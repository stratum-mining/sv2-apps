//! ## Pool Runtime Module
//!
//! Provides [`PoolRuntime`], a structured state-machine orchestrating the pool's
//! initialization, bootstrap stages, background service loops, and graceful teardown.
//!
//! The embedded Job Declaration Server, the connection to the Template Provider, the channel
//! manager and the downstream server make up a [`MiningRun`]: they are torn down and built anew
//! when one of them stops on an error. The runtime itself lasts until the Pool is shut down, and
//! with it the monitoring server.

use std::sync::Arc;
use stratum_apps::stratum_core::parsers_sv2::{MiningOwned, TemplateDistributionOwned};

use async_channel::{Receiver, Sender, unbounded};

use stratum_apps::{
    app_state::ReasonCode,
    bitcoin_core_tdp::{BitcoinCoreConnection, BitcoinCoreSv2TDPConfig, connect_to_bitcoin_core},
    mining_run::{MiningRun, MiningRunEnd},
    stratum_core::{
        bitcoin::{TxOut, consensus::Encodable},
        parsers_sv2::Tlv,
    },
    task_manager::TaskManager,
    tp_type::TemplateProviderType,
    utils::types::{DownstreamId, GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS},
};
use tracing::{info, warn};

use jd_server_sv2::job_declarator::{
    JobDeclarator,
    job_validation::{JobValidationEngine, bitcoin_core_ipc::BitcoinCoreIPCEngine},
};

use super::PoolSv2;
use crate::{
    channel_manager::ChannelManager, error::PoolErrorKind, template_receiver::sv2_tp::Sv2Tp,
};

struct Io {
    downstream_to_channel_manager_sender: Sender<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
    downstream_to_channel_manager_receiver: Receiver<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
    channel_manager_to_tp_sender: Sender<TemplateDistributionOwned>,
    channel_manager_to_tp_receiver: Receiver<TemplateDistributionOwned>,
    tp_to_channel_manager_sender: Sender<TemplateDistributionOwned>,
    tp_to_channel_manager_receiver: Receiver<TemplateDistributionOwned>,
}

pub(super) struct Init;

struct IoReady {
    io: Io,
}

struct JdsReady {
    io: Io,
}

struct TemplateProviderReady {
    io: Io,
}

struct ChannelManagerReady {
    io: Io,
    channel_manager: ChannelManager,
}

pub(super) struct Running;

pub(super) struct Failed;

#[must_use = "bootstrap errors include a partially initialized runtime that must be torn down"]
pub(super) struct BootstrapError {
    kind: PoolErrorKind,
    runtime: PoolRuntime<Failed>,
}

impl BootstrapError {
    pub(super) fn into_parts(self) -> (PoolErrorKind, PoolRuntime<Failed>) {
        (self.kind, self.runtime)
    }
}

impl<State> From<(PoolErrorKind, PoolRuntime<State>)> for BootstrapError {
    // The run that could not be built ends here. A stage whose error has a reason of its own has
    // ended it already, for that reason.
    fn from((kind, runtime): (PoolErrorKind, PoolRuntime<State>)) -> Self {
        runtime.mining_run.fail(ReasonCode::InternalError, &kind);
        Self {
            kind,
            runtime: runtime.into_failed(),
        }
    }
}

/// The core coordinator of the Pool runtime, parameterized by its current bootstrap `State`.
///
/// It manages the lifecycle of essential sub-services and channels, ensuring resources
/// are correctly initialized, passed to background executors, and cleanly torn down.
pub(super) struct PoolRuntime<State> {
    pool: PoolSv2,
    // Runs what lasts as long as the Pool does: the monitoring server.
    task_manager: Arc<TaskManager>,
    mining_run: MiningRun,
    state: State,
    jd: Option<JobDeclarator>,
    bitcoin_core_sv2: Option<BitcoinCoreConnection>,
    encoded_outputs: Vec<u8>,
    coinbase_outputs: Vec<TxOut>,
}

impl<State> PoolRuntime<State> {
    fn into_failed(self) -> PoolRuntime<Failed> {
        PoolRuntime {
            pool: self.pool,
            task_manager: self.task_manager,
            mining_run: self.mining_run,
            state: Failed,
            jd: self.jd,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            encoded_outputs: self.encoded_outputs,
            coinbase_outputs: self.coinbase_outputs,
        }
    }

