pub mod common_message_handler;

use crate::{
    error::{self, Action, LoopControl, TproxyError, TproxyErrorKind, TproxyResult},
    io_task::spawn_io_tasks,
    utils::{ReconnectRequest, UpstreamEntry},
};
use async_channel::{Receiver, RecvError, Sender, unbounded};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use stratum_apps::{
    channel_utils::ReceiverCleanup,
    fallback_coordinator::FallbackCoordinator,
    network_helpers::{TCP_CONNECT_TIMEOUT, connect_with_noise, resolve_host},
    stratum_core::{
        binary_sv2::Seq064KOwned,
        common_messages_sv2::{
            MESSAGE_TYPE_SETUP_CONNECTION_ERROR, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol,
            SetupConnectionOwned,
        },
        extensions_sv2::RequestExtensionsOwned,
        handlers_sv2::HandleCommonMessagesFromServerOwnedAsync,
        parsers_sv2::AnyMessageOwned,
    },
    sync::SharedLock,
    task_manager::TaskManager,
    utils::{
        protocol_message_type::{MessageType, protocol_message_type},
        types::{InboundFrame, Message, OutboundFrame},
    },
};

use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Minimum time between two reconnects requested by the upstream that tProxy follows.
///
/// Every reconnect disconnects all SV1 miners. A request arriving sooner after the last followed
/// one is ignored, and tProxy stays on the current upstream.
const PROTOCOL_RECONNECT_MIN_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Reconnects requested by the upstream with `Reconnect` or `ChannelEndpointChanged`.
///
/// Shared by the runtime and every upstream connection, so the interval between followed requests
/// holds across reconnects.
#[derive(Debug, Default)]
pub struct ProtocolReconnect {
    /// The recorded request, taken by the runtime once the teardown starts.
    requested: Option<ReconnectRequest>,
    /// When the runtime last took a request to follow it.
    last_followed: Option<Instant>,
}

impl ProtocolReconnect {
    /// Records a request made at `now` for the runtime to follow, unless it arrives within
    /// [`PROTOCOL_RECONNECT_MIN_INTERVAL`] of the last followed one. Returns whether it is
    /// recorded.
    fn record(&mut self, request: ReconnectRequest, now: Instant) -> bool {
        if self
            .last_followed
            .is_some_and(|last| now.duration_since(last) < PROTOCOL_RECONNECT_MIN_INTERVAL)
        {
            return false;
        }
        self.requested = Some(request);
        true
    }

    /// Takes the recorded request to follow it at `now`, which starts the interval before the
    /// next one can be followed.
    pub(crate) fn take(&mut self, now: Instant) -> Option<ReconnectRequest> {
        let request = self.requested.take()?;
        self.last_followed = Some(now);
        Some(request)
    }

    /// Drops the recorded request without following it.
    pub(crate) fn discard(&mut self) {
        self.requested = None;
    }
}

