//! ## JDC Runtime Module
//!
//! Provides [`JdcRuntime`], a structured state-machine orchestrating the Job Declarator
//! Client's (JDC) initialization, bootstrap stages, background service loops, and graceful teardown
//! or fallback.

use std::{sync::Arc, thread::JoinHandle};

use async_channel::{Receiver, Sender, unbounded};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    fallback_coordinator::FallbackCoordinator,
    stratum_core::{
        bitcoin::TxOut,
        parsers_sv2::{JobDeclarationOwned, MiningOwned, TemplateDistributionOwned, Tlv},
    },
    task_manager::TaskManager,
    tp_type::{TemplateProviderType, resolve_ipc_socket_path},
    upstream_selector::{Attempt, UpstreamSelector},
    utils::types::{DownstreamId, GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS, InboundFrame, OutboundFrame},
};
use tracing::{debug, error, info, warn};

use crate::{
    JobDeclaratorClient,
    channel_manager::ChannelManager,
    config::ConfigJDCMode,
    error::{Action, JDCError, JDCErrorKind, JDCResult},
    jd_mode::JDMode,
    job_declarator::JobDeclarator,
    template_receiver::{
        bitcoin_core::{BitcoinCoreSv2TDPConfig, connect_to_bitcoin_core},
        sv2_tp::Sv2Tp,
    },
    upstream::Upstream,
    utils::{UpstreamEntry, UpstreamState},
};
#[cfg(feature = "monitoring")]
use std::net::SocketAddr;

struct Io {
    channel_manager_to_upstream_sender: Sender<OutboundFrame>,
    channel_manager_to_upstream_receiver: Receiver<OutboundFrame>,
    upstream_to_channel_manager_sender: Sender<InboundFrame>,
    upstream_to_channel_manager_receiver: Receiver<InboundFrame>,
    channel_manager_to_jd_sender: Sender<JobDeclarationOwned>,
    channel_manager_to_jd_receiver: Receiver<JobDeclarationOwned>,
    jd_to_channel_manager_sender: Sender<JobDeclarationOwned>,
    jd_to_channel_manager_receiver: Receiver<JobDeclarationOwned>,
    downstream_to_channel_manager_sender: Sender<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
    downstream_to_channel_manager_receiver: Receiver<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
    channel_manager_to_tp_sender: Sender<TemplateDistributionOwned>,
    channel_manager_to_tp_receiver: Receiver<TemplateDistributionOwned>,
    tp_to_channel_manager_sender: Sender<TemplateDistributionOwned>,
    tp_to_channel_manager_receiver: Receiver<TemplateDistributionOwned>,
}

struct BitcoinCoreSv2Handle {
    join_handle: JoinHandle<()>,
    cancellation_token: CancellationToken,
}

/// The core coordinator of the JDC runtime, parameterized by its current bootstrap `State`.
///
/// It manages the lifecycle of essential sub-services and channels, ensuring resources
/// are correctly initialized, passed to background executors, and cleanly torn down.
pub(super) struct JdcRuntime<State> {
    miner_coinbase_outputs: Vec<TxOut>,
    mode: JDMode,
    fallback_coordinator: FallbackCoordinator,
    task_manager: Arc<TaskManager>,
    bitcoin_core_sv2: Option<BitcoinCoreSv2Handle>,
    jd_client: JobDeclaratorClient,
    upstreams: UpstreamSelector<UpstreamEntry>,
    state: State,
}

pub(super) struct Init;

struct IoReady {
    io: Io,
}

pub(super) struct TemplateProviderReady {
    io: Io,
}

struct ChannelManagerReady {
    io: Io,
    channel_manager: ChannelManager,
}

struct UpstreamReady {
    io: Io,
    channel_manager: ChannelManager,
}

struct SoloMiningReady {
    io: Io,
    channel_manager: ChannelManager,
}

pub(super) struct Running {
    io: Io,
}

pub(super) struct Failed;

