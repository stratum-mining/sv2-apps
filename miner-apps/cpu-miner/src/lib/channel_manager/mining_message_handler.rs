//! Mining messages from the server, routed by the id they carry: a group id reaches every
//! member of that group, a channel id reaches that channel alone. An error returned here ends
//! the connection; a problem with a single channel is logged and that channel skipped.

use super::ChannelManager;
use crate::{
    error::CpuMinerSv2Error,
    miner::{extended::ExtendedChannelMiner, standard::StandardChannelMiner},
};
use stratum_apps::stratum_core::{
    bitcoin::Target,
    channels_sv2::{
        client::{extended::ExtendedChannel, group::GroupChannel, standard::StandardChannel},
        extranonce_manager::ExtranoncePrefix,
    },
    handlers_sv2::{HandleMiningMessagesFromServerOwnedAsync, HandlerErrorType},
    mining_sv2::{
        CloseChannelOwned, MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS, NewExtendedMiningJobOwned, NewMiningJobOwned,
        OpenExtendedMiningChannelSuccessOwned, OpenMiningChannelErrorOwned,
        OpenStandardMiningChannelSuccessOwned, SetCustomMiningJobErrorOwned,
        SetCustomMiningJobSuccessOwned, SetExtranoncePrefixOwned, SetGroupChannelOwned,
        SetNewPrevHashOwned, SetTargetOwned, SubmitSharesErrorOwned, SubmitSharesSuccessOwned,
        UpdateChannelErrorOwned,
    },
    parsers_sv2::Tlv,
};
use tracing::{debug, error, info};

impl ChannelManager {
    /// Channels addressed by a server message: the members of `channel_id` when it names a
    /// group, otherwise `channel_id` itself. Group and channel ids share one namespace per
    /// connection (spec 5.2.3), so the lookup is unambiguous.
    fn addressed_channels(&self, channel_id: u32) -> Vec<u32> {
        match self.group_channels.get(&channel_id) {
            Some(group) => group.get_channel_ids().copied().collect(),
            None => vec![channel_id],
        }
    }

    /// Full extranonce size of an open channel, which every member of a group must share.
    fn full_extranonce_size(&self, channel_id: u32) -> Result<Option<usize>, CpuMinerSv2Error> {
        if let Some(standard_miner) = self.standard_channels.get(&channel_id) {
            return Ok(Some(standard_miner.full_extranonce_size()?));
        }
        if let Some(extended_miner) = self.extended_channels.get(&channel_id) {
            return Ok(Some(extended_miner.full_extranonce_size()?));
        }
        Ok(None)
    }

    /// Gives every group the full extranonce size of its channels, once they all share one.
    ///
    /// The mining server sends each channel of a group its own `SetExtranoncePrefix`, so their
    /// sizes can differ for a while. Until they agree, a group keeps the size it has. They can
    /// come to agree when a channel takes a new prefix, closes or is moved to another group, so
    /// this runs after each of those.
    fn sync_group_extranonce_sizes(&mut self) -> Result<(), CpuMinerSv2Error> {
        let mut agreed_sizes = Vec::new();
        for (group_channel_id, group) in &self.group_channels {
            let mut sizes = Vec::new();
            for channel_id in group.get_channel_ids() {
                sizes.push(self.full_extranonce_size(*channel_id)?);
            }
            if let Some(Some(size)) = sizes.first().copied()
                && group.get_full_extranonce_size() != Some(size)
                && sizes.iter().all(|other| *other == Some(size))
            {
                agreed_sizes.push((*group_channel_id, size));
            }
        }
        for (group_channel_id, size) in agreed_sizes {
            if let Some(group) = self.group_channels.get_mut(&group_channel_id) {
                group.set_full_extranonce_size(size);
            }
        }
        Ok(())
    }

    /// Records a newly opened channel as a member of its group, creating the group on first use.
    ///
    /// Returns `true` when the channel is now a member and opening it may proceed. Returns
    /// `false` when the channel cannot be used on this connection: its ids collide with ids
    /// already in use (group and channel ids share one namespace, spec 5.2.3) or its full
    /// extranonce size differs from the group's (spec 5.2.3). The reason is logged here, so the
    /// caller only has to drop the OpenMiningChannel.Success it was handling.
    fn join_group(
        &mut self,
        channel_id: u32,
        group_channel_id: u32,
        full_extranonce_size: usize,
    ) -> bool {
        let reinterprets_channel = self.standard_channels.contains_key(&group_channel_id)
            || self.extended_channels.contains_key(&group_channel_id);
        if reinterprets_channel
            || channel_id == group_channel_id
            || self.group_channels.contains_key(&channel_id)
        {
            error!(
                "Channel ID: {} and Group Channel ID: {} collide with ids already in use on this connection",
                channel_id, group_channel_id
            );
            return false;
        }

        let group = self
            .group_channels
            .entry(group_channel_id)
            .or_insert_with(|| GroupChannel::new(group_channel_id));
        match group.add_channel_id(channel_id, full_extranonce_size) {
            Ok(()) => true,
            Err(e) => {
                error!(
                    "Channel ID: {} cannot join Group Channel ID: {}: {:?}",
                    channel_id, group_channel_id, e
                );
                self.group_channels.retain(|_, group| !group.is_empty());
                false
            }
        }
    }
}

impl HandleMiningMessagesFromServerOwnedAsync for ChannelManager {
    type Error = CpuMinerSv2Error;

    fn get_negotiated_extensions_with_server(
        &self,
        _server_id: Option<usize>,
    ) -> Result<Vec<u16>, Self::Error> {
        Ok(vec![])
    }

