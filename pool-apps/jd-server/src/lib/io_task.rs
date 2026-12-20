//! Low-level Noise I/O tasks.
//!
//! [`spawn_io_tasks`] creates a matched pair of reader and writer tasks that bridge a
//! Noise-encrypted TCP stream to in-process `async_channel` endpoints. Both tasks honour
//! a [`CancellationToken`] for graceful shutdown.

use std::sync::Arc;

use async_channel::{Receiver, Sender};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    network_helpers::{
        Error as NetworkError,
        noise_stream::{NoiseTcpReadHalf, NoiseTcpWriteHalf},
    },
    task_manager::TaskManager,
    utils::{
        log_format::frame_summary,
        types::{InboundFrame, OutboundFrame},
    },
};
use tracing::{Instrument as _, debug, trace};

/// Spawns a reader task and a writer task for framed Noise I/O.
///
/// The reader forwards inbound SV2 frames into `inbound_tx`; the writer drains `outbound_rx`
/// and writes each frame to the TCP stream. Both tasks exit (and close their channels) when
/// the [`CancellationToken`] fires or the underlying stream errors.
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
                                    trace!(
                                        "Read frame from JDC: {}",
                                        frame_summary(sv2_frame.header())
                                    );
                                    if let Err(e) = inbound_tx.send(sv2_frame).await {
                                        inbound_tx.close();
                                        trace!(error = ?e, "Inbound channel closed, stopping reader");
                                        break;
                                    }
                                }
                                Err(NetworkError::SocketClosed) => {
                                    debug!("JDC closed the connection");
                                    inbound_tx.close();
                                    break;
                                }
                                Err(e) => {
                                    debug!(error = %e, "Failed to read or decode frame from JDC; terminating connection");
                                    inbound_tx.close();
                                    break;
                                }
                            }
                        }
                    }
                }
                inbound_tx.close();
                outbound_rx_clone.close();
                drop(inbound_tx);
                drop(outbound_rx_clone);
                trace!("Reader task exited");
            }
            .instrument(tracing::trace_span!(
                "reader_task",
                spawned_at = %format!("{}:{}", caller.file(), caller.line())
            )),
        );
    }

    {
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
                                    trace!(
                                        "Writing frame to JDC: {}",
                                        frame_summary(frame.header())
                                    );
                                    match writer.write_frame(frame).await {
                                        Ok(()) => {}
                                        Err(NetworkError::SocketClosed) => {
                                            debug!("JDC closed the connection while writing");
                                            outbound_rx.close();
                                            break;
                                        }
                                        Err(e) => {
                                            debug!(error = %e, "Failed to encode or send frame to JDC; terminating connection");
                                            outbound_rx.close();
                                            break;
                                        }
                                    }
                                }
                                Err(_) => {
                                    outbound_rx.close();
                                    trace!("Outbound channel closed");
                                    break;
                                }
                            }
                        }
                    }
                }
                outbound_rx.close();
                inbound_tx_clone.close();
                drop(outbound_rx);
                drop(inbound_tx_clone);
                trace!("Writer task exited");
            }
            .instrument(tracing::trace_span!(
                "writer_task",
                spawned_at = %format!("{}:{}", caller.file(), caller.line())
            )),
        );
    }
}
