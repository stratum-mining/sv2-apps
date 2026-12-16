//! ## JDC Runtime Module
//!
//! Provides [`JdcRuntime`], a structured state-machine orchestrating the Job Declarator
//! Client's (JDC) initialization, bootstrap stages, background service loops, and graceful teardown
//! or fallback.
//!
//! A [`JdcRuntime`] is one mining run: the connection to the Template Provider, the channel
//! manager, the downstream server and the connections to an upstream. It falls back from one
//! upstream to another by itself, and is over when JDC shuts down or when one of its components
//! stops on an error. [`JobDeclaratorClient::start`] then starts the next one.

use std::{sync::Arc, time::Duration};

use async_channel::{Receiver, Sender, unbounded};
use stratum_apps::{
    app_state::{ReasonCode, StopHandle},
    bitcoin_core_sv2::CancellationToken,
    bitcoin_core_tdp::{BitcoinCoreSv2TDPConfig, connect_to_bitcoin_core},
    fallback_coordinator::FallbackCoordinator,
    mining_run::MiningRun,
    stratum_core::{
        bitcoin::TxOut,
        parsers_sv2::{JobDeclarationOwned, MiningOwned, TemplateDistributionOwned, Tlv},
    },
    task_manager::TaskManager,
    tp_type::{TemplateProviderType, resolve_ipc_socket_path},
    upstream_selector::{Attempt, UpstreamSelector},
    utils::types::{DownstreamId, GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS, InboundFrame, OutboundFrame},
};
use tracing::{error, info, warn};

use crate::{
    JobDeclaratorClient,
    channel_manager::ChannelManager,
    config::ConfigJDCMode,
    error::JDCErrorKind,
    jd_mode::JDMode,
    job_declarator::JobDeclarator,
    template_receiver::sv2_tp::Sv2Tp,
    upstream::Upstream,
    utils::{UpstreamEntry, UpstreamState},
};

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

/// The core coordinator of the JDC runtime, parameterized by its current bootstrap `State`.
///
/// It manages the lifecycle of essential sub-services and channels, ensuring resources
/// are correctly initialized, passed to background executors, and cleanly torn down.
pub(super) struct JdcRuntime<State> {
    miner_coinbase_outputs: Vec<TxOut>,
    mode: JDMode,
    // What the components stop on, and spawn their tasks on.
    stop_handle: StopHandle,
    task_manager: Arc<TaskManager>,
    fallback_coordinator: FallbackCoordinator,
    jd_client: Arc<JobDeclaratorClient>,
    upstreams: UpstreamSelector<UpstreamEntry>,
    state: State,
}

pub(super) struct Init;

struct IoReady {
    io: Io,
}

struct TemplateProviderReady {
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

struct Running {
    io: Io,
}

impl<State> JdcRuntime<State> {
    // Makes this channel manager what the monitoring server reports from, and starts the miner
    // telemetry loop, which ends with it.
    #[cfg(feature = "monitoring")]
    fn start_monitoring_tasks(&self, channel_manager: &ChannelManager) {
        let _ = self
            .jd_client
            .monitoring_source
            .set(Some(Arc::new(channel_manager.clone())));

        let telemetry_cm = channel_manager.clone();
        self.task_manager.spawn(self.fallback_coordinator.track({
            let refresh_interval = self.jd_client.monitoring_refresh_interval();
            let cancellation_token = (*self.stop_handle).clone();
            let fallback_token = self.fallback_coordinator.token();
            async move {
                telemetry_cm
                    .run_miner_telemetry_loop(refresh_interval, cancellation_token, fallback_token)
                    .await;

                info!("JDC miner telemetry task exited");
            }
        }));
    }