    async fn handle_open_standard_mining_channel_success(
        &mut self,
        _server_id: Option<usize>,
        open_standard_mining_channel_success: OpenStandardMiningChannelSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!(
            "Received OpenStandardMiningChannel.Success: {}",
            open_standard_mining_channel_success
        );

        let extranonce_prefix = match ExtranoncePrefix::from_wire(
            open_standard_mining_channel_success
                .extranonce_prefix
                .to_owned_bytes(),
        ) {
            Ok(extranonce_prefix) => extranonce_prefix,
            Err(e) => {
                error!(
                    "Invalid extranonce_prefix in OpenStandardMiningChannel.Success: {:?}",
                    e
                );
                return Ok(());
            }
        };

        let standard_channel = match StandardChannel::new(
            open_standard_mining_channel_success.channel_id,
            self.user_identity.clone(),
            extranonce_prefix,
            Target::from_le_bytes(open_standard_mining_channel_success.target.to_array()),
            self.nominal_hashrate_per_channel,
            None,
        ) {
            Ok(standard_channel) => standard_channel,
            Err(e) => {
                error!("Failed to create Standard Channel: {:?}", e);
                return Ok(());
            }
        };

        debug!("Created new Standard Channel: {:?}", standard_channel);

        if !self.join_group(
            open_standard_mining_channel_success.channel_id,
            open_standard_mining_channel_success.group_channel_id,
            open_standard_mining_channel_success.extranonce_prefix.len(),
        ) {
            return Ok(());
        }

        self.standard_channels.insert(
            open_standard_mining_channel_success.channel_id,
            StandardChannelMiner::new(
                standard_channel,
                self.cpu_usage_percent,
                self.single_submit,
                self.upstream_sender.clone(),
                self.cancellation_token.clone(),
            ),
        );

        Ok(())
    }

    async fn handle_open_extended_mining_channel_success(
        &mut self,
        _server_id: Option<usize>,
        open_extended_mining_channel_success: OpenExtendedMiningChannelSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!(
            "Received OpenExtendedMiningChannel.Success: {}",
            open_extended_mining_channel_success
        );

        let extranonce_prefix = match ExtranoncePrefix::from_wire(
            open_extended_mining_channel_success
                .extranonce_prefix
                .to_owned_bytes(),
        ) {
            Ok(extranonce_prefix) => extranonce_prefix,
            Err(e) => {
                error!(
                    "Invalid extranonce_prefix in OpenExtendedMiningChannel.Success: {:?}",
                    e
                );
                return Ok(());
            }
        };

        let extended_channel = match ExtendedChannel::new(
            open_extended_mining_channel_success.channel_id,
            self.user_identity.clone(),
            extranonce_prefix,
            Target::from_le_bytes(open_extended_mining_channel_success.target.to_array()),
            self.nominal_hashrate_per_channel,
            true,
            open_extended_mining_channel_success.extranonce_size,
            None,
        ) {
            Ok(extended_channel) => extended_channel,
            Err(e) => {
                error!("Failed to create Extended Channel: {:?}", e);
                return Ok(());
            }
        };

        debug!("Created new Extended Channel: {:?}", extended_channel);

        if !self.join_group(
            open_extended_mining_channel_success.channel_id,
            open_extended_mining_channel_success.group_channel_id,
            open_extended_mining_channel_success.extranonce_prefix.len()
                + open_extended_mining_channel_success.extranonce_size as usize,
        ) {
            return Ok(());
        }

        self.extended_channels.insert(
            open_extended_mining_channel_success.channel_id,
            ExtendedChannelMiner::new(
                extended_channel,
                self.cpu_usage_percent,
                self.single_submit,
                self.upstream_sender.clone(),
                self.cancellation_token.clone(),
            ),
        );

        Ok(())
    }

    async fn handle_open_mining_channel_error(
        &mut self,
        _server_id: Option<usize>,
        open_standard_mining_channel_error: OpenMiningChannelErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!(
            "Received OpenMiningChannel.Error: {}",
            open_standard_mining_channel_error
        );
        Ok(())
    }

    async fn handle_update_channel_error(
        &mut self,
        _server_id: Option<usize>,
        update_channel_error: UpdateChannelErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received UpdateChannel.Error: {}", update_channel_error);
        Ok(())
    }

    async fn handle_close_channel(
        &mut self,
        _server_id: Option<usize>,
        close_channel: CloseChannelOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received CloseChannel: {}", close_channel);

        for channel_id in self.addressed_channels(close_channel.channel_id) {
            if self.standard_channels.remove(&channel_id).is_some() {
                info!("Removed Standard Channel with ID: {}", channel_id);
            } else if self.extended_channels.remove(&channel_id).is_some() {
                info!("Removed Extended Channel with ID: {}", channel_id);
            } else {
                error!(
                    "Channel with ID: {} not found, ignoring CloseChannel.",
                    channel_id
                );
                continue;
            }
            for group in self.group_channels.values_mut() {
                group.remove_channel_id(channel_id);
            }
        }
        self.group_channels.retain(|_, group| !group.is_empty());

        self.sync_group_extranonce_sizes()
    }