#[must_use = "bootstrap errors include a partially initialized runtime that must be shut down"]
pub(super) struct BootstrapError {
    kind: JDCErrorKind,
    runtime: JdcRuntime<Failed>,
}

impl BootstrapError {
    pub(super) fn into_parts(self) -> (JDCErrorKind, JdcRuntime<Failed>) {
        (self.kind, self.runtime)
    }
}

impl<State> From<(JDCErrorKind, JdcRuntime<State>)> for BootstrapError {
    fn from((kind, runtime): (JDCErrorKind, JdcRuntime<State>)) -> Self {
        Self {
            kind,
            runtime: runtime.into_failed(),
        }
    }
}

impl<State> JdcRuntime<State> {
    #[cfg(feature = "monitoring")]
    fn start_monitoring_tasks(
        &self,
        channel_manager: &ChannelManager,
        monitoring_addr: SocketAddr,
    ) -> Result<(), String> {
        let refresh_interval = std::time::Duration::from_secs(
            self.jd_client
                .config
                .monitoring_cache_refresh_secs()
                .unwrap_or(15),
        );

        let monitoring_server = stratum_apps::monitoring::MonitoringServer::new(
            monitoring_addr,
            Some(Arc::new(channel_manager.clone())),
            Some(Arc::new(channel_manager.clone())),
            refresh_interval,
        )
        .map_err(|e| format!("failed to initialize monitoring server: {e}"))?;

        let cancellation_token_clone = self.jd_client.cancellation_token.clone();
        let fallback_coordinator_token = self.fallback_coordinator.token();
        let shutdown_signal = async move {
            tokio::select! {
                _ = cancellation_token_clone.cancelled() => {
                    debug!("Monitoring server received shutdown signal");
                }
                _ = fallback_coordinator_token.cancelled() => {
                    debug!("Monitoring server fallback triggered");
                }
            }
        };

        self.task_manager.spawn(self.fallback_coordinator.track({
            let cancellation_token = self.jd_client.cancellation_token.clone();
            async move {
                if let Err(e) = monitoring_server.run(shutdown_signal).await {
                    error!(error = ?e, "Monitoring server encountered an error");
                    cancellation_token.cancel();
                }

                debug!("Monitoring server task exited");
            }
        }));

        let telemetry_cm = channel_manager.clone();
        self.task_manager.spawn(self.fallback_coordinator.track({
            let cancellation_token = self.jd_client.cancellation_token.clone();
            let fallback_token = self.fallback_coordinator.token();
            async move {
                telemetry_cm
                    .run_miner_telemetry_loop(refresh_interval, cancellation_token, fallback_token)
                    .await;

                debug!("JDC miner telemetry task exited");
            }
        }));

        Ok(())
    }

    async fn start_services_inner(
        &self,
        io: &Io,
        channel_manager: ChannelManager,
    ) -> Result<(), JDCErrorKind> {
        // Start monitoring server if configured
        #[cfg(feature = "monitoring")]
        if let Some(monitoring_addr) = self.jd_client.config.monitoring_address() {
            debug!(address = %monitoring_addr, "Initializing monitoring server");
            self.start_monitoring_tasks(&channel_manager, monitoring_addr)
                .map_err(JDCErrorKind::MonitoringServerError)?;
        }

        let config = self.jd_client.config.clone();
        let cancellation_token = self.jd_client.cancellation_token.clone();
        let task_manager = self.task_manager.clone();
        let fallback_coordinator = self.fallback_coordinator.clone();
        let downstream_to_channel_manager_sender = io.downstream_to_channel_manager_sender.clone();

        channel_manager
            .clone()
            .start(
                cancellation_token.clone(),
                fallback_coordinator.clone(),
                task_manager.clone(),
                self.miner_coinbase_outputs.clone(),
            )
            .await
            .map_err(|e| e.kind)?;

        channel_manager
            .start_downstream_server(
                config.responder_credentials().clone(),
                *config.listening_address(),
                task_manager,
                cancellation_token.clone(),
                fallback_coordinator,
                downstream_to_channel_manager_sender,
                config.supported_downstream_extensions().to_vec(),
                config.required_downstream_extensions().to_vec(),
            )
            .await
            .map_err(|e| e.kind)?;

        if config.mode != ConfigJDCMode::SoloMining {
            self.start_upstream_probe();
        }

        Ok(())
    }

