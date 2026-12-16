//! The connection to Bitcoin Core over IPC that Pool and JDC take their templates from.

use crate::{app_state::ReasonCode, mining_run::MiningRun};
use async_channel::{Receiver, Sender};
use bitcoin_core_sv2::runtime_api::template_distribution_protocol;
use std::{path::PathBuf, thread::JoinHandle};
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

// Bitcoin Core went away, unless the connection ended because it was told to.
fn connection_lost(mining_run: &MiningRun) {
    mining_run.fail(
        ReasonCode::TemplateProviderUnreachable,
        "Lost the connection to Bitcoin Core",
    );
}

// Waits for the thread of a connection without holding up the runtime meanwhile.
async fn join(thread: JoinHandle<()>) {
    info!("Waiting for BitcoinCoreSv2TDP dedicated thread to shutdown...");
    match tokio::task::spawn_blocking(move || thread.join()).await {
        Ok(Ok(())) => info!("BitcoinCoreSv2TDP dedicated thread shutdown complete."),
        Ok(Err(e)) => error!("BitcoinCoreSv2TDP dedicated thread error: {e:?}"),
        Err(e) => error!("Could not wait for the BitcoinCoreSv2TDP dedicated thread: {e}"),
    }
}

/// Connects to Bitcoin Core and serves the Template Distribution Protocol over that connection
/// on a dedicated thread. Resolves once the connection is made, and tells whether it was: it was
/// not if Bitcoin Core could not be reached, or if `mining_run` was stopped first.
///
/// The connection and `mining_run` end together: the run fails with
/// [`ReasonCode::TemplateProviderUnreachable`] when the connection cannot be made or Bitcoin Core
/// goes away, and stopping the run ends the connection. A task of the run then waits for the
/// thread, so whoever finishes the run waits for the connection to be gone too.
pub async fn connect_to_bitcoin_core(
    bitcoin_core_config: BitcoinCoreSv2TDPConfig,
    mining_run: MiningRun,
) -> bool {
    // Stopping the run ends the connection, as it cancels this child of its token.
    let bitcoin_core_sv2_token = mining_run.child_token();
    let (connected_sender, connected_receiver) = tokio::sync::oneshot::channel::<()>();

    // spawn a dedicated thread to run the BitcoinCoreSv2TDP instance
    // because we're limited to tokio::task::LocalSet due to the use of `capnp` clients on
    // `bitcoin-core-sv2`, which are not `Send`
    let thread = std::thread::spawn({
        let bitcoin_core_sv2_token = bitcoin_core_sv2_token.clone();
        let mining_run = mining_run.clone();
        move || {
            // we need a dedicated runtime so we can spawn an async task inside the LocalSet
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    error!("Failed to create Tokio runtime: {:?}", e);
                    mining_run.fail(ReasonCode::InternalError, e);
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
                            mining_run.fail(ReasonCode::TemplateProviderUnreachable, e);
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
                connection_lost(&mining_run);
            });
        }
    });

    // Stops the run when the connection ends on its own. Either way the thread is on its way out
    // by then, and is waited for.
    mining_run.clone().spawn(async move {
        bitcoin_core_sv2_token.cancelled().await;
        connection_lost(&mining_run);
        join(thread).await;
    });

    // The thread lets go of the sender without sending when it could not connect.
    connected_receiver.await.is_ok()
}
