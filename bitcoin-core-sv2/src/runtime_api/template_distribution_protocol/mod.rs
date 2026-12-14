//! Version-agnostic Template Distribution Protocol runtime API.
//!
//! This module exposes a runtime handle that sits between Sv2 TDP message channels and the
//! selected Bitcoin Core IPC backend.
//!
//! From the caller perspective, the runtime:
//! - consumes incoming [`stratum_core::parsers_sv2::TemplateDistribution`] messages (for example
//!   `CoinbaseOutputConstraints`, `RequestTransactionData`, and `SubmitSolution`);
//! - emits outgoing [`stratum_core::parsers_sv2::TemplateDistribution`] messages (`NewTemplate`,
//!   `SetNewPrevHash`, and transaction-data responses).
//!
//! `fee_threshold` controls template refreshes driven by mempool fee deltas, while `min_interval`
//! enforces a minimum spacing between mempool-driven template updates. Chain tip updates are never
//! throttled: while inside the `min_interval` window, `waitNext` requests are issued with
//! `fee_threshold = MAX_MONEY` so Bitcoin Core only wakes the monitor for a chain tip change.

use crate::{
    runtime_api::{
        BitcoinCoreSv2Error, BitcoinCoreSv2Protocol, BitcoinCoreVersion, detect_version,
    },
    unix_capnp::{v30x, v31x, v32x},
};
use async_channel::{Receiver, Sender};
use std::path::Path;
use stratum_core::parsers_sv2::TemplateDistributionOwned;
pub use tokio_util::sync::CancellationToken;

/// Version-agnostic TDP runtime handle.
///
/// Instances are created with [`new`], which selects the concrete backend for the
/// [`BitcoinCoreVersion`] of the node it connects to.
pub enum BitcoinCoreSv2TDP {
    V30X(v30x::template_distribution_protocol::BitcoinCoreSv2TDP),
    V31X(v31x::template_distribution_protocol::BitcoinCoreSv2TDP),
    V32X(v32x::template_distribution_protocol::BitcoinCoreSv2TDP),
}

impl BitcoinCoreSv2TDP {
    pub async fn run(&mut self) {
        match self {
            Self::V30X(runtime) => runtime.run().await,
            Self::V31X(runtime) => runtime.run().await,
            Self::V32X(runtime) => runtime.run().await,
        }
    }
}

pub type BitcoinCoreSv2TDPError = BitcoinCoreSv2Error;

/// Builds a version-agnostic TDP runtime for the Bitcoin Core major version that
/// [`detect_version`] finds behind the socket.
///
/// `max_same_tip_templates` is how many templates to retain at one chain tip, which a caller sizes
/// from whatever it may still name in a later request. `None` leaves the runtime on its default.
#[allow(clippy::too_many_arguments)]
pub async fn new<P>(
    bitcoin_core_unix_socket_path: P,
    fee_threshold: u64,
    min_interval: u8,
    max_same_tip_templates: Option<usize>,
    incoming_messages: Receiver<TemplateDistributionOwned>,
    outgoing_messages: Sender<TemplateDistributionOwned>,
    global_cancellation_token: CancellationToken,
) -> Result<BitcoinCoreSv2TDP, BitcoinCoreSv2TDPError>
where
    P: AsRef<Path>,
{
    let version = detect_version(
        bitcoin_core_unix_socket_path.as_ref(),
        &global_cancellation_token,
    )
    .await?;

    match version {
        BitcoinCoreVersion::V30X => v30x::template_distribution_protocol::BitcoinCoreSv2TDP::new(
            bitcoin_core_unix_socket_path,
            fee_threshold,
            min_interval,
            max_same_tip_templates,
            incoming_messages,
            outgoing_messages,
            global_cancellation_token,
        )
        .await
        .map(BitcoinCoreSv2TDP::V30X)
        .map_err(|error| match error {
            v30x::template_distribution_protocol::error::BitcoinCoreSv2TDPError::BootstrapCancelled => BitcoinCoreSv2TDPError::Cancelled {
                version,
                protocol: BitcoinCoreSv2Protocol::TDP,
            },
            error => BitcoinCoreSv2TDPError::initialization(version, BitcoinCoreSv2Protocol::TDP, error),
        }),
        BitcoinCoreVersion::V31X => v31x::template_distribution_protocol::BitcoinCoreSv2TDP::new(
            bitcoin_core_unix_socket_path,
            fee_threshold,
            min_interval,
            max_same_tip_templates,
            incoming_messages,
            outgoing_messages,
            global_cancellation_token,
        )
        .await
        .map(BitcoinCoreSv2TDP::V31X)
        .map_err(|error| match error {
            v31x::template_distribution_protocol::error::BitcoinCoreSv2TDPError::BootstrapCancelled => BitcoinCoreSv2TDPError::Cancelled {
                version,
                protocol: BitcoinCoreSv2Protocol::TDP,
            },
            error => BitcoinCoreSv2TDPError::initialization(version, BitcoinCoreSv2Protocol::TDP, error),
        }),
        BitcoinCoreVersion::V32X => v32x::template_distribution_protocol::BitcoinCoreSv2TDP::new(
            bitcoin_core_unix_socket_path,
            fee_threshold,
            min_interval,
            max_same_tip_templates,
            incoming_messages,
            outgoing_messages,
            global_cancellation_token,
        )
        .await
        .map(BitcoinCoreSv2TDP::V32X)
        .map_err(|error| match error {
            v32x::template_distribution_protocol::error::BitcoinCoreSv2TDPError::BootstrapCancelled => BitcoinCoreSv2TDPError::Cancelled {
                version,
                protocol: BitcoinCoreSv2Protocol::TDP,
            },
            error => BitcoinCoreSv2TDPError::initialization(version, BitcoinCoreSv2Protocol::TDP, error),
        }),
    }
}