    fn pair_connector(&self) -> PairConnector {
        let config = &self.jd_client.config;
        PairConnector {
            cancellation_token: self.jd_client.cancellation_token.clone(),
            task_manager: self.task_manager.clone(),
            required_extensions: config.required_extensions().to_vec(),
            min_version: config.min_supported_version(),
            max_version: config.max_supported_version(),
            mode: self.mode.clone(),
        }
    }

    // Probes the upstreams ranked above the active one, or all of them while mining solo, and
    // switches to the first that answers through this generation's fallback.
    fn start_upstream_probe(&self) {
        // The JDS answering `SetupConnection` activates the mode it is given, so a probe gets a
        // mode of its own rather than one shared with the running generation.
        let connector = PairConnector {
            mode: JDMode::new(self.jd_client.config.mode),
            ..self.pair_connector()
        };
        self.upstreams.start_probe(
            &self.task_manager,
            self.jd_client.cancellation_token.clone(),
            &self.fallback_coordinator,
            move |upstream_entry, fallback_coordinator| {
                let connector = connector.clone();
                async move {
                    connector
                        .connect(
                            &upstream_entry,
                            PairChannels::unused(),
                            fallback_coordinator,
                        )
                        .await
                        .map(|_| ())
                        .map_err(|e| e.kind)
                }
            },
        );
    }

    fn into_failed(self) -> JdcRuntime<Failed> {
        JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: self.fallback_coordinator,
            task_manager: self.task_manager,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: Failed,
        }
    }

    /// Performs a coordinated, graceful shutdown of the runtime.
    ///
    /// Signals cancellation to all active sub-services and background tasks, awaiting
    /// their clean termination up to a configured graceful timeout, and finally marks the
    /// owning [`JobDeclaratorClient`] as stopped — callers do not need to do so themselves.
    pub(super) async fn shutdown(self) {
        self.jd_client.cancellation_token.cancel();

        if let Some(bitcoin_core_sv2) = self.bitcoin_core_sv2 {
            bitcoin_core_sv2.cancellation_token.cancel();

            debug!("Waiting for Bitcoin Core Template Provider thread to shut down");
            match bitcoin_core_sv2.join_handle.join() {
                Ok(_) => debug!("Bitcoin Core Template Provider thread shutdown complete"),
                Err(e) => {
                    error!(error = ?e, "Bitcoin Core Template Provider thread panicked or errored")
                }
            }
        }

        debug!(
            timeout_secs = GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS,
            "Graceful shutdown: waiting for tasks to finish"
        );
        match tokio::time::timeout(
            std::time::Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS),
            self.task_manager.join_all(),
        )
        .await
        {
            Ok(_) => {
                debug!("All tasks joined cleanly");
            }
            Err(_) => {
                warn!(
                    timeout_secs = GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS,
                    "Tasks did not finish within timeout; aborting"
                );
                self.task_manager.abort_all().await;
                debug!("Joining aborted tasks");
                self.task_manager.join_all().await;
                debug!("Forced shutdown complete");
            }
        }
        self.jd_client.mark_stopped();
        info!("Job Declarator Client shutdown complete");
    }
}

impl JdcRuntime<Init> {
    pub(super) fn new(jd_client: JobDeclaratorClient) -> Result<Self, JDCErrorKind> {
        let miner_coinbase_outputs = vec![jd_client.config.get_txout()];
        let mode = JDMode::new(jd_client.config.mode);
        let upstreams =
            UpstreamSelector::new(jd_client.config.upstreams().iter().map(|u| UpstreamEntry {
                pool_host: u.pool_address.clone(),
                pool_port: u.pool_port,
                jds_host: u.jds_address.clone(),
                jds_port: u.jds_port,
                authority_pubkey: u.authority_pubkey,
                user_identity: u.user_identity.clone(),
            }))
            .with_initial_backoff(jd_client.initial_upstream_backoff);

        Ok(JdcRuntime {
            miner_coinbase_outputs,
            mode,
            fallback_coordinator: FallbackCoordinator::new(),
            task_manager: Arc::new(TaskManager::new()),
            bitcoin_core_sv2: None,
            jd_client,
            upstreams,
            state: Init,
        })
    }