#[derive(Debug, Clone)]
struct UpstreamIo {
    /// Receiver for the SV2 Upstream role
    upstream_receiver: Receiver<InboundFrame>,
    /// Sender for the SV2 Upstream role
    upstream_sender: Sender<OutboundFrame>,
    /// Sender for the ChannelManager to send SV2 frames
    channel_manager_sender: Sender<InboundFrame>,
    /// Receiver for the ChannelManager to receive SV2 frames
    channel_manager_receiver: Receiver<OutboundFrame>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl UpstreamIo {
    fn new(
        upstream_receiver: Receiver<InboundFrame>,
        upstream_sender: Sender<OutboundFrame>,
        channel_manager_sender: Sender<InboundFrame>,
        channel_manager_receiver: Receiver<OutboundFrame>,
    ) -> Self {
        Self {
            upstream_receiver,
            upstream_sender,
            channel_manager_sender,
            channel_manager_receiver,
        }
    }

    fn close(&self) {
        debug!("Closing all upstream channels");
        self.upstream_sender.close();
        self.channel_manager_sender.close();
        self.upstream_receiver.close_and_drain();
        self.channel_manager_receiver.close_and_drain();
    }
}

/// Manages the upstream SV2 connection to a mining pool or proxy.
///
/// This struct handles the SV2 protocol communication with upstream servers,
/// including:
/// - Connection establishment with multiple upstream fallbacks
/// - SV2 handshake and setup procedures
/// - Message routing between channel manager and upstream
/// - Connection monitoring and error handling
/// - Graceful shutdown coordination
///
/// The upstream connection supports automatic failover between multiple
/// configured upstream servers and implements retry logic for connection
/// establishment.
#[derive(Debug, Clone)]
pub struct Upstream {
    upstream_io: UpstreamIo,
    /// Extensions that the translator requires (must be supported by server)
    required_extensions: Vec<u16>,
    address: SocketAddr,
    /// The configured upstream this connection reaches. A reconnect it requests keeps its
    /// authority key and user identity.
    entry: UpstreamEntry,
    /// Hands a reconnect requested by the upstream to the runtime, which follows it once the
    /// components have shut down.
    protocol_reconnect: SharedLock<ProtocolReconnect>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl Upstream {
    fn handle_error_action(
        &self,
        context: &str,
        e: &TproxyError<error::Upstream>,
        cancellation_token: &CancellationToken,
        fallback_token: &CancellationToken,
    ) -> LoopControl {
        if cancellation_token.is_cancelled() {
            debug!(
                error_kind = ?e.kind,
                "{context} returned an error after shutdown was requested"
            );
            return LoopControl::Continue;
        }

        if fallback_token.is_cancelled() {
            debug!(
                error_kind = ?e.kind,
                "{context} returned an error during fallback"
            );
            return LoopControl::Continue;
        }

        match e.action {
            Action::Log => {
                warn!(
                    error_kind = ?e.kind,
                    "{context} returned a log-only error"
                );
                LoopControl::Continue
            }
            Action::Fallback => {
                warn!(
                    error_kind = ?e.kind,
                    "{context} requested fallback"
                );
                fallback_token.cancel();
                LoopControl::Break
            }
            Action::Reconnect => {
                let TproxyErrorKind::ReconnectRequested(request) = &e.kind else {
                    warn!(
                        error_kind = ?e.kind,
                        "{context} requested a reconnect without an endpoint; falling back"
                    );
                    fallback_token.cancel();
                    return LoopControl::Break;
                };
                match self.protocol_reconnect.with(|protocol_reconnect| {
                    protocol_reconnect.record((**request).clone(), Instant::now())
                }) {
                    // The runtime follows the request once every component has shut down,
                    // through the same coordinated teardown as a fallback.
                    Ok(true) => {
                        info!(%request, "Upstream requested reconnect");
                        fallback_token.cancel();
                        LoopControl::Break
                    }
                    Ok(false) => {
                        debug!(
                            %request,
                            min_interval_secs = PROTOCOL_RECONNECT_MIN_INTERVAL.as_secs(),
                            "Upstream requested reconnect ignored (within minimum interval)"
                        );
                        LoopControl::Continue
                    }
                    Err(_) => {
                        error!("Failed to record requested reconnect");
                        cancellation_token.cancel();
                        LoopControl::Break
                    }
                }
            }
            Action::Shutdown => {
                warn!(
                    error_kind = ?e.kind,
                    "{context} requested shutdown"
                );
                cancellation_token.cancel();
                LoopControl::Break
            }
            other => {
                warn!(
                    action = ?other,
                    error_kind = ?e.kind,
                    "{context} returned an unhandled action"
                );
                LoopControl::Continue
            }
        }
    }

    /// Connects to `upstream` and completes the Noise handshake, in a single attempt. Retrying and
    /// moving on to other upstreams is up to the caller.
    ///
    /// # Arguments
    /// * `upstream` - The upstream candidate currently being attempted.
    /// * `channel_manager_sender` - Channel to send messages to the channel manager
    /// * `channel_manager_receiver` - Channel to receive messages from the channel manager
    /// * `cancellation_token` - Global application cancellation token
    /// * `fallback_coordinator` - Coordinator the connection's I/O ends with
    /// * `protocol_reconnect` - Where a reconnect requested by the upstream is handed to the
    ///   runtime
    ///
    /// # Returns
    /// * `Ok(Upstream)` - Successfully connected to an upstream server
    /// * `Err(TproxyError)` - Failed to connect to any upstream server
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        upstream: &UpstreamEntry,
        channel_manager_sender: Sender<InboundFrame>,
        channel_manager_receiver: Receiver<OutboundFrame>,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
        required_extensions: Vec<u16>,
        protocol_reconnect: SharedLock<ProtocolReconnect>,
    ) -> TproxyResult<Self, error::Upstream> {
        debug!(
            host = %upstream.host,
            port = upstream.port,
            "Connecting to upstream"
        );

        if cancellation_token.is_cancelled() {
            debug!("Shutdown signal received during upstream connection attempt; aborting");
            return Err(TproxyError::shutdown(
                TproxyErrorKind::CouldNotInitiateSystem,
            ));
        }

        let candidate_addrs = resolve_host(&upstream.host, upstream.port)
            .await
            .map_err(|e| {
                warn!(
                    host = %upstream.host,
                    port = upstream.port,
                    error = %e,
                    "Failed to resolve upstream address (triggering fallback)"
                );
                TproxyError::fallback(TproxyErrorKind::NetworkHelpersError(e.into()))
            })?;

        // Each resolved address gets an attempt, so a pool that publishes both an IPv6 and an
        // IPv4 address is still reachable when only one of the two accepts connections.
        match tokio::time::timeout(
            TCP_CONNECT_TIMEOUT,
            TcpStream::connect(&candidate_addrs[..]),
        )
        .await
        .map_err(TproxyError::fallback)?
        {
            Ok(socket) => {
                let resolved_addr = socket.peer_addr().map_err(TproxyError::fallback)?;
                debug!(addr = %resolved_addr, "Connected to upstream");

                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        debug!("Shutdown signal received during upstream Noise handshake, aborting connection");
                        Err(TproxyError::shutdown(TproxyErrorKind::CouldNotInitiateSystem))
                    }
                    result = connect_with_noise(socket, upstream.authority_pubkey) => {
                        match result {
                            Ok(stream) => {
                                let (reader, writer) = stream.into_split();

                                let (outbound_tx, outbound_rx) = unbounded();
                                let (inbound_tx, inbound_rx) = unbounded();

                                spawn_io_tasks(
                                    task_manager,
                                    reader,
                                    writer,
                                    outbound_rx,
                                    inbound_tx,
                                    cancellation_token.clone(),
                                    fallback_coordinator.clone(),
                                );

                                let upstream_io = UpstreamIo::new(
                                    inbound_rx,
                                    outbound_tx,
                                    channel_manager_sender,
                                    channel_manager_receiver,
                                );
                                debug!(
                                    "Successfully initialized upstream channel with {}",
                                    resolved_addr
                                );

                                Ok(Self {
                                    upstream_io,
                                    required_extensions: required_extensions.clone(),
                                    address: resolved_addr,
                                    entry: upstream.clone(),
                                    protocol_reconnect,
                                })
                            }
                            Err(e) => {
                                warn!(
                                    addr = %resolved_addr,
                                    error = %e,
                                    "Failed Noise handshake with upstream (triggering fallback)"
                                );
                                Err(TproxyError::fallback(
                                    TproxyErrorKind::NetworkHelpersError(e),
                                ))
                            }
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    candidates = ?candidate_addrs,
                    error = %e,
                    "Failed to connect to upstream candidate addresses (triggering fallback)"
                );
                Err(TproxyError::fallback(e))
            }
        }
    }