    async fn handle_set_extranonce_prefix(
        &mut self,
        _server_id: Option<usize>,
        set_extranonce_prefix: SetExtranoncePrefixOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("received SetExtranoncePrefix: {}", set_extranonce_prefix);

        // ExtranoncePrefix is not Clone, so mint one per branch from the wire bytes
        let extranonce_prefix_bytes = set_extranonce_prefix.extranonce_prefix.to_owned_bytes();
        let extranonce_prefix = match ExtranoncePrefix::from_wire(extranonce_prefix_bytes.clone()) {
            Ok(extranonce_prefix) => extranonce_prefix,
            Err(e) => {
                error!("Invalid extranonce_prefix in SetExtranoncePrefix: {:?}", e);
                return Ok(());
            }
        };

        let has_standard_channel = self
            .standard_channels
            .contains_key(&set_extranonce_prefix.channel_id);
        let has_extended_channel = self
            .extended_channels
            .contains_key(&set_extranonce_prefix.channel_id);

        if has_standard_channel {
            let standard_channel = self
                .standard_channels
                .get_mut(&set_extranonce_prefix.channel_id)
                .expect("channel id must exist");

            match standard_channel.set_extranonce_prefix(extranonce_prefix) {
                Ok(()) => {
                    info!(
                        "updated standard channel with id: {}, new extranonce prefix: {}",
                        set_extranonce_prefix.channel_id, set_extranonce_prefix.extranonce_prefix
                    );
                }
                Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                Err(e) => {
                    error!(
                        "failed to set new extranonce prefix for standard channel with id: {}, error: {:?}",
                        set_extranonce_prefix.channel_id, e
                    );
                }
            };
        }

        if has_extended_channel {
            let extended_channel = self
                .extended_channels
                .get_mut(&set_extranonce_prefix.channel_id)
                .expect("channel id must exist");

            let extranonce_prefix =
                match ExtranoncePrefix::from_wire(extranonce_prefix_bytes.clone()) {
                    Ok(extranonce_prefix) => extranonce_prefix,
                    Err(e) => {
                        error!("Invalid extranonce_prefix in SetExtranoncePrefix: {:?}", e);
                        return Ok(());
                    }
                };

            match extended_channel.set_extranonce_prefix(extranonce_prefix) {
                Ok(()) => {
                    info!(
                        "updated extended channel with id: {}, new extranonce prefix: {}",
                        set_extranonce_prefix.channel_id, set_extranonce_prefix.extranonce_prefix
                    );
                }
                Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                Err(e) => {
                    error!(
                        "failed to set new extranonce prefix for extended channel with id: {}, error: {:?}",
                        set_extranonce_prefix.channel_id, e
                    );
                }
            }
        }

        if !has_standard_channel && !has_extended_channel {
            error!(
                "Channel with ID: {} not found, ignoring SetExtranoncePrefix.",
                set_extranonce_prefix.channel_id
            );
        }

        self.sync_group_extranonce_sizes()
    }

    async fn handle_submit_shares_success(
        &mut self,
        _server_id: Option<usize>,
        submit_shares_success: SubmitSharesSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("received SubmitShares.Success: {}", submit_shares_success);

        let channel_id = submit_shares_success.channel_id;
        let acknowledgement =
            if let Some(standard_channel) = self.standard_channels.get_mut(&channel_id) {
                Some(standard_channel.on_share_acknowledgement(
                    submit_shares_success.new_submits_accepted_count,
                    submit_shares_success.new_shares_sum,
                ))
            } else if let Some(extended_channel) = self.extended_channels.get_mut(&channel_id) {
                Some(extended_channel.on_share_acknowledgement(
                    submit_shares_success.new_submits_accepted_count,
                    submit_shares_success.new_shares_sum,
                ))
            } else {
                error!(
                    "Channel with ID: {} not found, ignoring SubmitShares.Success.",
                    channel_id
                );
                None
            };

        match acknowledgement {
            Some(Ok((acknowledged_shares, acknowledged_work_sum))) => {
                info!(
                    "share accounting updated: Channel ID: {}, acknowledged shares: {}, acknowledged work sum: {}",
                    channel_id, acknowledged_shares, acknowledged_work_sum
                );
            }
            Some(Err(e)) => {
                error!(
                    "failed to update share accounting for Channel ID: {}, error: {:?}",
                    channel_id, e
                );
            }
            None => {}
        }

        Ok(())
    }

    async fn handle_submit_shares_error(
        &mut self,
        _server_id: Option<usize>,
        submit_shares_error: SubmitSharesErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("received SubmitShares.Error: {}", submit_shares_error);

        let channel_id = submit_shares_error.channel_id;
        let error_code = submit_shares_error.error_code.as_str();
        let rejection = if let Some(standard_channel) = self.standard_channels.get_mut(&channel_id)
        {
            Some(standard_channel.on_share_rejection(error_code))
        } else if let Some(extended_channel) = self.extended_channels.get_mut(&channel_id) {
            Some(extended_channel.on_share_rejection(error_code))
        } else {
            error!(
                "Channel with ID: {} not found, ignoring SubmitShares.Error.",
                channel_id
            );
            None
        };

        match rejection {
            Some(Ok(rejected_shares)) => {
                info!(
                    "share accounting updated: Channel ID: {}, rejected shares: {}",
                    channel_id, rejected_shares
                );
            }
            Some(Err(e)) => {
                error!(
                    "failed to update share accounting for Channel ID: {}, error: {:?}",
                    channel_id, e
                );
            }
            None => {}
        }

        Ok(())
    }

    async fn handle_new_mining_job(
        &mut self,
        _server_id: Option<usize>,
        new_mining_job: NewMiningJobOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received NewMiningJob: {}", new_mining_job);

        match self.standard_channels.get_mut(&new_mining_job.channel_id) {
            None => {
                error!(
                    "Standard Channel ID: {} not found. Ignoring NewMiningJob.",
                    new_mining_job.channel_id
                );
            }
            Some(standard_channel) => {
                match standard_channel.on_new_mining_job(new_mining_job.clone()) {
                    Ok(()) => {
                        info!(
                            "NewMiningJob processed: Standard Channel ID: {}, Job ID: {}",
                            new_mining_job.channel_id, new_mining_job.job_id
                        );
                    }
                    Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                    Err(e) => {
                        error!(
                            "Failed to process NewMiningJob for Standard Channel with ID: {}, error: {:?}",
                            new_mining_job.channel_id, e
                        );
                    }
                }
            }
        }

        Ok(())
    }

