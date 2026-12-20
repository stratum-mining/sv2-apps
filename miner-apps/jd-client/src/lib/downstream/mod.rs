use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32},
    },
    time::Duration,
};
use stratum_apps::stratum_core::parsers_sv2::{AnyMessageOwned, MiningOwned};

use async_channel::{Receiver, RecvError, Sender, unbounded};
#[cfg(feature = "monitoring")]
use stratum_apps::monitoring::client::Sv2ClientKind;
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    channel_utils::ReceiverCleanup,
    fallback_coordinator::FallbackCoordinator,
    network_helpers::noise_stream::NoiseTcpStream,
    stratum_core::{
        channels_sv2::server::{
            extended::ExtendedChannel, group::GroupChannel, standard::StandardChannel,
        },
        common_messages_sv2::MESSAGE_TYPE_SETUP_CONNECTION,
        handlers_sv2::{
            HandleCommonMessagesFromClientOwnedAsync, HandleExtensionsFromClientOwnedAsync,
        },
        parsers_sv2::{Tlv, parse_message_frame_with_tlvs},
    },
    sync::{SharedLock, SharedMap},
    task_manager::TaskManager,
    utils::types::{DownstreamId, InboundFrame, OutboundFrame},
};
use tracing::{debug, error, info, warn};

use crate::{
    error::{self, Action, JDCError, JDCErrorKind, JDCResult, LoopControl},
    io_task::spawn_io_tasks,
};

use stratum_apps::utils::types::ChannelId;

mod common_message_handler;
mod extensions_message_handler;

/// Communication layer for a downstream connection.
///
/// Provides the messaging primitives for interacting with the
/// channel manager and the downstream peer:
/// - `channel_manager_sender`: sends frames to the channel manager.
/// - `channel_manager_receiver`: receives messages from the channel manager.
/// - `downstream_sender`: sends frames to the downstream.
/// - `downstream_receiver`: receives frames from the downstream.
#[derive(Clone)]
pub struct DownstreamIo {
    channel_manager_sender: Sender<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
    channel_manager_receiver: Receiver<(MiningOwned, Option<Vec<Tlv>>)>,
    downstream_sender: Sender<OutboundFrame>,
    downstream_receiver: Receiver<InboundFrame>,
}

impl DownstreamIo {
    fn close(&self) {
        self.downstream_sender.close();
        self.channel_manager_receiver.close_and_drain();
        self.downstream_receiver.close_and_drain();
    }
}

