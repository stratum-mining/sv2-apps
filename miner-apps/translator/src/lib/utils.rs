use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use stratum_apps::{
    key_utils::Secp256k1PublicKey,
    stratum_core::{
        binary_sv2::U256Owned,
        bitcoin::{
            BlockHash, CompactTarget, Target, TxMerkleNode,
            block::{Header, Version},
            hashes::Hash,
        },
        channels_sv2::{
            merkle_root::merkle_root_from_path,
            target::{bytes_to_hex, u256_to_block_hash},
        },
        extensions_sv2::{MAX_USER_IDENTITY_LENGTH, UserIdentity},
        sv1_api::{
            Notify, Submit, json_rpc,
            utils::{HexU32Be, VERSION_ROLLING_MASK},
        },
    },
    utils::types::{ChannelId, DownstreamId},
};

use tracing::{debug, warn};

use crate::error::TproxyErrorKind;

/// Channel ID used to broadcast messages to all downstreams in aggregated mode.
/// This sentinel value distinguishes broadcast from a legitimate channel 0.
pub const AGGREGATED_CHANNEL_ID: ChannelId = u32::MAX;

/// Whether the reconstructed share meets the target advertised for its job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sv1ShareValidationOutcome {
    MeetsTarget(BlockHash),
    DoesNotMeetTarget,
}

/// Validates an SV1 share against the target difficulty and job parameters.
///
/// This function performs complete share validation by:
/// 1. Using the supplied job and its advertised validation parameters
/// 2. Constructing the full extranonce from extranonce1 and extranonce2
/// 3. Calculating the merkle root from the coinbase transaction and merkle path
/// 4. Building the block header with the share's nonce and timestamp
/// 5. Hashing the header and comparing against the target difficulty
///
/// # Arguments
/// * `share` - The SV1 submit message containing the share data
/// * `target` - The target difficulty for this share
/// * `extranonce1` - The first part of the extranonce (from server)
/// * `version_rolling_mask` - Optional mask for version rolling
/// * `job` - The SV1 job advertised to the downstream
///
/// # Returns
/// * `Ok(Sv1ShareValidationOutcome::MeetsTarget(hash))` if the share meets the target
/// * `Ok(Sv1ShareValidationOutcome::DoesNotMeetTarget)` otherwise
/// * `Err(TproxyErrorKind)` if the supplied data cannot form a valid header
pub fn validate_sv1_share(
    share: &Submit,
    target: Target,
    extranonce1: Vec<u8>,
    version_rolling_mask: Option<HexU32Be>,
    job: Notify,
) -> Result<Sv1ShareValidationOutcome, TproxyErrorKind> {
    let mut full_extranonce = vec![];
    full_extranonce.extend_from_slice(extranonce1.as_slice());
    full_extranonce.extend_from_slice(share.extranonce2.0.as_ref());

    let share_version = share.version_bits.map(|vb| vb.0).unwrap_or(job.version.0);
    let mask = version_rolling_mask
        .unwrap_or(HexU32Be(VERSION_ROLLING_MASK))
        .0;
    let version = (job.version.0 & !mask) | (share_version & mask);

    let prev_hash: U256Owned = Vec::<u8>::from(job.prev_hash.clone())
        .try_into()
        .map_err(TproxyErrorKind::BinarySv2)?;

    // calculate the merkle root from:
    // - job coinbase_tx_prefix
    // - full extranonce
    // - job coinbase_tx_suffix
    // - job merkle_path
    let merkle_root: [u8; 32] = merkle_root_from_path(
        job.coinbase1.as_ref(),
        job.coinbase2.as_ref(),
        full_extranonce.as_ref(),
        job.merkle_branch.as_ref(),
    )
    .ok_or(TproxyErrorKind::InvalidMerkleRoot)?;

    // create the header for validation
    let header = Header {
        version: Version::from_consensus(version as i32),
        prev_blockhash: u256_to_block_hash(prev_hash),
        merkle_root: TxMerkleNode::from_byte_array(merkle_root),
        time: share.ntime.0,
        bits: CompactTarget::from_consensus(job.nbits.0),
        nonce: share.nonce.0,
    };

    // convert the header hash to a target type for easy comparison
    let hash = header.block_hash();
    let raw_hash: [u8; 32] = *hash.to_raw_hash().as_ref();
    let hash_as_target = Target::from_le_bytes(raw_hash);

    // print hash_as_target and self.target as human readable hex
    let hash_bytes = hash_as_target.to_be_bytes();
    let target_bytes = target.to_be_bytes();

    debug!(
        "Share validation: hash {} against the SV1 client's target {}",
        bytes_to_hex(&hash_bytes),
        bytes_to_hex(&target_bytes),
    );
    // check if the share hash meets the downstream target
    if hash_as_target < target {
        return Ok(Sv1ShareValidationOutcome::MeetsTarget(hash));
    }

    Ok(Sv1ShareValidationOutcome::DoesNotMeetTarget)
}