    /// Starts the upstream connection and begins message processing.
    ///
    /// This method:
    /// - Completes the SV2 handshake with the upstream server
    /// - Spawns the main message processing task
    /// - Handles graceful shutdown coordination
    ///
    /// The method will first attempt to complete the SV2 setup connection
    /// handshake. If successful, it spawns a task to handle bidirectional
    /// message flow between the channel manager and upstream server.
    pub async fn start(
        mut self,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
    ) -> TproxyResult<(), error::Upstream> {
        let fallback_token: CancellationToken = fallback_coordinator.token();

        // wait for connection setup or cancellation signal
        tokio::select! {
            biased;

            _ = cancellation_token.cancelled() => {
                debug!("Shutdown signal received during upstream connection setup");
                self.upstream_io.close();
                return Ok(());
            }
            _ = fallback_token.cancelled() => {
                debug!("Fallback signal received during upstream connection setup");
                self.upstream_io.close();
                return Ok(());
            }
            result = self.setup_connection() => {
                if let Err(e) = result {
                    error!(error = ?e, "Failed to set up connection with upstream");
                    return Err(e);
                }
            }
        }

        self.run_upstream_task(cancellation_token, fallback_coordinator, task_manager)?;

        Ok(())
    }

    /// Performs the SV2 handshake setup with the upstream server.
    ///
    /// This method handles the initial SV2 protocol handshake by:
    /// - Creating and sending a SetupConnection message
    /// - Waiting for the handshake response
    /// - Validating and processing the response
    ///
    /// The handshake establishes the protocol version, capabilities, and
    /// other connection parameters needed for SV2 communication.
    pub(crate) async fn setup_connection(&mut self) -> TproxyResult<(), error::Upstream> {
        debug!("Upstream: initiating SV2 handshake...");
        // Build SetupConnection message
        let setup_conn_msg = Self::get_setup_connection_message(2, 2, &self.address, false)
            .map_err(TproxyError::shutdown)?;
        let sv2_frame = OutboundFrame::from_message(Message::Common(setup_conn_msg.into()))
            .map_err(|error| {
                error!(error = ?error, "Failed to serialize SetupConnection message");
                TproxyError::shutdown(error)
            })?;

        // Send SetupConnection message to upstream
        self.upstream_io
            .upstream_sender
            .send(sv2_frame)
            .await
            .map_err(|e| {
                debug!(error = ?e, "Failed to forward message (channel closed)");
                TproxyError::fallback(TproxyErrorKind::ChannelErrorSender)
            })?;

        let mut incoming: InboundFrame = match self.upstream_io.upstream_receiver.recv().await {
            Ok(frame) => {
                debug!("Received handshake response from upstream.");
                frame
            }
            Err(e) => {
                warn!(error = %e, "Upstream connection closed during handshake");
                return Err(TproxyError::fallback(e));
            }
        };

        let header = incoming.header();

        if header.ext_type() != 0
            || !matches!(
                header.msg_type(),
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS | MESSAGE_TYPE_SETUP_CONNECTION_ERROR
            )
        {
            return Err(TproxyError::fallback(TproxyErrorKind::UnexpectedMessage(
                header.ext_type(),
                header.msg_type(),
            )));
        }

        let payload = incoming.payload();

        self.handle_common_message_frame_from_server(None, header, payload)
            .await?;
        debug!("Upstream: handshake completed successfully.");

        // Send RequestExtensions message if there are any required extensions
        if !self.required_extensions.is_empty() {
            let require_extensions = RequestExtensionsOwned {
                request_id: 1,
                requested_extensions: Seq064KOwned::new(self.required_extensions.clone())
                    .map_err(TproxyError::shutdown)?,
            };

            debug!(
                required_extensions = ?self.required_extensions,
                "Sending RequestExtensions to upstream"
            );

            let sv2_frame =
                OutboundFrame::from_message(AnyMessageOwned::Extensions(require_extensions.into()))
                    .map_err(TproxyError::shutdown)?;

            self.upstream_io
                .upstream_sender
                .send(sv2_frame)
                .await
                .map_err(|e| {
                    debug!(error = ?e, "Failed to forward message (channel closed)");
                    TproxyError::fallback(TproxyErrorKind::ChannelErrorSender)
                })?;
        }
        Ok(())
    }

