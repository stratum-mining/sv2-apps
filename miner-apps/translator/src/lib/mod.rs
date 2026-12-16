//! ## Translator Sv2
//!
//! Provides the core logic and main struct (`TranslatorSv2`) for running a
//! Stratum V1 to Stratum V2 translation proxy.
//!
//! This module orchestrates the interaction between downstream SV1 miners and upstream SV2
//! applications (proxies or pool servers).
//!
//! The central component is the `TranslatorSv2` struct, which encapsulates the state and
//! provides the `start` method as the main entry point for running the translator service.
//! It relies on several sub-modules (`config`, `downstream_sv1`, `upstream_sv2`, `proxy`, `status`,
//! etc.) for specialized functionalities.
use error::TproxyErrorKind;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use stratum_apps::{
    app_state::ReasonCode,
    mining_run::MiningRun,
    task_manager::TaskManager,
    upstream_selector::{INITIAL_BACKOFF, UpstreamSelector},
    utils::types::GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use config::TranslatorConfig;

use crate::utils::{TproxyMode, UpstreamEntry};

use translator_runtime::TranslatorRuntime;

#[cfg(feature = "monitoring")]
use stratum_apps::sync::SharedLock;

pub mod config;
pub mod error;
mod io_task;
#[cfg(feature = "monitoring")]
mod monitoring;
pub mod sv1;
pub mod sv2;
mod translator_runtime;
pub mod utils;

/// The main struct that manages the SV1/SV2 translator.
#[derive(Clone)]
pub struct TranslatorSv2 {
    config: TranslatorConfig,
    cancellation_token: CancellationToken,
    shutdown_notify: Arc<Notify>,
    is_alive: Arc<AtomicBool>,
    initial_upstream_backoff: Duration,
    // What the monitoring server reports from. The server runs for as long as the translator does,
    // while these two are built anew for every mining run: the runtime puts the current ones here,
    // and takes them out again when that run ends.
    #[cfg(feature = "monitoring")]
    monitoring_channel_manager: SharedLock<Option<Arc<sv2::ChannelManager>>>,
    #[cfg(feature = "monitoring")]
    monitoring_sv1_server: SharedLock<Option<Arc<sv1::Sv1Server>>>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl TranslatorSv2 {
    /// Creates a new `TranslatorSv2`.
    ///
    /// Initializes the translator with the given configuration and sets up
    /// the reconnect wait time.
    pub fn new(config: TranslatorConfig) -> Self {
        Self {
            config,
            cancellation_token: CancellationToken::new(),
            shutdown_notify: Arc::new(Notify::new()),
            is_alive: Arc::new(AtomicBool::new(true)),
            initial_upstream_backoff: INITIAL_BACKOFF,
            #[cfg(feature = "monitoring")]
            monitoring_channel_manager: SharedLock::new(None),
            #[cfg(feature = "monitoring")]
            monitoring_sv1_server: SharedLock::new(None),
        }
    }

    /// Backs off for `initial_backoff` after an upstream's first failure instead of
    /// [`INITIAL_BACKOFF`], so tests do not sit through the backoffs of a deployment. A mining run
    /// that failed is followed no sooner than that after it began either.
    pub fn with_initial_upstream_backoff(mut self, initial_backoff: Duration) -> Self {
        self.initial_upstream_backoff = initial_backoff;
        self
    }

    /// Marks the Translator Proxy as stopped and releases anyone blocked on
    /// [`TranslatorSv2::shutdown`].
    ///
    /// Called by [`TranslatorSv2::start`] once nothing is left running.
    fn mark_stopped(&self) {
        self.is_alive.store(false, Ordering::Release);
        self.cancellation_token.cancel();
        self.shutdown_notify.notify_waiters();
    }

    /// Runs the Translator Proxy until [`TranslatorSv2::shutdown`] is called.
    ///
    /// Checks the configuration and starts the monitoring server: an error here is the only one
    /// this returns. Then the translator mines, one [`TranslatorRuntime`] after the other: when one
    /// stops on an error, the next one builds everything anew, on the same downstream address.
    ///
    /// With no upstream configured, or none it can verify the payout of when it has to, there is
    /// nothing to mine on: the translator accepts no miner and connects to nothing, and only its
    /// monitoring server runs.
    pub async fn start(&self) -> Result<(), TproxyErrorKind> {
        info!("Starting Translator Proxy...");

        // What outlasts the mining runs: the monitoring server, and what is remembered of the
        // upstreams that failed.
        let task_manager = TaskManager::new(self.cancellation_token.clone());
        let upstreams = self.upstreams();
        let mut mining_run = MiningRun::new(&task_manager);

        let listen_addr = match self.initialize(&task_manager, &mining_run).await {
            Ok(listen_addr) => listen_addr,
            Err(kind) => {
                self.mark_stopped();
                return Err(kind);
            }
        };

        if let Some(missing) = self.not_configured(&upstreams) {
            warn!("{missing}: not mining, and SV1 miners cannot connect");
            mining_run.report_not_ready(ReasonCode::NotConfigured, missing);
            self.cancellation_token.cancelled().await;
        }

        // Dropping a translator shuts it down, so the runtimes share one.
        let translator = Arc::new(self.clone());
        while !self.cancellation_token.is_cancelled() {
            let runtime = TranslatorRuntime::new(
                translator.clone(),
                &mining_run,
                upstreams.clone(),
                listen_addr,
            );
            if let Err(kind) = runtime.mine().await {
                error!("Mining could not start or go on: {kind}");
                mining_run.fail(ReasonCode::InternalError, &kind);
            }
            self.clear_monitoring_sources();
            // The run leaves its upstream, if it had one, which counts against the upstream
            // unless the run ended for a reason that is not the upstream's doing.
            upstreams.mining_run_ended(mining_run.state().current().reason);
            // A run is followed no sooner than a backoff after it began.
            mining_run = mining_run
                .next(&task_manager, self.initial_upstream_backoff)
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
        info!("TranslatorSv2 shutdown complete.");
        Ok(())
    }

    // The upstreams the translator can use, in priority order. When payouts are to be verified,
    // an upstream whose `user_identity` holds no payout to verify can never be used: it is left
    // out, and why is logged here.
    fn upstreams(&self) -> UpstreamSelector<UpstreamEntry> {
        let usable = self.config.upstreams.iter().filter_map(|u| {
            match self.config.expected_payout_distribution(&u.user_identity) {
                Ok(payout_mode) => Some(UpstreamEntry {
                    host: u.address.clone(),
                    port: u.port,
                    authority_pubkey: u.authority_pubkey,
                    user_identity: u.user_identity.clone(),
                    payout_mode,
                }),
                Err(e) => {
                    error!(
                        "Cannot use {}:{}: invalid payout user_identity `{}`: {e}",
                        u.address, u.port, u.user_identity
                    );
                    None
                }
            }
        });
        UpstreamSelector::new(usable).with_initial_backoff(self.initial_upstream_backoff)
    }

    // Returns the address to accept miners on, and starts the monitoring server, if an address is
    // configured for it.
    async fn initialize(
        &self,
        #[cfg_attr(not(feature = "monitoring"), allow(unused))] task_manager: &TaskManager,
        #[cfg_attr(not(feature = "monitoring"), allow(unused))] mining_run: &MiningRun,
    ) -> Result<SocketAddr, TproxyErrorKind> {
        let downstream_ip = self
            .config
            .downstream_address
            .parse::<IpAddr>()
            .map_err(|e| TproxyErrorKind::General(format!("Invalid downstream address: {e}")))?;

        // The server reports from the components of the current mining run, or no channels and no
        // clients while there is none.
        #[cfg(feature = "monitoring")]
        if let Some(monitoring_addr) = self.config.monitoring_address() {
            info!("Initializing monitoring server on http://{monitoring_addr}");
            stratum_apps::monitoring::MonitoringServer::new(
                monitoring_addr,
                Some(Arc::new(self.monitoring_channel_manager.clone())),
                None,
                self.monitoring_refresh_interval(),
            )
            .map_err(|e| {
                TproxyErrorKind::General(format!("failed to initialize monitoring server: {e}"))
            })?
            .with_sv1_monitoring(Arc::new(self.monitoring_sv1_server.clone()))
            .map_err(|e| TproxyErrorKind::General(format!("failed to add SV1 monitoring: {e}")))?
            .with_app_state(mining_run.state().clone())
            .bind()
            .await
            .map_err(|e| {
                TproxyErrorKind::General(format!(
                    "failed to bind monitoring server to {monitoring_addr}: {e}"
                ))
            })?
            .spawn(task_manager);
        }
        Ok(SocketAddr::new(downstream_ip, self.config.downstream_port))
    }

    #[cfg(feature = "monitoring")]
    fn monitoring_refresh_interval(&self) -> Duration {
        Duration::from_secs(self.config.monitoring_cache_refresh_secs().unwrap_or(15))
    }

    fn clear_monitoring_sources(&self) {
        #[cfg(feature = "monitoring")]
        {
            let _ = self.monitoring_channel_manager.set(None);
            let _ = self.monitoring_sv1_server.set(None);
        }
    }

    // What the translator lacks to mine, if anything: an upstream, or one it can use among those
    // configured, which are the ones in `upstreams`. The monitoring API reports what this returns,
    // so it names no `user_identity`: why an upstream cannot be used is in the log.
    fn not_configured(&self, upstreams: &UpstreamSelector<UpstreamEntry>) -> Option<&'static str> {
        if self.config.upstreams.is_empty() {
            Some("No upstream is configured")
        } else if upstreams.is_empty() {
            Some(
                "verify_payout is enabled, but no upstream has a user_identity with a payout it \
                 can verify: disable verify_payout, or use a user_identity with a payout address",
            )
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

impl Drop for TranslatorSv2 {
    fn drop(&mut self) {
        info!("TranslatorSv2 dropped");
        self.cancellation_token.cancel();
    }
}