/// Tracks the state of the single upstream extended channel in aggregated mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregatedState {
    /// No upstream channel has been opened yet.
    NoChannel = 0,
    /// An `OpenExtendedMiningChannel` has been sent and we are waiting for the success response.
    Pending = 1,
    /// The upstream channel is open and ready to accept new downstream connections directly.
    Connected = 2,
}

/// Atomic wrapper around `UpstreamState` for lock-free state transitions.
#[derive(Clone, Debug)]
pub struct AtomicAggregatedState {
    inner: Arc<AtomicU8>,
}

impl AtomicAggregatedState {
    pub fn new(state: AggregatedState) -> Self {
        Self {
            inner: Arc::new(AtomicU8::new(state as u8)),
        }
    }

    pub fn get(&self) -> AggregatedState {
        match self.inner.load(Ordering::SeqCst) {
            0 => AggregatedState::NoChannel,
            1 => AggregatedState::Pending,
            2 => AggregatedState::Connected,
            v => panic!("Invalid UpstreamState value: {v}"),
        }
    }

    pub fn set(&self, state: AggregatedState) {
        self.inner.store(state as u8, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
pub struct UpstreamEntry {
    /// Upstream host — can be an IP address or a hostname (resolved at connection time).
    pub host: String,
    pub port: u16,
    pub authority_pubkey: Secp256k1PublicKey,
    pub user_identity: String,
}

impl std::fmt::Display for UpstreamEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// A reconnect the upstream asked for, with the endpoint to connect to.
#[derive(Clone, Debug)]
pub enum ReconnectRequest {
    /// Redirect to another endpoint authenticated by the same pool authority.
    Redirect(UpstreamEntry),
    /// Reconnect to the current upstream, to negotiate extensions again after the endpoint of one
    /// of its channels changed.
    EndpointChanged {
        channel_id: ChannelId,
        upstream: UpstreamEntry,
    },
}

impl ReconnectRequest {
    /// The endpoint to connect to.
    pub fn upstream(&self) -> &UpstreamEntry {
        match self {
            Self::Redirect(upstream) | Self::EndpointChanged { upstream, .. } => upstream,
        }
    }

    /// Consumes the request and returns the endpoint to connect to.
    pub fn into_upstream(self) -> UpstreamEntry {
        match self {
            Self::Redirect(upstream) | Self::EndpointChanged { upstream, .. } => upstream,
        }
    }
}

impl std::fmt::Display for ReconnectRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Redirect(upstream) => write!(
                f,
                "upstream requested a reconnect to {}:{}",
                upstream.host, upstream.port
            ),
            Self::EndpointChanged {
                channel_id,
                upstream,
            } => write!(
                f,
                "upstream changed the endpoint of channel {channel_id}; extensions must be negotiated again with {}:{}",
                upstream.host, upstream.port
            ),
        }
    }
}

