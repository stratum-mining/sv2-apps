//! ## Pool Runtime Module
//!
//! Provides [`PoolRuntime`], a structured state-machine orchestrating the bootstrap stages and
//! background service loops of one mining run.
//!
//! The embedded Job Declaration Server, the connection to the Template Provider, the channel
//! manager and the downstream server make up a [`MiningRun`]: they are torn down and built anew
//! when one of them stops on an error, by a runtime of their own each time. The Pool itself lasts
//! until it is shut down, and with it the monitoring server.

use std::sync::Arc;
use stratum_apps::stratum_core::parsers_sv2::{MiningOwned, TemplateDistributionOwned};

use async_channel::{Receiver, Sender, unbounded};

use stratum_apps::{
    app_state::ReasonCode,
    bitcoin_core_tdp::{BitcoinCoreSv2TDPConfig, connect_to_bitcoin_core},
    mining_run::MiningRun,
    stratum_core::{
        bitcoin::{TxOut, consensus::serialize},
        parsers_sv2::Tlv,
    },
    task_manager::ChildTaskManager,
    tp_type::{TemplateProviderType, resolve_ipc_socket_path},
    utils::types::DownstreamId,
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

// Why the Pool refuses a configuration when it starts, which the stage that cannot go on with it
// says as well.
pub(super) const JDS_WITHOUT_IPC: &str = "[jds] requires template_provider_type = BitcoinCoreIpc \
    (JDS needs direct IPC access to Bitcoin Core)";
pub(super) const NO_DATA_DIR: &str =
    "Could not determine Bitcoin data directory. Please set data_dir in config.";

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

/// The core coordinator of the Pool runtime, parameterized by its current bootstrap `State`.
///
/// It builds the sub-services and channels of one mining run, ensuring resources are correctly
/// initialized and passed to background executors. These run on the [`MiningRun`], so tearing
/// them down is left to whoever finishes it.
pub(super) struct PoolRuntime<State> {
    pool: Arc<PoolSv2>,
    mining_run: MiningRun,
    state: State,
    jd: Option<JobDeclarator>,
    encoded_outputs: Vec<u8>,
    coinbase_outputs: Vec<TxOut>,
}

impl PoolRuntime<Init> {
    /// The runtime of `mining_run`.
    pub(super) fn new(pool: Arc<PoolSv2>, mining_run: &MiningRun) -> Self {
        let coinbase_outputs: Vec<_> = pool.config.get_txout().into_iter().collect();
        PoolRuntime {
            encoded_outputs: serialize(&coinbase_outputs),
            coinbase_outputs,
            pool,
            mining_run: mining_run.clone(),
            state: Init,
            jd: None,
        }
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
            mining_run: self.mining_run,
            jd: self.jd,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: IoReady { io },
        }
    }

    /// Drives the linear bootstrap sequence of a mining run, and mines until the run is stopped.
    /// An error is why mining could not start.
    ///
    /// What it started is left for the owner of the run to finish, whether an intermediate phase
    /// failed or not.
    pub(super) async fn mine(self) -> Result<(), PoolErrorKind> {
        let mining_run = self.mining_run.clone();
        let runtime = self.bootstrap_io();

        let runtime: PoolRuntime<JdsReady> = runtime.bootstrap_jds().await?;

        let runtime: PoolRuntime<TemplateProviderReady> =
            runtime.bootstrap_template_provider().await?;

        let runtime: PoolRuntime<ChannelManagerReady> = runtime.bootstrap_channel_manager().await?;

        runtime.start_services().await?;

        mining_run.cancelled().await;
        Ok(())
    }
}

impl PoolRuntime<IoReady> {
    async fn bootstrap_jds(mut self) -> Result<PoolRuntime<JdsReady>, PoolErrorKind> {
        let jds_config = self.pool.config.build_jds_config()?;

        let task_manager = ChildTaskManager::clone(&self.mining_run);

        if let Some(jds_config) = jds_config {
            info!("JDS config present — initializing embedded Job Declaration Server");

            let ipc_engine: Arc<dyn JobValidationEngine> =
                match self.pool.config.template_provider_type() {
                    TemplateProviderType::BitcoinCoreIpc {
                        network, data_dir, ..
                    } => {
                        let engine = BitcoinCoreIPCEngine::new(
                            network.clone(),
                            data_dir.clone(),
                            &self.mining_run,
                        )
                        .await
                        .map_err(PoolErrorKind::Jds)?;
                        Arc::new(engine)
                    }
                    // The Pool checked at startup that this is not its configuration.
                    TemplateProviderType::Sv2Tp { .. } => {
                        return Err(PoolErrorKind::Configuration(JDS_WITHOUT_IPC.to_string()));
                    }
                };

            let jd = JobDeclarator::new(
                ipc_engine,
                jds_config.coinbase_reward_script().clone(),
                task_manager.clone(),
            )
            .await
            .map_err(PoolErrorKind::Jds)?;
            // Shutting the JDS down waits for the thread of its own connection to Bitcoin Core,
            // which is kept off the runtime. A task of the run does it once the run is stopped,
            // whether the JDS was started by then or not, so whoever finishes the run waits for
            // the JDS to be gone too.
            task_manager.spawn({
                let (mining_run, jd) = (self.mining_run.clone(), jd.clone());
                async move {
                    mining_run.cancelled().await;
                    if let Err(e) = tokio::task::spawn_blocking(move || jd.shutdown()).await {
                        warn!("Could not wait for the Job Declarator to shut down: {e}");
                    }
                }
            });
            self.jd = Some(jd.clone());

            jd.clone()
                .start(self.mining_run.clone())
                .await
                .map_err(|err| PoolErrorKind::Jds(err.kind))?;

            let listen_address = *jds_config.listen_address();
            jd.clone()
                .start_downstream_server(
                    jds_config.responder_credentials().clone(),
                    listen_address,
                    task_manager.clone(),
                    jds_config.supported_extensions().to_vec(),
                    jds_config.required_extensions().to_vec(),
                )
                .await
                .map_err(|err| {
                    self.mining_run.fail(
                        ReasonCode::ListenerFailed,
                        format_args!(
                            "Cannot accept Job Declaration clients on {listen_address}: {:?}",
                            err.kind
                        ),
                    );
                    PoolErrorKind::Jds(err.kind)
                })?;
        } else {
            info!("No [jds] config — Job Declaration not available");
        }

        let new_state = JdsReady { io: self.state.io };

        Ok(PoolRuntime {
            pool: self.pool,
            mining_run: self.mining_run,
            jd: self.jd,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: new_state,
        })
    }
}

