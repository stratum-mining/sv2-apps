//! Mock Sv2 roles: a [`MockServer`] that roles under test connect to, and a [`MockClient`] that
//! connects to a role under test.
//!
//! A test drives a mock through its methods. It sends messages and raw frames, asserts on the
//! messages the mock has received, closes a connection and waits for the peer to close it. Once a
//! connection has closed, the test is told why with a [`CloseReason`].
//!
//! `SetupConnection` is the only exchange a mock performs on its own, and only when its
//! constructor is given one. Every other message is the test's to send: it waits for a message
//! to arrive and then sends the answer.
//!
//! A mock's tasks never panic. When one of them can't go on with a connection, for example because
//! the peer sent a frame that can't be parsed, every method the test then calls on that connection,
//! other than closing it, panics with the reason, in the test's own task.
//!
//! Dropping a mock closes its connections and ends its tasks.

mod client;
mod server;

pub use client::{ClientSetupConnection, MockClient};
pub use server::{ConnectionId, MockServer, ServerSetupConnection};

use crate::{
    message_aggregator::{DEFAULT_TIMEOUT, MessagesAggregator},
    types::{InboundFrame, MsgType},
    utils::{POLL_INTERVAL, try_message_from_frame},
};
use async_channel::{Receiver, Sender};
use std::{
    io::ErrorKind,
    sync::OnceLock,
    time::{Duration, Instant},
};
use stratum_apps::{
    network_helpers::{
        Error as NetworkError,
        noise_stream::{NoiseTcpReadHalf, NoiseTcpWriteHalf},
    },
    stratum_core::{
        codec_sv2::SerializedFrame,
        parsers_sv2::{AnyMessageOwned, message_type_to_name},
    },
    sync::SharedLock,
    utils::types::OutboundFrame,
};
use tokio_util::sync::CancellationToken;

/// Why a connection of a mock closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// The peer closed the connection. Every message it sent before closing is in the queue.
    Peer,
    /// The mock closed the connection: the test asked it to, or a [`MockServer`] closed it after
    /// answering `SetupConnection` with `SetupConnection.Error`.
    Local,
    /// The connection broke, in the way described: the socket failed, on a read or on a write of
    /// the mock, or what arrived on it couldn't be decoded into a frame. The peer may have sent
    /// messages that were never received, so their absence from the queue proves nothing.
    Transport(String),
}

// One Noise connection of a mock, and the messages received on it. Clones share the connection.
#[derive(Clone)]
struct Connection {
    // Names the mock and the connection in panic messages.
    label: String,
    sender: Sender<OutboundFrame>,
    received: MessagesAggregator,
    // Set once no further message will be queued. The first end is kept.
    end: SharedLock<Option<End>>,
}

// Why a connection queues no further message.
#[derive(Clone)]
enum End {
    // The connection closed, and everything received on it is in `received`.
    Closed(CloseReason),
    // What went wrong on the connection inside a task of the mock. Those tasks don't panic, so
    // every method of the connection other than `close` panics with this instead.
    Failed(String),
}

impl Connection {
    // A connection that isn't running yet, and the frames sent on it, for `run` to write out.
    fn new(label: String) -> (Self, Receiver<OutboundFrame>) {
        let (sender, outgoing) = async_channel::unbounded();
        let connection = Self {
            label,
            sender,
            received: MessagesAggregator::new(),
            end: SharedLock::new(None),
        };
        (connection, outgoing)
    }

    // Parses `frame` and queues its message. A frame that can't be parsed fails the connection.
    fn record(&self, frame: &mut InboundFrame) -> Option<AnyMessageOwned> {
        let Some((message_type, message)) = try_message_from_frame(frame) else {
            self.fail(format!("received a frame that can't be parsed: {frame:?}"));
            return None;
        };
        tracing::info!("{}: received {}", self.label, message);
        self.received.add_message(message_type, message.clone());
        Some(message)
    }