    // Stops what the current mining run started and waits until none of it is left: the embedded
    // Job Declaration Server, the connection to Bitcoin Core, and the tasks of the run, which
    // are aborted if they outlive the graceful timeout. The clients of the run are disconnected
    // by then, and its listening addresses are free. Tells whether the tasks all finished on
    // their own.
    async fn stop_mining(&mut self) -> bool {
        self.mining_run.stop();
        #[cfg(feature = "monitoring")]
        let _ = self.pool.monitoring_source.set(None);

        if let Some(jd) = self.jd.take() {
            // Waits for the thread of its own connection to Bitcoin Core, which is kept off the
            // runtime.
            if let Err(e) = tokio::task::spawn_blocking(move || jd.shutdown()).await {
                warn!("Could not wait for the Job Declarator to shut down: {e}");
            }
        }

        if let Some(bitcoin_core_sv2) = self.bitcoin_core_sv2.take() {
            bitcoin_core_sv2.close().await;
        }

        self.mining_run.finish().await
    }

    /// Ends the current mining run and returns the runtime of the next one, which nothing is
    /// built for yet. It is returned no sooner than [`PoolSv2::mining_restart_floor`] after the
    /// current run began, unless the Pool is shut down first.
    pub(super) async fn end_mining_run(mut self) -> PoolRuntime<Init> {
        self.stop_mining().await;
        let mining_run = self.mining_run.next(self.pool.mining_restart_floor).await;

        PoolRuntime {
            pool: self.pool,
            task_manager: self.task_manager,
            mining_run,
            state: Init,
            jd: None,
            bitcoin_core_sv2: None,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
        }
    }

    /// Performs a coordinated, graceful shutdown of the runtime.
    ///
    /// Signals cancellation to all active sub-services and background tasks, awaiting
    /// their clean termination up to a configured graceful timeout, and finally marks the
    /// owning [`PoolSv2`] as stopped — callers do not need to do so themselves.
    pub(super) async fn shutdown(mut self) {
        self.pool.cancellation_token.cancel();

        warn!(
            "Graceful shutdown: waiting {} seconds for tasks to finish",
            GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS
        );
        let mining_joined = self.stop_mining().await;
        let timeout = std::time::Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS);
        if self.task_manager.join_or_abort(timeout).await && mining_joined {
            info!("All tasks joined cleanly");
        } else {
            warn!("Forced shutdown complete");
        }

        self.pool.mark_stopped();
        info!("Pool shutdown complete.");
    }
}

#[allow(clippy::result_large_err)]
impl PoolRuntime<Init> {
    pub(super) async fn new(pool: PoolSv2) -> Result<Self, PoolErrorKind> {
        // Keys that are not valid when the Pool starts are an error in its configuration. Each
        // mining run checks them again, as they can expire, or be replaced in their file.
        pool.config.responder_credentials().check().await?;

        let coinbase_outputs: Vec<_> = pool.config.get_txout().into_iter().collect();
        let mut encoded_outputs = vec![];

        coinbase_outputs
            .consensus_encode(&mut encoded_outputs)
            .map_err(|err| PoolErrorKind::Io(err.into()))?;

        Ok(PoolRuntime {
            mining_run: MiningRun::new(&pool.cancellation_token),
            pool,
            task_manager: Arc::new(TaskManager::new()),
            state: Init,
            jd: None,
            bitcoin_core_sv2: None,
            coinbase_outputs,
            encoded_outputs,
        })
    }