impl PoolRuntime<JdsReady> {
    async fn bootstrap_template_provider(
        self,
    ) -> Result<PoolRuntime<TemplateProviderReady>, PoolErrorKind> {
        let mining_run = self.mining_run.clone();

        match self.pool.config.template_provider_type().clone() {
            TemplateProviderType::Sv2Tp {
                address,
                public_key,
            } => {
                let report_unreachable = |kind: &PoolErrorKind| {
                    mining_run.fail(
                        ReasonCode::TemplateProviderUnreachable,
                        format_args!("Cannot use the Template Provider at {address}: {kind}"),
                    );
                };
                let sv2_tp = Sv2Tp::new(
                    address.clone(),
                    public_key,
                    self.state.io.channel_manager_to_tp_receiver.clone(),
                    self.state.io.tp_to_channel_manager_sender.clone(),
                    &mining_run,
                )
                .await
                .map_err(|err| {
                    report_unreachable(&err.kind);
                    err.kind
                })?;

                sv2_tp
                    .start(address.clone(), mining_run.clone())
                    .await
                    .map_err(|err| {
                        report_unreachable(&err.kind);
                        err.kind
                    })?;

                // Sv2Tp manages its own lifecycle via spawned tasks that run on `mining_run`.
                // It handles its own shutdown internally when that is cancelled, so we don't
                // explicitly store and shut it down.
                info!("Sv2 Template Provider setup done");
            }
            TemplateProviderType::BitcoinCoreIpc {
                network,
                data_dir,
                fee_threshold,
                min_interval,
            } => {
                // The Pool checked at startup that there is one.
                let unix_socket_path = resolve_ipc_socket_path(&network, data_dir)
                    .ok_or_else(|| PoolErrorKind::Configuration(NO_DATA_DIR.to_string()))?;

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
                if !connect_to_bitcoin_core(bitcoin_core_config, mining_run).await {
                    return Err(PoolErrorKind::CouldNotInitiateSystem);
                }
            }
        }

        self.mining_run
            .report_recovered_from(ReasonCode::TemplateProviderUnreachable);

        let new_state = TemplateProviderReady { io: self.state.io };

        Ok(PoolRuntime {
            pool: self.pool,
            mining_run: self.mining_run,
            jd: self.jd,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: new_state,
        })
    }
}

impl PoolRuntime<TemplateProviderReady> {
    async fn bootstrap_channel_manager(
        self,
    ) -> Result<PoolRuntime<ChannelManagerReady>, PoolErrorKind> {
        let channel_manager = ChannelManager::new(
            self.pool.config.clone(),
            self.state.io.channel_manager_to_tp_sender.clone(),
            self.state.io.tp_to_channel_manager_receiver.clone(),
            self.state.io.downstream_to_channel_manager_receiver.clone(),
            self.encoded_outputs.clone(),
            self.jd.clone(),
        )
        .await
        .map_err(|err| err.kind)?;

        let new_state = ChannelManagerReady {
            io: self.state.io,
            channel_manager,
        };

        Ok(PoolRuntime {
            pool: self.pool,
            mining_run: self.mining_run,
            jd: self.jd,
            coinbase_outputs: self.coinbase_outputs,
            encoded_outputs: self.encoded_outputs,
            state: new_state,
        })
    }
}

impl PoolRuntime<ChannelManagerReady> {
    /// Activates the background execution loop of the [`ChannelManager`], spawns the
    /// downstream TCP listening server, and makes the channel manager what the monitoring server
    /// reports from. Nothing is left to build after that, which ends the runtime.
    async fn start_services(self) -> Result<(), PoolErrorKind> {
        let mining_run = self.mining_run.clone();

        self.state
            .channel_manager
            .clone()
            .start(mining_run.clone(), self.coinbase_outputs.clone())
            .await
            .map_err(|err| err.kind)?;

        let listen_address = *self.pool.config.listen_address();
        self.state
            .channel_manager
            .clone()
            .start_downstream_server(
                self.pool.config.responder_credentials().clone(),
                listen_address,
                mining_run,
                self.state.io.downstream_to_channel_manager_sender.clone(),
            )
            .await
            .map_err(|err| {
                self.mining_run.fail(
                    ReasonCode::ListenerFailed,
                    format_args!("Cannot accept miners on {listen_address}: {}", err.kind),
                );
                err.kind
            })?;
        // This is the last port the run opens: the one of the Job Declaration Server, if there
        // is one, comes first.
        self.mining_run
            .report_recovered_from(ReasonCode::ListenerFailed);

        #[cfg(feature = "monitoring")]
        let _ = self
            .pool
            .monitoring_source
            .set(Some(Arc::new(self.state.channel_manager.clone())));

        Ok(())
    }
}
