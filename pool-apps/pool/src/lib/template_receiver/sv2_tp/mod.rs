use std::sync::Arc;
use stratum_apps::stratum_core::parsers_sv2::{AnyMessageOwned, TemplateDistributionOwned};
mod common_message_handler;
use async_channel::{Receiver, RecvError, Sender, unbounded};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    channel_utils::ReceiverCleanup,
    key_utils::Secp256k1PublicKey,
    network_helpers::{TCP_CONNECT_TIMEOUT, connect_with_noise, resolve_host_port},
    stratum_core::{
        common_messages_sv2::{
            MESSAGE_TYPE_SETUP_CONNECTION_ERROR, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        },
        handlers_sv2::HandleCommonMessagesFromServerOwnedAsync,
        parsers_sv2::TemplateDistribution,
    },
    task_manager::TaskManager,
    utils::{
        protocol_message_type::{MessageType, protocol_message_type},
        types::{InboundFrame, Message, OutboundFrame},
    },
};
use tokio::{net::TcpStream, time::timeout};
use tracing::{debug, error, warn};

use crate::{
    error::{self, Action, LoopControl, PoolError, PoolErrorKind, PoolResult},
    io_task::spawn_io_tasks,
    utils::get_setup_connection_message_tp,
};

#[derive(Clone)]
pub struct Sv2TpIo {
    channel_manager_sender: Sender<TemplateDistributionOwned>,
    channel_manager_receiver: Receiver<TemplateDistributionOwned>,
    tp_sender: Sender<OutboundFrame>,
    tp_receiver: Receiver<InboundFrame>,
}

impl Sv2TpIo {
    fn close(&self) {
        self.channel_manager_sender.close();
        self.tp_sender.close();
        self.channel_manager_receiver.close_and_drain();
        self.tp_receiver.close_and_drain();
    }
}

