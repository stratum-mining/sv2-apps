//! ## Translator Runtime Module
//!
//! Provides [`TranslatorRuntime`], a structured state-machine orchestrating the translator proxy's
//! initialization, bootstrap stages, background service loops, and graceful teardown or fallback.
//!
//! A [`TranslatorRuntime`] is one mining run: the channel manager, the SV1 server and the
//! connection to an upstream. It goes from one upstream to another by itself, and is over when the
//! translator shuts down or when one of its components stops on an error.
//! [`TranslatorSv2::start`] then starts the next one.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_channel::{Receiver, Sender, unbounded};
use stratum_apps::{
    app_state::{ReasonCode, StopHandle},
    fallback_coordinator::FallbackCoordinator,
    mining_run::MiningRun,
    stratum_core::parsers_sv2::MiningOwned,
    sync::SharedLock,
    task_manager::TaskManager,
    upstream_selector::{Attempt, UpstreamSelector, attempts},
    utils::types::{GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS, InboundFrame, OutboundFrame},
};
use tracing::{error, info, warn};

use crate::{
    TranslatorSv2,
    error::{TproxyError, TproxyErrorKind},
    sv1::Sv1Server,
    sv2::{ChannelManager, ProtocolReconnect, Upstream},
    utils::{OWN_CHANNEL_REQUEST_ID, ReconnectRequest, TproxyMode, UpstreamEntry},
};

struct Io {
    channel_manager_to_upstream_sender: Sender<OutboundFrame>,
    channel_manager_to_upstream_receiver: Receiver<OutboundFrame>,
    upstream_to_channel_manager_sender: Sender<InboundFrame>,
    upstream_to_channel_manager_receiver: Receiver<InboundFrame>,
    channel_manager_to_sv1_server_sender: Sender<MiningOwned>,
    channel_manager_to_sv1_server_receiver: Receiver<MiningOwned>,
    sv1_server_to_channel_manager_sender: Sender<(MiningOwned, Option<String>)>,
    sv1_server_to_channel_manager_receiver: Receiver<(MiningOwned, Option<String>)>,
}

/// The core coordinator of the Translator runtime, parameterized by its current bootstrap `State`.
///
/// It manages the lifecycle of essential sub-services and channels, ensuring resources
/// are correctly initialized, passed to background executors, and cleanly torn down.
pub(super) struct TranslatorRuntime<State> {
    tproxy_mode: TproxyMode,
    // What the components stop on, and spawn their tasks on.
    stop_handle: StopHandle,
    task_manager: Arc<TaskManager>,
    fallback_coordinator: FallbackCoordinator,
    translator: Arc<TranslatorSv2>,
    upstreams: UpstreamSelector<UpstreamEntry>,
    protocol_reconnect: SharedLock<ProtocolReconnect>,
    listen_addr: SocketAddr,
    state: State,
}

pub(super) struct Init;

struct IoReady {
    io: Io,
}

struct ChannelManagerReady {
    io: Io,
    channel_manager: Arc<ChannelManager>,
}

struct Sv1ServerReady {
    io: Io,
    channel_manager: Arc<ChannelManager>,
    sv1_server: Arc<Sv1Server>,
}

struct UpstreamReady {
    sv1_server: Arc<Sv1Server>,
    channel_manager: Arc<ChannelManager>,
}

struct Running;

impl TranslatorRuntime<Init> {
    /// The runtime of `mining_run`. `upstreams` is the same for every run, as it remembers which
    /// of them failed.
    pub(super) fn new(
        translator: Arc<TranslatorSv2>,
        mining_run: &MiningRun,
        upstreams: UpstreamSelector<UpstreamEntry>,
        listen_addr: SocketAddr,
    ) -> Self {
        TranslatorRuntime {
            tproxy_mode: TproxyMode::from(translator.config.aggregate_channels),
            stop_handle: mining_run.stop_handle(),
            task_manager: mining_run.task_manager(),
            fallback_coordinator: FallbackCoordinator::new(),
            translator,
            upstreams,
            protocol_reconnect: SharedLock::new(ProtocolReconnect::default()),
            listen_addr,
            state: Init,
        }
    }

    /// Mines until the run is stopped, going from one upstream to another. An error is why it
    /// could not start or go on.
    ///
    /// What it started is left for the owner of the run to finish.
    pub(super) async fn mine(self) -> Result<(), TproxyErrorKind> {
        let mut upstream_ready = self.bootstrap_components().try_upstream().await;
        while let Some(runtime) = upstream_ready {
            let running = runtime.start_services().await?;
            let Some(left) = running.wait().await else {
                break;
            };
            let runtime = running.cleanup_for_fallback().await?;
            upstream_ready = match left {
                UpstreamLeft::Fallback => runtime.try_upstream().await,
                UpstreamLeft::Reconnect(request) => runtime.try_reconnect(request).await,
            };
        }
        Ok(())
    }