    /// Drives the linear bootstrap sequence of the JDC, transitioning the runtime
    /// from [`Init`] to the active [`Running`] state.
    ///
    /// If an intermediate phase fails, the caller receives the partially initialized
    /// runtime and is responsible for shutting down any resources that were already started.
    pub(super) async fn bootstrap(self) -> Result<JdcRuntime<Running>, BootstrapError> {
        let runtime = self.bootstrap_io();

        let runtime = runtime.bootstrap_template_provider().await?;

        runtime.bootstrap_mining().await
    }

    fn bootstrap_io(self) -> JdcRuntime<IoReady> {
        let (channel_manager_to_upstream_sender, channel_manager_to_upstream_receiver) =
            unbounded();
        let (upstream_to_channel_manager_sender, upstream_to_channel_manager_receiver) =
            unbounded();

        let (channel_manager_to_jd_sender, channel_manager_to_jd_receiver) = unbounded();
        let (jd_to_channel_manager_sender, jd_to_channel_manager_receiver) = unbounded();

        let (downstream_to_channel_manager_sender, downstream_to_channel_manager_receiver) =
            unbounded();

        let (channel_manager_to_tp_sender, channel_manager_to_tp_receiver) = unbounded();
        let (tp_to_channel_manager_sender, tp_to_channel_manager_receiver) = unbounded();

        JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: self.fallback_coordinator,
            task_manager: self.task_manager,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: IoReady {
                io: Io {
                    channel_manager_to_upstream_sender,
                    channel_manager_to_upstream_receiver,
                    upstream_to_channel_manager_sender,
                    upstream_to_channel_manager_receiver,
                    channel_manager_to_jd_sender,
                    channel_manager_to_jd_receiver,
                    jd_to_channel_manager_sender,
                    jd_to_channel_manager_receiver,
                    downstream_to_channel_manager_sender,
                    downstream_to_channel_manager_receiver,
                    channel_manager_to_tp_sender,
                    channel_manager_to_tp_receiver,
                    tp_to_channel_manager_sender,
                    tp_to_channel_manager_receiver,
                },
            },
        }
    }
}