    async fn handle_new_extended_mining_job(
        &mut self,
        _server_id: Option<usize>,
        new_extended_mining_job: NewExtendedMiningJobOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received NewExtendedMiningJob: {}", new_extended_mining_job);

        if self.requires_standard_jobs {
            return Err(CpuMinerSv2Error::StandardJobsOnly("NewExtendedMiningJob"));
        }

        let channel_id = new_extended_mining_job.channel_id;
        let job_id = new_extended_mining_job.job_id;

        let Some(group) = self.group_channels.get(&channel_id) else {
            // addressed to one extended channel; a standard channel only ever receives an
            // extended job through its group
            match self.extended_channels.get_mut(&channel_id) {
                None => {
                    error!(
                        "Extended Channel ID: {} not found. Ignoring NewExtendedMiningJob.",
                        channel_id
                    );
                }
                Some(extended_miner) => {
                    match extended_miner.on_new_extended_mining_job(new_extended_mining_job) {
                        Ok(()) => {
                            info!(
                                "NewExtendedMiningJob processed: Extended Channel ID: {}, Job ID: {}",
                                channel_id, job_id
                            );
                        }
                        Err(CpuMinerSv2Error::PoisonLock) => {
                            return Err(CpuMinerSv2Error::PoisonLock);
                        }
                        Err(e) => {
                            error!(
                                "Failed to process NewExtendedMiningJob for Extended Channel with ID: {}, error: {:?}",
                                channel_id, e
                            );
                        }
                    }
                }
            }
            return Ok(());
        };

        // group broadcast: standard members derive their own merkle root from the extended job
        let members: Vec<u32> = group.get_channel_ids().copied().collect();
        for member_id in members {
            if let Some(standard_miner) = self.standard_channels.get_mut(&member_id) {
                match standard_miner.on_group_channel_job(new_extended_mining_job.clone()) {
                    Ok(()) => {
                        info!(
                            "NewExtendedMiningJob processed: Group Channel ID: {}, Standard Channel ID: {}, Job ID: {}",
                            channel_id, member_id, job_id
                        );
                    }
                    Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                    Err(e) => {
                        error!(
                            "Failed to process group NewExtendedMiningJob for Standard Channel with ID: {}, error: {:?}",
                            member_id, e
                        );
                    }
                }
            } else if let Some(extended_miner) = self.extended_channels.get_mut(&member_id) {
                match extended_miner.on_new_extended_mining_job(new_extended_mining_job.clone()) {
                    Ok(()) => {
                        info!(
                            "NewExtendedMiningJob processed: Group Channel ID: {}, Extended Channel ID: {}, Job ID: {}",
                            channel_id, member_id, job_id
                        );
                    }
                    Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                    Err(e) => {
                        error!(
                            "Failed to process group NewExtendedMiningJob for Extended Channel with ID: {}, error: {:?}",
                            member_id, e
                        );
                    }
                }
            } else {
                error!(
                    "Group Channel ID: {} lists unknown Channel ID: {}. Ignoring NewExtendedMiningJob for it.",
                    channel_id, member_id
                );
            }
        }

        Ok(())
    }

    async fn handle_set_new_prev_hash(
        &mut self,
        _server_id: Option<usize>,
        set_new_prev_hash: SetNewPrevHashOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received SetNewPrevHash: {}", set_new_prev_hash);

        for channel_id in self.addressed_channels(set_new_prev_hash.channel_id) {
            if let Some(standard_miner) = self.standard_channels.get_mut(&channel_id) {
                match standard_miner.on_set_new_prev_hash(set_new_prev_hash.clone()) {
                    Ok(()) => {
                        info!(
                            "SetNewPrevHash processed: Standard Channel ID: {}, Job ID: {}",
                            channel_id, set_new_prev_hash.job_id
                        );
                    }
                    Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                    Err(e) => {
                        error!(
                            "Failed to process SetNewPrevHash for Standard Channel with ID: {}, error: {:?}",
                            channel_id, e
                        );
                    }
                }
            } else if let Some(extended_miner) = self.extended_channels.get_mut(&channel_id) {
                match extended_miner.on_set_new_prev_hash(set_new_prev_hash.clone()) {
                    Ok(()) => {
                        info!(
                            "SetNewPrevHash processed: Extended Channel ID: {}, Job ID: {}",
                            channel_id, set_new_prev_hash.job_id
                        );
                    }
                    Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                    Err(e) => {
                        error!(
                            "Failed to process SetNewPrevHash for Extended Channel with ID: {}, error: {:?}",
                            channel_id, e
                        );
                    }
                }
            } else {
                error!(
                    "Channel with ID: {} not found, ignoring SetNewPrevHash.",
                    channel_id
                );
            }
        }

        Ok(())
    }

    async fn handle_set_custom_mining_job_success(
        &mut self,
        _server_id: Option<usize>,
        _set_custom_mining_job_success: SetCustomMiningJobSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        error!("Received unexpected SetCustomMiningJob.Success");
        Err(CpuMinerSv2Error::unexpected_message(
            0,
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS,
        ))
    }

    async fn handle_set_custom_mining_job_error(
        &mut self,
        _server_id: Option<usize>,
        _set_custom_mining_job_error: SetCustomMiningJobErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        error!("Received unexpected SetCustomMiningJob.Error");
        Err(CpuMinerSv2Error::unexpected_message(
            0,
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
        ))
    }

    async fn handle_set_target(
        &mut self,
        _server_id: Option<usize>,
        set_target: SetTargetOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received SetTarget: {}", set_target);

        let target = Target::from_le_bytes(set_target.target.to_array());

        for channel_id in self.addressed_channels(set_target.channel_id) {
            if let Some(standard_miner) = self.standard_channels.get_mut(&channel_id) {
                match standard_miner.set_target(target) {
                    Ok(()) => {
                        info!("SetTarget processed: Standard Channel ID: {}", channel_id);
                    }
                    Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                    Err(e) => {
                        error!(
                            "Failed to process SetTarget for Standard Channel with ID: {}, error: {:?}",
                            channel_id, e
                        );
                    }
                }
            } else if let Some(extended_miner) = self.extended_channels.get_mut(&channel_id) {
                match extended_miner.set_target(target) {
                    Ok(()) => {
                        info!("SetTarget processed: Extended Channel ID: {}", channel_id);
                    }
                    Err(CpuMinerSv2Error::PoisonLock) => return Err(CpuMinerSv2Error::PoisonLock),
                    Err(e) => {
                        error!(
                            "Failed to process SetTarget for Extended Channel with ID: {}, error: {:?}",
                            channel_id, e
                        );
                    }
                }
            } else {
                error!(
                    "Channel with ID: {} not found, ignoring SetTarget.",
                    channel_id
                );
            }
        }

        Ok(())
    }

