use error::PoolErrorKind;
use jd_server_sv2::error::JDSErrorKind;
use pool_runtime::{Init, PoolRuntime};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use stratum_apps::{bitcoin_core_sv2::CancellationToken, mining_run::MiningRunEnd};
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

    /// Starts the Pool server and blocks asynchronously on the `PoolRuntime`, until
    /// [`PoolSv2::shutdown`] is called.
    ///
    /// 1. **Initialize:** Sets up the pool runtime state machine and starts the monitoring server.
    ///    An error here ends the Pool.
    /// 2. **Mine:** Configures internal channels, starts the Job Declarator Server (JDS), connects
    ///    to the Template Provider, initializes the Channel Manager and starts the downstream
    ///    server. This is one mining run, which lasts until one of its components stops on an error
    ///    it cannot go on from, the loss of the Template Provider included. Its clients are
    ///    disconnected then, and the next run follows, on the same addresses.
    /// 3. **Teardown:** Performs a coordinated graceful cleanup of all services and tasks once
    ///    shutdown is requested, remaining blocked until all sub-services have exited.
    ///
    /// A run that cannot be built is torn down and followed by the next one like one that failed,
    /// so the Pool waits for a Template Provider that cannot be reached. A configuration the Pool
    /// cannot run with is the exception: that error is returned.
    ///
    /// A Pool that is not configured, with no payout script, accepts no client and connects to
    /// nothing, and only its monitoring server runs.
    pub async fn start(&self) -> Result<(), PoolErrorKind> {
        let mut runtime = match PoolRuntime::<Init>::new(self.clone()).await {
            Ok(runtime) => runtime,
            Err(err) => {
                self.mark_stopped();
                return Err(err);
            }
        };

        #[cfg(feature = "monitoring")]
        if let Err(kind) = runtime.start_monitoring().await {
            runtime.shutdown().await;
            return Err(kind);
        }

        if let Some(missing) = runtime.not_configured() {
            warn!("{missing}: not mining, and clients cannot connect");
            runtime.report_not_configured(missing);
            self.cancellation_token.cancelled().await;
            runtime.shutdown().await;
            return Ok(());
        }

        loop {
            runtime = match runtime.bootstrap().await {
                Ok(running) => match running.wait().await {
                    MiningRunEnd::Shutdown => {
                        running.shutdown().await;
                        return Ok(());
                    }
                    MiningRunEnd::Failed => running.end_mining_run().await,
                },
                Err(bootstrap_err) => {
                    let (kind, failed) = bootstrap_err.into_parts();
                    // No later attempt gets past a configuration error.
                    if matches!(
                        kind,
                        PoolErrorKind::Configuration(_)
                            | PoolErrorKind::Jds(JDSErrorKind::InvalidConfig(_))
                    ) {
                        failed.shutdown().await;
                        return Err(kind);
                    }
                    if !self.cancellation_token.is_cancelled() {
                        error!("Failed to start mining: {kind}; trying again");
                    }
                    failed.end_mining_run().await
                }
            };

            // Told to stop while a run was torn down, or while the next one was held back.
            if self.cancellation_token.is_cancelled() {
                runtime.shutdown().await;
                return Ok(());
            }
        }
    }

    /// Marks the pool as stopped and releases anyone blocked on [`PoolSv2::shutdown`].
    ///
    /// Called by [`PoolRuntime::shutdown`] once teardown completes, and directly by
    /// [`PoolSv2::start`] on the failure path where no runtime exists to tear down.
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