impl JdcRuntime<IoReady> {
    async fn bootstrap_template_provider(
        self,
    ) -> Result<JdcRuntime<TemplateProviderReady>, (JDCErrorKind, JdcRuntime<IoReady>)> {
        let mut bitcoin_core_sv2: Option<BitcoinCoreSv2Handle> = None;

        match self.jd_client.config.template_provider_type().clone() {
            TemplateProviderType::Sv2Tp {
                address,
                public_key,
            } => {
                let template_receiver = match Sv2Tp::new(
                    address.clone(),
                    public_key,
                    self.state.io.channel_manager_to_tp_receiver.clone(),
                    self.state.io.tp_to_channel_manager_sender.clone(),
                    self.jd_client.cancellation_token.clone(),
                    self.task_manager.clone(),
                )
                .await
                {
                    Ok(template_receiver) => template_receiver,
                    Err(e) => {
                        debug!(error = ?e, "Failed to initialize SV2 Template Provider");
                        return Err((e.kind, self));
                    }
                };

                let cancellation_token_tp = self.jd_client.cancellation_token.clone();
                let task_manager_cl = self.task_manager.clone();

                if let Err(e) = template_receiver
                    .start(address.clone(), cancellation_token_tp, task_manager_cl)
                    .await
                {
                    debug!(error = ?e, "Failed to start SV2 Template Provider");
                    return Err((e.kind, self));
                }

                info!("SV2 handshake completed with Template Provider {address}");
            }
            TemplateProviderType::BitcoinCoreIpc {
                network,
                data_dir,
                fee_threshold,
                min_interval,
            } => {
                let unix_socket_path = match resolve_ipc_socket_path(&network, data_dir) {
                    Some(unix_socket_path) => unix_socket_path,
                    None => {
                        error!(
                            "Could not determine Bitcoin data directory; please set data_dir in config"
                        );
                        return Err((JDCErrorKind::InvalidBitcoinDataDir, self));
                    }
                };

                info!(
                    "Using Bitcoin Core IPC Template Provider at {}",
                    unix_socket_path.display()
                );

                // incoming and outgoing TDP channels from the perspective of BitcoinCoreSv2TDP
                let incoming_tdp_receiver = self.state.io.channel_manager_to_tp_receiver.clone();
                let outgoing_tdp_sender = self.state.io.tp_to_channel_manager_sender.clone();

                let bitcoin_core_cancellation_token = CancellationToken::new();
                let max_past_jobs = self.jd_client.config.max_past_jobs();
                // One template per job a channel can still accept a share on: the active job
                // plus the past ones it keeps, each built from its own template. A zero is not a
                // job count but the "use the default" marker, so it is dropped to `None` here and
                // the runtime picks its own default.
                let max_same_tip_templates = match max_past_jobs {
                    Some(jobs) if jobs > 0 => Some(jobs.saturating_add(1)),
                    _ => None,
                };

                let bitcoin_core_config = BitcoinCoreSv2TDPConfig {
                    unix_socket_path,
                    fee_threshold,
                    min_interval,
                    max_same_tip_templates,
                    incoming_tdp_receiver,
                    outgoing_tdp_sender,
                    cancellation_token: bitcoin_core_cancellation_token.clone(),
                };

                bitcoin_core_sv2 = Some(BitcoinCoreSv2Handle {
                    join_handle: connect_to_bitcoin_core(
                        bitcoin_core_config,
                        self.jd_client.cancellation_token.clone(),
                        self.task_manager.clone(),
                    )
                    .await,
                    cancellation_token: bitcoin_core_cancellation_token,
                });
            }
        }

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: self.fallback_coordinator,
            task_manager: self.task_manager,
            bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: TemplateProviderReady { io: self.state.io },
        })
    }
}

impl JdcRuntime<TemplateProviderReady> {
    pub(super) async fn bootstrap_mining(self) -> Result<JdcRuntime<Running>, BootstrapError> {
        let runtime = self.bootstrap_channel_manager().await?;

        if runtime.jd_client.config.mode == ConfigJDCMode::SoloMining {
            return Ok(runtime.into_solo_mining().start_services().await?);
        }

        match runtime.try_upstream().await {
            Ok(upstream_ready) => Ok(upstream_ready.start_services().await?),
            Err((JDCErrorKind::NoUpstreamConfig(mode), runtime)) => {
                error!(
                    ?mode,
                    "Invalid configuration: Job Declarator Client mode is non-solo but no SV2 server addresses were configured"
                );
                Err((JDCErrorKind::NoUpstreamConfig(mode), runtime).into())
            }
            Err((_, template_provider_ready)) => {
                warn!("SV2 server initialization failed; falling back to solo mining mode");
                Ok(template_provider_ready
                    .into_solo_mining()
                    .start_services()
                    .await?)
            }
        }
    }