    /// What the Pool lacks to mine, if anything: a payout script.
    pub(super) fn not_configured(&self) -> Option<&'static str> {
        self.coinbase_outputs
            .is_empty()
            .then_some("No payout script is configured")
    }

    /// Reports that the Pool is not configured, because of what it lacks.
    pub(super) fn report_not_configured(&self, missing: &str) {
        self.mining_run
            .state()
            .not_ready(ReasonCode::NotConfigured, missing);
    }

    /// Starts the monitoring server, if an address is configured for it. An address that cannot
    /// be bound is an error.
    ///
    /// The server runs until the Pool shuts down, whatever happens to mining in the meantime,
    /// and reports from the channel manager of the current mining run, or no clients while there
    /// is none.
    #[cfg(feature = "monitoring")]
    pub(super) async fn start_monitoring(&self) -> Result<(), PoolErrorKind> {
        let Some(monitoring_addr) = self.pool.config.monitoring_address() else {
            return Ok(());
        };
        info!("Initializing monitoring server on http://{monitoring_addr}");

        let monitoring_server = stratum_apps::monitoring::MonitoringServer::new(
            monitoring_addr,
            None, // Pool doesn't have channels opened with servers
            Some(Arc::new(self.pool.monitoring_source.clone())), // channels opened with clients
            std::time::Duration::from_secs(
                self.pool
                    .config
                    .monitoring_cache_refresh_secs()
                    .unwrap_or(15),
            ),
        )
        .map_err(|err| {
            PoolErrorKind::Configuration(format!("Failed to initialize monitoring server: {err}"))
        })?
        .with_app_state(self.mining_run.state())
        .bind()
        .await
        .map_err(|err| {
            PoolErrorKind::Configuration(format!(
                "Failed to bind monitoring server to {monitoring_addr}: {err}"
            ))
        })?;

        monitoring_server.spawn(&self.task_manager, self.pool.cancellation_token.clone());

        Ok(())
    }

    /// Allocates internal channels, transitioning the runtime from
    /// [`Init`] to [`IoReady`].
    fn bootstrap_io(self) -> PoolRuntime<IoReady> {
        let (downstream_to_channel_manager_sender, downstream_to_channel_manager_receiver) =
            unbounded();
        let (channel_manager_to_tp_sender, channel_manager_to_tp_receiver) = unbounded();
        let (tp_to_channel_manager_sender, tp_to_channel_manager_receiver) = unbounded();

        let io = Io {
            downstream_to_channel_manager_sender,
            downstream_to_channel_manager_receiver,
            channel_manager_to_tp_sender,
            channel_manager_to_tp_receiver,
            tp_to_channel_manager_sender,
            tp_to_channel_manager_receiver,
        };

        PoolRuntime {
            pool: self.pool,
            task_manager: self.task_manager,
            mining_run: self.mining_run,
            jd: self.jd,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: IoReady { io },
        }
    }

    /// Drives the linear bootstrap sequence of a mining run, transitioning the runtime
    /// from [`Init`] to the active [`Running`] state.
    ///
    /// If an intermediate phase fails, the caller receives the partially initialized
    /// runtime and is responsible for tearing down any resources that were already started,
    /// with [`PoolRuntime::end_mining_run`] or [`PoolRuntime::shutdown`].
    pub(super) async fn bootstrap(self) -> Result<PoolRuntime<Running>, BootstrapError> {
        let runtime = self.bootstrap_io();

        let runtime: PoolRuntime<JdsReady> = runtime.bootstrap_jds().await?;

        let runtime: PoolRuntime<TemplateProviderReady> =
            runtime.bootstrap_template_provider().await?;

        let runtime: PoolRuntime<ChannelManagerReady> = runtime.bootstrap_channel_manager().await?;

        Ok(runtime.start_services().await?)
    }
}

impl PoolRuntime<IoReady> {
    async fn bootstrap_jds(
        mut self,
    ) -> Result<PoolRuntime<JdsReady>, (PoolErrorKind, PoolRuntime<IoReady>)> {
        let jds_config = match self.pool.config.build_jds_config() {
            Ok(config) => config,
            Err(err_kind) => return Err((err_kind, self)),
        };

        // JDS cancels the token it is given when it loses its connection to Bitcoin Core.
        let cancellation_token = self.mining_run.stop_token().child_token();
        let task_manager = self.mining_run.task_manager();

        if let Some(jds_config) = jds_config {
            info!("JDS config present — initializing embedded Job Declaration Server");

            let ipc_engine: Arc<dyn JobValidationEngine> =
                match self.pool.config.template_provider_type() {
                    TemplateProviderType::BitcoinCoreIpc {
                        network, data_dir, ..
                    } => {
                        let ipc_engine_result = BitcoinCoreIPCEngine::new(
                            network.clone(),
                            data_dir.clone(),
                            cancellation_token.clone(),
                        )
                        .await;

                        match ipc_engine_result {
                            Ok(engine) => Arc::new(engine),
                            Err(err) => {
                                self.mining_run.fail(
                                    ReasonCode::TemplateProviderUnreachable,
                                    format_args!("JDS cannot use Bitcoin Core: {err:?}"),
                                );
                                return Err((PoolErrorKind::Jds(err), self));
                            }
                        }
                    }
                    TemplateProviderType::Sv2Tp { .. } => {
                        return Err((
                            PoolErrorKind::Configuration(
                                "[jds] requires template_provider_type = BitcoinCoreIpc \
                                                     (JDS needs direct IPC access to Bitcoin Core)"
                                    .to_string(),
                            ),
                            self,
                        ));
                    }
                };

            let jd = match JobDeclarator::new(
                ipc_engine,
                cancellation_token.clone(),
                jds_config.coinbase_reward_script().clone(),
                task_manager.clone(),
            )
            .await
            {
                Ok(jd) => jd,
                Err(err) => return Err((PoolErrorKind::Jds(err), self)),
            };
            // The runtime holds it from here on, so that whatever ends the mining run shuts it
            // down.
            self.jd = Some(jd.clone());

            match jd
                .clone()
                .start(self.mining_run.stop_handle(), task_manager.clone())
                .await
            {
                Ok(_) => (),
                Err(err) => return Err((PoolErrorKind::Jds(err.kind), self)),
            };

            let listen_address = *jds_config.listen_address();
            match jd
                .clone()
                .start_downstream_server(
                    jds_config.responder_credentials().clone(),
                    listen_address,
                    task_manager.clone(),
                    cancellation_token.clone(),
                    jds_config.supported_extensions().to_vec(),
                    jds_config.required_extensions().to_vec(),
                )
                .await
            {
                Ok(_) => (),
                Err(err) => {
                    self.mining_run.fail(
                        ReasonCode::ListenerFailed,
                        format_args!(
                            "Cannot accept Job Declaration clients on {listen_address}: {:?}",
                            err.kind
                        ),
                    );
                    return Err((PoolErrorKind::Jds(err.kind), self));
                }
            };

            task_manager.spawn({
                let stop_handle = self.mining_run.stop_handle();
                async move {
                    cancellation_token.cancelled().await;
                    stop_handle.fail(
                        ReasonCode::TemplateProviderUnreachable,
                        "JDS lost its connection to Bitcoin Core",
                    );
                }
            });
        } else {
            info!("No [jds] config — Job Declaration not available");
        }

        let new_state = JdsReady { io: self.state.io };

        Ok(PoolRuntime {
            pool: self.pool,
            task_manager: self.task_manager,
            mining_run: self.mining_run,
            jd: self.jd,
            bitcoin_core_sv2: None,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: new_state,
        })
    }
}