/// Represents a downstream client connected to this node.
#[derive(Clone)]
pub struct Downstream {
    #[cfg(feature = "monitoring")]
    pub client_kind: SharedLock<Sv2ClientKind>,
    /// Whether the downstream requires standard jobs.
    pub require_std_job: Arc<AtomicBool>,
    pub group_channel: SharedLock<GroupChannel>,
    pub extended_channels: SharedMap<ChannelId, ExtendedChannel>,
    pub standard_channels: SharedMap<ChannelId, StandardChannel>,
    pub channel_id_factory: Arc<AtomicU32>,
    /// Extensions that have been successfully negotiated with this client.
    pub negotiated_extensions: SharedLock<Vec<u16>>,
    /// Extensions that the JDC supports.
    pub supported_extensions: Vec<u16>,
    /// Extensions that the JDC requires.
    pub required_extensions: Vec<u16>,
    downstream_io: DownstreamIo,
    pub downstream_id: DownstreamId,
    /// Address the SV2 client connected from, used to name it in logs.
    pub peer_addr: SocketAddr,
    /// Per-connection cancellation token (child of the global token).
    /// Cancelled when this downstream's message loop exits, causing
    /// the associated I/O tasks to shut down.
    pub downstream_cancellation_token: CancellationToken,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl Downstream {
    fn handle_error_action(
        &self,
        context: &str,
        e: &JDCError<error::Downstream>,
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
                debug!(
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
                error!(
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

    /// Creates a new [`Downstream`] instance and spawns the necessary I/O tasks.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        downstream_id: DownstreamId,
        peer_addr: SocketAddr,
        channel_id_factory: AtomicU32,
        group_channel: GroupChannel,
        channel_manager_sender: Sender<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
        channel_manager_receiver: Receiver<(MiningOwned, Option<Vec<Tlv>>)>,
        noise_stream: NoiseTcpStream,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
        supported_extensions: Vec<u16>,
        required_extensions: Vec<u16>,
    ) -> Self {
        let (noise_stream_reader, noise_stream_writer) = noise_stream.into_split();
        let (inbound_tx, inbound_rx) = unbounded::<InboundFrame>();
        let (outbound_tx, outbound_rx) = unbounded::<OutboundFrame>();

        // Create a per-connection child token so we can cancel this
        // connection's I/O tasks independently of the global shutdown.
        let downstream_cancellation_token = cancellation_token.child_token();
        spawn_io_tasks(
            task_manager,
            noise_stream_reader,
            noise_stream_writer,
            outbound_rx,
            inbound_tx,
            downstream_cancellation_token.clone(),
            Some(fallback_coordinator),
        );

        let downstream_io = DownstreamIo {
            channel_manager_receiver,
            channel_manager_sender,
            downstream_sender: outbound_tx,
            downstream_receiver: inbound_rx,
        };

        Downstream {
            downstream_io,
            #[cfg(feature = "monitoring")]
            client_kind: SharedLock::new(Sv2ClientKind::Unknown),
            require_std_job: Arc::new(AtomicBool::new(false)),
            group_channel: SharedLock::new(group_channel),
            extended_channels: SharedMap::new(),
            standard_channels: SharedMap::new(),
            channel_id_factory: Arc::new(channel_id_factory),
            negotiated_extensions: SharedLock::new(Vec::new()),
            supported_extensions,
            required_extensions,
            downstream_id,
            peer_addr,
            downstream_cancellation_token,
        }
    }

    // A downstream with no connection behind it, for tests that need one registered with the
    // channel manager.
    #[cfg(test)]
    pub(crate) fn for_test(downstream_id: DownstreamId, group_channel: GroupChannel) -> Self {
        let (channel_manager_sender, _) = unbounded();
        let (_, channel_manager_receiver) = unbounded();
        let (downstream_sender, _) = unbounded();
        let (_, downstream_receiver) = unbounded();
        Downstream {
            downstream_io: DownstreamIo {
                channel_manager_sender,
                channel_manager_receiver,
                downstream_sender,
                downstream_receiver,
            },
            #[cfg(feature = "monitoring")]
            client_kind: SharedLock::new(Sv2ClientKind::Unknown),
            require_std_job: Arc::new(AtomicBool::new(false)),
            group_channel: SharedLock::new(group_channel),
            extended_channels: SharedMap::new(),
            standard_channels: SharedMap::new(),
            channel_id_factory: Arc::new(AtomicU32::new(1)),
            negotiated_extensions: SharedLock::new(Vec::new()),
            supported_extensions: Vec::new(),
            required_extensions: Vec::new(),
            downstream_id,
            peer_addr: "127.0.0.1:0".parse().unwrap(),
            downstream_cancellation_token: CancellationToken::new(),
        }
    }

    /// Starts the downstream loop.
    ///
    /// Responsibilities:
    /// - Performs the initial `SetupConnection` handshake with the downstream.
    /// - Forwards mining-related messages to the channel manager.
    /// - Forwards channel manager messages back to the downstream peer.
    pub async fn start(
        mut self,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
        on_disconnect: impl FnOnce(DownstreamId) + Send + 'static,
    ) {
        let fallback_token = fallback_coordinator.token();
        // Setup initial connection
        if let Err(e) = self.setup_connection_with_downstream().await {
            debug!(
                downstream_id = self.downstream_id,
                error = ?e,
                "Failed to set up downstream connection (disconnecting downstream; server unaffected)"
            );

            // sleep to make sure SetupConnectionError is sent
            // before we break the TCP connection
            tokio::time::sleep(Duration::from_secs(1)).await;

            _ = self.handle_error_action(
                "Downstream::setup_connection_with_downstream",
                &e,
                &cancellation_token,
                &fallback_token,
            );
            on_disconnect(self.downstream_id);
            self.downstream_io.close();
            return;
        }
        info!(
            downstream_id = self.downstream_id,
            "SV2 handshake completed with SV2 client {}", self.peer_addr
        );

        task_manager.spawn(fallback_coordinator.track(async move {
            loop {
                let self_clone_1 = self.clone();
                let downstream_id = self_clone_1.downstream_id;
                let self_clone_2 = self.clone();
                // Each message arm only receives. A handler runs in its arm's body, where a message
                // on another channel cannot stop it, and shutdown and fallback are looked at again
                // once it returns. A handler that waits holds both back for as long as it waits,
                // and nothing bounds fallback's wait for this loop, so whatever a handler awaits
                // has to be bounded.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        debug!("Downstream {downstream_id}: received shutdown signal");
                        break;
                    }
                    _ = fallback_token.cancelled() => {
                        debug!("Downstream {downstream_id}: received fallback signal");
                        break;
                    }
                    received = self.downstream_io.downstream_receiver.recv() => {
                        let control = match self_clone_1.handle_message_from_downstream(received).await {
                            Ok(control) => control,
                            Err(e) => {
                                // A cancelled connection's writer drops the frames still queued, so a
                                // downstream refused for leaving out a required extension keeps its
                                // connection for a second, until its RequestExtensionsError has gone
                                // out, as a refused SetupConnection does.
                                if matches!(
                                    e.kind,
                                    JDCErrorKind::ClientDoesNotSupportRequiredExtensions(_)
                                ) {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                                self.handle_error_action(
                                    "Downstream::handle_message_from_downstream",
                                    &e,
                                    &cancellation_token,
                                    &fallback_token,
                                )
                            }
                        };
                        if let LoopControl::Break = control {
                            break;
                        }
                    }
                    received = self.downstream_io.channel_manager_receiver.recv() => {
                        let control = self_clone_2
                            .handle_message_from_channel_manager(received)
                            .await
                            .unwrap_or_else(|e| {
                                self.handle_error_action(
                                    "Downstream::handle_message_from_channel_manager",
                                    &e,
                                    &cancellation_token,
                                    &fallback_token,
                                )
                            });
                        if let LoopControl::Break = control {
                            break;
                        }
                    }

                }
            }
            if !cancellation_token.is_cancelled() && !fallback_token.is_cancelled() {
                // Only remove downstream when system is not going through shutdown
                // or fallback. As in those cases we initialize new set of subsystems
                // and free old allocated memory.
                on_disconnect(self.downstream_id);
                info!(
                    downstream_id = self.downstream_id,
                    "SV2 client {} disconnected",
                    self.peer_addr
                );
            }
            self.downstream_cancellation_token.cancel();
            self.downstream_io.close();
            debug!(
                downstream_id = self.downstream_id,
                "Downstream message loop exited"
            );
        }));
    }

    // Performs the initial handshake with a downstream peer.
    async fn setup_connection_with_downstream(&mut self) -> JDCResult<(), error::Downstream> {
        let mut frame = self
            .downstream_io
            .downstream_receiver
            .recv()
            .await
            .map_err(|error| JDCError::disconnect(error, self.downstream_id))?;
        let header = frame.header();
        if header.ext_type() == 0 && header.msg_type() == MESSAGE_TYPE_SETUP_CONNECTION {
            self.handle_common_message_frame_from_client(None, header, frame.payload())
                .await?;
            return Ok(());
        }
        Err(JDCError::disconnect(
            JDCErrorKind::UnexpectedMessage(header.ext_type(), header.msg_type()),
            self.downstream_id,
        ))
    }

    // Handles what the `channel_manager_receiver` channel delivered for this downstream. A closed
    // channel disconnects the downstream.
    async fn handle_message_from_channel_manager(
        self,
        received: Result<(MiningOwned, Option<Vec<Tlv>>), RecvError>,
    ) -> JDCResult<LoopControl, error::Downstream> {
        let Ok((message, _tlv_fields)) = received else {
            debug!(
                downstream_id = self.downstream_id,
                "Channel manager closed event channel for SV2 client"
            );
            return Ok(LoopControl::Break);
        };

        let message = AnyMessageOwned::Mining(message);
        let sv2_frame = OutboundFrame::from_message(message).map_err(JDCError::shutdown)?;

        if self
            .downstream_io
            .downstream_sender
            .send(sv2_frame)
            .await
            .is_err()
        {
            debug!(
                downstream_id = self.downstream_id,
                "SV2 client connection closed while forwarding message"
            );
            return Ok(LoopControl::Break);
        }

        Ok(LoopControl::Continue)
    }

    // Handles what the `downstream_receiver` channel delivered from the downstream peer. A closed
    // channel breaks the loop cleanly.
    async fn handle_message_from_downstream(
        mut self,
        received: Result<InboundFrame, RecvError>,
    ) -> JDCResult<LoopControl, error::Downstream> {
        let Ok(mut sv2_frame) = received else {
            debug!(
                downstream_id = self.downstream_id,
                "SV2 client connection closed"
            );
            return Ok(LoopControl::Break);
        };
        let header = sv2_frame.header();
        let payload = sv2_frame.payload();
        let negotiated_extensions = self
            .negotiated_extensions
            .get()
            .map_err(JDCError::shutdown)?;
        let (any_message, tlv_fields) =
            parse_message_frame_with_tlvs(header, payload, &negotiated_extensions)
                .map_err(|error| JDCError::disconnect(error, self.downstream_id))?;
        match any_message.into_owned() {
            AnyMessageOwned::Mining(message) => {
                self.downstream_io
                    .channel_manager_sender
                    .send((self.downstream_id, message, tlv_fields))
                    .await
                    .map_err(|e| {
                        debug!(
                            downstream_id = self.downstream_id,
                            error = ?e,
                            "Failed to forward message (channel closed)"
                        );
                        JDCError::shutdown(JDCErrorKind::ChannelErrorSender)
                    })?;
            }
            AnyMessageOwned::Extensions(message) => {
                self.handle_extensions_message_from_client(None, message, tlv_fields.as_deref())
                    .await?;
            }
            _ => {
                debug!(
                    downstream_id = self.downstream_id,
                    msg_type = header.msg_type(),
                    ext_type = header.ext_type(),
                    "Received unsupported message type from downstream"
                );
                return Ok(LoopControl::Continue);
            }
        }
        Ok(LoopControl::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::{create_close_channel_msg, get_setup_connection_message};
    use stratum_apps::stratum_core::parsers_sv2::CommonMessagesOwned;

    // A peer sends framed bytes, so a test standing in for one has to frame and serialize the
    // message it injects.
    fn serialize_frame(message: AnyMessageOwned) -> InboundFrame {
        use stratum_apps::stratum_core::codec_sv2::EncodableFrame as _;
        let frame =
            OutboundFrame::from_message(message).expect("Failed to frame the injected message");
        let mut bytes = vec![0u8; frame.encoded_length()];
        frame
            .encode_into(&mut bytes)
            .expect("Failed to serialize the injected frame");
        InboundFrame::from_bytes(bytes.into()).expect("Injected frame is a whole frame")
    }

    // The loop handles a message it took off a channel to the end, even while the handler waits
    // and the other channel has a message ready.
    #[tokio::test]
    async fn loop_finishes_a_waiting_handler_when_the_other_channel_is_ready() {
        // The channel manager's queue is full, so forwarding to it has to wait.
        let (channel_manager_sender, channel_manager_inbox) = async_channel::bounded(1);
        let (cm_tx, channel_manager_receiver) = unbounded();
        let (downstream_sender, downstream_outbox) = unbounded();
        let (downstream_inbound_tx, downstream_receiver) = unbounded();

        let message =
            |channel_id| MiningOwned::CloseChannel(create_close_channel_msg(channel_id, ""));
        channel_manager_sender
            .send((1, message(0), None))
            .await
            .unwrap();

        let group_channel =
            GroupChannel::new_for_job_declaration_client(1, 32, true, None, "test-jdc".to_string())
                .unwrap();
        let mut downstream = Downstream::for_test(1, group_channel);
        downstream.downstream_io = DownstreamIo {
            channel_manager_sender,
            channel_manager_receiver,
            downstream_sender,
            downstream_receiver,
        };
        // The handshake `start` runs before it enters the loop.
        let mut setup_connection =
            get_setup_connection_message(2, 2, &"127.0.0.1:1234".parse().unwrap()).unwrap();
        setup_connection.flags = 0;
        downstream_inbound_tx
            .send(serialize_frame(AnyMessageOwned::Common(
                CommonMessagesOwned::SetupConnection(setup_connection),
            )))
            .await
            .unwrap();
        downstream
            .start(
                CancellationToken::new(),
                FallbackCoordinator::new(),
                Arc::new(TaskManager::new()),
                |_| {},
            )
            .await;
        downstream_outbox
            .recv()
            .await
            .expect("SetupConnectionSuccess was sent");

        downstream_inbound_tx
            .send(serialize_frame(AnyMessageOwned::Mining(message(1))))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !downstream_inbound_tx.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never took the message off its queue");
        cm_tx.send((message(2), None)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Make room for the message that is waiting to be forwarded.
        channel_manager_inbox.recv().await.unwrap();
        let wait = Duration::from_secs(5);
        let (_, forwarded, _) = tokio::time::timeout(wait, channel_manager_inbox.recv())
            .await
            .expect("the message taken from the downstream was never forwarded")
            .unwrap();
        assert!(matches!(forwarded, MiningOwned::CloseChannel(m) if m.channel_id == 1));
        tokio::time::timeout(wait, downstream_outbox.recv())
            .await
            .expect("the channel manager's message was never forwarded")
            .unwrap();
    }
}