    // Builds the components that serve miners through one upstream, none of them started yet.
    fn bootstrap_components(self) -> TranslatorRuntime<Sv1ServerReady> {
        self.bootstrap_io()
            .bootstrap_channel_manager()
            .bootstrap_sv1_server()
    }

    fn bootstrap_io(self) -> TranslatorRuntime<IoReady> {
        let (channel_manager_to_upstream_sender, channel_manager_to_upstream_receiver) =
            unbounded();
        let (upstream_to_channel_manager_sender, upstream_to_channel_manager_receiver) =
            unbounded();
        let (channel_manager_to_sv1_server_sender, channel_manager_to_sv1_server_receiver) =
            unbounded();
        let (sv1_server_to_channel_manager_sender, sv1_server_to_channel_manager_receiver) =
            unbounded();

        TranslatorRuntime {
            tproxy_mode: self.tproxy_mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            translator: self.translator,
            upstreams: self.upstreams,
            protocol_reconnect: self.protocol_reconnect,
            listen_addr: self.listen_addr,
            state: IoReady {
                io: Io {
                    channel_manager_to_upstream_sender,
                    channel_manager_to_upstream_receiver,
                    upstream_to_channel_manager_sender,
                    upstream_to_channel_manager_receiver,
                    channel_manager_to_sv1_server_sender,
                    channel_manager_to_sv1_server_receiver,
                    sv1_server_to_channel_manager_sender,
                    sv1_server_to_channel_manager_receiver,
                },
            },
        }
    }
}

impl TranslatorRuntime<IoReady> {
    fn bootstrap_channel_manager(self) -> TranslatorRuntime<ChannelManagerReady> {
        let channel_manager = Arc::new(ChannelManager::new(
            self.state.io.channel_manager_to_upstream_sender.clone(),
            self.state.io.upstream_to_channel_manager_receiver.clone(),
            self.state.io.channel_manager_to_sv1_server_sender.clone(),
            self.state.io.sv1_server_to_channel_manager_receiver.clone(),
            self.translator.config.supported_extensions.clone(),
            self.translator.config.required_extensions.clone(),
            self.tproxy_mode,
            self.translator.config.max_past_jobs,
            #[cfg(feature = "monitoring")]
            self.translator
                .config
                .downstream_difficulty_config
                .enable_vardiff,
        ));

        TranslatorRuntime {
            tproxy_mode: self.tproxy_mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            translator: self.translator,
            upstreams: self.upstreams,
            protocol_reconnect: self.protocol_reconnect,
            listen_addr: self.listen_addr,
            state: ChannelManagerReady {
                io: self.state.io,
                channel_manager,
            },
        }
    }
}

impl TranslatorRuntime<ChannelManagerReady> {
    fn bootstrap_sv1_server(self) -> TranslatorRuntime<Sv1ServerReady> {
        let sv1_server = Arc::new(Sv1Server::new(
            self.listen_addr,
            self.state.io.channel_manager_to_sv1_server_receiver.clone(),
            self.state.io.sv1_server_to_channel_manager_sender.clone(),
            self.translator.config.clone(),
            self.tproxy_mode,
            self.state.channel_manager.request_id_factory.clone(),
        ));

        TranslatorRuntime {
            tproxy_mode: self.tproxy_mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            translator: self.translator,
            upstreams: self.upstreams,
            protocol_reconnect: self.protocol_reconnect,
            listen_addr: self.listen_addr,
            state: Sv1ServerReady {
                io: self.state.io,
                channel_manager: self.state.channel_manager,
                sv1_server,
            },
        }
    }
}

impl TranslatorRuntime<Sv1ServerReady> {
    /// Connects to one of the configured upstreams, waiting for as long as none can be reached.
    /// `None` means the run was stopped while it waited.
    async fn try_upstream(self) -> Option<TranslatorRuntime<UpstreamReady>> {
        self.initialize_upstream().await?;
        Some(self.into_upstream_ready())
    }