#[derive(Clone)]
pub struct Sv2Tp {
    sv2_tp_io: Sv2TpIo,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl Sv2Tp {
    fn handle_error_action(
        context: &str,
        e: &PoolError<error::TemplateProvider>,
        cancellation_token: &CancellationToken,
    ) -> LoopControl {
        if cancellation_token.is_cancelled() {
            debug!(
                error_kind = ?e.kind,
                "{context} returned an error after shutdown was requested"
            );
            return LoopControl::Continue;
        }
        match e.action {
            Action::Log => {
                warn!(error_kind = ?e.kind, "{context} returned a log-only error");
                LoopControl::Continue
            }
            Action::Shutdown => {
                warn!(error_kind = ?e.kind, "{context} requested shutdown");
                cancellation_token.cancel();
                LoopControl::Break
            }
            other => {
                warn!(action = ?other, error_kind = ?e.kind, "{context} returned an unhandled action");
                LoopControl::Continue
            }
        }
    }

    /// Establish a new connection to a Sv2 Template Provider.
    ///
    /// - Opens a TCP connection
    /// - Performs Noise handshake
    /// - Spawns IO tasks for inbound/outbound frames
    ///
    /// Retries up to 3 times before returning [`PoolError::shutdown`].
    pub async fn new(
        tp_address: String,
        public_key: Secp256k1PublicKey,
        channel_manager_receiver: Receiver<TemplateDistributionOwned>,
        channel_manager_sender: Sender<TemplateDistributionOwned>,
        cancellation_token: CancellationToken,
        task_manager: Arc<TaskManager>,
    ) -> PoolResult<Sv2Tp, error::TemplateProvider> {
        const MAX_RETRIES: usize = 3;

        for attempt in 1..=MAX_RETRIES {
            debug!(
                attempt,
                max_retries = MAX_RETRIES,
                "Connecting to Template Provider"
            );

            match timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(tp_address.as_str()))
                .await
                .map_err(PoolError::shutdown)?
            {
                Ok(stream) => {
                    debug!(
                        attempt,
                        "TCP connection established with Template Provider, starting Noise handshake"
                    );

                    tokio::select! {
                        biased;
                        _ = cancellation_token.cancelled() => {
                            debug!("Shutdown signal received during Template Provider handshake, aborting connection");
                            return Err(PoolError::shutdown(PoolErrorKind::CouldNotInitiateSystem))
                        }
                        result = connect_with_noise(stream, public_key) => {
                            match result {
                                Ok(noise_stream) => {
                                    debug!(attempt, "Noise handshake with Template Provider completed successfully");

                                    let (noise_stream_reader, noise_stream_writer) =
                                        noise_stream.into_split();

                                    let (inbound_tx, inbound_rx) = unbounded::<InboundFrame>();
                                    let (outbound_tx, outbound_rx) = unbounded::<OutboundFrame>();

                                    debug!(attempt, "Spawning IO tasks for Template Provider connection");

                                    spawn_io_tasks(
                                        task_manager.clone(),
                                        noise_stream_reader,
                                        noise_stream_writer,
                                        outbound_rx,
                                        inbound_tx,
                                        cancellation_token.clone(),
                                    );

                                    let sv2_tp_io = Sv2TpIo {
                                        channel_manager_receiver,
                                        channel_manager_sender,
                                        tp_receiver: inbound_rx,
                                        tp_sender: outbound_tx,
                                    };

                                    debug!(attempt, "Connected to Template Provider successfully");
                                    return Ok(Sv2Tp {
                                        sv2_tp_io,
                                    });
                                }
                                Err(e) => {
                                    error!(attempt, error = %e, "Noise handshake failed");
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    debug!(attempt, max_retries = MAX_RETRIES, error = ?e, "Failed to connect to Template Provider");
                }
            }

            if attempt < MAX_RETRIES {
                debug!(
                    attempt,
                    "Retrying connection to Template Provider after backoff"
                );
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }

        error!("Exhausted all connection attempts to Template Provider");
        Err(PoolError::shutdown(PoolErrorKind::CouldNotInitiateSystem))
    }

    /// Start unified message loop for Sv2Tp.
    ///
    /// Responsibilities:
    /// - Run handshake (`setup_connection`)
    /// - Handle:
    ///   - Messages from Template Provider
    ///   - Messages from ChannelManager
    ///   - Shutdown signals (upstream/job-declarator fallback)
    pub async fn start(
        mut self,
        socket_address: String,
        cancellation_token: CancellationToken,
        task_manager: Arc<TaskManager>,
    ) -> PoolResult<(), error::TemplateProvider> {
        debug!("Initializing state for starting Template Provider receiver");
        if let Err(e) = self.setup_connection(socket_address).await {
            self.sv2_tp_io.close();
            return Err(e);
        }

        debug!("SetupConnection with Template Provider completed");
        task_manager.spawn(async move {
            loop {
                let mut self_clone_1 = self.clone();
                let self_clone_2 = self.clone();
                // Each message arm only receives. A handler runs in its arm's body, where a message
                // on another channel cannot stop it, and shutdown is looked at again once it
                // returns.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        debug!("Template Provider receiver received shutdown signal");
                        break;
                    }
                    received = self.sv2_tp_io.tp_receiver.recv() => {
                        if let Err(e) = self_clone_1.handle_message_from_template_provider(received).await {
                            error!("TemplateReceiver template provider handler failed: {e:?}");
                            if let LoopControl::Break = Self::handle_error_action(
                                "Sv2Tp::handle_message_from_template_provider",
                                &e,
                                &cancellation_token,
                            ) {
                                break;
                            }
                        }
                    }
                    received = self.sv2_tp_io.channel_manager_receiver.recv() => {
                        if let Err(e) = self_clone_2.handle_message_from_channel_manager(received).await {
                            error!("TemplateReceiver channel manager handler failed: {e:?}");
                            if let LoopControl::Break = Self::handle_error_action(
                                "Sv2Tp::handle_message_from_channel_manager",
                                &e,
                                &cancellation_token,
                            ) {
                                break;
                            }
                        }
                    },
                }
            }
            self.sv2_tp_io.close();
            debug!("Template Provider receiver message loop exited");
        });
        Ok(())
    }

    /// Handle what the `tp_receiver` channel delivered from the template provider.
    ///
    /// A closed channel is a shutdown error. Frames are routed:
    /// - `Common` messages → handled locally
    /// - `TemplateDistribution` messages → forwarded to ChannelManager
    /// - Unsupported messages → logged and ignored
    pub async fn handle_message_from_template_provider(
        &mut self,
        received: Result<InboundFrame, RecvError>,
    ) -> PoolResult<(), error::TemplateProvider> {
        let mut sv2_frame = received.map_err(PoolError::shutdown)?;
        debug!("Received SV2 frame from Template provider.");
        let header = sv2_frame.header();

        match protocol_message_type(header.ext_type(), header.msg_type()) {
            MessageType::Common => {
                debug!(
                    ext_type = ?header.ext_type(),
                    msg_type = ?header.msg_type(),
                    "Handling common message from Template Provider"
                );

                self.handle_common_message_frame_from_server(None, header, sv2_frame.payload())
                    .await?;
            }
            MessageType::TemplateDistribution => {
                let message =
                    TemplateDistribution::try_from((header.msg_type(), sv2_frame.payload()))
                        .map_err(PoolError::shutdown)?
                        .into_owned();

                self.sv2_tp_io
                    .channel_manager_sender
                    .send(message)
                    .await
                    .map_err(|e| {
                        debug!(error = ?e, "Failed to forward message (channel closed)");
                        PoolError::shutdown(PoolErrorKind::ChannelErrorSender)
                    })?;
            }
            _ => {
                debug!(
                    ext_type = ?header.ext_type(),
                    msg_type = ?header.msg_type(),
                    "Received unsupported message type from Template Provider"
                );
            }
        }
        Ok(())
    }

    /// Handle what the `channel_manager_receiver` channel delivered for the template provider.
    ///
    /// Forwards outbound frames upstream. A closed channel is a shutdown error.
    pub async fn handle_message_from_channel_manager(
        &self,
        received: Result<TemplateDistributionOwned, RecvError>,
    ) -> PoolResult<(), error::TemplateProvider> {
        let msg = received.map_err(PoolError::shutdown)?;
        let message = AnyMessageOwned::TemplateDistribution(msg);
        let frame = OutboundFrame::from_message(message).map_err(PoolError::shutdown)?;

        debug!("Forwarding message from channel manager to outbound_tx");
        self.sv2_tp_io.tp_sender.send(frame).await.map_err(|e| {
            debug!(error = ?e, "Failed to forward message (channel closed)");
            PoolError::shutdown(PoolErrorKind::ChannelErrorSender)
        })?;

        Ok(())
    }

    // Performs the initial handshake with Template Provider.
    pub async fn setup_connection(
        &mut self,
        addr: String,
    ) -> PoolResult<(), error::TemplateProvider> {
        let socket = resolve_host_port(&addr).await.map_err(|e| {
            error!(%addr, error = %e, "Failed to resolve Template Provider address");
            PoolError::shutdown(PoolErrorKind::InvalidSocketAddress(addr.clone()))
        })?;

        debug!(%socket, "Building SetupConnection message to the Template Provider");
        let setup_msg = get_setup_connection_message_tp(socket).map_err(PoolError::shutdown)?;
        let frame = OutboundFrame::from_message(Message::Common(setup_msg.into()))
            .map_err(PoolError::shutdown)?;

        debug!("Sending SetupConnection to Template Provider");
        self.sv2_tp_io.tp_sender.send(frame).await.map_err(|e| {
            debug!(error = ?e, "Failed to forward message (channel closed)");
            PoolError::shutdown(PoolErrorKind::ChannelErrorSender)
        })?;

        debug!("Waiting for Template Provider handshake response");
        let mut incoming: InboundFrame = self.sv2_tp_io.tp_receiver.recv().await.map_err(|e| {
            warn!(error = ?e, "Template Provider connection closed during handshake");
            PoolError::shutdown(e)
        })?;

        let header = incoming.header();
        debug!(
            ext_type = ?header.ext_type(),
            msg_type = ?header.msg_type(),
            "Received upstream handshake response"
        );

        if header.ext_type() != 0
            || !matches!(
                header.msg_type(),
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS | MESSAGE_TYPE_SETUP_CONNECTION_ERROR
            )
        {
            return Err(PoolError::shutdown(PoolErrorKind::UnexpectedMessage(
                header.ext_type(),
                header.msg_type(),
            )));
        }

        self.handle_common_message_frame_from_server(None, header, incoming.payload())
            .await?;
        debug!("Template Provider handshake completed successfully");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use stratum_apps::stratum_core::{
        common_messages_sv2::SetupConnectionSuccess,
        parsers_sv2::CommonMessagesOwned,
        template_distribution_sv2::{RequestTransactionData, RequestTransactionDataErrorOwned},
    };

    // A peer sends framed bytes, so a test standing in for one has to frame and serialize the
    // message it injects.
    fn serialize_frame(message: Message) -> InboundFrame {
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
        let (tp_sender, tp_outbox) = unbounded();
        let (tp_inbound_tx, tp_receiver) = unbounded();

        let message = |template_id| {
            TemplateDistributionOwned::RequestTransactionData(RequestTransactionData {
                template_id,
            })
        };
        let from_provider = |template_id| {
            TemplateDistributionOwned::RequestTransactionDataError(
                RequestTransactionDataErrorOwned {
                    template_id,
                    error_code: "".to_string().try_into().expect("empty string fits"),
                },
            )
        };
        channel_manager_sender.send(from_provider(0)).await.unwrap();

        let sv2_tp = Sv2Tp {
            sv2_tp_io: Sv2TpIo {
                channel_manager_sender,
                channel_manager_receiver,
                tp_sender,
                tp_receiver,
            },
        };
        // The handshake `start` runs before it enters the loop.
        tp_inbound_tx
            .send(serialize_frame(Message::Common(
                CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccess {
                    used_version: 2,
                    flags: 0,
                }),
            )))
            .await
            .unwrap();
        sv2_tp
            .start(
                "127.0.0.1:1234".to_string(),
                CancellationToken::new(),
                Arc::new(TaskManager::new()),
            )
            .await
            .expect("the handshake succeeds");
        tp_outbox.recv().await.expect("SetupConnection was sent");

        tp_inbound_tx
            .send(serialize_frame(Message::TemplateDistribution(
                from_provider(1),
            )))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !tp_inbound_tx.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never took the message off its queue");
        cm_tx.send(message(2)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Make room for the message that is waiting to be forwarded.
        channel_manager_inbox.recv().await.unwrap();
        let wait = Duration::from_secs(5);
        let forwarded = tokio::time::timeout(wait, channel_manager_inbox.recv())
            .await
            .expect("the message taken from the template provider was never forwarded")
            .unwrap();
        assert!(matches!(
            forwarded,
            TemplateDistributionOwned::RequestTransactionDataError(m) if m.template_id == 1
        ));
        tokio::time::timeout(wait, tp_outbox.recv())
            .await
            .expect("the channel manager's message was never forwarded")
            .unwrap();
    }
}