    async fn start_services_inner(
        &self,
        io: &Io,
        channel_manager: ChannelManager,
    ) -> Result<(), JDCErrorKind> {
        #[cfg(feature = "monitoring")]
        if self.jd_client.config.monitoring_address().is_some() {
            self.start_monitoring_tasks(&channel_manager);
        }

        let config = self.jd_client.config.clone();
        let stop_handle = self.stop_handle.clone();
        let task_manager = self.task_manager.clone();
        let fallback_coordinator = self.fallback_coordinator.clone();
        let downstream_to_channel_manager_sender = io.downstream_to_channel_manager_sender.clone();

        channel_manager
            .clone()
            .start(
                stop_handle.clone(),
                fallback_coordinator.clone(),
                task_manager.clone(),
                self.miner_coinbase_outputs.clone(),
            )
            .await
            .map_err(|e| e.kind)?;

        let listening_address = *config.listening_address();
        channel_manager
            .start_downstream_server(
                config.responder_credentials().clone(),
                listening_address,
                task_manager,
                stop_handle,
                fallback_coordinator,
                downstream_to_channel_manager_sender,
                config.supported_downstream_extensions().to_vec(),
                config.required_downstream_extensions().to_vec(),
            )
            .await
            .map_err(|e| {
                self.stop_handle.fail(
                    ReasonCode::ListenerFailed,
                    format_args!("Cannot accept miners on {listening_address}: {}", e.kind),
                );
                e.kind
            })?;
        // The downstream port is open, so it is no longer what keeps JDC from being ready.
        self.stop_handle
            .state()
            .recovered_from(ReasonCode::ListenerFailed);

        if config.mode != ConfigJDCMode::SoloMining {
            self.start_upstream_probe();
        }

        Ok(())
    }

    fn pair_connector(&self) -> PairConnector {
        let config = &self.jd_client.config;
        PairConnector {
            cancellation_token: (*self.stop_handle).clone(),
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
            (*self.stop_handle).clone(),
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
                }
            },
        );
    }
}

impl JdcRuntime<Init> {
    /// The runtime of `mining_run`. `upstreams` is the same for every run, as it remembers which
    /// of them failed.
    pub(super) fn new(
        jd_client: Arc<JobDeclaratorClient>,
        mining_run: &MiningRun,
        upstreams: UpstreamSelector<UpstreamEntry>,
    ) -> Self {
        JdcRuntime {
            miner_coinbase_outputs: jd_client.config.get_txout().into_iter().collect(),
            mode: JDMode::new(jd_client.config.mode),
            stop_handle: mining_run.stop_handle(),
            task_manager: mining_run.task_manager(),
            fallback_coordinator: FallbackCoordinator::new(),
            jd_client,
            upstreams,
            state: Init,
        }
    }

