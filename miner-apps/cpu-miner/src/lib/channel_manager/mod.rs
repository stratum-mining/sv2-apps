//! Channel and group state for one connection, and the handling of every mining message.
//!
//! Every channel belongs to a group (sv2-spec 5.2.3). A message addressed to a group id fans
//! out to that group's members; one addressed to a channel id reaches that channel alone.

use crate::miner::format_number_with_underscores;
use std::collections::HashMap;
use stratum_apps::{
    stratum_core::{
        channels_sv2::client::group::GroupChannel,
        mining_sv2::{OpenExtendedMiningChannelOwned, OpenStandardMiningChannelOwned},
        parsers_sv2::MiningOwned,
    },
    utils::types::{Message, OutboundFrame},
};

use crate::miner::{extended::ExtendedChannelMiner, standard::StandardChannelMiner};

use crate::error::CpuMinerSv2Error;
use tokio_util::sync::CancellationToken;

use tracing::info;

mod mining_message_handler;

/// Owns the open channels, their group membership and the mining task behind each channel.
pub struct ChannelManager {
    user_identity: String,
    nominal_hashrate_per_channel: f32,
    single_submit: bool,
    cpu_usage_percent: u64,
    requires_standard_jobs: bool,
    extended_channels: HashMap<u32, ExtendedChannelMiner>,
    standard_channels: HashMap<u32, StandardChannelMiner>,
    group_channels: HashMap<u32, GroupChannel>,
    upstream_sender: async_channel::Sender<OutboundFrame>,
    cancellation_token: CancellationToken,
}

impl ChannelManager {
    pub fn new(
        user_identity: String,
        nominal_hashrate_per_channel: f32,
        single_submit: bool,
        cpu_usage_percent: u64,
        requires_standard_jobs: bool,
        upstream_sender: async_channel::Sender<OutboundFrame>,
        cancellation_token: CancellationToken,
    ) -> Self {
        Self {
            user_identity,
            nominal_hashrate_per_channel,
            single_submit,
            cpu_usage_percent,
            requires_standard_jobs,
            extended_channels: HashMap::new(),
            standard_channels: HashMap::new(),
            group_channels: HashMap::new(),
            upstream_sender,
            cancellation_token,
        }
    }

    /// Requests `n_standard_channels` standard and `n_extended_channels` extended channels,
    /// each advertising this miner's per-channel hashrate scaled by
    /// `nominal_hashrate_multiplier`. The channels themselves are created with the unscaled
    /// figure once the mining server answers with `OpenMiningChannel.Success`.
    pub async fn open_channels(
        &mut self,
        n_standard_channels: u8,
        n_extended_channels: u8,
        nominal_hashrate_multiplier: f32,
    ) -> Result<(), CpuMinerSv2Error> {
        let advertised_hashrate_per_channel =
            self.nominal_hashrate_per_channel * nominal_hashrate_multiplier;

        for i in 0..n_standard_channels {
            info!(
                "Sending OpenStandardMiningChannel with nominal hashrate: {} H/s",
                format_number_with_underscores(advertised_hashrate_per_channel as u64)
            );
            let open_standard_mining_channel = OpenStandardMiningChannelOwned {
                request_id: i as u32,
                user_identity: self
                    .user_identity
                    .clone()
                    .try_into()
                    .expect("user_identity checked at config load"),
                nominal_hash_rate: advertised_hashrate_per_channel,
                max_target: [0xFF_u8; 32].into(), // allow maximum possible target
            };
            let frame = OutboundFrame::from_message(Message::Mining(
                MiningOwned::OpenStandardMiningChannel(open_standard_mining_channel),
            ))?;
            self.upstream_sender.send(frame).await?;
        }

        for i in 0..n_extended_channels {
            info!(
                "Sending OpenExtendedMiningChannel with nominal hashrate: {} H/s",
                format_number_with_underscores(advertised_hashrate_per_channel as u64)
            );
            let open_extended_mining_channel = OpenExtendedMiningChannelOwned {
                request_id: i as u32 + n_standard_channels as u32,
                user_identity: self
                    .user_identity
                    .clone()
                    .try_into()
                    .expect("user_identity checked at config load"),
                nominal_hash_rate: advertised_hashrate_per_channel,
                max_target: [0xFF_u8; 32].into(), // allow maximum possible target
                // no extranonce rolling to avoid merkle root calculation overhead
                min_extranonce_size: 0,
            };
            let frame = OutboundFrame::from_message(Message::Mining(
                MiningOwned::OpenExtendedMiningChannel(open_extended_mining_channel),
            ))?;
            self.upstream_sender.send(frame).await?;
        }

        Ok(())
    }
}