    async fn handle_set_group_channel(
        &mut self,
        _server_id: Option<usize>,
        set_group_channel: SetGroupChannelOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received SetGroupChannel: {}", set_group_channel);

        if self.requires_standard_jobs {
            return Err(CpuMinerSv2Error::StandardJobsOnly("SetGroupChannel"));
        }

        let group_channel_id = set_group_channel.group_channel_id;
        let channel_ids = set_group_channel.channel_ids.into_inner();

        if self.standard_channels.contains_key(&group_channel_id)
            || self.extended_channels.contains_key(&group_channel_id)
        {
            error!(
                "SetGroupChannel reinterprets open Channel ID: {} as a group channel, ignoring.",
                group_channel_id
            );
            return Ok(());
        }

        // validate the whole redefinition before touching any group
        let mut redefined_group = GroupChannel::new(group_channel_id);
        for &channel_id in &channel_ids {
            let Some(full_extranonce_size) = self.full_extranonce_size(channel_id)? else {
                error!(
                    "SetGroupChannel lists unknown Channel ID: {}, ignoring.",
                    channel_id
                );
                return Ok(());
            };
            if let Err(e) = redefined_group.add_channel_id(channel_id, full_extranonce_size) {
                error!(
                    "Channel ID: {} cannot join Group Channel ID: {}: {:?}, ignoring SetGroupChannel.",
                    channel_id, group_channel_id, e
                );
                return Ok(());
            }
        }

        // the listed channels leave their previous groups and the target group is redefined as
        // exactly the listed channels, matching the translator
        for group in self.group_channels.values_mut() {
            for channel_id in &channel_ids {
                group.remove_channel_id(*channel_id);
            }
        }
        self.group_channels.remove(&group_channel_id);
        if !channel_ids.is_empty() {
            self.group_channels
                .insert(group_channel_id, redefined_group);
        }
        self.group_channels.retain(|_, group| !group.is_empty());

        self.sync_group_extranonce_sizes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stratum_apps::{stratum_core::binary_sv2::Sv2OptionOwned, utils::types::OutboundFrame};
    use tokio_util::sync::CancellationToken;

    fn handler(
        requires_standard_jobs: bool,
    ) -> (ChannelManager, async_channel::Receiver<OutboundFrame>) {
        let (upstream_sender, receiver) = async_channel::unbounded();
        let handler = ChannelManager::new(
            "user".to_string(),
            1000.0,
            false,
            100,
            requires_standard_jobs,
            upstream_sender,
            CancellationToken::new(),
        );
        (handler, receiver)
    }

    fn open_standard_success(
        channel_id: u32,
        group_channel_id: u32,
    ) -> OpenStandardMiningChannelSuccessOwned {
        OpenStandardMiningChannelSuccessOwned {
            request_id: channel_id,
            channel_id,
            target: [0xFF_u8; 32].into(),
            // 32 bytes: the group job fixture's coinbase carries a 32-byte extranonce
            extranonce_prefix: vec![0_u8; 32].try_into().unwrap(),
            group_channel_id,
        }
    }

    /// Future job whose coinbase parses once a 32-byte extranonce is inserted; the bytes come
    /// from the channels_sv2 client tests.
    fn group_job(channel_id: u32, job_id: u32) -> NewExtendedMiningJobOwned {
        NewExtendedMiningJobOwned {
            channel_id,
            job_id,
            ntime_start: Sv2OptionOwned::new(None),
            version: 536870912,
            version_rolling_allowed: true,
            merkle_path: vec![].try_into().unwrap(),
            coinbase_tx_prefix: vec![
                2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 34, 82, 0,
            ]
            .try_into()
            .unwrap(),
            coinbase_tx_suffix: vec![
                255, 255, 255, 255, 2, 0, 242, 5, 42, 1, 0, 0, 0, 22, 0, 20, 235, 225, 183, 220,
                194, 147, 204, 170, 14, 231, 67, 168, 111, 137, 223, 130, 88, 194, 8, 252, 0, 0, 0,
                0, 0, 0, 0, 0, 38, 106, 36, 170, 33, 169, 237, 226, 246, 28, 63, 113, 209, 222,
                253, 63, 169, 153, 223, 163, 105, 83, 117, 92, 105, 6, 137, 121, 153, 98, 180, 139,
                235, 216, 54, 151, 78, 140, 249, 0, 0, 0, 0,
            ]
            .try_into()
            .unwrap(),
        }
    }

    /// Opens standard channels 2 and 3 in group 1 and channel 5 in group 4.
    async fn handler_with_two_groups() -> (ChannelManager, async_channel::Receiver<OutboundFrame>) {
        let (mut handler, receiver) = handler(false);
        for (channel_id, group_channel_id) in [(2, 1), (3, 1), (5, 4)] {
            handler
                .handle_open_standard_mining_channel_success(
                    None,
                    open_standard_success(channel_id, group_channel_id),
                    None,
                )
                .await
                .unwrap();
        }
        (handler, receiver)
    }

    fn future_job_ids(handler: &ChannelManager, channel_id: u32) -> Vec<u32> {
        let mut job_ids = handler.standard_channels[&channel_id]
            .future_job_ids()
            .unwrap();
        job_ids.sort_unstable();
        job_ids
    }

    /// (acknowledged shares, rejected shares) of a standard channel.
    fn share_accounting_totals(handler: &ChannelManager, channel_id: u32) -> (u32, u32) {
        handler.standard_channels[&channel_id]
            .share_accounting_totals()
            .unwrap()
    }

    #[tokio::test]
    async fn submit_shares_verdicts_update_the_channel_accounting() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_submit_shares_success(
                None,
                SubmitSharesSuccessOwned {
                    channel_id: 2,
                    last_sequence_number: 1,
                    new_submits_accepted_count: 2,
                    new_shares_sum: 2,
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_submit_shares_error(
                None,
                SubmitSharesErrorOwned {
                    channel_id: 3,
                    sequence_number: 1,
                    error_code: "difficulty-too-low".to_string().try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        assert_eq!(share_accounting_totals(&handler, 2), (2, 0));
        assert_eq!(share_accounting_totals(&handler, 3), (0, 1));
        assert_eq!(share_accounting_totals(&handler, 5), (0, 0));
    }

    #[tokio::test]
    async fn group_job_reaches_only_the_members_of_that_group() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_new_extended_mining_job(None, group_job(1, 10), None)
            .await
            .unwrap();
        handler
            .handle_new_extended_mining_job(None, group_job(4, 40), None)
            .await
            .unwrap();

        assert_eq!(future_job_ids(&handler, 2), vec![10]);
        assert_eq!(future_job_ids(&handler, 3), vec![10]);
        assert_eq!(future_job_ids(&handler, 5), vec![40]);
    }

    #[tokio::test]
    async fn extended_job_sent_to_a_standard_channel_is_ignored() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_new_extended_mining_job(None, group_job(2, 10), None)
            .await
            .unwrap();

        assert!(future_job_ids(&handler, 2).is_empty());
    }

    #[tokio::test]
    async fn set_group_channel_redefines_membership() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        // group 4 becomes {3, 5}; channel 3 leaves group 1
        handler
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 4,
                    channel_ids: vec![3, 5].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_new_extended_mining_job(None, group_job(1, 10), None)
            .await
            .unwrap();
        handler
            .handle_new_extended_mining_job(None, group_job(4, 40), None)
            .await
            .unwrap();

        assert_eq!(future_job_ids(&handler, 2), vec![10]);
        assert_eq!(future_job_ids(&handler, 3), vec![40]);
        assert_eq!(future_job_ids(&handler, 5), vec![40]);
    }

    #[tokio::test]
    async fn set_group_channel_reusing_a_channel_id_is_ignored() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 2,
                    channel_ids: vec![3].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_new_extended_mining_job(None, group_job(1, 10), None)
            .await
            .unwrap();

        assert_eq!(future_job_ids(&handler, 3), vec![10]);
        assert!(!handler.group_channels.contains_key(&2));
    }