    /// Handles what the `upstream_receiver` channel delivered: one SV2 frame from upstream, or a
    /// fallback error once the channel is closed.
    async fn handle_message_from_upstream(
        mut self,
        received: Result<InboundFrame, RecvError>,
    ) -> TproxyResult<(), error::Upstream> {
        let mut sv2_frame = received.map_err(TproxyError::fallback)?;

        debug!("Upstream: received frame.");
        let header = sv2_frame.header();

        match protocol_message_type(header.ext_type(), header.msg_type()) {
            MessageType::Common => {
                debug!(
                    extension_type = header.ext_type(),
                    message_type = header.msg_type(),
                    "Handling common message from upstream"
                );
                self.handle_common_message_frame_from_server(None, header, sv2_frame.payload())
                    .await?;
            }
            MessageType::Mining | MessageType::Extensions => {
                self.upstream_io
                    .channel_manager_sender
                    .send(sv2_frame)
                    .await
                    .map_err(|e| {
                        debug!(error = ?e, "Failed to forward message (channel closed)");
                        TproxyError::shutdown(TproxyErrorKind::ChannelErrorSender)
                    })?;
            }
            _ => {
                warn!(
                    extension_type = header.ext_type(),
                    message_type = header.msg_type(),
                    "Received unsupported message type from upstream"
                );
                return Err(TproxyError::fallback(TproxyErrorKind::UnexpectedMessage(
                    header.ext_type(),
                    header.msg_type(),
                )));
            }
        }

        Ok(())
    }