    // Writes out the frames of `outgoing` and queues every message read from `reader`, until the
    // connection closes or fails, or `tasks` is cancelled. Only the reading ends the connection
    // on what the peer does, so a peer's close is seen after everything the peer sent before it,
    // and once the connection has ended no further message is queued.
    async fn run(
        &self,
        mut reader: NoiseTcpReadHalf,
        mut writer: NoiseTcpWriteHalf,
        outgoing: Receiver<OutboundFrame>,
        tasks: CancellationToken,
    ) {
        // A socket reports a failure only once, to the write or the read that meets it first, and
        // the read after a write that took it sees nothing but a closed socket. A broken pipe is
        // not such a failure: it only says the peer is gone, which the read reports by itself.
        let write_failure = OnceLock::new();
        // Ends once `close` was called and everything sent before it is written out, or with
        // `None` on a frame that can't be encoded, which fails the connection.
        let writing = async {
            while let Ok(frame) = outgoing.recv().await {
                match writer.write_frame(frame).await {
                    Ok(()) => {}
                    // The socket is gone, so the reading is about to end the connection, after
                    // queuing whatever the peer sent first.
                    Err(NetworkError::Io(error)) => {
                        if error.kind() != ErrorKind::BrokenPipe {
                            _ = write_failure.set(NetworkError::Io(error).to_string());
                        }
                        std::future::pending::<()>().await;
                    }
                    Err(error) => {
                        self.fail(format!("a frame can't be written: {error}"));
                        return None;
                    }
                }
            }
            Some(CloseReason::Local)
        };
        // Ends with `None` on a frame that can't be parsed, which already failed the connection.
        let reading = async {
            loop {
                match reader.read_frame().await {
                    Ok(mut frame) => self.record(&mut frame)?,
                    Err(NetworkError::SocketClosed) => {
                        return Some(match write_failure.get() {
                            Some(failure) => CloseReason::Transport(failure.clone()),
                            None => CloseReason::Peer,
                        });
                    }
                    Err(error) => return Some(CloseReason::Transport(error.to_string())),
                };
            }
        };
        let reason = tokio::select! {
            _ = tasks.cancelled() => Some(CloseReason::Local),
            reason = writing => reason,
            reason = reading => reason,
        };
        // A connection that has ended accepts nothing more to send, and its socket is closed by
        // the time the test is told.
        self.sender.close();
        drop((reader, writer));
        if let Some(reason) = reason {
            tracing::info!("{}: closed: {reason:?}", self.label);
            self.end(End::Closed(reason));
        }
    }

    fn end(&self, end: End) {
        _ = self.end.with(|first| {
            first.get_or_insert(end);
        });
    }

    // Ends the connection with what went wrong on it, unless it has already ended.
    fn fail(&self, reason: String) {
        tracing::error!("{}: {}", self.label, reason);
        self.end(End::Failed(reason));
    }

    fn failure(&self) -> Option<String> {
        match self.end.get().ok().flatten() {
            Some(End::Failed(reason)) => Some(reason),
            _ => None,
        }
    }

    fn closed(&self) -> bool {
        matches!(self.end.get().ok().flatten(), Some(End::Closed(_)))
    }

    // Panics in the test's task if the connection failed inside a task of the mock.
    fn panic_on_failure(&self) {
        if let Some(failure) = self.failure() {
            panic!("{}: {failure}", self.label);
        }
    }

    // Sends `message`, or returns why it couldn't be sent.
    async fn try_send(&self, message: AnyMessageOwned) -> Result<(), String> {
        let frame = OutboundFrame::from_message(message)
            .map_err(|error| format!("the message can't be framed: {error:?}"))?;
        self.sender
            .send(frame)
            .await
            .map_err(|_| "the connection is closed".to_string())
    }

    async fn send(&self, message: AnyMessageOwned) {
        self.panic_on_failure();
        if let Err(reason) = self.try_send(message).await {
            panic!("{}: {reason}", self.label);
        }
    }

