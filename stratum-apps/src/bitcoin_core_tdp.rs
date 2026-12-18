//! The connection to Bitcoin Core over IPC that Pool and JDC take their templates from.

use crate::{
    app_state::{ReasonCode, StopHandle},
    task_manager::TaskManager,
};
use async_channel::{Receiver, Sender};
use bitcoin_core_sv2::{CancellationToken, runtime_api::template_distribution_protocol};
use std::{path::PathBuf, sync::Arc, thread::JoinHandle};
use stratum_core::parsers_sv2::TemplateDistributionOwned;
use tracing::{error, info};

#[derive(Clone)]
pub struct BitcoinCoreSv2TDPConfig {
    pub unix_socket_path: PathBuf,
    pub fee_threshold: u64,
    pub min_interval: u8,
    pub max_same_tip_templates: Option<usize>,
    pub incoming_tdp_receiver: Receiver<TemplateDistributionOwned>,
    pub outgoing_tdp_sender: Sender<TemplateDistributionOwned>,
}

/// A connection made by [`connect_to_bitcoin_core`], which lasts until it is closed, until the
/// token it was made with is cancelled, or until Bitcoin Core goes away.
pub struct BitcoinCoreConnection {
    thread: JoinHandle<()>,
    cancellation_token: CancellationToken,
}

impl BitcoinCoreConnection {
    /// Ends the connection and waits for its thread.
    pub async fn close(self) {
        self.cancellation_token.cancel();

        info!("Waiting for BitcoinCoreSv2TDP dedicated thread to shutdown...");
        if self.join().await {
            info!("BitcoinCoreSv2TDP dedicated thread shutdown complete.");
        }
    }

    // Waits for the thread without holding up the runtime meanwhile, and tells whether it ended
    // without a panic.
    async fn join(self) -> bool {
        match tokio::task::spawn_blocking(move || self.thread.join()).await {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                error!("BitcoinCoreSv2TDP dedicated thread error: {e:?}");
                false
            }
            Err(e) => {
                error!("Could not wait for the BitcoinCoreSv2TDP dedicated thread: {e}");
                false
            }
        }
    }
}

// Bitcoin Core went away, unless the connection ended because it was told to.
fn connection_lost(stop_handle: &StopHandle) {
    stop_handle.fail(
        ReasonCode::TemplateProviderUnreachable,
        "Lost the connection to Bitcoin Core",
    );
}

/// Connects to Bitcoin Core and serves the Template Distribution Protocol over that connection
/// on a dedicated thread. Resolves once the connection is made.
///
/// `None` means that the connection could not be made, or that `stop_handle` was cancelled first.
///
/// The connection and `stop_handle` end together: the handle fails with
/// [`ReasonCode::TemplateProviderUnreachable`] when the connection cannot be made or Bitcoin Core
/// goes away, and cancelling it ends the connection.
pub async fn connect_to_bitcoin_core(
    bitcoin_core_config: BitcoinCoreSv2TDPConfig,
    stop_handle: StopHandle,
    task_manager: Arc<TaskManager>,
) -> Option<BitcoinCoreConnection> {
    let bitcoin_core_sv2_token = CancellationToken::new();

    // spawn a task to handle shutdown signals and cancellation token activations
    task_manager.spawn({
        let bitcoin_core_sv2_token = bitcoin_core_sv2_token.clone();
        let stop_handle = stop_handle.clone();
        async move {
            tokio::select! {
                _ = stop_handle.cancelled() => {
                    bitcoin_core_sv2_token.cancel();
                }
                _ = bitcoin_core_sv2_token.cancelled() => connection_lost(&stop_handle),
            }
        }
    });

    let (connected_sender, connected_receiver) = tokio::sync::oneshot::channel::<()>();

    // spawn a dedicated thread to run the BitcoinCoreSv2TDP instance
    // because we're limited to tokio::task::LocalSet due to the use of `capnp` clients on
    // `bitcoin-core-sv2`, which are not `Send`
    let thread = std::thread::spawn({
        let bitcoin_core_sv2_token = bitcoin_core_sv2_token.clone();
        move || {
            // we need a dedicated runtime so we can spawn an async task inside the LocalSet
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    error!("Failed to create Tokio runtime: {:?}", e);
                    stop_handle.fail(ReasonCode::InternalError, e);
                    return;
                }
            };
            let tokio_local_set = tokio::task::LocalSet::new();

            tokio_local_set.block_on(&rt, async move {
                // create a new BitcoinCoreSv2TDP instance
                let mut sv2_bitcoin_core = match template_distribution_protocol::new(
                    &bitcoin_core_config.unix_socket_path,
                    bitcoin_core_config.fee_threshold,
                    bitcoin_core_config.min_interval,
                    bitcoin_core_config.max_same_tip_templates,
                    bitcoin_core_config.incoming_tdp_receiver,
                    bitcoin_core_config.outgoing_tdp_sender,
                    bitcoin_core_sv2_token.clone(),
                )
                .await
                {
                    Ok(sv2_bitcoin_core) => sv2_bitcoin_core,
                    Err(e) => {
                        if e.is_cancelled() {
                            tracing::debug!("BitcoinCoreSv2TDP bootstrap gave way to cancellation");
                        } else {
                            error!("Failed to create BitcoinCoreToSv2: {:?}", e);
                            stop_handle.fail(ReasonCode::TemplateProviderUnreachable, e);
                        }
                        return;
                    }
                };

                // A caller that stopped waiting for the connection does not have to hear of it.
                let _ = connected_sender.send(());

                // run the BitcoinCoreSv2TDP instance, which will block until the cancellation
                // token is activated
                sv2_bitcoin_core.run().await;

                // Reported before the instance closes its channels, which is an error for the
                // component at their other end.
                connection_lost(&stop_handle);
            });
        }
    });

    let connection = BitcoinCoreConnection {
        thread,
        cancellation_token: bitcoin_core_sv2_token,
    };
    match connected_receiver.await {
        Ok(()) => Some(connection),
        // The thread let go of the sender without connecting, and is on its way out.
        Err(_) => {
            connection.join().await;
            None
        }
    }
}
