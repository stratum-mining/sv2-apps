#![allow(clippy::new_ret_no_self)]
use crate::network_helpers::{
    Error, NOISE_HANDSHAKE_TIMEOUT,
    noise_stream::{NoiseTcpReadHalf, NoiseTcpStream, NoiseTcpWriteHalf},
};
use async_channel::{Receiver, Sender, unbounded};
use std::sync::Arc;
use stratum_core::{
    codec_sv2::{EncodableFrame, SerializedFrame},
    noise_sv2::{Initiator, Responder},
};
use tokio::{net::TcpStream, task};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace};

pub struct Connection;

struct ConnectionIo<F> {
    sender_incoming: Sender<SerializedFrame>,
    receiver_incoming: Receiver<SerializedFrame>,
    sender_outgoing: Sender<F>,
    receiver_outgoing: Receiver<F>,
}

impl<F> ConnectionIo<F> {
    fn close_all(&self) {
        self.sender_incoming.close();
        self.receiver_incoming.close();
        self.sender_outgoing.close();
        self.receiver_outgoing.close();
    }
}

impl Connection {
    /// Performs the Noise handshake as the initiator and spawns the reader and writer tasks.
    ///
    /// Cancelling `cancellation_token` makes both tasks exit and closes all channels.
    pub async fn connect<F>(
        stream: TcpStream,
        initiator: Box<Initiator>,
        cancellation_token: CancellationToken,
    ) -> Result<(Receiver<SerializedFrame>, Sender<F>), Error>
    where
        F: EncodableFrame + Send + 'static,
    {
        let stream = NoiseTcpStream::connect(stream, initiator, NOISE_HANDSHAKE_TIMEOUT).await?;
        Self::spawn_tasks::<F>(stream, cancellation_token)
    }

    /// Performs the Noise handshake as the responder and spawns the reader and writer tasks.
    ///
    /// Cancelling `cancellation_token` makes both tasks exit and closes all channels.
    pub async fn accept<F>(
        stream: TcpStream,
        responder: Box<Responder>,
        cancellation_token: CancellationToken,
    ) -> Result<(Receiver<SerializedFrame>, Sender<F>), Error>
    where
        F: EncodableFrame + Send + 'static,
    {
        let stream = NoiseTcpStream::accept(stream, responder, NOISE_HANDSHAKE_TIMEOUT).await?;
        Self::spawn_tasks::<F>(stream, cancellation_token)
    }

    fn spawn_tasks<F>(
        stream: NoiseTcpStream,
        cancellation_token: CancellationToken,
    ) -> Result<(Receiver<SerializedFrame>, Sender<F>), Error>
    where
        F: EncodableFrame + Send + 'static,
    {
        let (sender_incoming, receiver_incoming) = unbounded();
        let (sender_outgoing, receiver_outgoing) = unbounded();

        let conn_state = Arc::new(ConnectionIo {
            sender_incoming,
            receiver_incoming: receiver_incoming.clone(),
            sender_outgoing: sender_outgoing.clone(),
            receiver_outgoing,
        });

        let (read_half, write_half) = stream.into_split();

        Self::spawn_reader(
            read_half,
            Arc::clone(&conn_state),
            cancellation_token.clone(),
        );
        Self::spawn_writer::<F>(write_half, conn_state, cancellation_token);

        Ok((receiver_incoming, sender_outgoing))
    }
    fn spawn_reader<F: Send + 'static>(
        mut read_half: NoiseTcpReadHalf,
        conn_state: Arc<ConnectionIo<F>>,
        cancellation_token: CancellationToken,
    ) -> task::JoinHandle<()> {
        let sender_incoming = conn_state.sender_incoming.clone();

        task::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        trace!("Reader received shutdown signal");
                        break;
                    }
                    res = read_half.read_frame() => match res {
                        Ok(frame) => {
                            if sender_incoming.send(frame).await.is_err() {
                                trace!("Reader channel closed, stopping reader");
                                break;
                            }
                        }
                        Err(Error::SocketClosed) => {
                            trace!("Socket closed by remote peer");
                            break;
                        }
                        Err(e) => {
                            debug!(error = %e, "Failed to read Noise frame from peer; closing connection");
                            break;
                        }
                    }
                }
            }

            conn_state.close_all();
        })
    }

    fn spawn_writer<F>(
        mut write_half: NoiseTcpWriteHalf,
        conn_state: Arc<ConnectionIo<F>>,
        cancellation_token: CancellationToken,
    ) -> task::JoinHandle<()>
    where
        F: EncodableFrame + Send + 'static,
    {
        let receiver_outgoing = conn_state.receiver_outgoing.clone();

        task::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        trace!("Writer received shutdown signal");
                        break;
                    }
                    res = receiver_outgoing.recv() => match res {
                        Ok(frame) => {
                            match write_half.write_frame(frame).await {
                                Ok(()) => {}
                                Err(Error::SocketClosed) => {
                                    trace!("Socket closed by remote peer while writing");
                                    break;
                                }
                                Err(e) => {
                                    debug!(error = %e, "Failed to write Noise frame to peer; closing connection");
                                    break;
                                }
                            }
                        }
                        Err(_) => {
                            trace!("Writer channel closed, stopping writer");
                            break;
                        }
                    }
                }
            }

            if let Err(e) = write_half.shutdown().await {
                trace!(error = %e, "Writer error during socket shutdown");
            }

            conn_state.close_all();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network_helpers::ResponderCredentials;
    use stratum_core::{
        codec_sv2::MessageFrame, noise_sv2::Initiator, parsers_sv2::AnyMessageOwned,
    };
    use tokio::net::TcpListener;

    // A throwaway static key and a certificate over it from the development authority, valid
    // until the year 2106. The initiator below pins that authority.
    const AUTHORITY_PUBLIC: &str = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";
    const STATIC_KEY: &str = "2Zdzjqd9c7EB4C9FBuqyDNzErruL4DNrJHoL5jhdE6QVArUTR8";
    const CERTIFICATE: &str = "11HpWbvGUzBwSTTVZMX6Dc1bVAupxFfvzkFqWfcQzXwVWWeCFQ6rQTDtrNbv4ncSx11gBb1trRbuhuCuXNptqbQBHnyx4VJKULV9e4AWew";

    #[tokio::test]
    async fn cancellation_shuts_down_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let responder_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let responder = ResponderCredentials::PreIssued {
                static_private_key: STATIC_KEY.parse().unwrap(),
                certificate: CERTIFICATE.parse().unwrap(),
                authority_public_key: None,
            }
            .responder()
            .await
            .unwrap();
            Connection::accept::<MessageFrame<AnyMessageOwned>>(
                stream,
                responder,
                CancellationToken::new(),
            )
            .await
            .unwrap()
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let initiator = Initiator::new(
            AUTHORITY_PUBLIC
                .parse::<crate::key_utils::Secp256k1PublicKey>()
                .unwrap()
                .0,
        );
        let cancellation_token = CancellationToken::new();
        let (receiver, sender) = Connection::connect::<MessageFrame<AnyMessageOwned>>(
            stream,
            initiator,
            cancellation_token.clone(),
        )
        .await
        .unwrap();
        let _responder_side = responder_task.await.unwrap();

        cancellation_token.cancel();

        // both tasks must exit and close every channel
        assert!(receiver.recv().await.is_err());
        assert!(sender.is_closed());
    }
}