    #[tokio::test]
    async fn close_channel_addressed_to_a_group_closes_its_members() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_close_channel(
                None,
                CloseChannelOwned {
                    channel_id: 1,
                    reason_code: "test".to_string().try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            handler
                .standard_channels
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![5]
        );
        assert_eq!(
            handler.group_channels.keys().copied().collect::<Vec<_>>(),
            vec![4]
        );
    }

    #[tokio::test]
    async fn close_channel_addressed_to_a_channel_closes_only_that_channel() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        for channel_id in [2, 5] {
            handler
                .handle_close_channel(
                    None,
                    CloseChannelOwned {
                        channel_id,
                        reason_code: "test".to_string().try_into().unwrap(),
                    },
                    None,
                )
                .await
                .unwrap();
        }
        handler
            .handle_new_extended_mining_job(None, group_job(1, 10), None)
            .await
            .unwrap();

        // channel 3 still mines for group 1; group 4 lost its only member and is gone
        assert_eq!(
            handler
                .standard_channels
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(future_job_ids(&handler, 3), vec![10]);
        assert_eq!(
            handler.group_channels.keys().copied().collect::<Vec<_>>(),
            vec![1]
        );
    }

    // every member of a group must share the same full extranonce size (spec 5.2.3)
    #[tokio::test]
    async fn channel_with_a_different_full_extranonce_size_cannot_join_a_group() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_open_standard_mining_channel_success(
                None,
                OpenStandardMiningChannelSuccessOwned {
                    extranonce_prefix: vec![0_u8; 16].try_into().unwrap(),
                    ..open_standard_success(6, 1)
                },
                None,
            )
            .await
            .unwrap();