    async fn bootstrap_channel_manager(
        self,
    ) -> Result<JdcRuntime<ChannelManagerReady>, (JDCErrorKind, JdcRuntime<TemplateProviderReady>)>
    {
        let channel_manager = match ChannelManager::new(
            self.jd_client.config.clone(),
            self.state.io.channel_manager_to_upstream_sender.clone(),
            self.state.io.upstream_to_channel_manager_receiver.clone(),
            self.state.io.channel_manager_to_jd_sender.clone(),
            self.state.io.jd_to_channel_manager_receiver.clone(),
            self.state.io.channel_manager_to_tp_sender.clone(),
            self.state.io.tp_to_channel_manager_receiver.clone(),
            self.state.io.downstream_to_channel_manager_receiver.clone(),
            self.miner_coinbase_outputs.clone(),
            self.jd_client.config.supported_extensions().to_vec(),
            self.jd_client.config.required_extensions().to_vec(),
            self.mode.clone(),
        )
        .await
        {
            Ok(cm) => cm,
            Err(e) => return Err((e.kind, self)),
        };

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: self.fallback_coordinator,
            task_manager: self.task_manager,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: ChannelManagerReady {
                io: self.state.io,
                channel_manager,
            },
        })
    }
}

impl JdcRuntime<ChannelManagerReady> {
    async fn try_upstream(
        self,
    ) -> Result<JdcRuntime<UpstreamReady>, (JDCErrorKind, JdcRuntime<ChannelManagerReady>)> {
        if self.upstreams.is_empty() {
            return Err((
                JDCErrorKind::NoUpstreamConfig(self.jd_client.config.mode),
                self,
            ));
        }

        debug!("Attempting to initialize upstream");

        match self.initialize_jd().await {
            Ok((upstream, job_declarator, user_identity)) => {
                upstream
                    .start(
                        self.jd_client.cancellation_token.clone(),
                        self.fallback_coordinator.clone(),
                        self.task_manager.clone(),
                    )
                    .await;

                job_declarator
                    .start(
                        self.jd_client.cancellation_token.clone(),
                        self.fallback_coordinator.clone(),
                        self.task_manager.clone(),
                    )
                    .await;

                self.state.channel_manager.set_user_identity(user_identity);
                self.state
                    .channel_manager
                    .upstream_state
                    .set(UpstreamState::NoChannel);
                _ = self.state.channel_manager.allocate_tokens(2).await;

                Ok(JdcRuntime {
                    miner_coinbase_outputs: self.miner_coinbase_outputs,
                    mode: self.mode,
                    fallback_coordinator: self.fallback_coordinator,
                    task_manager: self.task_manager,
                    bitcoin_core_sv2: self.bitcoin_core_sv2,
                    jd_client: self.jd_client,
                    upstreams: self.upstreams,
                    state: UpstreamReady {
                        io: self.state.io,
                        channel_manager: self.state.channel_manager,
                    },
                })
            }
            Err(e) => {
                debug!(error = ?e, "Failed to initialize SV2 server connection");
                Err((e, self))
            }
        }
    }

    fn into_solo_mining(self) -> JdcRuntime<SoloMiningReady> {
        info!("Starting in solo mining mode");
        self.mode.set_solo_mining();

        JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: self.fallback_coordinator,
            task_manager: self.task_manager,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: SoloMiningReady {
                io: self.state.io,
                channel_manager: self.state.channel_manager,
            },
        }
    }

    /// Connects to the first upstream pool + JD pair that answers, in priority order. The
    /// connections of each attempt are tied to that attempt's coordinator, which ends them if the
    /// attempt fails.
    async fn initialize_jd(&self) -> Result<(Upstream, JobDeclarator, String), JDCErrorKind> {
        let connector = self.pair_connector();
        let connect = |upstream_entry: UpstreamEntry, attempt: FallbackCoordinator| {
            let connector = connector.clone();
            let channels = PairChannels::of(&self.state.io);
            async move {
                match connector.connect(&upstream_entry, channels, attempt).await {
                    Ok((upstream, job_declarator)) => {
                        Attempt::Connected((upstream, job_declarator, upstream_entry.user_identity))
                    }
                    Err(e) if e.action.is_shutdown() => Attempt::Abort(e.kind),
                    Err(e) => {
                        warn!(
                            server = %upstream_entry,
                            error = %e.kind,
                            "Could not connect to SV2 server; trying next"
                        );
                        Attempt::Failed
                    }
                }
            }
        };
        let walk = self.upstreams.walk(&self.fallback_coordinator, connect);

        tokio::select! {
            biased;
            _ = self.jd_client.cancellation_token.cancelled() => {
                debug!("Shutdown requested while connecting to SV2 server");
                Err(JDCErrorKind::CouldNotInitiateSystem)
            }
            outcome = walk => match outcome {
                Attempt::Connected(connected) => Ok(connected),
                Attempt::Failed => Err(JDCErrorKind::CouldNotInitiateSystem),
                Attempt::Abort(kind) => Err(kind),
            },
        }
    }
}