/// Defines the operational mode for Translator Proxy.
///
/// It can operate in two different modes that affect how Sv1
/// downstream connections are mapped to the upstream Sv2 channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TproxyMode {
    /// All Sv1 downstream connections share a single extended Sv2 channel.
    /// This mode uses extranonce_prefix allocation to distinguish between
    /// different downstream miners while presenting them as a single entity
    /// to the upstream server. This is more efficient for pools with many
    /// miners.
    Aggregated,
    /// Each Sv1 downstream connection gets its own dedicated extended Sv2 channel.
    /// This mode provides complete isolation between downstream connections
    /// but may be less efficient for large numbers of miners.
    NonAggregated,
}

impl From<bool> for TproxyMode {
    fn from(value: bool) -> Self {
        if value {
            return TproxyMode::Aggregated;
        }
        TproxyMode::NonAggregated
    }
}

impl TproxyMode {
    pub(crate) fn is_aggregated(self) -> bool {
        TproxyMode::Aggregated == self
    }

    pub(crate) fn is_non_aggregated(self) -> bool {
        TproxyMode::NonAggregated == self
    }
}

/// Messages sent from downstream handling logic to the SV1 server.
///
/// This enum defines the types of messages that downstream connections can send
/// to the central SV1 server for processing and forwarding to upstream.
#[derive(Debug)]
pub enum DownstreamMessages {
    /// Represents a submitted share from a downstream miner,
    /// wrapped with the relevant channel ID.
    SubmitShares(SubmitShareWithChannelId),
    /// Request to open an extended mining channel for a downstream that just sent its first
    /// message.
    OpenChannel(DownstreamId), // downstream_id
}

/// A wrapper around a `mining.submit` message with additional channel information.
///
/// This struct contains all the necessary information to process a share submission
/// from an SV1 miner, including the share data itself and metadata needed for
/// proper routing and validation.
#[derive(Debug, Clone)]
pub struct SubmitShareWithChannelId {
    /// The SV2 channel ID this share belongs to
    pub channel_id: ChannelId,
    /// The downstream connection ID that submitted this share
    pub downstream_id: DownstreamId,
    /// The actual SV1 share submission data
    pub share: Submit,
    /// The complete extranonce used for this share
    pub extranonce: Vec<u8>,
    /// The length of the extranonce2 field
    pub extranonce2_len: usize,
    /// Optional version rolling mask for the share
    pub version_rolling_mask: Option<HexU32Be>,
    /// The version field from the job, used for validation
    pub job_version: Option<u32>,
}

/// Delimiter used to separate original job ID from keepalive mutation counter.
/// Format: `{original_job_id}#{counter}`
pub(crate) const KEEPALIVE_JOB_ID_DELIMITER: char = '#';

/// Names a channel in the `TRACE` lines for messages tProxy's components pass to each other.
///
/// [`AGGREGATED_CHANNEL_ID`] is not a channel of its own: it stands for every SV1 client on the
/// aggregated SV2 channel. Any other ID is named as plain "channel", because in aggregated mode it
/// is one of tProxy's per-client channels, not a channel the SV2 server knows.
pub(crate) fn channel_label(channel_id: ChannelId) -> String {
    if channel_id == AGGREGATED_CHANNEL_ID {
        "the aggregated SV2 channel".to_string()
    } else {
        format!("channel {channel_id}")
    }
}

/// Renders an SV1 message as the single line of JSON that goes on the wire, for `DEBUG` lines.
///
/// Only for messages tProxy sends: a client's `mining.authorize` carries its password.
pub(crate) fn sv1_message_json(message: &json_rpc::Message) -> String {
    serde_json::to_string(message).unwrap_or_else(|_| message.to_string())
}

/// Derives the SV1 worker name from the full `mining.authorize` username.
pub(crate) fn sv1_worker_name_from_sv1_username(sv1_username: &str) -> &str {
    sv1_username
        .split_once('.')
        .map(|(_, worker_name)| worker_name)
        .filter(|worker_name| !worker_name.is_empty())
        .unwrap_or(sv1_username)
}