    /// Handles what the `channel_manager_receiver` channel delivered: one SV2 frame from the
    /// channel manager, which is forwarded upstream, or a shutdown error once the channel is
    /// closed.
    async fn handle_message_from_channel_manager(
        &self,
        received: Result<OutboundFrame, RecvError>,
    ) -> TproxyResult<(), error::Upstream> {
        let sv2_frame = received.map_err(TproxyError::shutdown)?;

        debug!(
            "Upstream: sending sv2 frame from channel manager: {:?}",
            sv2_frame
        );
        self.upstream_io
            .upstream_sender
            .send(sv2_frame)
            .await
            .map_err(|e| {
                debug!(error = ?e, "Failed to forward message (channel closed)");
                TproxyError::fallback(TproxyErrorKind::ChannelErrorSender)
            })?;

        Ok(())
    }

    /// Spawns a unified task to handle upstream message I/O and shutdown logic.
    #[allow(clippy::result_large_err)]
    fn run_upstream_task(
        self,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
    ) -> TproxyResult<(), error::Upstream> {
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

                    // Handle app shutdown signal
                    _ = cancellation_token.cancelled() => {
                        debug!("Upstream received shutdown signal");
                        break;
                    }

                    // Handle fallback trigger
                    _ = fallback_token.cancelled() => {
                        debug!("Upstream fallback triggered");
                        break;
                    }

                    received = self.upstream_io.upstream_receiver.recv() => {
                        if let Err(e) = self.clone().handle_message_from_upstream(received).await {
                            if let LoopControl::Break = self.handle_error_action(
                                "Upstream::handle_message_from_upstream",
                                &e,
                                &cancellation_token,
                                &fallback_token,
                            ) {
                                break;
                            }
                        }
                    }
                    received = self.upstream_io.channel_manager_receiver.recv() => {
                        if let Err(e) = self.handle_message_from_channel_manager(received).await {
                            if let LoopControl::Break = self.handle_error_action(
                                "Upstream::handle_message_from_channel_manager",
                                &e,
                                &cancellation_token,
                                &fallback_token,
                            ) {
                                break;
                            }
                        }
                    }
                }
            }