// What connecting to a Pool/JDS pair takes besides the pair itself and the channels and
// coordinator its connections are tied to. The probe task holds a copy, as it connects outside
// any runtime state.
#[derive(Clone)]
struct PairConnector {
    cancellation_token: CancellationToken,
    task_manager: Arc<TaskManager>,
    required_extensions: Vec<u16>,
    min_version: u16,
    max_version: u16,
    mode: JDMode,
}

// The channels a pair's connections exchange traffic with once they are started.
struct PairChannels {
    upstream_to_channel_manager: Sender<InboundFrame>,
    channel_manager_to_upstream: Receiver<OutboundFrame>,
    jd_to_channel_manager: Sender<JobDeclarationOwned>,
    channel_manager_to_jd: Receiver<JobDeclarationOwned>,
}

impl PairChannels {
    fn of(io: &Io) -> Self {
        Self {
            upstream_to_channel_manager: io.upstream_to_channel_manager_sender.clone(),
            channel_manager_to_upstream: io.channel_manager_to_upstream_receiver.clone(),
            jd_to_channel_manager: io.jd_to_channel_manager_sender.clone(),
            channel_manager_to_jd: io.channel_manager_to_jd_receiver.clone(),
        }
    }

    // Channels connected to nothing, for a pair that is probed and never started.
    fn unused() -> Self {
        Self {
            upstream_to_channel_manager: unbounded().0,
            channel_manager_to_upstream: unbounded().1,
            jd_to_channel_manager: unbounded().0,
            channel_manager_to_jd: unbounded().1,
        }
    }
}

impl PairConnector {
    // Connects to a Pool/JDS pair and sets up both connections.
    //
    // The pair is usable only once both the Pool and the JDS have answered their
    // `SetupConnection`, so a failed setup fails the attempt like a failed connection does,
    // whatever action its error carries. The connections are tied to `fallback_coordinator`, whose
    // fallback closes JDC's side of each.
    #[cfg_attr(not(test), hotpath::measure)]
    async fn connect(
        &self,
        upstream_entry: &UpstreamEntry,
        channels: PairChannels,
        fallback_coordinator: FallbackCoordinator,
    ) -> JDCResult<(Upstream, JobDeclarator), super::error::JobDeclaratorClient> {
        let mut upstream = Upstream::new(
            upstream_entry,
            channels.upstream_to_channel_manager,
            channels.channel_manager_to_upstream,
            self.cancellation_token.clone(),
            fallback_coordinator.clone(),
            self.task_manager.clone(),
            self.required_extensions.clone(),
        )
        .await
        .map_err(Self::failed_attempt)?;
        upstream
            .setup_connection(self.min_version, self.max_version)
            .await
            .map_err(Self::failed_attempt)?;

        let mut job_declarator = JobDeclarator::new(
            upstream_entry,
            channels.jd_to_channel_manager,
            channels.channel_manager_to_jd,
            self.cancellation_token.clone(),
            fallback_coordinator,
            self.mode.clone(),
            self.task_manager.clone(),
        )
        .await
        .map_err(Self::failed_attempt)?;
        job_declarator
            .setup_connection()
            .await
            .map_err(Self::failed_attempt)?;

        Ok((upstream, job_declarator))
    }

    // The error of a failed step in an attempt at a Pool/JDS pair: one asking for a shutdown still
    // shuts JDC down, and any other fails the attempt, so JDC retries the pair or moves on.
    fn failed_attempt<O>(err: JDCError<O>) -> JDCError<super::error::JobDeclaratorClient> {
        match err.action {
            Action::Shutdown => JDCError::shutdown(err.kind),
            _ => JDCError::fallback(err.kind),
        }
    }
}

