use error::PoolErrorKind;
use pool_runtime::{JDS_WITHOUT_IPC, NO_DATA_DIR, PoolRuntime};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use stratum_apps::{
    app_state::ReasonCode,
    bitcoin_core_sv2::CancellationToken,
    mining_run::MiningRun,
    task_manager::TaskManager,
    tp_type::{TemplateProviderType, resolve_ipc_socket_path},
    utils::types::GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS,
};
use tokio::sync::Notify;
use tracing::{error, info, warn};

#[cfg(feature = "monitoring")]
use crate::channel_manager::ChannelManager;
use crate::config::PoolConfig;
#[cfg(feature = "monitoring")]
use stratum_apps::sync::SharedLock;

pub mod channel_manager;
pub mod config;
pub mod downstream;
pub mod error;
mod io_task;
#[cfg(feature = "monitoring")]
mod monitoring;
mod pool_runtime;
pub mod template_receiver;
pub mod utils;

// How long after mining started the Pool waits, at the least, before it starts mining again once
// it stopped on an error.
const MINING_RESTART_FLOOR: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct PoolSv2 {
    config: PoolConfig,
    cancellation_token: CancellationToken,
    shutdown_notify: Arc<Notify>,
    is_alive: Arc<AtomicBool>,
    mining_restart_floor: Duration,
    // What the monitoring server reports from. The server runs for as long as the Pool does,
    // while the channel manager is built anew for every mining run: the runtime puts the current
    // one here, and takes it out again when that run ends.
    #[cfg(feature = "monitoring")]
    monitoring_source: SharedLock<Option<Arc<ChannelManager>>>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl PoolSv2 {
    pub fn new(config: PoolConfig) -> Self {
        Self {
            config,
            cancellation_token: CancellationToken::new(),
            shutdown_notify: Arc::new(Notify::new()),
            is_alive: Arc::new(AtomicBool::new(true)),
            mining_restart_floor: MINING_RESTART_FLOOR,
            #[cfg(feature = "monitoring")]
            monitoring_source: SharedLock::new(None),
        }
    }

    /// Starts mining again no sooner than `floor` after it started, once it stopped on an error,
    /// instead of 10 seconds: tests do not sit through the wait of a deployment.
    pub fn with_mining_restart_floor(mut self, floor: Duration) -> Self {
        self.mining_restart_floor = floor;
        self
    }

    /// Starts the Pool server and mines until [`PoolSv2::shutdown`] is called.
    ///
    /// 1. **Initialize:** Checks the configuration and starts the monitoring server. An error here
    ///    is the only one this returns, and ends the Pool.
    /// 2. **Mine:** Configures internal channels, starts the Job Declarator Server (JDS), connects
    ///    to the Template Provider, initializes the Channel Manager and starts the downstream
    ///    server. This is one mining run, built by a [`PoolRuntime`] of its own, which lasts until
    ///    one of its components stops on an error it cannot go on from, the loss of the Template
    ///    Provider included. Its clients are disconnected then, and the next run follows, on the
    ///    same addresses.
    /// 3. **Teardown:** Performs a coordinated graceful cleanup of all services and tasks once
    ///    shutdown is requested, remaining blocked until all sub-services have exited.
    ///
    /// A run that cannot be built is followed by the next one like one that failed, so the Pool
    /// waits for a Template Provider that cannot be reached.
    ///
    /// A Pool that is not configured, with no payout script, accepts no client and connects to
    /// nothing, and only its monitoring server runs.
    pub async fn start(&self) -> Result<(), PoolErrorKind> {
        // What outlasts the mining runs: the monitoring server.
        let task_manager = TaskManager::new(self.cancellation_token.clone());
        let mut mining_run = MiningRun::new(&task_manager);

        if let Err(kind) = self.initialize(&task_manager, &mining_run).await {
            self.mark_stopped();
            return Err(kind);
        }

        if let Some(missing) = self.not_configured() {
            warn!("{missing}: not mining, and clients cannot connect");
            mining_run.report_not_ready(ReasonCode::NotConfigured, missing);
            self.cancellation_token.cancelled().await;
        }

        // Dropping a Pool shuts it down, so the runtimes share one.
        let pool = Arc::new(self.clone());
        while !self.cancellation_token.is_cancelled() {
            let runtime = PoolRuntime::new(pool.clone(), &mining_run);
            if let Err(kind) = runtime.mine().await {
                // A Pool that is told to stop while it starts mining has nothing to say.
                if !self.cancellation_token.is_cancelled() {
                    error!("Failed to start mining: {kind}; trying again");
                }
                // A stage whose error has a reason of its own has ended the run already, for that
                // reason.
                mining_run.fail(ReasonCode::InternalError, &kind);
            }
            #[cfg(feature = "monitoring")]
            let _ = self.monitoring_source.set(None);

            mining_run = mining_run
                .next(&task_manager, self.mining_restart_floor)
                .await;
        }

        warn!(
            "Graceful shutdown: waiting {GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS} seconds for tasks to finish"
        );
        if task_manager.finish().await {
            info!("All tasks joined cleanly");
        } else {
            warn!("Forced shutdown complete");
        }
        self.mark_stopped();
        info!("Pool shutdown complete.");
        Ok(())
    }

    // Refuses a configuration no mining run gets past, and starts the monitoring server, if an
    // address is configured for it.
    async fn initialize(
        &self,
        #[cfg_attr(not(feature = "monitoring"), allow(unused))] task_manager: &TaskManager,
        #[cfg_attr(not(feature = "monitoring"), allow(unused))] mining_run: &MiningRun,
    ) -> Result<(), PoolErrorKind> {
        // Each mining run checks the keys again, as they can expire, or be replaced in their file.
        self.config.responder_credentials().check().await?;

        match self.config.template_provider_type() {
            // Without a data directory there is no socket to reach Bitcoin Core on, now or later.
            TemplateProviderType::BitcoinCoreIpc {
                network, data_dir, ..
            } => {
                if resolve_ipc_socket_path(network, data_dir.clone()).is_none() {
                    return Err(PoolErrorKind::Configuration(NO_DATA_DIR.to_string()));
                }
            }
            // The JDS validates the jobs declared to it with Bitcoin Core, which it reaches over
            // IPC only.
            TemplateProviderType::Sv2Tp { .. } => {
                if self.config.build_jds_config()?.is_some() {
                    return Err(PoolErrorKind::Configuration(JDS_WITHOUT_IPC.to_string()));
                }
            }
        }

        // The server runs until the Pool shuts down, whatever happens to mining in the meantime,
        // and reports from the channel manager of the current mining run, or no clients while
        // there is none.
        #[cfg(feature = "monitoring")]
        if let Some(monitoring_addr) = self.config.monitoring_address() {
            info!("Initializing monitoring server on http://{monitoring_addr}");
            stratum_apps::monitoring::MonitoringServer::new(
                monitoring_addr,
                None, // Pool doesn't have channels opened with servers
                Some(Arc::new(self.monitoring_source.clone())), // channels opened with clients
                Duration::from_secs(self.config.monitoring_cache_refresh_secs().unwrap_or(15)),
            )
            .map_err(|err| {
                PoolErrorKind::Configuration(format!(
                    "Failed to initialize monitoring server: {err}"
                ))
            })?
            .with_app_state(mining_run.state().clone())
            .bind()
            .await
            .map_err(|err| {
                PoolErrorKind::Configuration(format!(
                    "Failed to bind monitoring server to {monitoring_addr}: {err}"
                ))
            })?
            .spawn(task_manager);
        }
        Ok(())
    }

    // What the Pool lacks to mine, if anything: a payout script.
    fn not_configured(&self) -> Option<&'static str> {
        self.config
            .get_txout()
            .is_none()
            .then_some("No payout script is configured")
    }

    /// Marks the pool as stopped and releases anyone blocked on [`PoolSv2::shutdown`].
    ///
    /// Called by [`PoolSv2::start`] once nothing is left running.
    fn mark_stopped(&self) {
        self.is_alive.store(false, Ordering::Release);
        self.cancellation_token.cancel();
        self.shutdown_notify.notify_waiters();
    }

    pub async fn shutdown(&self) {
        if !self.is_alive.load(Ordering::Acquire) {
            return;
        }
        // The Notified future is guaranteed to receive wakeups from notify_waiters()
        // as soon as it has been created, even if it has not yet been polled.
        let notified = self.shutdown_notify.notified();
        self.cancellation_token.cancel();
        notified.await;
    }
}

impl Drop for PoolSv2 {
    fn drop(&mut self) {
        info!("PoolSv2 dropped");
        self.cancellation_token.cancel();
    }
}