    async fn send_frame(&self, frame: SerializedFrame) {
        self.panic_on_failure();
        if self.sender.send(frame.into()).await.is_err() {
            panic!("{}: the connection is closed", self.label);
        }
    }

    fn next_message(&self) -> Option<(MsgType, AnyMessageOwned)> {
        self.panic_on_failure();
        self.received.next_message()
    }

    // Waits for a message of `message_type`, giving up as soon as it can no longer arrive: the
    // connection failed, or closed with everything received on it already queued.
    async fn wait_for_message_type(&self, message_type: u8) {
        let arrived = tokio::select! {
            arrived = self.received.wait_for_message_type(message_type, DEFAULT_TIMEOUT) => arrived,
            _ = self.stopped_receiving() => self.received.has_message_type(message_type),
        };
        self.panic_on_failure();
        if arrived {
            return;
        }
        let awaited = message_type_to_name(message_type);
        if self.closed() {
            panic!(
                "{}: the connection closed while waiting for message {awaited}",
                self.label
            );
        }
        panic!(
            "{}: timeout while waiting for message {awaited}",
            self.label
        );
    }

    // Waits for a message of `message_type`, then removes the messages from the queue up to and
    // including the first one of that type.
    async fn wait_for_message_type_and_clean_queue(&self, message_type: u8) {
        self.wait_for_message_type(message_type).await;
        self.received.has_message_type_with_remove(message_type);
    }

    fn has_message_type(&self, message_type: u8) -> bool {
        self.panic_on_failure();
        self.received.has_message_type(message_type)
    }

    fn clean_queue(&self) {
        self.panic_on_failure();
        self.received.clear();
    }

    // Completes once no further message will be queued.
    async fn stopped_receiving(&self) {
        while self.end.get().ok().flatten().is_none() {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    // A failed connection stopped queuing messages, so their absence from the queue proves
    // nothing: this panics instead of answering.
    async fn assert_message_not_present(&self, message_type: u8, deadline: Duration) -> bool {
        let absent = self
            .received
            .assert_message_not_present(message_type, deadline)
            .await;
        self.panic_on_failure();
        absent
    }

    // Closes the connection once the frames already sent have been written out.
    fn close(&self) {
        self.sender.close();
    }

    // Waits until the connection has closed and queues no further message, and returns why it
    // closed.
    async fn wait_for_close(&self) -> CloseReason {
        let start = Instant::now();
        loop {
            match self.end.get().ok().flatten() {
                Some(End::Closed(reason)) => return reason,
                Some(End::Failed(failure)) => panic!("{}: {failure}", self.label),
                None => {}
            }
            if start.elapsed() > DEFAULT_TIMEOUT {
                panic!(
                    "{}: timeout while waiting for the connection to close",
                    self.label
                );
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::get_available_address;
    use std::io::Write;
    use stratum_apps::{
        network_helpers::connect_with_noise,
        stratum_core::{
            common_messages_sv2::{
                MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
                MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol, SetupConnectionSuccessOwned,
            },
            mining_sv2::MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            parsers_sv2::CommonMessagesOwned,
        },
    };
    use tokio::net::TcpStream;

    fn mining() -> Option<ServerSetupConnection> {
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)]))
    }

    #[tokio::test]
    async fn server_accepts_a_supported_setup_connection() {
        let address = get_available_address();
        let server = MockServer::new(address, mining()).await;
        let client = MockClient::new(
            address,
            Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
        )
        .await;

        client
            .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
            .await;
        server
            .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
        assert!(
            server
                .assert_message_not_present(
                    0,
                    MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                    Duration::from_millis(200),
                )
                .await
        );
    }

    #[tokio::test]
    #[should_panic(expected = "the Noise handshake failed: Invalid Certificate")]
    async fn client_rejects_a_certificate_from_another_authority() {
        let address = get_available_address();
        let _server = MockServer::new(address, None).await;
        let wrong_authority: stratum_apps::key_utils::Secp256k1PublicKey =
            "9bDuixKmZqAJnrmP746n8zU1wyAQRrus7th9dxnkPg6RzQvCnan"
                .parse()
                .unwrap();
        MockClient::new_with_authority(address, None, wrong_authority).await;
    }

    #[tokio::test]
    async fn server_refuses_an_unsupported_protocol_or_version() {
        let address = get_available_address();
        let _server = MockServer::new(address, mining()).await;

        let wrong_protocol = MockClient::new(
            address,
            Some(ClientSetupConnection::new(
                Protocol::TemplateDistributionProtocol,
            )),
        )
        .await;
        let wrong_version = MockClient::new(
            address,
            Some(ClientSetupConnection {
                min_version: 3,
                max_version: 3,
                ..ClientSetupConnection::new(Protocol::MiningProtocol)
            }),
        )
        .await;

        // The answer sent right before the close is in the queue once the close is seen.
        for client in [wrong_protocol, wrong_version] {
            assert_eq!(client.wait_for_close().await, CloseReason::Peer);
            assert!(client.has_message_type(MESSAGE_TYPE_SETUP_CONNECTION_ERROR));
        }
    }

    // A peer that closes without sending anything leaves a queue that is known to be empty.
    #[tokio::test]
    async fn a_peer_close_without_a_message_leaves_an_empty_queue() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let client = MockClient::new(address, None).await;

        server.close(0).await;

        assert_eq!(client.wait_for_close().await, CloseReason::Peer);
        assert!(client.next_message().is_none());
    }

