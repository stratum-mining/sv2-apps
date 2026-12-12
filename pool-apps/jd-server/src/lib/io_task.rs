//! Low-level Noise I/O tasks.
//!
//! [`spawn_io_tasks`] creates a matched pair of reader and writer tasks that bridge a
//! Noise-encrypted TCP stream to in-process `async_channel` endpoints. Both tasks honour
//! a [`CancellationToken`] for graceful shutdown.

use std::sync::Arc;

use async_channel::{Receiver, Sender};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    channel_utils::ReceiverCleanup,
    network_helpers::noise_stream::{NoiseTcpReadHalf, NoiseTcpWriteHalf},
    task_manager::TaskManager,
    utils::types::{InboundFrame, OutboundFrame},
};
use tracing::{Instrument as _, error, trace, warn};

/// Spawns a reader task and a writer task for framed Noise I/O.
///
/// The reader forwards inbound SV2 frames into `inbound_tx`; the writer drains `outbound_rx`
/// and writes each frame to the TCP stream. Both tasks exit (and close their channels) when
/// the [`CancellationToken`] fires or the underlying stream errors.
///
/// A task that exits also drops the frames still queued in `outbound_rx`, whichever of the two
/// it is. The connection is over once either exits, and the other task can be held by a peer
/// that does not read, with its clone of the channel keeping the frames alive.
#[track_caller]
#[cfg_attr(not(test), hotpath::measure)]
pub fn spawn_io_tasks(
    task_manager: Arc<TaskManager>,
    mut reader: NoiseTcpReadHalf,
    mut writer: NoiseTcpWriteHalf,
    outbound_rx: Receiver<OutboundFrame>,
    inbound_tx: Sender<InboundFrame>,
    cancellation_token: CancellationToken,
) {
    let caller = std::panic::Location::caller();
    let inbound_tx_clone = inbound_tx.clone();
    let outbound_rx_clone = outbound_rx.clone();

    {
        let cancellation_token = cancellation_token.clone();

        task_manager.spawn(
            async move {
                trace!("Reader task started");
                loop {
                    tokio::select! {
                        _ = cancellation_token.cancelled() => {
                            trace!("Received shutdown");
                            inbound_tx.close();
                            break;
                        }
                        res = reader.read_frame() => {
                            match res {
                                Ok(sv2_frame) => {
                                    trace!("Received inbound frame");
                                    if let Err(e) = inbound_tx.send(sv2_frame).await {
                                        inbound_tx.close();
                                        error!(error=?e, "Failed to forward inbound frame");
                                        break;
                                    }
                                }
                                Err(e) => {
                                    error!(error=?e, "Reader error");
                                    inbound_tx.close();
                                    break;
                                }
                            }
                        }
                    }
                }
                inbound_tx.close();
                outbound_rx_clone.close_and_drain();
                drop(inbound_tx);
                drop(outbound_rx_clone);
                warn!("Reader task exited.");
            }
            .instrument(tracing::trace_span!(
                "reader_task",
                spawned_at = %format!("{}:{}", caller.file(), caller.line())
            )),
        );
    }

    {
        let cancellation_token = cancellation_token.clone();
        task_manager.spawn(
            async move {
                trace!("Writer task started");
                loop {
                    tokio::select! {
                        _ = cancellation_token.cancelled() => {
                            trace!("Received shutdown");
                            outbound_rx.close();
                            break;
                        }
                        res = outbound_rx.recv() => {
                            match res {
                                Ok(frame) => {
                                    trace!("Sending outbound frame");
                                    if let Err(e) = writer.write_frame(frame).await {
                                        error!(error=?e, "Writer error");
                                        outbound_rx.close();
                                        break;
                                    }
                                }
                                Err(_) => {
                                    outbound_rx.close();
                                    warn!("Outbound channel closed");
                                    break;
                                }
                            }
                        }
                    }
                }
                outbound_rx.close_and_drain();
                inbound_tx_clone.close();
                drop(outbound_rx);
                drop(inbound_tx_clone);
                warn!("Writer task exited.");
            }
            .instrument(tracing::trace_span!(
                "writer_task",
                spawned_at = %format!("{}:{}", caller.file(), caller.line())
            )),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use stratum_apps::{
        key_utils::{Certificate, Secp256k1PublicKey, Secp256k1SecretKey},
        network_helpers::{
            ResponderCredentials, accept_noise_connection, connect_with_noise,
            noise_stream::NoiseTcpStream,
        },
        stratum_core::{
            job_declaration_sv2::DeclareMiningJobOwned,
            parsers_sv2::{AnyMessageOwned, JobDeclarationOwned},
        },
    };
    use tokio::net::{TcpListener, TcpStream};

    const AUTHORITY_SECRET: &str = "mkDLTBBRxdBv998612qipDYoTK3YUrqLe8uWw7gu3iXbSrn2n";
    const STATIC_SECRET: &str = "24Zfqe5i5LQVc8yV6okoMpiQn7DohfxTBRJSgBKeH65oS6Gtkd";

    // A Noise connection over loopback: the end the I/O tasks serve, and the peer's.
    async fn noise_pair() -> (NoiseTcpStream, NoiseTcpStream) {
        let authority: Secp256k1SecretKey = AUTHORITY_SECRET.parse().unwrap();
        let static_private_key: Secp256k1SecretKey = STATIC_SECRET.parse().unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        let credentials = ResponderCredentials::PreIssued {
            static_private_key,
            certificate: Certificate::sign(
                &Secp256k1PublicKey::from(static_private_key),
                &authority,
                now - 60,
                now + 3600,
            ),
            authority_public_key: None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accept = async {
            let (stream, _) = listener.accept().await.unwrap();
            accept_noise_connection(stream, &credentials).await.unwrap()
        };
        let connect = async {
            let stream = TcpStream::connect(address).await.unwrap();
            connect_with_noise(stream, Secp256k1PublicKey::from(authority))
                .await
                .unwrap()
        };
        tokio::join!(accept, connect)
    }

    // More than the socket buffers of a loopback connection take, so that a peer that does not
    // read holds the writer in the middle of a frame with the rest still queued.
    async fn queue_a_backlog(outbound_tx: &Sender<OutboundFrame>) {
        for request_id in 0..1024 {
            let message = JobDeclarationOwned::DeclareMiningJob(DeclareMiningJobOwned {
                request_id,
                mining_job_token: vec![0; 8].try_into().unwrap(),
                version: 0,
                coinbase_tx_prefix: Vec::<u8>::new().try_into().unwrap(),
                coinbase_tx_suffix: Vec::<u8>::new().try_into().unwrap(),
                wtxid_list: Vec::new().try_into().unwrap(),
                excess_data: vec![0; 60_000].try_into().unwrap(),
            });
            let frame =
                OutboundFrame::from_message(AnyMessageOwned::JobDeclaration(message)).unwrap();
            outbound_tx.send(frame).await.unwrap();
        }
        // Until the writer is held: the queue stops shrinking.
        let mut queued = usize::MAX;
        while outbound_tx.len() < queued {
            queued = outbound_tx.len();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(queued > 0, "the peer's socket took the whole backlog");
    }

    async fn assert_backlog_released(outbound_tx: &Sender<OutboundFrame>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !(outbound_tx.is_closed() && outbound_tx.is_empty()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("frames stayed queued after the I/O tasks were told to stop");
    }

    // The peer stopped reading, so the writer is held in a write with its clone of the queue.
    // Cancellation reaches the reader, which drops what is queued.
    #[tokio::test]
    async fn cancellation_releases_the_frames_queued_for_a_peer_that_does_not_read() {
        let (stream, _peer) = noise_pair().await;
        let (reader, writer) = stream.into_split();
        let (outbound_tx, outbound_rx) = async_channel::unbounded();
        let (inbound_tx, _inbound_rx) = async_channel::unbounded();
        let cancellation_token = CancellationToken::new();
        spawn_io_tasks(
            Arc::new(TaskManager::new()),
            reader,
            writer,
            outbound_rx,
            inbound_tx,
            cancellation_token.clone(),
        );
        queue_a_backlog(&outbound_tx).await;

        cancellation_token.cancel();
        assert_backlog_released(&outbound_tx).await;
    }

    // The same when the peer closes its sending side and still does not read: the reader ends
    // on the closed stream while the writer stays held.
    #[tokio::test]
    async fn a_peer_that_stops_sending_releases_the_frames_queued_for_it() {
        let (stream, peer) = noise_pair().await;
        let (reader, writer) = stream.into_split();
        let (outbound_tx, outbound_rx) = async_channel::unbounded();
        let (inbound_tx, _inbound_rx) = async_channel::unbounded();
        spawn_io_tasks(
            Arc::new(TaskManager::new()),
            reader,
            writer,
            outbound_rx,
            inbound_tx,
            CancellationToken::new(),
        );
        queue_a_backlog(&outbound_tx).await;

        let (_peer_reader, peer_writer) = peer.into_split();
        drop(peer_writer);
        assert_backlog_released(&outbound_tx).await;
    }
}