    /// Mines until the run is stopped, falling back from one upstream to another. An error is why
    /// it could not start or go on.
    ///
    /// What it started is left for the owner of the run to finish.
    pub(super) async fn mine(self) -> Result<(), JDCErrorKind> {
        let mut running = self
            .bootstrap_io()
            .bootstrap_template_provider()
            .await?
            .bootstrap_mining()
            .await?;

        loop {
            match running.wait().await {
                RuntimeEvent::Stopped => return Ok(()),
                RuntimeEvent::Fallback => {
                    running = running
                        .cleanup_for_fallback()
                        .await?
                        .bootstrap_mining()
                        .await?;
                }
            }
        }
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
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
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
    // Connects to the Template Provider, or reports why it cannot be reached.
    async fn bootstrap_template_provider(
        self,
    ) -> Result<JdcRuntime<TemplateProviderReady>, JDCErrorKind> {
        match self.jd_client.config.template_provider_type().clone() {
            TemplateProviderType::Sv2Tp {
                address,
                public_key,
            } => {
                let report_unreachable = |kind: &JDCErrorKind| {
                    self.stop_handle.fail(
                        ReasonCode::TemplateProviderUnreachable,
                        format_args!("Cannot use the Template Provider at {address}: {kind}"),
                    );
                };
                let template_receiver = Sv2Tp::new(
                    address.clone(),
                    public_key,
                    self.state.io.channel_manager_to_tp_receiver.clone(),
                    self.state.io.tp_to_channel_manager_sender.clone(),
                    (*self.stop_handle).clone(),
                    self.task_manager.clone(),
                )
                .await
                .map_err(|e| {
                    error!(error = ?e, "Failed to initialize SV2 template receiver");
                    report_unreachable(&e.kind);
                    e.kind
                })?;

                template_receiver
                    .start(
                        address.clone(),
                        self.stop_handle.clone(),
                        self.task_manager.clone(),
                    )
                    .await
                    .map_err(|e| {
                        error!(error = ?e, "Failed to start SV2 template receiver");
                        report_unreachable(&e.kind);
                        e.kind
                    })?;

                info!("Sv2 Template Provider setup done");
            }
            TemplateProviderType::BitcoinCoreIpc {
                network,
                data_dir,
                fee_threshold,
                min_interval,
            } => {
                // JDC checked at startup that there is one.
                let unix_socket_path = resolve_ipc_socket_path(&network, data_dir)
                    .ok_or(JDCErrorKind::InvalidBitcoinDataDir)?;

                info!(
                    "Using Bitcoin Core IPC socket at: {}",
                    unix_socket_path.display()
                );

                // incoming and outgoing TDP channels from the perspective of BitcoinCoreSv2TDP
                let incoming_tdp_receiver = self.state.io.channel_manager_to_tp_receiver.clone();
                let outgoing_tdp_sender = self.state.io.tp_to_channel_manager_sender.clone();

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
                };

                // Mining starts once the connection is made, so that JDC connects to no upstream
                // and accepts no downstream while Bitcoin Core cannot be reached.
                let bitcoin_core_sv2 = connect_to_bitcoin_core(
                    bitcoin_core_config,
                    self.stop_handle.clone(),
                    self.task_manager.clone(),
                )
                .await
                .ok_or(JDCErrorKind::CouldNotInitiateSystem)?;

                // Its thread ends with the run, which waits for it like for its tasks.
                let stop_handle = self.stop_handle.clone();
                self.task_manager.spawn(async move {
                    stop_handle.cancelled().await;
                    bitcoin_core_sv2.close().await;
                });
            }
        }
        self.stop_handle
            .state()
            .recovered_from(ReasonCode::TemplateProviderUnreachable);

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: TemplateProviderReady { io: self.state.io },
        })
    }
}

impl JdcRuntime<TemplateProviderReady> {
    async fn bootstrap_mining(self) -> Result<JdcRuntime<Running>, JDCErrorKind> {
        let runtime = self.bootstrap_channel_manager().await?;

        if runtime.jd_client.config.mode == ConfigJDCMode::SoloMining {
            return runtime.into_solo_mining().start_services().await;
        }

        match runtime.try_upstream().await {
            Ok(upstream_ready) => upstream_ready.start_services().await,
            // Solo mining does not go on without templates either.
            Err((kind, runtime)) if runtime.stop_handle.is_cancelled() => Err(kind),
            Err((_, runtime)) => {
                info!("Upstream initialization failed; falling back to solo mining mode");
                runtime.into_solo_mining().start_services().await
            }
        }
    }

    async fn bootstrap_channel_manager(
        self,
    ) -> Result<JdcRuntime<ChannelManagerReady>, JDCErrorKind> {
        let channel_manager = ChannelManager::new(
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
        .map_err(|e| e.kind)?;

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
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
        info!("Attempting to initialize upstream...");

        match self.initialize_jd().await {
            Ok((upstream, job_declarator, user_identity)) => {
                upstream
                    .start(
                        self.stop_handle.clone(),
                        self.fallback_coordinator.clone(),
                        self.task_manager.clone(),
                    )
                    .await;

                job_declarator
                    .start(
                        self.stop_handle.clone(),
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
                    stop_handle: self.stop_handle,
                    task_manager: self.task_manager,
                    fallback_coordinator: self.fallback_coordinator,
                    jd_client: self.jd_client,
                    upstreams: self.upstreams,
                    state: UpstreamReady {
                        io: self.state.io,
                        channel_manager: self.state.channel_manager,
                    },
                })
            }
            Err(e) => {
                tracing::error!("Failed to initialize upstream: {:?}", e);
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
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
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
                    Err(kind) => {
                        warn!("Could not connect to {upstream_entry}: {kind}");
                        Attempt::Failed
                    }
                }
            }
        };
        let walk = self.upstreams.walk(&self.fallback_coordinator, connect);

