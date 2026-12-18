use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use error::JDCErrorKind;
use jdc_runtime::JdcRuntime;
use stratum_apps::{
    app_state::ReasonCode,
    bitcoin_core_sv2::CancellationToken,
    mining_run::MiningRun,
    task_manager::TaskManager,
    tp_type::{TemplateProviderType, resolve_ipc_socket_path},
    upstream_selector::{INITIAL_BACKOFF, UpstreamSelector},
    utils::types::GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS,
};
use tokio::sync::Notify;
use tracing::{error, info, warn};

#[cfg(feature = "monitoring")]
use crate::channel_manager::ChannelManager;
use crate::{
    config::{ConfigJDCMode, JobDeclaratorClientConfig},
    utils::UpstreamEntry,
};
#[cfg(feature = "monitoring")]
use stratum_apps::sync::SharedLock;

mod channel_manager;
pub mod config;
mod downstream;
pub mod error;
mod io_task;
pub mod jd_mode;
mod jdc_runtime;
mod job_declarator;
#[cfg(feature = "monitoring")]
pub mod monitoring;
mod template_receiver;
mod upstream;
pub mod utils;

/// Represent Job Declarator Client
#[derive(Clone)]
pub struct JobDeclaratorClient {
    config: JobDeclaratorClientConfig,
    cancellation_token: CancellationToken,
    shutdown_notify: Arc<Notify>,
    is_alive: Arc<AtomicBool>,
    initial_upstream_backoff: Duration,
    // What the monitoring server reports from. The server runs for as long as JDC does, while the
    // channel manager is built anew for every mining run: the runtime puts the current one here,
    // and takes it out again when that run ends.
    #[cfg(feature = "monitoring")]
    monitoring_source: SharedLock<Option<Arc<ChannelManager>>>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl JobDeclaratorClient {
    /// Creates a new [`JobDeclaratorClient`] instance.
    pub fn new(config: JobDeclaratorClientConfig) -> Self {
        Self {
            config,
            cancellation_token: CancellationToken::new(),
            shutdown_notify: Arc::new(Notify::new()),
            is_alive: Arc::new(AtomicBool::new(true)),
            initial_upstream_backoff: INITIAL_BACKOFF,
            #[cfg(feature = "monitoring")]
            monitoring_source: SharedLock::new(None),
        }
    }

    /// Backs off for `initial_backoff` after an upstream's first failure instead of
    /// [`INITIAL_BACKOFF`], so tests do not sit through the backoffs of a deployment. A mining run
    /// that failed is followed no sooner than that after it began either.
    pub fn with_initial_upstream_backoff(mut self, initial_backoff: Duration) -> Self {
        self.initial_upstream_backoff = initial_backoff;
        self
    }

    /// Marks the JDC as stopped and releases anyone blocked on [`JobDeclaratorClient::shutdown`].
    ///
    /// Called by [`JobDeclaratorClient::start`] once nothing is left running.
    fn mark_stopped(&self) {
        self.is_alive.store(false, Ordering::Release);
        self.cancellation_token.cancel();
        self.shutdown_notify.notify_waiters();
    }

    /// Runs the Job Declarator Client (JDC) until [`JobDeclaratorClient::shutdown`] is called.
    ///
    /// Checks the configuration and starts the monitoring server: an error here is the only one
    /// this returns. Then JDC mines, one [`JdcRuntime`] after the other: when one stops on an
    /// error, the loss of the Template Provider included, the next one builds everything anew, on
    /// the same downstream address.
    ///
    /// A JDC that is not configured, with no payout script, or with no upstream outside solo mode,
    /// has nothing to mine on: it accepts no downstream and connects to nothing, neither an
    /// upstream nor the Template Provider, and only its monitoring server runs.
    pub async fn start(&self) -> Result<(), JDCErrorKind> {
        // What outlasts the mining runs: the monitoring server, and what is remembered of the
        // upstreams that failed.
        let task_manager = Arc::new(TaskManager::new());
        let upstreams = self.upstreams();
        let mut mining_run = MiningRun::new(&self.cancellation_token);

        if let Err(kind) = self.initialize(&task_manager, &mining_run).await {
            self.mark_stopped();
            return Err(kind);
        }

        if let Some(missing) = self.not_configured() {
            warn!("{missing}: not mining, and downstreams cannot connect");
            mining_run
                .state()
                .not_ready(ReasonCode::NotConfigured, missing);
            self.cancellation_token.cancelled().await;
        }

        // Dropping a client shuts JDC down, so the runtimes share one.
        let jd_client = Arc::new(self.clone());
        while !self.cancellation_token.is_cancelled() {
            let runtime = JdcRuntime::new(jd_client.clone(), &mining_run, upstreams.clone());
            if let Err(kind) = runtime.mine().await {
                error!("Mining could not start or go on: {kind}");
                mining_run.fail(ReasonCode::InternalError, &kind);
            }
            #[cfg(feature = "monitoring")]
            let _ = self.monitoring_source.set(None);

            // The run leaves its upstream, if it had one. Losing the Template Provider and not
            // being able to accept downstreams are not the upstream's doing. Anything else is a
            // drop, which counts against the upstream when the connection was a short one.
            match mining_run.state().current().reason {
                Some(ReasonCode::TemplateProviderUnreachable | ReasonCode::ListenerFailed) => {
                    upstreams.leave();
                }
                Some(
                    ReasonCode::Starting
                    | ReasonCode::NotConfigured
                    | ReasonCode::NoServerAvailable
                    | ReasonCode::InternalError
                    | ReasonCode::Unknown,
                )
                | None => {
                    upstreams.disconnected();
                }
            }
            // Solo mining has no upstream backoff, so a run is followed no sooner than the initial
            // one after it began.
            mining_run = mining_run.next(self.initial_upstream_backoff).await;
        }

        warn!(
            "Graceful shutdown: waiting {GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS} seconds for tasks to finish"
        );
        let timeout = Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS);
        if task_manager.join_or_abort(timeout).await {
            info!("All tasks joined cleanly");
        } else {
            warn!("Forced shutdown complete");
        }
        self.mark_stopped();
        info!("JD Client shutdown complete.");
        Ok(())
    }

