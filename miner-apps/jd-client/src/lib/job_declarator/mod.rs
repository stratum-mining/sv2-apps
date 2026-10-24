use std::{net::SocketAddr, sync::Arc};
use stratum_apps::stratum_core::parsers_sv2::{AnyMessageOwned, JobDeclarationOwned};

use async_channel::{Receiver, RecvError, Sender, unbounded};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    channel_utils::ReceiverCleanup,
    fallback_coordinator::FallbackCoordinator,
    network_helpers::{TCP_CONNECT_TIMEOUT, connect_with_noise, resolve_host},
    stratum_core::{
        common_messages_sv2::{
            MESSAGE_TYPE_SETUP_CONNECTION_ERROR, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        },
        handlers_sv2::HandleCommonMessagesFromServerOwnedAsync,
        parsers_sv2::JobDeclaration,
    },
    task_manager::TaskManager,
    utils::{
        protocol_message_type::{MessageType, protocol_message_type},
        types::{InboundFrame, Message, OutboundFrame},
    },
};
use tokio::net::TcpStream;
use tracing::{debug, error, warn};

use crate::{
    error::{self, Action, JDCError, JDCErrorKind, JDCResult, LoopControl},
    io_task::spawn_io_tasks,
    jd_mode::JDMode,
    utils::{UpstreamEntry, get_setup_connection_message_jds},
};

mod message_handler;

/// Holds all channels required for Job Declarator communication.
#[derive(Clone)]
pub struct JobDeclaratorIo {
    channel_manager_sender: Sender<JobDeclarationOwned>,
    channel_manager_receiver: Receiver<JobDeclarationOwned>,
    jds_sender: Sender<OutboundFrame>,
    jds_receiver: Receiver<InboundFrame>,
}

impl JobDeclaratorIo {
    fn close(&self) {
        self.channel_manager_sender.close();
        self.jds_sender.close();
        self.channel_manager_receiver.close_and_drain();
        self.jds_receiver.close_and_drain();
    }
}

/// Manages the lifecycle and communication with a Job Declarator (JDS)
#[allow(warnings)]
#[derive(Clone)]
pub struct JobDeclarator {
    /// Messaging channels to/from the channel manager and JD.
    job_declarator_io: JobDeclaratorIo,
    /// Socket address of the Job Declarator server.
    socket_address: SocketAddr,
    /// Config JDC mode
    mode: JDMode,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl JobDeclarator {
    fn handle_error_action(
        context: &str,
        e: &JDCError<error::JobDeclarator>,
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

    /// Creates a new JobDeclarator instance by connecting and performing a Noise handshake.
    ///
    /// - Resolves hostname to IP address via DNS (if not already an IP)
    /// - Establishes TCP connection.
    /// - Performs SV2 Noise handshake.
    /// - Spawns background IO tasks for reading/writing frames.
    pub async fn new(
        upstream_entry: &UpstreamEntry,
        channel_manager_sender: Sender<JobDeclarationOwned>,
        channel_manager_receiver: Receiver<JobDeclarationOwned>,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        mode: JDMode,
        task_manager: Arc<TaskManager>,
    ) -> JDCResult<Self, error::JobDeclarator> {
        let candidate_addrs = resolve_host(&upstream_entry.jds_host, upstream_entry.jds_port)
            .await
            .map_err(|e| {
                warn!(
                    host = %upstream_entry.jds_host,
                    port = upstream_entry.jds_port,
                    error = %e,
                    "Failed to resolve JDS address"
                );
                JDCError::fallback(JDCErrorKind::NetworkHelpersError(e.into()))
            })?;

        debug!(?candidate_addrs, "Connecting to JDS");
        // Each resolved address gets an attempt, so a JD Server that publishes both an IPv6 and
        // an IPv4 address is still reachable when only one of the two accepts connections.
        let stream = tokio::time::timeout(
            TCP_CONNECT_TIMEOUT,
            TcpStream::connect(&candidate_addrs[..]),
        )
        .await
        .map_err(JDCError::fallback)?
        .map_err(JDCError::fallback)?;
        let addr = stream.peer_addr().map_err(JDCError::fallback)?;
        debug!(%addr, ?mode, "Connection established with JDS");

        let (noise_stream_reader, noise_stream_writer) = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                debug!("Shutdown received during handshake, dropping connection");
                return Err(JDCError::shutdown(JDCErrorKind::CouldNotInitiateSystem));
            }
            result = connect_with_noise(stream, upstream_entry.authority_pubkey) => {
                result.map_err(JDCError::fallback)?.into_split()
            }
        };

        let (inbound_tx, inbound_rx) = unbounded::<InboundFrame>();
        let (outbound_tx, outbound_rx) = unbounded::<OutboundFrame>();

        spawn_io_tasks(
            task_manager,
            noise_stream_reader,
            noise_stream_writer,
            outbound_rx,
            inbound_tx,
            cancellation_token,
            Some(fallback_coordinator),
        );

        let job_declarator_io = JobDeclaratorIo {
            channel_manager_receiver,
            channel_manager_sender,
            jds_sender: outbound_tx,
            jds_receiver: inbound_rx,
        };
        Ok(JobDeclarator {
            job_declarator_io,
            socket_address: addr,
            mode,
        })
    }

