use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32},
    },
};
use stratum_apps::stratum_core::parsers_sv2::{AnyMessageOwned, MiningOwned};

use async_channel::{Receiver, RecvError, Sender, unbounded};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    channel_utils::ReceiverCleanup,
    config_helpers::CoinbaseRewardScript,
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
    utils::{
        protocol_message_type::{MessageType, protocol_message_type},
        types::{ChannelId, DownstreamId, InboundFrame, OutboundFrame},
    },
};
use tracing::{debug, error, info, warn};

use crate::{
    error::{self, Action, LoopControl, PoolError, PoolErrorKind, PoolResult},
    io_task::spawn_io_tasks,
    utils::PayoutMode,
};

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
    pub group_channel: SharedLock<GroupChannel>,
    pub extended_channels: SharedMap<ChannelId, ExtendedChannel>,
    pub standard_channels: SharedMap<ChannelId, StandardChannel>,
    pub channel_id_factory: Arc<AtomicU32>,
    /// Extensions that have been successfully negotiated with this client
    pub negotiated_extensions: SharedLock<Vec<u16>>,
    /// Payout policy for this connection, derived from the first channel's user_identity.
    pub payout_mode: SharedLock<Option<PayoutMode>>,
    downstream_io: DownstreamIo,
    pub downstream_id: usize,
    /// Address the SV2 client connected from, used to name it in logs.
    pub peer_addr: SocketAddr,
    pub requires_standard_jobs: Arc<AtomicBool>,
    pub requires_custom_work: Arc<AtomicBool>,
    /// Extensions that the pool supports
    pub supported_extensions: Vec<u16>,
    /// Extensions that the pool requires
    pub required_extensions: Vec<u16>,
    /// Per-connection cancellation token (child of the global token).
    /// Cancelled when this downstream's message loop exits, causing
    /// the associated I/O tasks to shut down.
    downstream_connection_token: CancellationToken,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl Downstream {
    #[allow(clippy::result_large_err)]
    pub(crate) fn payout_is_compatible(
        &self,
        payout_mode: &PayoutMode,
        pool_reward_script: &CoinbaseRewardScript,
    ) -> Result<bool, PoolError<error::ChannelManager>> {
        self.payout_mode
            .with(|current| {
                current.as_ref().is_none_or(|current| {
                    current.has_same_coinbase_outputs_as(payout_mode, pool_reward_script)
                })
            })
            .map_err(PoolError::shutdown)
    }

    fn handle_error_action(
        &self,
        context: &str,
        e: &PoolError<error::Downstream>,
        cancellation_token: &CancellationToken,
    ) -> LoopControl {
        if cancellation_token.is_cancelled() {
            debug!(
                downstream_id = self.downstream_id,
                error_kind = ?e.kind,
                "{context} returned an error after shutdown was requested"
            );
            return LoopControl::Continue;
        }
        match e.action {
            Action::Log => {
                warn!(
                    downstream_id = self.downstream_id,
                    error_kind = ?e.kind,
                    "{context} returned a log-only error; ignoring"
                );
                LoopControl::Continue
            }
            Action::Disconnect(_) => {
                debug!(
                    downstream_id = self.downstream_id,
                    error_kind = ?e.kind,
                    "{context} requested disconnect"
                );
                self.downstream_connection_token.cancel();
                LoopControl::Break
            }
            Action::Shutdown => {
                error!(
                    downstream_id = self.downstream_id,
                    error_kind = ?e.kind,
                    "{context} requested shutdown"
                );
                cancellation_token.cancel();
                LoopControl::Break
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
        task_manager: Arc<TaskManager>,
        supported_extensions: Vec<u16>,
        required_extensions: Vec<u16>,
    ) -> Self {
        let (noise_stream_reader, noise_stream_writer) = noise_stream.into_split();
        let (inbound_tx, inbound_rx) = unbounded::<InboundFrame>();
        let (outbound_tx, outbound_rx) = unbounded::<OutboundFrame>();

        // Create a per-connection child token so we can cancel this
        // connection's I/O tasks independently of the global shutdown.
        let downstream_connection_token = cancellation_token.child_token();
        spawn_io_tasks(
            task_manager,
            noise_stream_reader,
            noise_stream_writer,
            outbound_rx,
            inbound_tx,
            downstream_connection_token.clone(),
        );

        let downstream_io = DownstreamIo {
            channel_manager_receiver,
            channel_manager_sender,
            downstream_sender: outbound_tx,
            downstream_receiver: inbound_rx,
        };

        Downstream {
            downstream_io,
            group_channel: SharedLock::new(group_channel),
            extended_channels: SharedMap::new(),
            standard_channels: SharedMap::new(),
            channel_id_factory: Arc::new(channel_id_factory),
            negotiated_extensions: SharedLock::new(Vec::new()),
            payout_mode: SharedLock::new(None),
            downstream_id,
            peer_addr,
            requires_standard_jobs: Arc::new(AtomicBool::new(false)),
            requires_custom_work: Arc::new(AtomicBool::new(false)),
            supported_extensions,
            required_extensions,
            downstream_connection_token,
        }
    }

    // A downstream with no connection behind it, for tests that need one registered with the
    // channel manager.
    #[cfg(test)]
    pub(crate) fn for_test(downstream_id: DownstreamId) -> Self {
        let (channel_manager_sender, _) = unbounded();
        let (_, channel_manager_receiver) = unbounded();
        let (downstream_sender, _) = unbounded();
        let (_, downstream_receiver) = unbounded();
        Downstream {
            group_channel: SharedLock::new(
                GroupChannel::new_for_pool(
                    1,
                    crate::channel_manager::FULL_EXTRANONCE_SIZE as usize,
                    true,
                    "test-pool".to_string(),
                )
                .expect("valid group channel"),
            ),
            extended_channels: SharedMap::new(),
            standard_channels: SharedMap::new(),
            channel_id_factory: Arc::new(AtomicU32::new(1)),
            negotiated_extensions: SharedLock::new(vec![]),
            payout_mode: SharedLock::new(None),
            downstream_io: DownstreamIo {
                channel_manager_sender,
                channel_manager_receiver,
                downstream_sender,
                downstream_receiver,
            },
            downstream_id,
            peer_addr: "127.0.0.1:0".parse().unwrap(),
            requires_standard_jobs: Arc::new(AtomicBool::new(false)),
            requires_custom_work: Arc::new(AtomicBool::new(false)),
            supported_extensions: vec![],
            required_extensions: vec![],
            downstream_connection_token: CancellationToken::new(),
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
        task_manager: Arc<TaskManager>,
        on_disconnect: impl FnOnce(DownstreamId) + Send + 'static,
    ) {
        // Setup initial connection
        if let Err(e) = self.setup_connection_with_downstream().await {
            debug!(
                downstream_id = self.downstream_id,
                error = ?e,
                "Failed to set up downstream connection (disconnecting downstream; server unaffected)"
            );

            // sleep to make sure SetupConnectionError is sent
            // before we break the TCP connection
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

            _ = self.handle_error_action(
                "Downstream::setup_connection_with_downstream",
                &e,
                &cancellation_token,
            );
            on_disconnect(self.downstream_id);
            self.downstream_io.close();
            return;
        }
        info!(
            downstream_id = self.downstream_id,
            "SV2 handshake completed with SV2 client {}", self.peer_addr
        );

        task_manager.spawn(async move {
            loop {
                let mut self_clone_1 = self.clone();
                let downstream_id = self_clone_1.downstream_id;
                let self_clone_2 = self.clone();
                // Each message arm only receives. A handler runs in its arm's body, where a message
                // on another channel cannot stop it, and shutdown is looked at again once it
                // returns.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        debug!(downstream_id, "Received shutdown signal");
                        break;
                    }
                    received = self.downstream_io.downstream_receiver.recv() => {
                        let control = self_clone_1
                            .handle_message_from_downstream(received)
                            .await
                            .unwrap_or_else(|e| {
                                self.handle_error_action(
                                    "Downstream::handle_message_from_downstream",
                                    &e,
                                    &cancellation_token,
                                )
                            });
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
                                )
                            });
                        if let LoopControl::Break = control {
                            break;
                        }
                    }
                }
            }
            self.downstream_connection_token.cancel();
            self.downstream_io.close();
            on_disconnect(self.downstream_id);
            if !cancellation_token.is_cancelled() {
                info!(
                    downstream_id = self.downstream_id,
                    "SV2 client {} disconnected", self.peer_addr
                );
            }
            debug!(
                downstream_id = self.downstream_id,
                "SV2 client connection stopped"
            );
        });
    }

    // Performs the initial handshake with a downstream peer.
    async fn setup_connection_with_downstream(&mut self) -> PoolResult<(), error::Downstream> {
        let mut frame = self
            .downstream_io
            .downstream_receiver
            .recv()
            .await
            .map_err(|error| PoolError::disconnect(error, self.downstream_id))?;
        let header = frame.header();
        // The first ever message received on a new downstream connection
        // should always be a setup connection message.
        if header.ext_type() == 0 && header.msg_type() == MESSAGE_TYPE_SETUP_CONNECTION {
            self.handle_common_message_frame_from_client(
                Some(self.downstream_id),
                header,
                frame.payload(),
            )
            .await?;
            return Ok(());
        }
        Err(PoolError::disconnect(
            PoolErrorKind::UnexpectedMessage(
                header.ext_type_without_channel_msg(),
                header.msg_type(),
            ),
            self.downstream_id,
        ))
    }

    // Handles what the `channel_manager_receiver` channel delivered for this downstream. A closed
    // channel disconnects the downstream.
    async fn handle_message_from_channel_manager(
        self,
        received: Result<(MiningOwned, Option<Vec<Tlv>>), RecvError>,
    ) -> PoolResult<LoopControl, error::Downstream> {
        let Ok((msg, _tlv_fields)) = received else {
            debug!(
                downstream_id = self.downstream_id,
                "Channel manager closed event channel for SV2 client"
            );
            return Ok(LoopControl::Break);
        };

        let message = AnyMessageOwned::Mining(msg);
        let std_frame = OutboundFrame::from_message(message).map_err(PoolError::shutdown)?;

        if self
            .downstream_io
            .downstream_sender
            .send(std_frame)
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

    // Handles what the `downstream_receiver` channel delivered from the SV2 client. A closed
    // channel breaks the loop cleanly.
    async fn handle_message_from_downstream(
        &mut self,
        received: Result<InboundFrame, RecvError>,
    ) -> PoolResult<LoopControl, error::Downstream> {
        let Ok(mut sv2_frame) = received else {
            debug!(
                downstream_id = self.downstream_id,
                "SV2 client connection closed"
            );
            return Ok(LoopControl::Break);
        };
        let header = sv2_frame.header();

        match protocol_message_type(header.ext_type(), header.msg_type()) {
            MessageType::Mining => {
                let negotiated_extensions = self
                    .negotiated_extensions
                    .get()
                    .map_err(PoolError::shutdown)?;
                let (any_message, tlv_fields) = parse_message_frame_with_tlvs(
                    header,
                    sv2_frame.payload(),
                    &negotiated_extensions,
                )
                .map_err(|error| PoolError::disconnect(error, self.downstream_id))?;
                let mining_message = match any_message.into_owned() {
                    AnyMessageOwned::Mining(msg) => msg,
                    _ => {
                        debug!(
                            downstream_id = self.downstream_id,
                            "Expected Mining message from SV2 client but got different type; disconnecting"
                        );
                        return Err(PoolError::disconnect(
                            PoolErrorKind::UnexpectedMessage(
                                header.ext_type_without_channel_msg(),
                                header.msg_type(),
                            ),
                            self.downstream_id,
                        ));
                    }
                };
                self.downstream_io
                    .channel_manager_sender
                    .send((self.downstream_id, mining_message, tlv_fields))
                    .await
                    .map_err(|e| {
                        debug!(
                            downstream_id = self.downstream_id,
                            error = ?e,
                            "Failed to send mining message to channel manager"
                        );
                        PoolError::shutdown(e)
                    })?;
            }
            MessageType::Extensions => {
                self.handle_extensions_message_frame_from_client(None, header, sv2_frame.payload())
                    .await?;
            }
            MessageType::Common
            | MessageType::JobDeclaration
            | MessageType::TemplateDistribution => {
                debug!(
                    downstream_id = self.downstream_id,
                    ext_type = header.ext_type(),
                    msg_type = header.msg_type(),
                    "Received unexpected message from SV2 client; ignoring"
                );
            }
            MessageType::Unknown => {
                debug!(
                    downstream_id = self.downstream_id,
                    ext_type = header.ext_type(),
                    msg_type = header.msg_type(),
                    "Received unknown message from SV2 client; ignoring"
                );
            }
        }

        Ok(LoopControl::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use stratum_apps::stratum_core::{
        common_messages_sv2::{Protocol, SetupConnectionOwned},
        mining_sv2::CloseChannelOwned,
    };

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

        let empty = || "".to_string().try_into().expect("empty string fits");
        let message = |channel_id| {
            MiningOwned::CloseChannel(CloseChannelOwned {
                channel_id,
                reason_code: empty(),
            })
        };
        channel_manager_sender
            .send((1, message(0), None))
            .await
            .unwrap();

        let mut downstream = Downstream::for_test(1);
        downstream.downstream_io = DownstreamIo {
            channel_manager_sender,
            channel_manager_receiver,
            downstream_sender,
            downstream_receiver,
        };
        // The handshake `start` runs before it enters the loop.
        downstream_inbound_tx
            .send(serialize_frame(AnyMessageOwned::Common(
                SetupConnectionOwned {
                    protocol: Protocol::MiningProtocol,
                    min_version: 2,
                    max_version: 2,
                    flags: 0,
                    endpoint_host: empty(),
                    endpoint_port: 0,
                    vendor: empty(),
                    hardware_version: empty(),
                    firmware: empty(),
                    device_id: empty(),
                }
                .into(),
            )))
            .await
            .unwrap();
        downstream
            .start(
                CancellationToken::new(),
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