        assert!(!handler.standard_channels.contains_key(&6));
        let mut group_members: Vec<u32> = handler.group_channels[&1]
            .get_channel_ids()
            .copied()
            .collect();
        group_members.sort_unstable();
        assert_eq!(group_members, vec![2, 3]);
    }

    // A prefix of another length changes a channel's full extranonce size. Its group follows
    // once every channel in it has the new size, and then admits channels of that size.
    #[tokio::test]
    async fn group_takes_the_full_extranonce_size_a_new_prefix_leaves_its_channels() {
        let (mut handler, _receiver) = handler_with_two_groups().await;
        let shorter_prefix = |channel_id| SetExtranoncePrefixOwned {
            channel_id,
            extranonce_prefix: vec![0_u8; 16].try_into().unwrap(),
        };
        let joins_with_shorter_prefix = |channel_id| OpenStandardMiningChannelSuccessOwned {
            extranonce_prefix: vec![0_u8; 16].try_into().unwrap(),
            ..open_standard_success(channel_id, 1)
        };

        // channel 2 changes while channel 3 has not: group 1 keeps the size they joined with
        handler
            .handle_set_extranonce_prefix(None, shorter_prefix(2), None)
            .await
            .unwrap();
        assert_eq!(
            handler.group_channels[&1].get_full_extranonce_size(),
            Some(32)
        );
        handler
            .handle_open_standard_mining_channel_success(None, joins_with_shorter_prefix(6), None)
            .await
            .unwrap();
        assert!(!handler.standard_channels.contains_key(&6));

        // channel 3 changes too: group 1 takes the size they now share
        handler
            .handle_set_extranonce_prefix(None, shorter_prefix(3), None)
            .await
            .unwrap();
        assert_eq!(
            handler.group_channels[&1].get_full_extranonce_size(),
            Some(16)
        );
        handler
            .handle_open_standard_mining_channel_success(None, joins_with_shorter_prefix(6), None)
            .await
            .unwrap();
        assert!(handler.group_channels[&1].has_channel_id(6));
    }

    // The channels left in a group can come to share one size when another one closes.
    #[tokio::test]
    async fn group_takes_the_full_extranonce_size_its_remaining_channels_share() {
        let (mut handler, _receiver) = handler_with_two_groups().await;
        handler
            .handle_set_extranonce_prefix(
                None,
                SetExtranoncePrefixOwned {
                    channel_id: 2,
                    extranonce_prefix: vec![0_u8; 16].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        handler
            .handle_close_channel(
                None,
                CloseChannelOwned {
                    channel_id: 3,
                    reason_code: "test".to_string().try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            handler.group_channels[&1].get_full_extranonce_size(),
            Some(16)
        );
    }

    // The same when the channel that had not changed is moved to another group.
    #[tokio::test]
    async fn group_takes_the_full_extranonce_size_shared_once_a_channel_is_moved_out() {
        let (mut handler, _receiver) = handler_with_two_groups().await;
        handler
            .handle_set_extranonce_prefix(
                None,
                SetExtranoncePrefixOwned {
                    channel_id: 2,
                    extranonce_prefix: vec![0_u8; 16].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        handler
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 4,
                    channel_ids: vec![3, 5].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            handler.group_channels[&1].get_full_extranonce_size(),
            Some(16)
        );
    }

    // group and channel ids share one namespace per connection (spec 5.2.3)
    #[tokio::test]
    async fn channel_whose_group_id_is_an_open_channel_id_is_refused() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_open_standard_mining_channel_success(None, open_standard_success(6, 2), None)
            .await
            .unwrap();

        assert!(!handler.standard_channels.contains_key(&6));
        assert!(!handler.group_channels.contains_key(&2));
    }

    // SetExtranoncePrefix applies to one channel; addressed to a group it must be ignored
    // (spec 5.3.10)
    #[tokio::test]
    async fn set_extranonce_prefix_addressed_to_a_group_is_ignored() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_set_extranonce_prefix(
                None,
                SetExtranoncePrefixOwned {
                    channel_id: 1,
                    extranonce_prefix: vec![1_u8; 32].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        for channel_id in [2, 3] {
            assert_eq!(
                handler.standard_channels[&channel_id]
                    .extranonce_prefix()
                    .unwrap(),
                vec![0_u8; 32]
            );
        }

        handler
            .handle_set_extranonce_prefix(
                None,
                SetExtranoncePrefixOwned {
                    channel_id: 2,
                    extranonce_prefix: vec![1_u8; 32].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            handler.standard_channels[&2].extranonce_prefix().unwrap(),
            vec![1_u8; 32]
        );
        assert_eq!(
            handler.standard_channels[&3].extranonce_prefix().unwrap(),
            vec![0_u8; 32]
        );
    }

    // a target set on a group channel applies to each of its members and to no other channel
    // (spec 5.3.21 + group addressing)
    #[tokio::test]
    async fn set_target_addressed_to_a_group_updates_its_members() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        // any value distinct from the [0xFF; 32] the channels were opened with
        let mut raised_target = [0_u8; 32];
        raised_target[0] = 0xFF;
        handler
            .handle_set_target(
                None,
                SetTargetOwned {
                    channel_id: 1,
                    target: raised_target.into(),
                },
                None,
            )
            .await
            .unwrap();

        let expected = Target::from_le_bytes(raised_target);
        let opened_with = Target::from_le_bytes([0xFF_u8; 32]);
        assert_eq!(handler.standard_channels[&2].target().unwrap(), expected);
        assert_eq!(handler.standard_channels[&3].target().unwrap(), expected);
        assert_eq!(handler.standard_channels[&5].target().unwrap(), opened_with);
    }

    // a redefinition listing a channel that is not open cannot be honoured, so the whole
    // SetGroupChannel is dropped and the existing groups stay as they were
    #[tokio::test]
    async fn set_group_channel_listing_an_unknown_channel_is_ignored() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 7,
                    channel_ids: vec![2, 9].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_new_extended_mining_job(None, group_job(1, 10), None)
            .await
            .unwrap();

        assert!(!handler.group_channels.contains_key(&7));
        // channel 2 never left group 1
        assert_eq!(future_job_ids(&handler, 2), vec![10]);
    }

    // every member of a group must share the full extranonce size (spec 5.2.3), so a
    // redefinition that would mix sizes is dropped whole
    #[tokio::test]
    async fn set_group_channel_mixing_full_extranonce_sizes_is_ignored() {
        let (mut handler, _receiver) = handler_with_two_groups().await;
        // channel 7 in group 6, with a 16-byte prefix unlike the fixture's 32 bytes
        handler
            .handle_open_standard_mining_channel_success(
                None,
                OpenStandardMiningChannelSuccessOwned {
                    extranonce_prefix: vec![0_u8; 16].try_into().unwrap(),
                    ..open_standard_success(7, 6)
                },
                None,
            )
            .await
            .unwrap();

        handler
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 8,
                    channel_ids: vec![2, 7].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_new_extended_mining_job(None, group_job(1, 10), None)
            .await
            .unwrap();

        assert!(!handler.group_channels.contains_key(&8));
        // channel 2 never left group 1, and channel 7's group survived
        assert_eq!(future_job_ids(&handler, 2), vec![10]);
        assert!(handler.group_channels.contains_key(&6));
    }

    // work selection is never declared on the connection, so a SetCustomMiningJob reply is a
    // protocol violation that ends the run
    #[tokio::test]
    async fn set_custom_mining_job_replies_are_fatal() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        assert!(matches!(
            handler
                .handle_set_custom_mining_job_success(
                    None,
                    SetCustomMiningJobSuccessOwned {
                        channel_id: 2,
                        request_id: 0,
                        job_id: 1,
                    },
                    None,
                )
                .await,
            Err(CpuMinerSv2Error::UnexpectedMessage(
                _,
                MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS
            ))
        ));
        assert!(matches!(
            handler
                .handle_set_custom_mining_job_error(
                    None,
                    SetCustomMiningJobErrorOwned {
                        channel_id: 2,
                        request_id: 0,
                        error_code: "test".to_string().try_into().unwrap(),
                    },
                    None,
                )
                .await,
            Err(CpuMinerSv2Error::UnexpectedMessage(
                _,
                MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR
            ))
        ));
    }

    // a NewMiningJob addresses one standard channel (spec 5.3.15), never a group
    #[tokio::test]
    async fn new_mining_job_reaches_only_its_channel() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_new_mining_job(
                None,
                NewMiningJobOwned {
                    channel_id: 2,
                    job_id: 11,
                    ntime_start: Sv2OptionOwned::new(None),
                    version: 536870912,
                    merkle_root: [0_u8; 32].into(),
                },
                None,
            )
            .await
            .unwrap();

        assert_eq!(future_job_ids(&handler, 2), vec![11]);
        assert!(future_job_ids(&handler, 3).is_empty());
        assert!(future_job_ids(&handler, 5).is_empty());
    }

    // a SetNewPrevHash addressed to a group activates the referenced future job on every
    // member of that group and on no other channel (spec 5.3.17 + group addressing)
    #[tokio::test]
    async fn set_new_prev_hash_addressed_to_a_group_activates_its_members_future_job() {
        let (mut handler, _receiver) = handler_with_two_groups().await;
        handler
            .handle_new_extended_mining_job(None, group_job(1, 10), None)
            .await
            .unwrap();

        handler
            .handle_set_new_prev_hash(
                None,
                SetNewPrevHashOwned {
                    channel_id: 1,
                    job_id: 10,
                    prev_hash: [0_u8; 32].into(),
                    ntime_start: 1745596970,
                    nbits: 453040064,
                },
                None,
            )
            .await
            .unwrap();

        for channel_id in [2, 3] {
            assert_eq!(
                handler.standard_channels[&channel_id]
                    .active_job_id()
                    .unwrap(),
                Some(10)
            );
            assert!(future_job_ids(&handler, channel_id).is_empty());
        }
        assert_eq!(handler.standard_channels[&5].active_job_id().unwrap(), None);
    }

    // a refused channel opening or update only concerns that request: the other channels on
    // the connection keep working, so neither error reply may end the run
    #[tokio::test]
    async fn open_and_update_channel_errors_are_not_fatal() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_open_mining_channel_error(
                None,
                OpenMiningChannelErrorOwned {
                    request_id: 9,
                    error_code: "unknown-user".to_string().try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_update_channel_error(
                None,
                UpdateChannelErrorOwned {
                    channel_id: 2,
                    error_code: "max-target-out-of-range".to_string().try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        let mut open_channel_ids: Vec<u32> = handler.standard_channels.keys().copied().collect();
        open_channel_ids.sort_unstable();
        assert_eq!(open_channel_ids, vec![2, 3, 5]);
    }

    // a channel-scoped message naming a channel that is not open on this connection is a
    // server-side mistake that concerns no open channel, so it is logged and dropped rather
    // than ending the run or disturbing the channels that are open
    #[tokio::test]
    async fn messages_addressed_to_an_unknown_channel_are_ignored() {
        let (mut handler, _receiver) = handler_with_two_groups().await;

        handler
            .handle_close_channel(
                None,
                CloseChannelOwned {
                    channel_id: 9,
                    reason_code: "test".to_string().try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_set_extranonce_prefix(
                None,
                SetExtranoncePrefixOwned {
                    channel_id: 9,
                    extranonce_prefix: vec![1_u8; 32].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_submit_shares_success(
                None,
                SubmitSharesSuccessOwned {
                    channel_id: 9,
                    last_sequence_number: 1,
                    new_submits_accepted_count: 1,
                    new_shares_sum: 1,
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_submit_shares_error(
                None,
                SubmitSharesErrorOwned {
                    channel_id: 9,
                    sequence_number: 1,
                    error_code: "difficulty-too-low".to_string().try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_new_mining_job(
                None,
                NewMiningJobOwned {
                    channel_id: 9,
                    job_id: 11,
                    ntime_start: Sv2OptionOwned::new(None),
                    version: 536870912,
                    merkle_root: [0_u8; 32].into(),
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_set_new_prev_hash(
                None,
                SetNewPrevHashOwned {
                    channel_id: 9,
                    job_id: 11,
                    prev_hash: [0_u8; 32].into(),
                    ntime_start: 1745596970,
                    nbits: 453040064,
                },
                None,
            )
            .await
            .unwrap();
        handler
            .handle_set_target(
                None,
                SetTargetOwned {
                    channel_id: 9,
                    target: [0_u8; 32].into(),
                },
                None,
            )
            .await
            .unwrap();

        // the open channels kept every piece of state the messages above could have touched
        let mut open_channel_ids: Vec<u32> = handler.standard_channels.keys().copied().collect();
        open_channel_ids.sort_unstable();
        assert_eq!(open_channel_ids, vec![2, 3, 5]);
        for channel_id in [2, 3, 5] {
            let channel = &handler.standard_channels[&channel_id];
            assert_eq!(channel.extranonce_prefix().unwrap(), vec![0_u8; 32]);
            assert_eq!(channel.share_accounting_totals().unwrap(), (0, 0));
            assert!(channel.future_job_ids().unwrap().is_empty());
            assert_eq!(channel.active_job_id().unwrap(), None);
            assert_eq!(
                channel.target().unwrap(),
                Target::from_le_bytes([0xFF_u8; 32])
            );
        }
    }

    #[tokio::test]
    async fn extended_job_on_a_standard_jobs_connection_is_fatal() {
        let (mut handler, _receiver) = handler(true);
        handler
            .handle_open_standard_mining_channel_success(None, open_standard_success(2, 1), None)
            .await
            .unwrap();

        assert!(matches!(
            handler
                .handle_new_extended_mining_job(None, group_job(1, 10), None)
                .await,
            Err(CpuMinerSv2Error::StandardJobsOnly("NewExtendedMiningJob"))
        ));
        assert!(future_job_ids(&handler, 2).is_empty());
    }
}
