use crate::{
    error::{self, Action, LoopControl, TproxyError, TproxyErrorKind, TproxyResult},
    sv1::job_store::Sv1JobStore,
    utils::sv1_message_json,
};
use async_channel::{Receiver, RecvError, Sender};
#[cfg(feature = "monitoring")]
use std::net::IpAddr;
use std::{collections::VecDeque, future::Future, net::SocketAddr, sync::Arc, time::Instant};
use stratum_apps::{
    channel_utils::ReceiverCleanup,
    fallback_coordinator::FallbackCoordinator,
    stratum_core::{
        bitcoin::{BlockHash, Target},
        channels_sv2::{client::MAX_SEEN_SHARES, target::bytes_to_hex},
        sv1_api::{
            ClientToServer, Notify, SetExtranonce, json_rpc,
            utils::{Extranonce, HexU32Be},
        },
    },
    sync::SharedLock,
    task_manager::TaskManager,
    utils::types::{ChannelId, DownstreamId, Hashrate},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};

/// tProxy-local work queued by the SV1 server for a single downstream task.
///
/// Setup completion is queued alongside notifications so that this task releases cached mining
/// notifications in FIFO order after both setup responses have been queued to the miner.
/// `SetupComplete` and `notify_miner` are local delivery-order state rather than SV1 protocol
/// messages; protocol-level server-to-client message types remain in `sv1_api`.
#[derive(Clone, Debug)]
pub(super) enum Sv1ServerEvent {
    Notify(Arc<Notify>),
    SetDifficulty(Sv1Difficulty),
    SetExtranonce {
        message: SetExtranonce,
        /// Decided by the server in the same task that builds and records subscribe responses.
        /// Otherwise the prefix is already included in the upcoming subscribe response.
        notify_miner: bool,
    },
    SetupComplete,
}

/// A `mining.set_difficulty` together with the state it advertises to the miner.
///
/// The miner only starts working at the new difficulty with the next `mining.notify`, so the
/// validation target is applied when the message is sent, not when it is queued. Keeping them
/// together means a newer update cannot change what an already queued difficulty is validated
/// against.
#[derive(Clone, Debug)]
pub(super) struct Sv1Difficulty {
    pub(super) message: json_rpc::Message,
    /// Target that shares are validated against once the message is sent: the advertised
    /// difficulty, including any SV1 power-of-two rounding.
    pub(super) target: Target,
}