        tokio::select! {
            biased;
            _ = self.stop_handle.cancelled() => {
                info!("Told to stop while connecting to an upstream");
                Err(JDCErrorKind::CouldNotInitiateSystem)
            }
            outcome = walk => match outcome {
                Attempt::Connected(connected) => Ok(connected),
                Attempt::Failed => Err(JDCErrorKind::CouldNotInitiateSystem),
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
    ) -> Result<(Upstream, JobDeclarator), JDCErrorKind> {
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
        .map_err(|e| e.kind)?;
        upstream
            .setup_connection(self.min_version, self.max_version)
            .await
            .map_err(|e| e.kind)?;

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
        .map_err(|e| e.kind)?;
        job_declarator
            .setup_connection()
            .await
            .map_err(|e| e.kind)?;

        Ok((upstream, job_declarator))
    }
}

impl JdcRuntime<UpstreamReady> {
    /// Activates the background execution loops of the [`ChannelManager`] and the downstream
    /// server, and makes the channel manager what the monitoring server reports from,
    /// transitioning the runtime to [`Running`].
    async fn start_services(self) -> Result<JdcRuntime<Running>, JDCErrorKind> {
        self.start_services_inner(&self.state.io, self.state.channel_manager.clone())
            .await?;

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: Running { io: self.state.io },
        })
    }
}

impl JdcRuntime<SoloMiningReady> {
    /// Activates the background execution loops of the [`ChannelManager`] and the downstream
    /// server, and makes the channel manager what the monitoring server reports from,
    /// transitioning the runtime to [`Running`].
    async fn start_services(self) -> Result<JdcRuntime<Running>, JDCErrorKind> {
        self.start_services_inner(&self.state.io, self.state.channel_manager.clone())
            .await?;

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: Running { io: self.state.io },
        })
    }
}

// What a running runtime waits for.
enum RuntimeEvent {
    // The run is stopped: JDC shuts down, or a component stopped on an error.
    Stopped,
    // The current upstream is to be left.
    Fallback,
}

impl JdcRuntime<Running> {
    async fn wait(&self) -> RuntimeEvent {
        let fallback_token = self.fallback_coordinator.token();

        tokio::select! {
            biased;

            _ = self.stop_handle.cancelled() => RuntimeEvent::Stopped,
            _ = fallback_token.cancelled() => {
                if self.upstreams.disconnected() {
                    warn!("Upstream/Job Declarator connection dropped — attempting reconnection...");
                } else {
                    info!("Fallback triggered, walking the upstreams");
                }
                RuntimeEvent::Fallback
            }
        }
    }

    // Leaves the current upstream, and returns the runtime ready to mine on another one. The
    // connection to the Template Provider stays. A component that does not stop in time ends the
    // run, which aborts it.
    async fn cleanup_for_fallback(self) -> Result<JdcRuntime<TemplateProviderReady>, JDCErrorKind> {
        self.stop_handle.state().starting();
        #[cfg(feature = "monitoring")]
        let _ = self.jd_client.monitoring_source.set(None);

        let timeout = Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS);
        tokio::time::timeout(
            timeout,
            self.fallback_coordinator.trigger_fallback_and_wait(),
        )
        .await
        .map_err(|_| JDCErrorKind::Timeout)?;
        info!("All components finished fallback cleanup");

        self.mode.set_solo_mining();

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

        Ok(JdcRuntime {
            miner_coinbase_outputs: self.miner_coinbase_outputs,
            mode: self.mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: FallbackCoordinator::new(),
            jd_client: self.jd_client,
            upstreams: self.upstreams,
            state: TemplateProviderReady { io: new_io },
        })
    }
}