    fn upstreams(&self) -> UpstreamSelector<UpstreamEntry> {
        UpstreamSelector::new(self.config.upstreams().iter().map(|u| UpstreamEntry {
            pool_host: u.pool_address.clone(),
            pool_port: u.pool_port,
            jds_host: u.jds_address.clone(),
            jds_port: u.jds_port,
            authority_pubkey: u.authority_pubkey,
            user_identity: u.user_identity.clone(),
        }))
        .with_initial_backoff(self.initial_upstream_backoff)
    }

    // Refuses a configuration no mining run gets past, and starts the monitoring server, if an
    // address is configured for it.
    async fn initialize(
        &self,
        #[cfg_attr(not(feature = "monitoring"), allow(unused))] task_manager: &Arc<TaskManager>,
        #[cfg_attr(not(feature = "monitoring"), allow(unused))] mining_run: &MiningRun,
    ) -> Result<(), JDCErrorKind> {
        // Each mining run checks the keys again, as they can expire, or be replaced in their file.
        self.config.responder_credentials().check().await?;

        // Without a data directory there is no socket to reach Bitcoin Core on, now or later.
        if let TemplateProviderType::BitcoinCoreIpc {
            network, data_dir, ..
        } = self.config.template_provider_type()
        {
            if resolve_ipc_socket_path(network, data_dir.clone()).is_none() {
                return Err(JDCErrorKind::InvalidBitcoinDataDir);
            }
        }

        // The server reports from the channel manager of the current mining run, or no channels
        // and no clients while there is none.
        #[cfg(feature = "monitoring")]
        if let Some(monitoring_addr) = self.config.monitoring_address() {
            info!("Initializing monitoring server on http://{monitoring_addr}");
            let source = Arc::new(self.monitoring_source.clone());
            stratum_apps::monitoring::MonitoringServer::new(
                monitoring_addr,
                Some(source.clone()),
                Some(source),
                self.monitoring_refresh_interval(),
            )
            .map_err(|e| {
                JDCErrorKind::MonitoringServerError(format!(
                    "failed to initialize monitoring server: {e}"
                ))
            })?
            .with_app_state(mining_run.state())
            .bind()
            .await
            .map_err(|e| {
                JDCErrorKind::MonitoringServerError(format!(
                    "failed to bind monitoring server to {monitoring_addr}: {e}"
                ))
            })?
            .spawn(task_manager, self.cancellation_token.clone());
        }
        Ok(())
    }

    #[cfg(feature = "monitoring")]
    fn monitoring_refresh_interval(&self) -> Duration {
        Duration::from_secs(self.config.monitoring_cache_refresh_secs().unwrap_or(15))
    }

    // What JDC lacks to mine, if anything: a payout script, and an upstream unless it mines solo.
    fn not_configured(&self) -> Option<&'static str> {
        if self.config.get_txout().is_none() {
            Some("No payout script is configured")
        } else if self.config.upstreams().is_empty()
            && self.config.mode != ConfigJDCMode::SoloMining
        {
            Some("No upstream is configured and the mode is not solo mining")
        } else {
            None
        }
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

impl Drop for JobDeclaratorClient {
    fn drop(&mut self) {
        info!("JobDeclaratorClient dropped");
        self.cancellation_token.cancel();
    }
}