#[derive(Clone, Debug)]
pub struct DownstreamIo {
    pub downstream_sv1_sender: Sender<json_rpc::Message>,
    downstream_sv1_receiver: Receiver<json_rpc::Message>,
    sv1_server_sender: Sender<(DownstreamId, json_rpc::Message)>,
    sv1_server_receiver: Receiver<Sv1ServerEvent>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl DownstreamIo {
    fn new(
        downstream_sv1_sender: Sender<json_rpc::Message>,
        downstream_sv1_receiver: Receiver<json_rpc::Message>,
        sv1_server_sender: Sender<(DownstreamId, json_rpc::Message)>,
        sv1_server_receiver: Receiver<Sv1ServerEvent>,
    ) -> Self {
        Self {
            downstream_sv1_receiver,
            downstream_sv1_sender,
            sv1_server_receiver,
            sv1_server_sender,
        }
    }

    fn close(&self) {
        self.downstream_sv1_sender.close();
        self.downstream_sv1_receiver.close_and_drain();
        self.sv1_server_receiver.close_and_drain();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sv1SessionState {
    /// Setup responses are still pending, or cached notifications are still being delivered.
    Starting { subscribed: bool, authorized: bool },
    /// Setup is complete and job notifications can be forwarded normally.
    Ready,
}

impl Default for Sv1SessionState {
    fn default() -> Self {
        Self::Starting {
            subscribed: false,
            authorized: false,
        }
    }
}

impl Sv1SessionState {
    /// Records a queued setup response and returns `true` only when both required responses have
    /// been queued for the first time.
    pub(super) fn record_response(&mut self, request: Sv1SetupRequest) -> bool {
        let Self::Starting {
            subscribed,
            authorized,
        } = self
        else {
            return false;
        };

        let was_complete = *subscribed && *authorized;
        match request {
            Sv1SetupRequest::Subscribe => *subscribed = true,
            Sv1SetupRequest::Authorize => *authorized = true,
        }
        !was_complete && *subscribed && *authorized
    }

    pub(super) fn is_ready(self) -> bool {
        self == Self::Ready
    }

    pub(super) fn is_subscribed(self) -> bool {
        match self {
            Self::Starting { subscribed, .. } => subscribed,
            Self::Ready => true,
        }
    }

    pub(super) fn setup_complete(self) -> bool {
        match self {
            Self::Starting {
                subscribed,
                authorized,
            } => subscribed && authorized,
            Self::Ready => true,
        }
    }
}

/// Downstream-specific values needed to validate and translate a share for one advertised job.
///
/// Difficulty and extranonce assignments take effect on job boundaries, so late shares must use
/// the values that accompanied their own job rather than the downstream's newest values.
#[derive(Clone, Debug)]
pub(super) struct Sv1JobValidationContext {
    pub(super) extranonce: Extranonce,
    pub(super) extranonce2_len: usize,
    pub(super) target: Target,
}

/// Accepted SV1 share hashes retained for per-downstream duplicate detection.
///
/// This mirrors the client-channel policy in `channels_sv2`: the oldest hash is evicted once the
/// shared `MAX_SEEN_SHARES` bound is reached, and the cache is cleared on a chain-tip transition.
/// It remains separate from the SV2 channel cache because tProxy accepts shares at each miner's
/// advertised target even when they do not meet the upstream channel target.
#[derive(Debug, Default)]
pub(super) struct Sv1AcceptedShareCache {
    hashes: VecDeque<BlockHash>,
}

impl Sv1AcceptedShareCache {
    /// Records a share hash and returns `false` when it was already present.
    pub(super) fn insert_if_new(&mut self, hash: BlockHash) -> bool {
        if self.hashes.contains(&hash) {
            return false;
        }
        if self.hashes.len() == MAX_SEEN_SHARES {
            self.hashes.pop_front();
        }
        self.hashes.push_back(hash);
        true
    }

    fn clear(&mut self) {
        self.hashes.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.hashes.len()
    }
}

#[derive(Debug)]
pub struct DownstreamData {
    pub channel_id: Option<ChannelId>,
    pub extranonce1: Extranonce,
    pub extranonce2_len: usize,
    // Current SV1 share-validation target. This follows the advertised
    // difficulty sent to the miner, including any SV1 pow2 rounding.
    pub target: Target,
    /// Hashrate estimate of the miner: the latest vardiff estimate, or with vardiff disabled the
    /// hashrate its upstream target implies.
    pub hashrate: Option<Hashrate>,
    /// Address the SV1 client connected from.
    pub peer_addr: SocketAddr,
    #[cfg(feature = "monitoring")]
    pub connection_ip: IpAddr,
    pub version_rolling_mask: Option<HexU32Be>,
    pub version_rolling_min_bit: Option<u32>,
    /// Latest difficulty the miner suggested with `mining.suggest_difficulty`.
    pub suggested_difficulty: Option<f64>,
    pub sv1_username: String,
    pub sv1_worker_name: String,
    pub(super) cached_set_difficulty: Option<Sv1Difficulty>,
    pub cached_notify: Option<Arc<Notify>>,
    /// Prefix notification paired with the next deliverable job. Capability is checked only
    /// when that job is sent, allowing the miner to announce support during setup.
    pub(super) cached_set_extranonce: Option<SetExtranonce>,
    pub(super) session_state: Sv1SessionState,
    /// Per-job downstream state retained for late-share validation under the current chain tip.
    pub(super) job_validation_contexts: Sv1JobStore<Sv1JobValidationContext>,
    /// Bounded hashes of shares accepted from this miner under the current chain tip.
    pub(super) accepted_share_hashes: Sv1AcceptedShareCache,
    /// Number of queued `mining.set_extranonce` notifications not yet applied by this downstream.
    pub(super) pending_set_extranonce_notifications: usize,
    /// Target vardiff wants for the miner, `None` when vardiff is disabled.
    pub(super) desired_target: Option<Target>,
    /// Validation target of the latest `mining.set_difficulty` queued for the miner. `target`
    /// catches up when that difficulty is sent with the next job.
    pub(super) advertised_target: Option<Target>,
    pub stable_hashrate: bool,
    // Queue of Sv1 handshake messages received while waiting for SV2 channel to open
    pub queued_sv1_handshake_messages: Vec<ClientToServer>,
    // Exact target of the miner's upstream channel. The miner is never advertised a harder
    // difficulty.
    pub upstream_target: Option<Target>,
    /// Timestamp anchoring the next keepalive interval.
    ///
    /// `None` before the first job and while an extranonce change is waiting for the job that
    /// activates it.
    pub keepalive_timer_anchor: Option<Instant>,
    pub(super) supports_set_extranonce: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sv1SetupRequest {
    Subscribe,
    Authorize,
}

impl DownstreamData {
    pub fn new(
        hashrate: Option<Hashrate>,
        target: Target,
        max_past_jobs: Option<usize>,
        peer_addr: SocketAddr,
    ) -> Self {
        DownstreamData {
            channel_id: None,
            extranonce1: vec![0; 8]
                .try_into()
                .expect("8-byte extranonce is always valid"),
            extranonce2_len: 4,
            target,
            hashrate,
            peer_addr,
            #[cfg(feature = "monitoring")]
            connection_ip: peer_addr.ip(),
            version_rolling_mask: None,
            version_rolling_min_bit: None,
            suggested_difficulty: None,
            sv1_username: String::new(),
            sv1_worker_name: String::new(),
            cached_set_difficulty: None,
            cached_notify: None,
            cached_set_extranonce: None,
            session_state: Sv1SessionState::default(),
            job_validation_contexts: Sv1JobStore::new(max_past_jobs),
            accepted_share_hashes: Sv1AcceptedShareCache::default(),
            pending_set_extranonce_notifications: 0,
            desired_target: None,
            advertised_target: None,
            stable_hashrate: false,
            queued_sv1_handshake_messages: Vec::new(),
            upstream_target: None,
            keepalive_timer_anchor: None,
            supports_set_extranonce: false,
        }
    }

    /// Names the SV1 client in log lines: its worker name once authorized, its address before.
    pub(super) fn client_name(&self) -> String {
        if self.sv1_worker_name.is_empty() {
            self.peer_addr.to_string()
        } else {
            self.sv1_worker_name.clone()
        }
    }

    fn record_job_validation_context(&mut self, notify: &Notify) {
        if notify.clean_jobs {
            self.accepted_share_hashes.clear();
        }
        let context = Sv1JobValidationContext {
            extranonce: self.extranonce1.clone(),
            extranonce2_len: self.extranonce2_len,
            target: self.target,
        };
        self.job_validation_contexts
            .activate(notify.job_id.clone(), context, notify.clean_jobs);
        if self.pending_set_extranonce_notifications == 0 {
            self.keepalive_timer_anchor = Some(Instant::now());
        }
    }

    pub(super) fn job_validation_context(&self, job_id: &str) -> Option<Sv1JobValidationContext> {
        self.job_validation_contexts.get(job_id).cloned()
    }

    pub fn set_upstream_target(&mut self, upstream_target: Target, downstream_id: DownstreamId) {
        self.upstream_target = Some(upstream_target);
        trace!(
            "SV1 client {downstream_id}: SV2 channel target set to {}",
            bytes_to_hex(&upstream_target.to_be_bytes())
        );
    }
}

/// Represents a downstream SV1 miner connection.
///
/// This struct manages the state and communication for a single SV1 miner connected
/// to the translator. It handles:
/// - SV1 protocol message processing (subscribe, authorize, submit)
/// - Bidirectional message routing between miner and SV1 server
/// - Mining job tracking and share validation
/// - Difficulty adjustment coordination
/// - Connection lifecycle management
///
/// Each downstream connection runs in its own async task that processes messages
/// from both the miner and the server, ensuring proper message ordering and
/// handling connection-specific state.
#[derive(Clone, Debug)]
pub struct Downstream {
    pub downstream_id: DownstreamId,
    pub downstream_data: SharedLock<DownstreamData>,
    pub downstream_io: DownstreamIo,
    /// Per-connection cancellation token (child of the global token).
    /// Cancelled when this downstream's task loop exits, causing
    /// the associated SV1 I/O task to shut down.
    downstream_cancellation_token: CancellationToken,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl Downstream {
    /// Stops this miner's connection. Its task cleanup callback removes the associated server and
    /// channel-manager state.
    pub(super) fn disconnect(&self) {
        self.downstream_cancellation_token.cancel();
    }

    #[cfg(test)]
    pub(super) fn is_disconnected(&self) -> bool {
        self.downstream_cancellation_token.is_cancelled()
    }

    fn handle_error_action(
        &self,
        context: &str,
        e: &TproxyError<error::Downstream>,
        cancellation_token: &CancellationToken,
        fallback_token: &CancellationToken,
    ) -> LoopControl {
        if cancellation_token.is_cancelled() {
            debug!(
                downstream_id = self.downstream_id,
                error_kind = ?e.kind,
                "{context} returned an error after shutdown was requested"
            );
            return LoopControl::Continue;
        }

        if fallback_token.is_cancelled() {
            debug!(
                downstream_id = self.downstream_id,
                error_kind = ?e.kind,
                "{context} returned an error during fallback"
            );
            return LoopControl::Continue;
        }

        match e.action {
            Action::Log => {
                warn!(
                    downstream_id = self.downstream_id,
                    error_kind = ?e.kind,
                    "{context} returned a log-only error"
                );
                LoopControl::Continue
            }
            Action::Disconnect(_) => {
                debug!(
                    downstream_id = self.downstream_id,
                    error_kind = ?e.kind,
                    "{context} requested disconnect; cancelling downstream token"
                );
                self.downstream_cancellation_token.cancel();
                LoopControl::Break
            }
            Action::Shutdown => {
                warn!(
                    downstream_id = self.downstream_id,
                    error_kind = ?e.kind,
                    "{context} requested shutdown; cancelling global token"
                );
                cancellation_token.cancel();
                LoopControl::Break
            }
            other => {
                warn!(
                    downstream_id = self.downstream_id,
                    action = ?other,
                    error_kind = ?e.kind,
                    "{context} returned an unhandled action"
                );
                LoopControl::Continue
            }
        }
    }

    /// Creates a new downstream connection instance.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        downstream_id: DownstreamId,
        downstream_sv1_sender: Sender<json_rpc::Message>,
        downstream_sv1_receiver: Receiver<json_rpc::Message>,
        sv1_server_sender: Sender<(DownstreamId, json_rpc::Message)>,
        sv1_server_receiver: Receiver<Sv1ServerEvent>,
        target: Target,
        hashrate: Option<Hashrate>,
        max_past_jobs: Option<usize>,
        peer_addr: SocketAddr,
        downstream_cancellation_token: CancellationToken,
    ) -> Self {
        let downstream_data = SharedLock::new(DownstreamData::new(
            hashrate,
            target,
            max_past_jobs,
            peer_addr,
        ));
        let downstream_channel_io = DownstreamIo::new(
            downstream_sv1_sender,
            downstream_sv1_receiver,
            sv1_server_sender,
            sv1_server_receiver,
        );
        Self {
            downstream_id,
            downstream_data,
            downstream_io: downstream_channel_io,
            downstream_cancellation_token,
        }
    }

    /// Spawns and runs the main task loop for this downstream connection.
    ///
    /// This method creates an async task that handles all communication for this
    /// downstream connection. The task runs a select loop that processes:
    /// - Cancellation signals (global via cancellation_token or fallback)
    /// - Messages from the miner (subscribe, authorize, submit)
    /// - Messages from the SV1 server (notify, set_difficulty, etc.)
    ///
    /// The task will continue running until a cancellation signal is received, the client's
    /// connection closes, or an unrecoverable error occurs. `on_disconnect` runs only when the
    /// client leaves on its own: a shutdown or fallback tears down the SV1 server together with
    /// every client's state.
    pub(super) fn start<F, Fut>(
        self,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
        on_disconnect: F,
    ) where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let downstream_id = self.downstream_id;
        let fallback_token = fallback_coordinator.token();
        task_manager.spawn(fallback_coordinator.track(async move {
            loop {
                // Each message arm only receives. A handler runs in its arm's body, where a message
                // on another channel cannot stop it, and shutdown and fallback are looked at again
                // once it returns. A handler that waits holds both back for as long as it waits,
                // and nothing bounds fallback's wait for this loop, so whatever a handler awaits
                // has to be bounded.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => break,
                    _ = fallback_token.cancelled() => break,
                    // Handle downstream -> server message
                    received = self.downstream_io.downstream_sv1_receiver.recv() => {
                        let control = self
                            .handle_message_from_downstream(received)
                            .await
                            .unwrap_or_else(|e| {
                                self.handle_error_action(
                                    "Downstream::handle_message_from_downstream",
                                    &e,
                                    &cancellation_token,
                                    &fallback_token,
                                )
                            });
                        if let LoopControl::Break = control {
                            break;
                        }
                    }

                    // Handle server -> downstream message
                    received = self.downstream_io.sv1_server_receiver.recv() => {
                        let control = self
                            .handle_message_from_sv1_server(received)
                            .await
                            .unwrap_or_else(|e| {
                                self.handle_error_action(
                                    "Downstream::handle_message_from_sv1_server",
                                    &e,
                                    &cancellation_token,
                                    &fallback_token,
                                )
                            });
                        if let LoopControl::Break = control {
                            break;
                        }
                    }

                    else => {
                        debug!(downstream_id, "All channels closed; exiting downstream task");
                        break;
                    }
                }
            }

            self.downstream_cancellation_token.cancel();
            self.downstream_io.close();
            if !cancellation_token.is_cancelled() && !fallback_token.is_cancelled() {
                on_disconnect().await;
            }
        }));
    }

    /// Receives from the `sv1_server_receiver` channel and processes what it delivered, as one
    /// turn of the task loop does.
    #[cfg(test)]
    pub(super) async fn handle_next_message_from_sv1_server(
        &self,
    ) -> TproxyResult<(), error::Downstream> {
        let received = self.downstream_io.sv1_server_receiver.recv().await;
        self.handle_message_from_sv1_server(received)
            .await
            .map(|_| ())
    }

    /// Processes what the `sv1_server_receiver` channel delivered: typed notifications in
    /// per-downstream FIFO order, or [`LoopControl::Break`] once the channel is closed.
    ///
    /// Jobs wait for subscribe and authorize responses. Difficulty and extranonce changes are
    /// sent with the next deliverable job; prefix support is required only at that boundary.
    pub(super) async fn handle_message_from_sv1_server(
        &self,
        received: Result<Sv1ServerEvent, RecvError>,
    ) -> TproxyResult<LoopControl, error::Downstream> {
        let Ok(event) = received else {
            debug!(
                "SV1 client {}: the SV1 server closed its event channel",
                self.downstream_id
            );
            return Ok(LoopControl::Break);
        };
        match event {
            Sv1ServerEvent::SetupComplete => self.enable_notification_forwarding().await?,
            Sv1ServerEvent::SetDifficulty(difficulty) => {
                self.downstream_data
                    .with(|data| data.cached_set_difficulty = Some(difficulty))
                    .map_err(TproxyError::shutdown)?;
            }
            Sv1ServerEvent::Notify(notify) => {
                let ready = self
                    .downstream_data
                    .with(|data| {
                        if data.session_state.is_ready() {
                            true
                        } else {
                            data.cached_notify = Some(notify.clone());
                            false
                        }
                    })
                    .map_err(TproxyError::shutdown)?;
                if ready {
                    self.send_job(notify).await?;
                }
            }
            Sv1ServerEvent::SetExtranonce {
                message,
                notify_miner,
            } => {
                self.downstream_data
                    .with(|data| {
                        data.pending_set_extranonce_notifications =
                            data.pending_set_extranonce_notifications.saturating_sub(1);
                        // Pre-subscribe updates were applied by the server before response
                        // construction. Reapplying this event could overwrite a newer prefix
                        // already included in that response.
                        if notify_miner {
                            data.extranonce1 = message.extranonce1.clone();
                            data.extranonce2_len = message.extranonce2_size;
                            data.cached_set_extranonce = Some(message);
                        }
                        // A cached job predates this transition and has not reached the miner.
                        data.cached_notify = None;
                    })
                    .map_err(TproxyError::shutdown)?;
            }
        }
        Ok(LoopControl::Continue)
    }

    /// Handles what the `downstream_sv1_receiver` channel delivered from the downstream SV1 miner.
    ///
    /// Returns [`LoopControl::Break`] once the SV1 connection closes, because the client hung up
    /// or tProxy disconnected it. The SV1 protocol messages it sends include:
    /// - `mining.subscribe` - Subscription requests
    /// - `mining.authorize` - Authorization requests
    /// - `mining.submit` - Share submissions
    /// - Other SV1 protocol messages
    ///
    /// The method delegates message processing to the downstream data handler,
    /// which implements the SV1 protocol logic and generates appropriate responses.
    /// Responses are sent back to the miner, while share submissions are forwarded
    /// to the SV1 server for upstream processing.
    async fn handle_message_from_downstream(
        &self,
        received: Result<json_rpc::Message, RecvError>,
    ) -> TproxyResult<LoopControl, error::Downstream> {
        let downstream_id = self.downstream_id;
        let Ok(message) = received else {
            debug!("SV1 client {downstream_id}: connection closed");
            return Ok(LoopControl::Break);
        };

        self.downstream_io
            .sv1_server_sender
            .send((downstream_id, message))
            .await
            .map_err(|_| TproxyError::shutdown(TproxyErrorKind::ChannelErrorSender))?;

        Ok(LoopControl::Continue)
    }

    /// Releases the latest cached job once both setup responses have been queued.
    /// Capability announcements may also arrive after setup, provided they are processed before
    /// the first job delivery requiring a changed extranonce.
    async fn enable_notification_forwarding(&self) -> TproxyResult<(), error::Downstream> {
        let (enable, notify) = self
            .downstream_data
            .with(|data| {
                if data.session_state.is_ready() || !data.session_state.setup_complete() {
                    return (false, None);
                }
                (true, data.cached_notify.take())
            })
            .map_err(TproxyError::shutdown)?;
        if !enable {
            return Ok(());
        }
        if let Some(notify) = notify {
            self.send_job(notify).await?;
        }
        let (worker_name, peer_addr) = self
            .downstream_data
            .with(|data| {
                data.session_state = Sv1SessionState::Ready;
                (data.sv1_worker_name.clone(), data.peer_addr)
            })
            .map_err(TproxyError::shutdown)?;
        if worker_name.is_empty() {
            info!("SV1 handshake completed with {peer_addr}");
        } else {
            info!("SV1 handshake completed with {worker_name} ({peer_addr})");
        }
        Ok(())
    }

    /// Sends pending difficulty, then the required extranonce immediately before its job.
    /// A miner that has not announced prefix-update support is disconnected without advertising
    /// work it would hash with the wrong extranonce. No capability timeout is introduced.
    async fn send_job(&self, notify: Arc<Notify>) -> TproxyResult<(), error::Downstream> {
        let messages = self
            .downstream_data
            .with(|data| {
                if data.cached_set_extranonce.is_some() && !data.supports_set_extranonce {
                    return None;
                }
                let difficulty = data.cached_set_difficulty.take().map(|difficulty| {
                    data.target = difficulty.target;
                    difficulty.message
                });
                let extranonce = data.cached_set_extranonce.take();
                data.record_job_validation_context(&notify);
                Some((difficulty, extranonce))
            })
            .map_err(TproxyError::shutdown)?;
        let Some((difficulty, extranonce)) = messages else {
            let client = self
                .downstream_data
                .with(|data| data.client_name())
                .map_err(TproxyError::shutdown)?;
            warn!(
                downstream_id = self.downstream_id,
                client = %client,
                "SV1 client does not support mining.set_extranonce required for new extranonce; disconnecting"
            );
            self.disconnect();
            return Ok(());
        };
        let difficulty_and_extranonce = [difficulty, extranonce.map(json_rpc::Message::from)];
        for message in difficulty_and_extranonce.iter().flatten() {
            debug!(
                "Sending to SV1 client {}: {}",
                self.downstream_id,
                sv1_message_json(message)
            );
        }
        // The job's contents are in the job received from the SV2 server, so it is named by id.
        debug!(
            "Sending to SV1 client {}: mining.notify for job {} (clean_jobs: {})",
            self.downstream_id, notify.job_id, notify.clean_jobs
        );
        for message in difficulty_and_extranonce
            .into_iter()
            .flatten()
            .chain(Some(json_rpc::Message::from((*notify).clone())))
        {
            // The SV1 connection closes its incoming and outgoing channels together, so the
            // receiving side ends this task.
            if self
                .downstream_io
                .downstream_sv1_sender
                .send(message)
                .await
                .is_err()
            {
                debug!(
                    "SV1 client {}: connection closed, dropping job",
                    self.downstream_id
                );
                return Ok(());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_channel::unbounded;
    use std::time::Duration;
    use stratum_apps::stratum_core::{
        bitcoin::hashes::Hash,
        sv1_api::{ServerToClient, json_rpc::Message},
    };

    // JSON fixtures exercise the same typed events as production, without parsing internal messages
    // on the per-miner job delivery path.
    impl From<json_rpc::Message> for Sv1ServerEvent {
        fn from(message: json_rpc::Message) -> Self {
            let json_rpc::Message::Request(request) = message else {
                panic!("expected a notification fixture");
            };
            match ServerToClient::try_from(request).unwrap() {
                ServerToClient::Notify(notify) => Self::Notify(Arc::new(notify)),
                ServerToClient::SetExtranonce(message) => Self::SetExtranonce {
                    message,
                    notify_miner: true,
                },
                _ => panic!("unexpected notification fixture"),
            }
        }
    }

    #[test]
    fn accepted_share_cache_uses_channels_sv2_bound() {
        let mut cache = Sv1AcceptedShareCache::default();
        let mut first_hash = None;
        let mut last_hash = None;

        for value in 0..=MAX_SEEN_SHARES {
            let mut bytes = [0; 32];
            bytes[..8].copy_from_slice(&(value as u64).to_le_bytes());
            let hash = BlockHash::from_byte_array(bytes);
            first_hash.get_or_insert(hash);
            last_hash = Some(hash);
            assert!(cache.insert_if_new(hash));
        }

        assert_eq!(cache.len(), MAX_SEEN_SHARES);
        assert!(cache.insert_if_new(first_hash.unwrap()));
        assert!(!cache.insert_if_new(last_hash.unwrap()));
    }

    fn notify_with_clean_jobs(job_id: &str, clean_jobs: bool) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": null,
            "method": "mining.notify",
            "params": [
                job_id,
                "00".repeat(32),
                "00",
                "00",
                [],
                "20000000",
                "1d00ffff",
                "00000001",
                clean_jobs
            ]
        }))
        .unwrap()
    }

    fn notify(job_id: &str) -> Message {
        notify_with_clean_jobs(job_id, true)
    }

    /// A `mining.set_difficulty` validated against `target` once it reaches the miner.
    fn difficulty(target: Target) -> Sv1Difficulty {
        Sv1Difficulty {
            message: set_difficulty(),
            target,
        }
    }

    fn set_difficulty() -> Message {
        serde_json::from_value(serde_json::json!({
            "id": null,
            "method": "mining.set_difficulty",
            "params": [1.0]
        }))
        .unwrap()
    }

    fn notify_from(message: Message) -> Notify {
        let Message::Request(request) = message else {
            panic!("expected mining.notify");
        };
        match ServerToClient::try_from(request).unwrap() {
            ServerToClient::Notify(notify) => notify,
            other => panic!("expected mining.notify, got {other:?}"),
        }
    }

    fn assert_message_eq(actual: &Message, expected: &Message) {
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    #[tokio::test]
    async fn repeated_handshake_completion_preserves_cached_difficulty() {
        let (downstream_sv1_sender, downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (_sv1_server_sender, sv1_server_receiver) = unbounded();
        let old_target = Target::from_le_bytes([0x11; 32]);
        let new_target = Target::from_le_bytes([0x22; 32]);
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender,
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            old_target,
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );

        downstream
            .downstream_data
            .with(|data| {
                data.session_state = Sv1SessionState::Ready;
                data.cached_set_difficulty = Some(difficulty(new_target));
            })
            .unwrap();

        downstream.enable_notification_forwarding().await.unwrap();

        assert!(downstream_sv1_receiver.try_recv().is_err());
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(data.target, old_target);
                assert_eq!(
                    data.cached_set_difficulty
                        .as_ref()
                        .map(|difficulty| difficulty.target),
                    Some(new_target)
                );
                assert_eq!(data.session_state, Sv1SessionState::Ready);
            })
            .unwrap();
    }