    // A peer that closes in the middle of a frame didn't send that frame, and didn't just close
    // either: what it was sending is unknown.
    #[tokio::test]
    async fn a_connection_cut_in_the_middle_of_a_frame_is_a_transport_error() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let stream = TcpStream::connect(address).await.unwrap();
        // A second handle on the socket, to write to it past the Noise encryption.
        let stream = stream.into_std().unwrap();
        let mut raw = stream.try_clone().unwrap();
        let noise = connect_with_noise(
            TcpStream::from_std(stream).unwrap(),
            crate::TEST_AUTHORITY_PUBLIC_KEY.parse().unwrap(),
        )
        .await
        .unwrap();

        raw.write_all(&[0; 5]).unwrap();
        drop((noise, raw));

        let reason = server.wait_for_close(0).await;
        assert!(matches!(reason, CloseReason::Transport(_)), "{reason:?}");
    }

    // A peer that closes its connection without sending `SetupConnection` still takes its place
    // among the server's connections, where the test finds out what happened.
    #[tokio::test]
    #[should_panic(
        expected = "connection 0: the peer closed the connection before sending SetupConnection"
    )]
    async fn server_reports_a_connection_closed_before_setup_connection() {
        let address = get_available_address();
        let server = MockServer::new(address, mining()).await;
        MockClient::new(address, None).await.close();
        server.wait_for_connection(0).await;

        let _second = MockClient::new(
            address,
            Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
        )
        .await;
        server
            .wait_for_message_type(1, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;

        server
            .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
    }

    // A test that only waits for a connection to close still finds out that it failed.
    #[tokio::test]
    #[should_panic(expected = "connection 0: the first message was")]
    async fn waiting_for_close_reports_a_failed_connection() {
        let address = get_available_address();
        let server = MockServer::new(address, mining()).await;
        let client = MockClient::new(address, None).await;
        client
            .send(AnyMessageOwned::Common(
                CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
                    used_version: 2,
                    flags: 0,
                }),
            ))
            .await;
        server.wait_for_connection(0).await;
        client.close();

        server.wait_for_close(0).await;
    }

    #[tokio::test]
    #[should_panic(expected = "connection 0: received a frame that can't be parsed")]
    async fn absence_is_not_asserted_on_a_connection_that_failed() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let client = MockClient::new(address, None).await;
        // A `SetupConnection.Success` header with no payload.
        let truncated = SerializedFrame::from_bytes(
            vec![0, 0, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, 0, 0, 0].into(),
        )
        .expect("a header with an empty payload is a whole frame");
        client.send_frame(truncated).await;

        server
            .assert_message_not_present(
                0,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                Duration::from_millis(500),
            )
            .await;
    }

    #[tokio::test]
    #[should_panic(expected = "the connection closed while waiting for message")]
    async fn a_wait_ends_when_the_connection_closes() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        MockClient::new(address, None).await.close();

        // The wait must end because the connection closed, well before its own timeout.
        tokio::time::timeout(
            Duration::from_secs(10),
            server.wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL),
        )
        .await
        .expect("the wait ends once the connection closes");
    }

    // A server with a `ServerSetupConnection` fails a connection whose first message is anything
    // else, and a wait reports it even when the message it waits for did arrive.
    #[tokio::test]
    #[should_panic(expected = "connection 0: the first message was")]
    async fn server_reports_a_first_message_that_is_not_setup_connection() {
        let address = get_available_address();
        let server = MockServer::new(address, mining()).await;
        let client = MockClient::new(address, None).await;
        client
            .send(AnyMessageOwned::Common(
                CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
                    used_version: 2,
                    flags: 0,
                }),
            ))
            .await;

        server
            .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
            .await;
    }

    #[tokio::test]
    async fn server_answers_each_protocol_with_its_own_flags() {
        let address = get_available_address();
        let _server = MockServer::new(
            address,
            Some(ServerSetupConnection::new([
                (Protocol::MiningProtocol, 0b0001),
                (Protocol::JobDeclarationProtocol, 0b0010),
            ])),
        )
        .await;

        for (protocol, flags) in [
            (Protocol::MiningProtocol, 0b0001),
            (Protocol::JobDeclarationProtocol, 0b0010),
        ] {
            let client = MockClient::new(address, Some(ClientSetupConnection::new(protocol))).await;
            client
                .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
                .await;
            let Some((
                _,
                AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(success)),
            )) = client.next_message()
            else {
                panic!("the server answers with SetupConnection.Success");
            };
            assert_eq!(success.flags, flags);
        }
    }

    // Without a `SetupConnection` configured, neither mock sends anything on its own, and the
    // server tells its connections apart: a message sent to one doesn't reach the other.
    #[tokio::test]
    async fn server_addresses_each_connection() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let first = MockClient::new(address, None).await;
        server.wait_for_connection(0).await;
        let second = MockClient::new(address, None).await;

        server
            .send(
                1,
                AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(
                    SetupConnectionSuccessOwned {
                        used_version: 2,
                        flags: 0,
                    },
                )),
            )
            .await;

        second
            .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
            .await;
        assert!(first.next_message().is_none());
        assert!(server.next_message(0).is_none());
    }

    // A peer that closes right after its `SetupConnection` may be gone before the server's answer
    // is sent. That is a closed connection, not a failed one.
    #[tokio::test]
    async fn a_peer_closing_after_setup_connection_is_not_a_failure() {
        let address = get_available_address();
        let server = MockServer::new(address, mining()).await;
        let client = MockClient::new(
            address,
            Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
        )
        .await;
        client.close();

        server.wait_for_close(0).await;
        server
            .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
    }

    #[tokio::test]
    async fn waiting_and_cleaning_removes_the_awaited_message() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let _client = MockClient::new(
            address,
            Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
        )
        .await;

        server
            .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
        assert!(server.next_message(0).is_none());
    }

    #[tokio::test]
    async fn no_message_is_present_on_a_connection_nobody_opened() {
        let server = MockServer::new(get_available_address(), None).await;

        assert!(
            server
                .assert_message_not_present(
                    0,
                    MESSAGE_TYPE_SETUP_CONNECTION,
                    Duration::from_millis(300),
                )
                .await
        );
    }

    // A connection that opens while its absence is being watched is watched for the rest of the
    // deadline.
    #[tokio::test]
    async fn a_message_on_a_connection_opened_during_the_deadline_is_present() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let absent = server.assert_message_not_present(
            0,
            MESSAGE_TYPE_SETUP_CONNECTION,
            Duration::from_secs(5),
        );
        let connect = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            MockClient::new(
                address,
                Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
            )
            .await
        };

        let (absent, _client) = tokio::join!(absent, connect);
        assert!(!absent);
    }

    // A socket hands a reset to the write or the read that meets it first, and the read after a
    // write that took it sees a closed socket. Either way the connection broke.
    //
    // Only on Linux: how a socket reports a reset, and a write after its peer closed, differs
    // from one system to another.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_reset_met_by_a_write_is_a_transport_error() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let success = || {
            AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(
                SetupConnectionSuccessOwned {
                    used_version: 2,
                    flags: 0,
                },
            ))
        };
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        // Whether the write or the read goes first is random, so one round proves little.
        for connection in 0..8 {
            let stream = TcpStream::connect(address).await.unwrap();
            let stream = stream.into_std().unwrap();
            let fd = stream.as_raw_fd();
            // A second handle on the socket, to see when the server's message has arrived on it.
            let arrivals = TcpStream::from_std(stream.try_clone().unwrap()).unwrap();
            let noise = connect_with_noise(
                TcpStream::from_std(stream).unwrap(),
                crate::TEST_AUTHORITY_PUBLIC_KEY.parse().unwrap(),
            )
            .await
            .unwrap();
            server.send(connection, success()).await;
            arrivals.peek(&mut [0]).await.unwrap();

            // A socket closed with data it never read, and without shutting down its writing
            // side first, resets the connection. Dropping the Noise stream would shut it down,
            // so the stream is leaked and its handle on the socket is closed in its place.
            std::mem::forget(noise);
            // SAFETY: `fd` is the open socket of the leaked stream, which nothing uses again.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
            drop(arrivals);
            server.send(connection, success()).await;
            server.send(connection, success()).await;

            let reason = server.wait_for_close(connection).await;
            assert!(matches!(reason, CloseReason::Transport(_)), "{reason:?}");
        }
    }

    // A peer that closed stays a peer that closed, whatever the mock goes on to write to it.
    //
    // Only on Linux: how a socket reports a reset, and a write after its peer closed, differs
    // from one system to another.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_peer_close_met_by_writes_is_still_a_peer_close() {
        let success = || {
            AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(
                SetupConnectionSuccessOwned {
                    used_version: 2,
                    flags: 0,
                },
            ))
        };
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        // Whether the write or the read goes first is random, so one round proves little.
        for connection in 0..8 {
            let noise = connect_with_noise(
                TcpStream::connect(address).await.unwrap(),
                crate::TEST_AUTHORITY_PUBLIC_KEY.parse().unwrap(),
            )
            .await
            .unwrap();
            server.wait_for_connection(connection).await;

            drop(noise);
            server.send(connection, success()).await;
            server.send(connection, success()).await;

            assert_eq!(server.wait_for_close(connection).await, CloseReason::Peer);
        }
    }

    #[tokio::test]
    async fn closing_a_connection_is_seen_by_the_peer() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let first = MockClient::new(address, None).await;
        server.wait_for_connection(0).await;
        let second = MockClient::new(address, None).await;

        server.close(0).await;
        assert_eq!(first.wait_for_close().await, CloseReason::Peer);
        assert_eq!(server.wait_for_close(0).await, CloseReason::Local);

        second.close();
        assert_eq!(server.wait_for_close(1).await, CloseReason::Peer);
        assert_eq!(second.wait_for_close().await, CloseReason::Local);
    }

    #[tokio::test]
    async fn dropping_a_mock_closes_its_connections() {
        let address = get_available_address();
        let server = MockServer::new(address, None).await;
        let client = MockClient::new(address, None).await;
        server.wait_for_connection(0).await;

        drop(server);
        client.wait_for_close().await;

        let server = MockServer::new(address, None).await;
        let client = MockClient::new(address, None).await;
        drop(client);
        server.wait_for_close(0).await;
    }
}