    /// Follows a reconnect the upstream asked for, or goes through the configured upstreams from
    /// the top, the one that asked included, if its endpoint cannot be used.
    ///
    /// The endpoint keeps the authority key and user identity of the upstream that requested it,
    /// so it can only be another server of the same pool. It is tried on its own and does not join
    /// the configured list; once connected it stands in for that upstream, at its rank. Leaving the
    /// upstream to follow its request is not a failure of it.
    async fn try_reconnect(
        self,
        request: ReconnectRequest,
    ) -> Option<TranslatorRuntime<UpstreamReady>> {
        let upstream = request.into_upstream();
        info!("Reconnecting to {upstream}");
        let requester_rank = self.upstreams.leave();
        let outcome = self
            .unless_stopped(attempts(
                &upstream,
                &self.fallback_coordinator,
                &mut |upstream, attempt| self.connect_once(upstream, attempt),
            ))
            .await?;
        match outcome {
            Attempt::Connected(()) => {
                if let Some(rank) = requester_rank {
                    self.upstreams.connected(rank);
                }
                Some(self.into_upstream_ready())
            }
            Attempt::Failed => {
                warn!("Could not reconnect to {upstream}; trying the configured upstreams");
                self.try_upstream().await
            }
        }
    }

    fn into_upstream_ready(self) -> TranslatorRuntime<UpstreamReady> {
        TranslatorRuntime {
            tproxy_mode: self.tproxy_mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            translator: self.translator,
            upstreams: self.upstreams,
            protocol_reconnect: self.protocol_reconnect,
            listen_addr: self.listen_addr,
            state: UpstreamReady {
                sv1_server: self.state.sv1_server,
                channel_manager: self.state.channel_manager,
            },
        }
    }

    /// Connects to the first upstream that answers, in priority order.
    ///
    /// While none does, the SV1 server stays down, so miners cannot connect, and the upstreams are
    /// walked again whenever one of them may be tried again. Only a run that is stopped, which
    /// returns `None`, ends this without a connection.
    async fn initialize_upstream(&self) -> Option<()> {
        let connect = async {
            loop {
                let tried = AtomicBool::new(false);
                match self
                    .upstreams
                    .walk(&self.fallback_coordinator, |upstream, attempt| {
                        tried.store(true, Ordering::Relaxed);
                        self.connect_once(upstream, attempt)
                    })
                    .await
                {
                    Attempt::Connected(()) => return,
                    Attempt::Failed => {
                        warn!("No upstream is reachable; SV1 miners cannot connect until one is");
                        let state = self.stop_handle.state();
                        // An upstream backs off after a run that failed on it as well. While that
                        // is all that keeps it from being used, the error of that run is what is
                        // wrong.
                        if tried.into_inner()
                            || state.current().reason == Some(ReasonCode::Starting)
                        {
                            state.not_ready(
                                ReasonCode::NoServerAvailable,
                                "No configured upstream can be used for now, see the log",
                            );
                        }
                        self.upstreams.next_ready().await;
                    }
                }
            }
        };
        self.unless_stopped(connect).await
    }

    /// Runs `connect` unless the run is stopped first, which aborts it and returns `None`.
    async fn unless_stopped<T>(&self, connect: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = self.stop_handle.cancelled() => {
                info!("Told to stop while connecting to an upstream");
                None
            }
            outcome = connect => Some(outcome),
        }
    }

    /// Makes one attempt at `upstream` and, once connected, configures the channel manager and
    /// SV1 server for it. The connection itself is tied to `attempt`, the coordinator of this
    /// attempt.
    ///
    /// Whatever goes wrong is a failure of this upstream and nothing more: the others are still
    /// tried, and so is this one once it has backed off.
    async fn connect_once(
        &self,
        upstream: UpstreamEntry,
        attempt: FallbackCoordinator,
    ) -> Attempt<()> {
        // Worked out before connecting, so that an upstream that cannot be used is left alone.
        let payout_mode = match self.translator.payout_mode(&upstream.user_identity) {
            Ok(payout_mode) => payout_mode,
            Err(kind) => {
                error!("Cannot use {upstream}: {kind}");
                return Attempt::Failed;
            }
        };

        if let Err(e) = self
            .try_initialize_upstream_single(&upstream, attempt)
            .await
        {
            warn!("Could not connect to {upstream}: {}", e.kind);
            return Attempt::Failed;
        }

        if let Some(distribution) = &payout_mode {
            info!(
                "Payout verification enabled for configured user_identity: {}",
                distribution
            );
        }
        self.state
            .channel_manager
            .set_expected_payout_distribution(payout_mode);
        self.state
            .sv1_server
            .set_user_identity(upstream.user_identity);
        Attempt::Connected(())
    }

    // Attempts to initialize a single upstream. The connection's I/O is tracked on `attempt`,
    // which ends it if the attempt fails; the upstream task runs on the generation's coordinator,
    // whose fallback it triggers.
    #[cfg_attr(not(test), hotpath::measure)]
    async fn try_initialize_upstream_single(
        &self,
        upstream_addr: &UpstreamEntry,
        attempt: FallbackCoordinator,
    ) -> Result<(), TproxyError<crate::error::Upstream>> {
        let upstream = Upstream::new(
            upstream_addr,
            self.state.io.upstream_to_channel_manager_sender.clone(),
            self.state.io.channel_manager_to_upstream_receiver.clone(),
            (*self.stop_handle).clone(),
            attempt,
            self.task_manager.clone(),
            self.translator.config.required_extensions.clone(),
            self.protocol_reconnect.clone(),
        )
        .await?;

        upstream
            .start(
                self.stop_handle.clone(),
                self.fallback_coordinator.clone(),
                self.task_manager.clone(),
            )
            .await?;
        Ok(())
    }
}