    #[tokio::test]
    async fn notify_queued_before_setup_completion_is_flushed() {
        let (downstream_sv1_sender, downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (sv1_server_message_sender, sv1_server_receiver) = unbounded();
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender.clone(),
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            Target::from_le_bytes([0x11; 32]),
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        let queued_notify = notify("queued");
        downstream
            .downstream_data
            .with(|data| {
                data.session_state = Sv1SessionState::Starting {
                    subscribed: true,
                    authorized: true,
                };
            })
            .unwrap();

        sv1_server_message_sender
            .send(Sv1ServerEvent::from(queued_notify.clone()))
            .await
            .unwrap();
        sv1_server_message_sender
            .send(Sv1ServerEvent::SetupComplete)
            .await
            .unwrap();

        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        assert!(downstream_sv1_receiver.try_recv().is_err());
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();

        assert_message_eq(
            &downstream_sv1_receiver.recv().await.unwrap(),
            &queued_notify,
        );
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(data.session_state, Sv1SessionState::Ready);
                assert!(data.cached_notify.is_none());
            })
            .unwrap();
    }

    #[tokio::test]
    async fn difficulty_queued_before_setup_completion_waits_for_next_notify() {
        let (downstream_sv1_sender, downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (sv1_server_message_sender, sv1_server_receiver) = unbounded();
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender.clone(),
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            Target::from_le_bytes([0x11; 32]),
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        let queued_difficulty = difficulty(Target::from_le_bytes([0x11; 32]));
        downstream
            .downstream_data
            .with(|data| {
                data.session_state = Sv1SessionState::Starting {
                    subscribed: true,
                    authorized: true,
                };
            })
            .unwrap();

        sv1_server_message_sender
            .send(Sv1ServerEvent::SetDifficulty(queued_difficulty.clone()))
            .await
            .unwrap();
        sv1_server_message_sender
            .send(Sv1ServerEvent::SetupComplete)
            .await
            .unwrap();

        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        assert!(downstream_sv1_receiver.try_recv().is_err());
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(data.session_state, Sv1SessionState::Ready);
                assert_message_eq(
                    &data.cached_set_difficulty.as_ref().unwrap().message,
                    &queued_difficulty.message,
                );
            })
            .unwrap();

        let next_notify = notify_with_clean_jobs("next", false);
        sv1_server_message_sender
            .send(Sv1ServerEvent::from(next_notify.clone()))
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        assert_message_eq(
            &downstream_sv1_receiver.recv().await.unwrap(),
            &queued_difficulty.message,
        );
        let forwarded_notify = downstream_sv1_receiver.recv().await.unwrap();
        let forwarded_notify = notify_from(forwarded_notify);
        assert_eq!(forwarded_notify.job_id, "next");
        assert!(!forwarded_notify.clean_jobs);
    }

    #[tokio::test]
    async fn difficulty_change_preserves_previous_job_validation_context() {
        let (downstream_sv1_sender, downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (sv1_server_message_sender, sv1_server_receiver) = unbounded();
        let old_target = Target::from_le_bytes([0x22; 32]);
        let new_target = Target::from_le_bytes([0x11; 32]);
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender,
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            old_target,
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        downstream
            .downstream_data
            .with(|data| data.session_state = Sv1SessionState::Ready)
            .unwrap();

        sv1_server_message_sender
            .send(Sv1ServerEvent::from(notify("old")))
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream_sv1_receiver.recv().await.unwrap();

        for event in [
            Sv1ServerEvent::SetDifficulty(difficulty(new_target)),
            Sv1ServerEvent::from(notify_with_clean_jobs("new", false)),
        ] {
            sv1_server_message_sender.send(event).await.unwrap();
            downstream
                .handle_next_message_from_sv1_server()
                .await
                .unwrap();
        }
        downstream_sv1_receiver.recv().await.unwrap();
        let forwarded_notify = downstream_sv1_receiver.recv().await.unwrap();
        let forwarded_notify = notify_from(forwarded_notify);
        assert!(!forwarded_notify.clean_jobs);

        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(data.target, new_target);
                assert_eq!(
                    data.job_validation_context("old")
                        .map(|context| context.target),
                    Some(old_target)
                );
                assert_eq!(
                    data.job_validation_context("new")
                        .map(|context| context.target),
                    Some(new_target)
                );
                assert_eq!(data.job_validation_contexts.len(), 2);
                assert!(
                    data.accepted_share_hashes
                        .insert_if_new(BlockHash::all_zeros())
                );
            })
            .unwrap();

        sv1_server_message_sender
            .send(Sv1ServerEvent::from(notify("new-tip")))
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream_sv1_receiver.recv().await.unwrap();

        downstream
            .downstream_data
            .with(|data| {
                assert!(data.job_validation_context("old").is_none());
                assert!(data.job_validation_context("new").is_none());
                assert!(data.job_validation_context("new-tip").is_some());
                assert_eq!(data.job_validation_contexts.len(), 1);
                assert_eq!(data.accepted_share_hashes.len(), 0);
            })
            .unwrap();
    }

    #[tokio::test]
    async fn extranonce_change_cannot_overtake_queued_setup_job() {
        let (downstream_sv1_sender, downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (sv1_server_message_sender, sv1_server_receiver) = unbounded();
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender.clone(),
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            Target::from_le_bytes([0x11; 32]),
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        let old_extranonce = downstream
            .downstream_data
            .with(|data| data.extranonce1.clone())
            .unwrap();
        let new_extranonce: Extranonce = vec![1, 2, 3, 4].try_into().unwrap();
        let old_notify = notify("old");
        downstream
            .downstream_data
            .with(|data| {
                data.supports_set_extranonce = true;
                data.session_state = Sv1SessionState::Starting {
                    subscribed: true,
                    authorized: true,
                };
                data.pending_set_extranonce_notifications = 1;
            })
            .unwrap();

        sv1_server_message_sender
            .send(Sv1ServerEvent::from(old_notify.clone()))
            .await
            .unwrap();
        sv1_server_message_sender
            .send(Sv1ServerEvent::SetupComplete)
            .await
            .unwrap();
        sv1_server_message_sender
            .send(Sv1ServerEvent::from(Message::from(SetExtranonce {
                extranonce1: new_extranonce.clone(),
                extranonce2_size: 4,
            })))
            .await
            .unwrap();

        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();

        assert_message_eq(&downstream_sv1_receiver.recv().await.unwrap(), &old_notify);
        assert!(downstream_sv1_receiver.try_recv().is_err());
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(
                    data.job_validation_context("old")
                        .map(|context| context.extranonce),
                    Some(old_extranonce)
                );
                assert_eq!(data.extranonce1, new_extranonce);
                assert!(data.cached_set_extranonce.is_some());
                assert_eq!(data.session_state, Sv1SessionState::Ready);
                assert!(data.keepalive_timer_anchor.is_none());
            })
            .unwrap();
    }

    #[tokio::test]
    async fn extranonce_change_is_applied_to_the_next_job() {
        let (downstream_sv1_sender, downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (sv1_server_message_sender, sv1_server_receiver) = unbounded();
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender,
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            Target::from_le_bytes([0x11; 32]),
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        downstream
            .downstream_data
            .with(|data| {
                data.session_state = Sv1SessionState::Ready;
                data.supports_set_extranonce = true;
            })
            .unwrap();

        let old_extranonce = downstream
            .downstream_data
            .with(|data| data.extranonce1.clone())
            .unwrap();
        let new_extranonce: Extranonce = vec![1, 2, 3, 4].try_into().unwrap();
        let old_notify = notify("old");
        let new_notify = notify_with_clean_jobs("new", false);

        // The old job was queued before SetExtranoncePrefix, but the server installs the pending
        // marker before this downstream task processes either message.
        sv1_server_message_sender
            .send(Sv1ServerEvent::from(old_notify.clone()))
            .await
            .unwrap();
        downstream
            .downstream_data
            .with(|data| {
                data.pending_set_extranonce_notifications = 1;
            })
            .unwrap();
        sv1_server_message_sender
            .send(Sv1ServerEvent::from(Message::from(SetExtranonce {
                extranonce1: new_extranonce.clone(),
                extranonce2_size: 6,
            })))
            .await
            .unwrap();

        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        sv1_server_message_sender
            .send(Sv1ServerEvent::from(new_notify.clone()))
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();

        assert_message_eq(&downstream_sv1_receiver.recv().await.unwrap(), &old_notify);
        assert!(matches!(
            downstream_sv1_receiver.recv().await.unwrap(),
            Message::Request(notification)
                if notification.method == json_rpc::Method::SetExtranonce
        ));
        assert_message_eq(&downstream_sv1_receiver.recv().await.unwrap(), &new_notify);
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(
                    data.job_validation_context("old")
                        .map(|context| context.extranonce),
                    Some(old_extranonce)
                );
                assert_eq!(
                    data.job_validation_context("new")
                        .map(|context| context.extranonce),
                    Some(new_extranonce)
                );
                assert_eq!(
                    data.job_validation_context("old")
                        .map(|context| context.extranonce2_len),
                    Some(4)
                );
                assert_eq!(
                    data.job_validation_context("new")
                        .map(|context| context.extranonce2_len),
                    Some(6)
                );
                assert!(data.keepalive_timer_anchor.is_some());
            })
            .unwrap();
    }

    #[tokio::test]
    async fn consecutive_extranonce_changes_wait_for_the_latest_job() {
        let (downstream_sv1_sender, _downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (sv1_server_message_sender, sv1_server_receiver) = unbounded();
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender,
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            Target::from_le_bytes([0x11; 32]),
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        downstream
            .downstream_data
            .with(|data| {
                data.supports_set_extranonce = true;
                data.session_state = Sv1SessionState::Ready;
                data.pending_set_extranonce_notifications = 2;
            })
            .unwrap();
        let first_extranonce: Extranonce = vec![1, 2, 3, 4].try_into().unwrap();
        let second_extranonce: Extranonce = vec![5, 6, 7, 8].try_into().unwrap();
        for message in [
            Message::from(SetExtranonce {
                extranonce1: first_extranonce.clone(),
                extranonce2_size: 4,
            }),
            notify_with_clean_jobs("first", false),
            Message::from(SetExtranonce {
                extranonce1: second_extranonce.clone(),
                extranonce2_size: 4,
            }),
            notify_with_clean_jobs("second", false),
        ] {
            sv1_server_message_sender
                .send(Sv1ServerEvent::from(message))
                .await
                .unwrap();
        }

        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(data.pending_set_extranonce_notifications, 1);
                assert!(data.keepalive_timer_anchor.is_none());
                assert_eq!(
                    data.job_validation_context("first")
                        .map(|context| context.extranonce),
                    Some(first_extranonce)
                );
            })
            .unwrap();

        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(data.pending_set_extranonce_notifications, 0);
                assert!(data.keepalive_timer_anchor.is_some());
                assert_eq!(
                    data.job_validation_context("second")
                        .map(|context| context.extranonce),
                    Some(second_extranonce)
                );
            })
            .unwrap();
    }

    #[tokio::test]
    async fn presubscribe_event_does_not_overwrite_a_newer_response_prefix() {
        let (downstream_sv1_sender, downstream_sv1_receiver) = unbounded();
        let (_downstream_sender, downstream_receiver) = unbounded();
        let (sv1_server_sender, _sv1_server_receiver) = unbounded();
        let (sv1_server_message_sender, sv1_server_receiver) = unbounded();
        let downstream = Downstream::new(
            1,
            downstream_sv1_sender,
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            Target::from_le_bytes([0x11; 32]),
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        let new_extranonce: Extranonce = vec![1, 2, 3, 4].try_into().unwrap();
        downstream
            .downstream_data
            .with(|data| {
                let Sv1ServerEvent::Notify(notify) = Sv1ServerEvent::from(notify("old")) else {
                    panic!("expected notify fixture");
                };
                data.cached_notify = Some(notify);
                data.pending_set_extranonce_notifications = 1;
                // The server has already applied the latest prefix for response construction.
                data.extranonce1 = new_extranonce.clone();
            })
            .unwrap();
        sv1_server_message_sender
            .send(Sv1ServerEvent::SetExtranonce {
                message: SetExtranonce {
                    extranonce1: vec![9; 4].try_into().unwrap(),
                    extranonce2_size: 4,
                },
                notify_miner: false,
            })
            .await
            .unwrap();

        downstream
            .handle_next_message_from_sv1_server()
            .await
            .unwrap();

        assert!(downstream_sv1_receiver.try_recv().is_err());
        assert!(!downstream.is_disconnected());
        downstream
            .downstream_data
            .with(|data| {
                assert_eq!(data.extranonce1, new_extranonce);
                assert!(data.cached_notify.is_none());
                assert!(data.cached_set_extranonce.is_none());
                assert_eq!(data.pending_set_extranonce_notifications, 0);
                assert!(data.keepalive_timer_anchor.is_none());
            })
            .unwrap();
    }

    #[test]
    fn session_setup_completes_once_in_either_request_order() {
        for requests in [
            [Sv1SetupRequest::Subscribe, Sv1SetupRequest::Authorize],
            [Sv1SetupRequest::Authorize, Sv1SetupRequest::Subscribe],
        ] {
            let mut state = Sv1SessionState::default();

            assert!(!state.record_response(requests[0]));
            assert!(state.record_response(requests[1]));
            assert!(!state.is_ready());
            assert!(!state.record_response(requests[0]));
            assert!(!state.record_response(requests[1]));
        }
    }

    // The loop handles a message it took off a channel to the end, even while the handler waits
    // and the other channel has a message ready.
    #[tokio::test]
    async fn loop_finishes_a_waiting_handler_when_the_other_channel_is_ready() {
        let (downstream_sv1_sender, _downstream_sv1_receiver) = unbounded();
        let (from_miner, downstream_receiver) = unbounded();
        // The SV1 server's queue is full, so forwarding to it has to wait.
        let (sv1_server_sender, sv1_server_inbox) = async_channel::bounded(1);
        let (from_sv1_server, sv1_server_receiver) = unbounded();
        let request = |id: u64| {
            json_rpc::Message::Request(json_rpc::RpcRequest {
                id: Some(json_rpc::Id::from(id)),
                method: json_rpc::Method::Subscribe,
                params: serde_json::json!([]),
            })
        };
        sv1_server_sender.send((1, request(0))).await.unwrap();

        let downstream = Downstream::new(
            1,
            downstream_sv1_sender,
            downstream_receiver,
            sv1_server_sender,
            sv1_server_receiver,
            Target::from_le_bytes([0x11; 32]),
            None,
            None,
            "127.0.0.1:0".parse().unwrap(),
            CancellationToken::new(),
        );
        downstream.clone().start(
            CancellationToken::new(),
            FallbackCoordinator::new(),
            Arc::new(TaskManager::new()),
            || async {},
        );

        from_miner.send(request(1)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !from_miner.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never took the message off its queue");
        from_sv1_server
            .send(Sv1ServerEvent::SetDifficulty(difficulty(
                Target::from_le_bytes([0x22; 32]),
            )))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Make room for the message that is waiting to be forwarded.
        sv1_server_inbox.recv().await.unwrap();
        let wait = Duration::from_secs(5);
        let (_, forwarded) = tokio::time::timeout(wait, sv1_server_inbox.recv())
            .await
            .expect("the message taken from the miner was never forwarded")
            .unwrap();
        assert!(matches!(
            forwarded,
            json_rpc::Message::Request(request) if request.id == Some(json_rpc::Id::from(1u64))
        ));
        tokio::time::timeout(wait, async {
            while downstream
                .downstream_data
                .with(|data| data.cached_set_difficulty.is_none())
                .unwrap()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the SV1 server's message was never handled");
    }
}