impl PoolRuntime<JdsReady> {
    async fn bootstrap_template_provider(
        self,
    ) -> Result<PoolRuntime<TemplateProviderReady>, (PoolErrorKind, PoolRuntime<JdsReady>)> {
        let stop_handle = self.mining_run.stop_handle();
        let task_manager = self.mining_run.task_manager();
        let mut bitcoin_core_sv2: Option<BitcoinCoreConnection> = None;

        match self.pool.config.template_provider_type().clone() {
            TemplateProviderType::Sv2Tp {
                address,
                public_key,
            } => {
                let report_unreachable = |kind: &PoolErrorKind| {
                    stop_handle.fail(
                        ReasonCode::TemplateProviderUnreachable,
                        format_args!("Cannot use the Template Provider at {address}: {kind}"),
                    );
                };
                let sv2_tp = match Sv2Tp::new(
                    address.clone(),
                    public_key,
                    self.state.io.channel_manager_to_tp_receiver.clone(),
                    self.state.io.tp_to_channel_manager_sender.clone(),
                    self.mining_run.stop_token(),
                    task_manager.clone(),
                )
                .await
                {
                    Ok(tp) => tp,
                    Err(err) => {
                        report_unreachable(&err.kind);
                        return Err((err.kind, self));
                    }
                };

                match sv2_tp
                    .start(address.clone(), stop_handle.clone(), task_manager.clone())
                    .await
                {
                    Ok(_) => (),
                    Err(err) => {
                        report_unreachable(&err.kind);
                        return Err((err.kind, self));
                    }
                };

                // Sv2Tp manages its own lifecycle via spawned tasks that run on the `task_manager`.
                // It handles its own shutdown internally when the `cancellation_token` is
                // triggered, so we don't explicitly store and shut it down.
                info!("Sv2 Template Provider setup done");
            }
            TemplateProviderType::BitcoinCoreIpc {
                network,
                data_dir,
                fee_threshold,
                min_interval,
            } => {
                let unix_socket_path =
                    match stratum_apps::tp_type::resolve_ipc_socket_path(&network, data_dir) {
                        Some(path) => path,
                        None => {
                            return Err((
                                PoolErrorKind::Configuration(
                                                                "Could not determine Bitcoin data directory. Please set data_dir in config."
                                                                    .to_string(),
                                                            ),
                                self,
                            ))
                        }
                    };

                info!(
                    "Using Bitcoin Core IPC socket at: {}",
                    unix_socket_path.display()
                );

                // incoming and outgoing TDP channels from the perspective of BitcoinCoreSv2TDP
                let incoming_tdp_receiver = self.state.io.channel_manager_to_tp_receiver.clone();
                let outgoing_tdp_sender = self.state.io.tp_to_channel_manager_sender.clone();

                let max_past_jobs = self.pool.config.max_past_jobs();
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

                // Mining starts once the connection is made, so that no downstream is accepted
                // while Bitcoin Core cannot be reached.
                bitcoin_core_sv2 =
                    match connect_to_bitcoin_core(bitcoin_core_config, stop_handle, task_manager)
                        .await
                    {
                        Some(bitcoin_core_sv2) => Some(bitcoin_core_sv2),
                        None => return Err((PoolErrorKind::CouldNotInitiateSystem, self)),
                    };
            }
        }

        self.mining_run
            .state()
            .recovered_from(ReasonCode::TemplateProviderUnreachable);

        let new_state = TemplateProviderReady { io: self.state.io };

        Ok(PoolRuntime {
            pool: self.pool,
            task_manager: self.task_manager,
            mining_run: self.mining_run,
            jd: self.jd,
            bitcoin_core_sv2,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: new_state,
        })
    }
}