impl TranslatorRuntime<UpstreamReady> {
    /// Activates the background execution loops of the SV1 server and [`ChannelManager`], and
    /// makes both what the monitoring server reports from, transitioning the runtime to
    /// [`Running`].
    ///
    /// It first requests tProxy's own upstream channel, before the SV1 server accepts miners: the
    /// shared channel in aggregated mode, and in non-aggregated mode the channel held while no
    /// miner has one.
    async fn start_services(self) -> Result<TranslatorRuntime<Running>, TproxyErrorKind> {
        // The Mining Protocol says a client SHOULD open channels right after
        // `SetupConnection.Success`, and that a server SHOULD close a connection that opens none
        // within a reasonable period. Requesting a channel before the SV1 server accepts miners
        // keeps tProxy connected to such an upstream while no miner is connected. The request is
        // queued ahead of anything a miner sends: in aggregated mode it opens the shared channel,
        // and miners that connect before it opens are served once it does.
        let config = &self.translator.config.downstream_difficulty_config;
        let sv1_server = &self.state.sv1_server;
        // No miner is connected yet, and the spec requires a proxy with no device connected to
        // declare 0.0, which the configured minimum bounds:
        // - Aggregated mode with vardiff: miners start on the shared channel, so it gets the bound
        //   of a miner's channel.
        // - Aggregated mode without vardiff: tProxy never sends `UpdateChannel`, so a 0.0 would
        //   never be corrected and the upstream would set the shared channel's target for no
        //   hashrate. It declares the configured minimum instead, unbounded like a miner's channel.
        // - Non-aggregated mode: the channel serves no miner and closes before one gets a channel.
        //   It is bounded by the target of the configured minimum even without vardiff, as a JDC
        //   copies the first request it receives into its own upstream channel.
        let (hashrate, max_target) = if self.tproxy_mode.is_non_aggregated() {
            info!("Opening tProxy's own upstream channel...");
            (0.0, sv1_server.minimum_hashrate_target())
        } else if config.enable_vardiff {
            info!("Opening the aggregated upstream channel...");
            (0.0, sv1_server.channel_max_target())
        } else {
            info!("Opening the aggregated upstream channel...");
            (
                config.min_individual_miner_hashrate,
                sv1_server.channel_max_target(),
            )
        };
        let user_identity = sv1_server.user_identity().clone();
        sv1_server
            .send_open_channel_request(OWN_CHANNEL_REQUEST_ID, user_identity, hashrate, max_target)
            .await
            .map_err(|e| {
                error!("Failed to request tProxy's own upstream channel: {e:?}");
                e.kind
            })?;

        info!("Launching SV1 server...");
        self.state
            .sv1_server
            .clone()
            .start(
                self.stop_handle.clone(),
                self.fallback_coordinator.clone(),
                self.task_manager.clone(),
            )
            .await
            .map_err(|e| {
                self.stop_handle.fail(
                    ReasonCode::ListenerFailed,
                    format_args!("Cannot accept miners on {}: {}", self.listen_addr, e.kind),
                );
                e.kind
            })?;

        info!("Launching ChannelManager tasks...");
        ChannelManager::run_channel_manager_tasks(
            self.state.channel_manager.clone(),
            self.stop_handle.clone(),
            self.fallback_coordinator.clone(),
            self.task_manager.clone(),
        )
        .await;

        #[cfg(feature = "monitoring")]
        if self.translator.config.monitoring_address().is_some() {
            self.start_monitoring_tasks();
        }

        self.start_upstream_probe();
        self.stop_handle.report_ready();

        Ok(TranslatorRuntime {
            tproxy_mode: self.tproxy_mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: self.fallback_coordinator,
            translator: self.translator,
            upstreams: self.upstreams,
            protocol_reconnect: self.protocol_reconnect,
            listen_addr: self.listen_addr,
            state: Running,
        })
    }