impl JdcRuntime<UpstreamReady> {
    /// Activates the background execution loops of the [`ChannelManager`], downstream server, and
    /// monitoring server, transitioning the runtime to [`Running`].
    async fn start_services(
        self,
    ) -> Result<JdcRuntime<Running>, (JDCErrorKind, JdcRuntime<UpstreamReady>)> {
        if let Err(e) = self
            .start_services_inner(&self.state.io, self.state.channel_manager.clone())
            .await
        {
            return Err((e, self));
        }

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: self.fallback_coordinator,
            task_manager: self.task_manager,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: Running { io: self.state.io },
        })
    }
}

impl JdcRuntime<SoloMiningReady> {
    /// Activates the background execution loops of the [`ChannelManager`], downstream server, and
    /// monitoring server, transitioning the runtime to [`Running`].
    async fn start_services(
        self,
    ) -> Result<JdcRuntime<Running>, (JDCErrorKind, JdcRuntime<SoloMiningReady>)> {
        if let Err(e) = self
            .start_services_inner(&self.state.io, self.state.channel_manager.clone())
            .await
        {
            return Err((e, self));
        }

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: self.fallback_coordinator,
            task_manager: self.task_manager,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: Running { io: self.state.io },
        })
    }
}

pub(super) enum RuntimeEvent {
    Shutdown,
    Fallback,
}

impl JdcRuntime<Running> {
    pub(super) async fn wait(&self) -> RuntimeEvent {
        debug!("Spawning status listener task");
        let fallback_token = self.fallback_coordinator.token();

        tokio::select! {
            biased;

            _ = self.jd_client.cancellation_token.cancelled() => {
                RuntimeEvent::Shutdown
            }
            _ = fallback_token.cancelled() => {
                if self.upstreams.disconnected() {
                    warn!(
                        "SV2 server / Job Declarator Server connection dropped; attempting reconnection"
                    );
                } else {
                    info!("Fallback triggered; switching SV2 server");
                }
                RuntimeEvent::Fallback
            }
        }
    }

    pub(super) async fn cleanup_for_fallback(self) -> JdcRuntime<TemplateProviderReady> {
        // trigger fallback and wait for all components to finish cleanup
        self.fallback_coordinator.trigger_fallback_and_wait().await;
        self.mode.set_solo_mining();
        debug!("Fallback cleanup completed");

        let (channel_manager_to_upstream_sender, channel_manager_to_upstream_receiver) =
            unbounded();
        let (upstream_to_channel_manager_sender, upstream_to_channel_manager_receiver) =
            unbounded();
        let (channel_manager_to_jd_sender, channel_manager_to_jd_receiver) = unbounded();
        let (jd_to_channel_manager_sender, jd_to_channel_manager_receiver) = unbounded();
        let (downstream_to_channel_manager_sender, downstream_to_channel_manager_receiver) =
            unbounded();

        let new_io = Io {
            channel_manager_to_upstream_sender,
            channel_manager_to_upstream_receiver,
            upstream_to_channel_manager_sender,
            upstream_to_channel_manager_receiver,
            channel_manager_to_jd_sender,
            channel_manager_to_jd_receiver,
            jd_to_channel_manager_sender,
            jd_to_channel_manager_receiver,
            downstream_to_channel_manager_sender,
            downstream_to_channel_manager_receiver,
            // Re-use TP channels from running session
            channel_manager_to_tp_sender: self.state.io.channel_manager_to_tp_sender,
            channel_manager_to_tp_receiver: self.state.io.channel_manager_to_tp_receiver,
            tp_to_channel_manager_sender: self.state.io.tp_to_channel_manager_sender,
            tp_to_channel_manager_receiver: self.state.io.tp_to_channel_manager_receiver,
        };

        JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            fallback_coordinator: FallbackCoordinator::new(),
            task_manager: self.task_manager,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: TemplateProviderReady { io: new_io },
        }
    }
}
