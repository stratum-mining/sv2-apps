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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use stratum_apps::{upstream_selector::INITIAL_BACKOFF, utils::log_format::format_hashrate};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use config::TranslatorConfig;

use crate::utils::TproxyMode;

use translator_runtime::{Init, RuntimeEvent, TranslatorRuntime};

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
        }
    }

    /// Backs off for `initial_backoff` after an upstream's first failure instead of
    /// [`INITIAL_BACKOFF`], so tests do not sit through the backoffs of a deployment.
    pub fn with_initial_upstream_backoff(mut self, initial_backoff: Duration) -> Self {
        self.initial_upstream_backoff = initial_backoff;
        self
    }

    // Describes, for the startup log, how SV1 clients are mapped onto SV2 channels and how their
    // difficulty is set.
    fn mode_description(&self) -> String {
        let channels = if self.config.aggregate_channels {
            "Aggregating all SV1 clients into one SV2 channel"
        } else {
            "Opening one SV2 channel per SV1 client"
        };
        let difficulty = &self.config.downstream_difficulty_config;
        let start = format_hashrate(difficulty.min_individual_miner_hashrate);
        if difficulty.enable_vardiff {
            format!(
                "{channels}; new SV1 clients start at {start}, vardiff targets {} shares/min",
                difficulty.shares_per_minute
            )
        } else {
            format!(
                "{channels}; new SV1 clients start at {start}, then follow the SV2 server's target (vardiff disabled)"
            )
        }
    }

    /// Marks the Translator Proxy as stopped and releases anyone blocked on
    /// [`TranslatorSv2::shutdown`].
    ///
    /// Called by [`TranslatorRuntime::shutdown`] once teardown completes, and directly by
    /// [`TranslatorSv2::start`] on the failure path where no runtime exists to tear down.
    fn mark_stopped(&self) {
        self.is_alive.store(false, Ordering::Release);
        self.cancellation_token.cancel();
        self.shutdown_notify.notify_waiters();
    }

    /// Starts the main event loop for the Translator Proxy.
    ///
    /// The startup and execution sequence follows:
    /// 1. **Initialize:** Sets up the translator runtime state machine ([`TranslatorRuntime`]).
    /// 2. **Bootstrap:** Configures internal channels, initializes the Channel Manager,
    ///    instantiates the SV1 server, and establishes upstream SV2 connections.
    /// 3. **Run & Loop:** Activates all background loops/servers (SV1, Channel Manager, Monitoring)
    ///    and handles fallbacks or graceful shutdown.
    /// 4. **Teardown:** Performs a coordinated graceful cleanup of all services and tasks upon
    ///    termination.
    ///
    /// Every startup or reconnect failure logs its cause where it happens, so the errors returned
    /// here are logged at debug level.
    pub async fn start(&self) -> Result<(), TproxyErrorKind> {
        info!("Starting Translator Proxy");
        info!("{}", self.mode_description());

        let runtime = match TranslatorRuntime::<Init>::new(self.clone()) {
            Ok(runtime) => runtime,
            Err(e) => {
                self.mark_stopped();
                return Err(e);
            }
        };

        let mut running = match runtime.bootstrap().await {
            Ok(Some(running)) => running,
            Ok(None) => return Ok(()),
            Err(bootstrap_err) => {
                let (kind, runtime) = bootstrap_err.into_parts();
                debug!(error = ?kind, "Failed to bootstrap Translator Proxy");
                runtime.shutdown().await;
                return Err(kind);
            }
        };

        loop {
            let requested_reconnect = match running.wait().await {
                RuntimeEvent::Shutdown => {
                    running.shutdown().await;
                    return Ok(());
                }
                RuntimeEvent::Fallback => None,
                RuntimeEvent::Reconnect(request) => Some(request),
            };

            // A requested reconnect shuts the components down like a fallback, then connects to
            // the requested endpoint instead of the next configured upstream.
            let sv1_ready_runtime = running.cleanup_for_fallback().await;
            let upstream_ready = match requested_reconnect {
                Some(request) => sv1_ready_runtime.try_reconnect(request).await,
                None => sv1_ready_runtime.try_upstream().await,
            };

            running = match upstream_ready {
                Ok(None) => return Ok(()),
                Ok(Some(new_running)) => match new_running.start_services().await {
                    Ok(running) => running,
                    Err(bootstrap_err) => {
                        let (kind, runtime) = bootstrap_err.into_parts();
                        debug!(error = ?kind, "Failed to start services for Translator Proxy");
                        runtime.shutdown().await;
                        return Err(kind);
                    }
                },
                Err(bootstrap_err) => {
                    let (kind, runtime) = bootstrap_err.into_parts();
                    debug!(error = ?kind, "Failed to reconnect Translator Proxy");
                    runtime.shutdown().await;
                    return Err(kind);
                }
            };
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
        debug!("TranslatorSv2 dropped");
        self.cancellation_token.cancel();
    }
}