    /// Starts the JobDeclarator message loop, once [`Self::setup_connection`] has succeeded.
    ///
    /// - Waits for shutdown signals.
    /// - Handles incoming messages from Job Declarator and Channel Manager.
    /// - Cleans up on termination.
    pub async fn start(
        self,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
    ) {
        let fallback_token = fallback_coordinator.token();
        task_manager.spawn(fallback_coordinator.track(async move {
            loop {
                let mut self_clone_1 = self.clone();
                let self_clone_2 = self.clone();
                // Each message arm only receives. A handler runs in its arm's body, where a message
                // on another channel cannot stop it, and shutdown and fallback are looked at again
                // once it returns. A handler that waits holds both back for as long as it waits,
                // and nothing bounds fallback's wait for this loop, so whatever a handler awaits
                // has to be bounded.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        debug!("Job Declarator received shutdown signal");
                        break;
                    }
                    _ = fallback_token.cancelled() => {
                        debug!("Job Declarator received fallback signal");
                        break;
                    }
                    received = self.job_declarator_io.jds_receiver.recv() => {
                        if let Err(e) = self_clone_1.handle_message_from_jds(received).await {
                            error!(error = ?e, "Job Declarator message handling failed");
                            if let LoopControl::Break = Self::handle_error_action(
                                "JobDeclarator::handle_message_from_jds",
                                &e,
                                &cancellation_token,
                                &fallback_token,
                            ) {
                                break;
                            }
                        }
                    }
                    received = self.job_declarator_io.channel_manager_receiver.recv() => {
                        if let Err(e) = self_clone_2.handle_message_from_channel_manager(received).await {
                            error!(error = ?e, "Channel Manager message handling failed");
                            if let LoopControl::Break = Self::handle_error_action(
                                "JobDeclarator::handle_message_from_channel_manager",
                                &e,
                                &cancellation_token,
                                &fallback_token,
                            ) {
                                break;
                            }
                        }
                    },
                }
            }
            self.job_declarator_io.close();
            debug!("Job Declarator message loop exited");
        }));
    }

    /// Performs SV2 setup connection handshake with Job Declarator server.
    ///
    /// - Sends `SetupConnection` message.
    /// - Waits for and validates server response.
    /// - Completes SV2 protocol handshake.
    pub async fn setup_connection(&mut self) -> JDCResult<(), error::JobDeclarator> {
        debug!(socket_address = %self.socket_address, "Sending SetupConnection to JDS");

        let setup_connection = get_setup_connection_message_jds(&self.socket_address, &self.mode);
        let sv2_frame = OutboundFrame::from_message(Message::Common(setup_connection.into()))
            .map_err(|e| {
                error!(error = ?e, "Failed to serialize SetupConnection message");
                JDCError::shutdown(e)
            })?;

        if let Err(e) = self.job_declarator_io.jds_sender.send(sv2_frame).await {
            debug!(error = ?e, "Failed to forward message (channel closed)");
            return Err(JDCError::fallback(JDCErrorKind::ChannelErrorSender));
        }
        debug!("SetupConnection frame sent successfully.");

        let mut incoming = self
            .job_declarator_io
            .jds_receiver
            .recv()
            .await
            .map_err(|e| {
                warn!(error = ?e, "No handshake response received from JDS");
                JDCError::fallback(JDCErrorKind::ChannelErrorSender)
            })?;

        let header = incoming.header();

        debug!(ext_type = ?header.ext_type(),
            msg_type = ?header.msg_type(),
            "Processing handshake response.");

        if header.ext_type() != 0
            || !matches!(
                header.msg_type(),
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS | MESSAGE_TYPE_SETUP_CONNECTION_ERROR
            )
        {
            return Err(JDCError::fallback(JDCErrorKind::UnexpectedMessage(
                header.ext_type(),
                header.msg_type(),
            )));
        }

        self.handle_common_message_frame_from_server(None, header, incoming.payload())
            .await?;

        debug!("JDS handshake completed successfully");
        Ok(())
    }

    // Handles what the `channel_manager_receiver` channel delivered: a message is forwarded to
    // the Job Declarator, and a closed channel is logged.
    async fn handle_message_from_channel_manager(
        &self,
        received: Result<JobDeclarationOwned, RecvError>,
    ) -> JDCResult<(), error::JobDeclarator> {
        match received {
            Ok(msg) => {
                debug!("Forwarding message from channel manager to JDS.");
                let message = AnyMessageOwned::JobDeclaration(msg);
                let sv2_frame = OutboundFrame::from_message(message).map_err(JDCError::shutdown)?;
                self.job_declarator_io
                    .jds_sender
                    .send(sv2_frame)
                    .await
                    .map_err(|e| {
                        debug!(error = ?e, "Failed to forward message (channel closed)");
                        JDCError::fallback(JDCErrorKind::ChannelErrorSender)
                    })?;
            }
            Err(e) => {
                debug!(error = ?e, "Channel manager receiver closed");
            }
        }
        Ok(())
    }

    // Handles what the `jds_receiver` channel delivered from the Job Declarator.
    //
    // - Forwards `JobDeclaration` messages to Channel Manager.
    // - Processes `Common` messages via handler.
    // - Rejects unsupported message types.
    // - A closed channel is a fallback error.
    async fn handle_message_from_jds(
        &mut self,
        received: Result<InboundFrame, RecvError>,
    ) -> JDCResult<(), error::JobDeclarator> {
        let mut sv2_frame = received.map_err(JDCError::fallback)?;

        debug!("Received SV2 frame from JDS.");
        let header = sv2_frame.header();
        let message_type = header.msg_type();
        let extension_type = header.ext_type();

        match protocol_message_type(extension_type, message_type) {
            MessageType::Common => {
                debug!(ext_type = ?extension_type, msg_type = ?message_type, "Handling common message from JDS");
                self.handle_common_message_frame_from_server(None, header, sv2_frame.payload())
                    .await?;
            }
            MessageType::JobDeclaration => {
                let message = JobDeclaration::try_from((message_type, sv2_frame.payload()))
                    .map_err(JDCError::fallback)?
                    .into_owned();
                self.job_declarator_io
                    .channel_manager_sender
                    .send(message)
                    .await
                    .map_err(|e| {
                        debug!(error = ?e, "Failed to forward message (channel closed)");
                        JDCError::shutdown(JDCErrorKind::ChannelErrorSender)
                    })?;
            }
            _ => {
                debug!(
                    message_type,
                    extension_type, "Received unsupported message type from JDS"
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {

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
    use super::*;
    use crate::config::ConfigJDCMode;
    use std::time::Duration;
    use stratum_apps::stratum_core::{
        common_messages_sv2::ChannelEndpointChangedOwned,
        job_declaration_sv2::{AllocateMiningJobTokenOwned, AllocateMiningJobTokenSuccessOwned},
        parsers_sv2::CommonMessagesOwned,
    };

    #[tokio::test]
    async fn setup_connection_rejects_channel_endpoint_changed_response() {
        let (channel_manager_sender, _jd_to_cm_receiver) = unbounded();
        let (_cm_to_jd_sender, channel_manager_receiver) = unbounded();
        let (jds_sender, _jds_outbound_receiver) = unbounded();
        let (jds_inbound_sender, jds_receiver) = unbounded();

        let mut jd = JobDeclarator {
            job_declarator_io: JobDeclaratorIo {
                channel_manager_sender,
                channel_manager_receiver,
                jds_sender,
                jds_receiver,
            },
            socket_address: "127.0.0.1:1234".parse().expect("valid socket address"),
            mode: JDMode::new(ConfigJDCMode::FullTemplate),
        };

        let response: Message = Message::Common(CommonMessagesOwned::ChannelEndpointChanged(
            ChannelEndpointChangedOwned { channel_id: 0 },
        ));

        jds_inbound_sender
            .send(serialize_frame(response))
            .await
            .expect("Failed to inject ChannelEndpointChanged response");

        assert!(
            jd.setup_connection().await.is_err(),
            "setup_connection must reject responses other than SetupConnectionSuccess"
        );
        assert!(jd.mode.is_solo_mining());
    }

    // The loop handles a message it took off a channel to the end, even while the handler waits
    // and the other channel has a message ready.
    #[tokio::test]
    async fn loop_finishes_a_waiting_handler_when_the_other_channel_is_ready() {
        // The channel manager's queue is full, so forwarding to it has to wait.
        let (channel_manager_sender, channel_manager_inbox) = async_channel::bounded(1);
        let (cm_tx, channel_manager_receiver) = unbounded();
        let (jds_sender, jds_outbox) = unbounded();
        let (jds_inbound_sender, jds_receiver) = unbounded();

        let message = |request_id| {
            JobDeclarationOwned::AllocateMiningJobToken(AllocateMiningJobTokenOwned {
                user_identifier: "".to_string().try_into().expect("empty string fits"),
                request_id,
            })
        };
        let from_jds = |request_id| {
            JobDeclarationOwned::AllocateMiningJobTokenSuccess(AllocateMiningJobTokenSuccessOwned {
                request_id,
                mining_job_token: vec![].try_into().expect("empty token fits"),
                coinbase_outputs: vec![].try_into().expect("empty outputs fit"),
            })
        };
        channel_manager_sender.send(from_jds(0)).await.unwrap();

        let jd = JobDeclarator {
            job_declarator_io: JobDeclaratorIo {
                channel_manager_sender,
                channel_manager_receiver,
                jds_sender,
                jds_receiver,
            },
            socket_address: "127.0.0.1:1234".parse().expect("valid socket address"),
            mode: JDMode::new(ConfigJDCMode::FullTemplate),
        };
        jd.start(
            CancellationToken::new(),
            FallbackCoordinator::new(),
            Arc::new(TaskManager::new()),
        )
        .await;

        jds_inbound_sender
            .send(serialize_frame(Message::JobDeclaration(from_jds(1))))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !jds_inbound_sender.is_empty() {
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
            .expect("the message taken from the JDS was never forwarded")
            .unwrap();
        assert!(matches!(
            forwarded,
            JobDeclarationOwned::AllocateMiningJobTokenSuccess(m) if m.request_id == 1
        ));
        tokio::time::timeout(wait, jds_outbox.recv())
            .await
            .expect("the channel manager's message was never forwarded")
            .unwrap();
    }
}