impl PoolRuntime<TemplateProviderReady> {
    async fn bootstrap_channel_manager(
        self,
    ) -> Result<PoolRuntime<ChannelManagerReady>, (PoolErrorKind, PoolRuntime<TemplateProviderReady>)>
    {
        let channel_manager = match ChannelManager::new(
            self.pool.config.clone(),
            self.state.io.channel_manager_to_tp_sender.clone(),
            self.state.io.tp_to_channel_manager_receiver.clone(),
            self.state.io.downstream_to_channel_manager_receiver.clone(),
            self.encoded_outputs.clone(),
            self.jd.clone(),
        )
        .await
        {
            Ok(cm) => cm,
            Err(err) => {
                return Err((err.kind, self));
            }
        };

        let new_state = ChannelManagerReady {
            io: self.state.io,
            channel_manager,
        };

        Ok(PoolRuntime {
            pool: self.pool,
            task_manager: self.task_manager,
            mining_run: self.mining_run,
            jd: self.jd,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: new_state,
        })
    }
}

impl PoolRuntime<ChannelManagerReady> {
    /// Activates the background execution loop of the [`ChannelManager`], spawns the
    /// downstream TCP listening server, makes the channel manager what the monitoring server
    /// reports from, and transitions the runtime to [`Running`].
    async fn start_services(
        self,
    ) -> Result<PoolRuntime<Running>, (PoolErrorKind, PoolRuntime<ChannelManagerReady>)> {
        let stop_handle = self.mining_run.stop_handle();
        let task_manager = self.mining_run.task_manager();

        match self
            .state
            .channel_manager
            .clone()
            .start(
                stop_handle.clone(),
                task_manager.clone(),
                self.coinbase_outputs.clone(),
            )
            .await
        {
            Ok(_) => (),
            Err(err) => {
                return Err((err.kind, self));
            }
        };

        let listen_address = *self.pool.config.listen_address();
        match self
            .state
            .channel_manager
            .clone()
            .start_downstream_server(
                self.pool.config.responder_credentials().clone(),
                listen_address,
                task_manager,
                stop_handle,
                self.state.io.downstream_to_channel_manager_sender.clone(),
            )
            .await
        {
            Ok(_) => (),
            Err(err) => {
                self.mining_run.fail(
                    ReasonCode::ListenerFailed,
                    format_args!("Cannot accept miners on {listen_address}: {}", err.kind),
                );
                return Err((err.kind, self));
            }
        };
        // This is the last port the run opens: the one of the Job Declaration Server, if there
        // is one, comes first.
        self.mining_run
            .state()
            .recovered_from(ReasonCode::ListenerFailed);

        #[cfg(feature = "monitoring")]
        let _ = self
            .pool
            .monitoring_source
            .set(Some(Arc::new(self.state.channel_manager.clone())));

        info!("Spawning status listener task...");

        Ok(PoolRuntime {
            pool: self.pool,
            task_manager: self.task_manager,
            mining_run: self.mining_run,
            jd: self.jd,
            bitcoin_core_sv2: self.bitcoin_core_sv2,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: Running,
        })
    }
}

impl PoolRuntime<Running> {
    /// Resolves once the mining run is over, and tells why: the Pool is shutting down, or a
    /// component stopped on an error.
    pub(super) async fn wait(&self) -> MiningRunEnd {
        let end = self.mining_run.ended().await;
        if end == MiningRunEnd::Failed {
            // The error is in the log of the component that stopped.
            warn!("A component stopped on an error; starting mining again");
        }
        end
    }
}