    // Probes the upstreams ranked above the active one and switches to the first that answers
    // through this generation's fallback.
    fn start_upstream_probe(&self) {
        let cancellation_token = (*self.stop_handle).clone();
        let task_manager = self.task_manager.clone();
        let required_extensions = self.translator.config.required_extensions.clone();

        self.upstreams.start_probe(
            &self.task_manager,
            (*self.stop_handle).clone(),
            &self.fallback_coordinator,
            move |upstream, fallback_coordinator| {
                let cancellation_token = cancellation_token.clone();
                let task_manager = task_manager.clone();
                let required_extensions = required_extensions.clone();
                async move {
                    // Channels connected to nothing: a probed upstream is never started.
                    Upstream::new(
                        &upstream,
                        unbounded().0,
                        unbounded().1,
                        cancellation_token,
                        fallback_coordinator,
                        task_manager,
                        required_extensions,
                        SharedLock::new(ProtocolReconnect::default()),
                    )
                    .await
                    .map_err(|e| e.kind)?
                    .setup_connection()
                    .await
                    .map_err(|e| e.kind)
                }
            },
        );
    }

    // Hands the components to the monitoring server and starts the miner telemetry loop, which ends
    // with them.
    #[cfg(feature = "monitoring")]
    fn start_monitoring_tasks(&self) {
        let _ = self
            .translator
            .monitoring_channel_manager
            .set(Some(self.state.channel_manager.clone()));
        let _ = self
            .translator
            .monitoring_sv1_server
            .set(Some(self.state.sv1_server.clone()));

        self.task_manager.spawn(self.fallback_coordinator.track({
            let refresh_interval = self.translator.monitoring_refresh_interval();
            let cancellation_token = (*self.stop_handle).clone();
            let fallback_token = self.fallback_coordinator.token();
            let sv1_server = self.state.sv1_server.clone();
            async move {
                sv1_server
                    .run_miner_telemetry_loop(refresh_interval, cancellation_token, fallback_token)
                    .await;

                info!("SV1 miner telemetry task exited");
            }
        }));
    }
}

// Why the runtime leaves an upstream.
enum UpstreamLeft {
    /// A component asked for fallback.
    Fallback,
    /// The upstream asked tProxy to reconnect.
    Reconnect(ReconnectRequest),
}

impl TranslatorRuntime<Running> {
    // Resolves once the current upstream is to be left, or to `None` once the run is stopped.
    async fn wait(&self) -> Option<UpstreamLeft> {
        let fallback_token = self.fallback_coordinator.token();

        tokio::select! {
            biased;
            _ = self.stop_handle.cancelled() => None,
            _ = fallback_token.cancelled() => {
                // Taken as soon as the teardown starts. A request the upstream recorded after
                // another component started it, before this point, is followed too: it can only
                // point to another server of the same pool. One recorded later is dropped by
                // `cleanup_for_fallback`.
                match self
                    .protocol_reconnect
                    .with(|protocol_reconnect| protocol_reconnect.take(Instant::now()))
                {
                    Ok(Some(request)) => Some(UpstreamLeft::Reconnect(request)),
                    _ => {
                        self.upstreams.disconnected();
                        Some(UpstreamLeft::Fallback)
                    }
                }
            }
        }
    }

    // Leaves the current upstream, and returns the runtime ready to connect to another one. A
    // component that does not stop in time ends the run, which aborts it.
    async fn cleanup_for_fallback(
        self,
    ) -> Result<TranslatorRuntime<Sv1ServerReady>, TproxyErrorKind> {
        info!("Preparing fallback");
        self.stop_handle.state().starting();
        self.translator.clear_monitoring_sources();

        let timeout = Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS);
        tokio::time::timeout(
            timeout,
            self.fallback_coordinator.trigger_fallback_and_wait(),
        )
        .await
        .map_err(|_| TproxyErrorKind::Timeout)?;
        info!("All components finished fallback cleanup");
        // `wait` already took the request that caused this teardown. One recorded while it was
        // under way, after another component triggered it, is dropped rather than followed later.
        let _ = self
            .protocol_reconnect
            .with(|protocol_reconnect| protocol_reconnect.discard());

        Ok(TranslatorRuntime {
            tproxy_mode: self.tproxy_mode,
            stop_handle: self.stop_handle,
            task_manager: self.task_manager,
            fallback_coordinator: FallbackCoordinator::new(),
            translator: self.translator,
            upstreams: self.upstreams,
            protocol_reconnect: self.protocol_reconnect,
            listen_addr: self.listen_addr,
            state: Init,
        }
        .bootstrap_components())
    }
}