/// Formats the user identity used by the single upstream channel in aggregated mode.
pub(crate) fn aggregated_upstream_user_identity(user_identity: &str) -> String {
    if user_identity.starts_with("sri/") {
        user_identity.to_string()
    } else if let Some((account, _)) = user_identity.split_once('.') {
        format!("{account}.translator-proxy")
    } else {
        format!("{user_identity}.translator-proxy")
    }
}

/// Builds the TLV `UserIdentity` used by extension 0x0002 from an SV1 worker name.
///
/// This is intentionally TLV-specific: the full SV1 username and derived worker
/// name stay unmodified in translator state, and they are only adapted when
/// extension 0x0002 has been negotiated and the wire TLV is being built.
///
/// The TLV value holds at most 32 bytes of printable ASCII (`0x20` to `0x7E`), while an SV1
/// worker name is any string the miner sends. Every character outside that range is replaced
/// by `?`, and the result is truncated to 32 bytes, so that no SV1 worker name can keep its
/// shares from being submitted. Worker names that only differ in replaced characters, or past
/// the truncation point, reach the upstream as the same `user_identity`.
///
/// This runs for every share, and so does the warning about an adapted worker name.
pub(crate) fn tlv_user_identity_from_sv1_worker_name(
    sv1_worker_name: &str,
) -> Result<UserIdentity, TproxyErrorKind> {
    let mut tlv_user_identity: String = sv1_worker_name
        .chars()
        .map(|c| if matches!(c, ' '..='~') { c } else { '?' })
        .collect();
    // Only ASCII is left, so any byte offset is a character boundary.
    tlv_user_identity.truncate(MAX_USER_IDENTITY_LENGTH);
    if tlv_user_identity != sv1_worker_name {
        warn!(
            worker_name = %sv1_worker_name.escape_debug(),
            max_len = MAX_USER_IDENTITY_LENGTH,
            tlv_user_identity = %tlv_user_identity,
            "SV1 worker name is not printable ASCII within maximum length: adapting for extension 0x0002",
        );
    }

    UserIdentity::new(&tlv_user_identity)
        .map_err(|_| TproxyErrorKind::InvalidUserIdentity(tlv_user_identity))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_sv1_worker_name_from_first_dot() {
        assert_eq!(
            sv1_worker_name_from_sv1_username("account.worker1"),
            "worker1"
        );
        assert_eq!(sv1_worker_name_from_sv1_username("worker1"), "worker1");
        assert_eq!(sv1_worker_name_from_sv1_username("addr.rig.01"), "rig.01");
        assert_eq!(sv1_worker_name_from_sv1_username("account."), "account.");
    }

    #[test]
    fn formats_aggregated_upstream_user_identity() {
        assert_eq!(
            aggregated_upstream_user_identity("account.miner1"),
            "account.translator-proxy"
        );
        assert_eq!(
            aggregated_upstream_user_identity("account"),
            "account.translator-proxy"
        );
        assert_eq!(
            aggregated_upstream_user_identity("sri/solo/addr/worker"),
            "sri/solo/addr/worker"
        );
    }

    #[test]
    fn adapts_sv1_worker_name_to_tlv_user_identity() {
        let long = "a".repeat(MAX_USER_IDENTITY_LENGTH + 1);
        let cyrillic = format!("{}{}", "ж".repeat(7), "a".repeat(19));
        for (worker_name, expected) in [
            ("worker 1~", "worker 1~"),
            ("wörker\t1", "w?rker?1"),
            ("a\x1fb\x7fc", "a?b?c"),
            // 33 bytes, 26 characters: nothing is lost to truncation.
            (cyrillic.as_str(), "???????aaaaaaaaaaaaaaaaaaa"),
            (long.as_str(), &long[..MAX_USER_IDENTITY_LENGTH]),
        ] {
            let tlv_user_identity = tlv_user_identity_from_sv1_worker_name(worker_name).unwrap();
            assert_eq!(tlv_user_identity.as_str(), expected);
        }
    }
}