            self.upstream_io.close();
            debug!("Upstream message loop exited");
        }));

        Ok(())
    }

    /// Constructs the `SetupConnection` message.
    #[allow(clippy::result_large_err)]
    fn get_setup_connection_message(
        min_version: u16,
        max_version: u16,
        address: &SocketAddr,
        is_work_selection_enabled: bool,
    ) -> Result<SetupConnectionOwned, TproxyErrorKind> {
        let endpoint_host = address.ip().to_string().try_into()?;
        let vendor = "SRI".try_into()?;
        let hardware_version = "Translator Proxy".try_into()?;
        let firmware = "".try_into()?;
        let device_id = "".try_into()?;
        let flags = if is_work_selection_enabled {
            0b110
        } else {
            0b100
        };

        Ok(SetupConnectionOwned {
            protocol: Protocol::MiningProtocol,
            min_version,
            max_version,
            flags,
            endpoint_host,
            endpoint_port: address.port(),
            vendor,
            hardware_version,
            firmware,
            device_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stratum_apps::stratum_core::{
        codec_sv2::EncodableFrame as _, mining_sv2::CloseChannelOwned, parsers_sv2::MiningOwned,
    };

    // The loop handles a message it took off a channel to the end, even while the handler waits
    // and the other channel has a message ready.
    #[tokio::test]
    async fn loop_finishes_a_waiting_handler_when_the_other_channel_is_ready() {
        // The channel manager's queue is full, so forwarding to it has to wait.
        let (channel_manager_sender, channel_manager_inbox) = async_channel::bounded(1);
        let (from_channel_manager, channel_manager_receiver) = unbounded();
        let (upstream_sender, upstream_outbox) = unbounded();
        let (from_upstream, upstream_receiver) = unbounded();
        let outbound = |channel_id| {
            OutboundFrame::from_message(AnyMessageOwned::Mining(MiningOwned::CloseChannel(
                CloseChannelOwned {
                    channel_id,
                    reason_code: "".to_string().try_into().expect("empty string fits"),
                },
            )))
            .expect("Failed to frame the injected message")
        };
        // A peer sends framed bytes, so standing in for one takes serializing the frame.
        let inbound = |channel_id| {
            let frame = outbound(channel_id);
            let mut bytes = vec![0u8; frame.encoded_length()];
            frame
                .encode_into(&mut bytes)
                .expect("Failed to serialize the injected frame");
            InboundFrame::from_bytes(bytes.into()).expect("Injected frame is a whole frame")
        };
        channel_manager_sender.send(inbound(0)).await.unwrap();

        let upstream = Upstream {
            upstream_io: UpstreamIo {
                upstream_receiver,
                upstream_sender,
                channel_manager_sender,
                channel_manager_receiver,
            },
            required_extensions: vec![],
            address: "127.0.0.1:1234".parse().expect("valid socket address"),
            entry: UpstreamEntry {
                host: "127.0.0.1".to_string(),
                port: 1234,
                authority_pubkey: "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
                    .parse()
                    .expect("valid public key"),
                user_identity: "".to_string(),
            },
            protocol_reconnect: SharedLock::new(ProtocolReconnect::default()),
        };
        upstream
            .run_upstream_task(
                CancellationToken::new(),
                FallbackCoordinator::new(),
                Arc::new(TaskManager::new()),
            )
            .unwrap();

        from_upstream.send(inbound(1)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !from_upstream.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never took the message off its queue");
        from_channel_manager.send(outbound(2)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Make room for the frame that is waiting to be forwarded.
        channel_manager_inbox.recv().await.unwrap();
        let wait = Duration::from_secs(5);
        let mut forwarded = tokio::time::timeout(wait, channel_manager_inbox.recv())
            .await
            .expect("the frame taken from upstream was never forwarded")
            .unwrap();
        assert_eq!(forwarded.payload(), inbound(1).payload());
        tokio::time::timeout(wait, upstream_outbox.recv())
            .await
            .expect("the channel manager's frame was never forwarded")
            .unwrap();
    }
}
