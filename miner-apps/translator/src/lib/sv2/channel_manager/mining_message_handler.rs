use crate::{
    error::{self, TproxyError, TproxyErrorKind, TproxyResult},
    sv2::channel_manager::{
        AGGREGATED_TPROXY_LOCAL_PREFIX_BYTES, AGGREGATED_TPROXY_MAX_CHANNELS, ChannelManager,
        IdleChannelState, NON_AGGREGATED_TPROXY_MAX_CHANNELS, PendingChannelRequest,
        TPROXY_RANDOM_BYTES, max_target::UpstreamMaxTarget,
    },
    utils::{
        AGGREGATED_CHANNEL_ID, AggregatedState, OWN_CHANNEL_REQUEST_ID,
        aggregated_upstream_user_identity,
    },
};
use std::time::Instant;
use stratum_apps::{
    stratum_core::{
        bitcoin::Target,
        channels_sv2::{
            client::{extended::ExtendedChannel, group::GroupChannel},
            extranonce_manager::{
                ExtranonceAllocator, ExtranoncePrefix, MAX_EXTRANONCE_LEN, bytes_needed,
            },
        },
        handlers_sv2::HandleMiningMessagesFromServerOwnedAsync,
        mining_sv2::{
            CloseChannelOwned, MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR, MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS,
            NewExtendedMiningJobOwned, NewMiningJobOwned, OpenExtendedMiningChannelSuccessOwned,
            OpenMiningChannelErrorOwned, OpenStandardMiningChannelSuccessOwned,
            SetCustomMiningJobErrorOwned, SetCustomMiningJobSuccessOwned, SetExtranoncePrefixOwned,
            SetGroupChannelOwned, SetNewPrevHashOwned, SetTargetOwned, SubmitSharesErrorOwned,
            SubmitSharesSuccessOwned, UpdateChannelErrorOwned,
        },
        parsers_sv2::{MiningOwned, Tlv},
    },
    utils::{log_format::format_prev_hash, types::ChannelId},
};
use tracing::{debug, error, info, warn};

#[cfg_attr(not(test), hotpath::measure_all)]
impl HandleMiningMessagesFromServerOwnedAsync for ChannelManager {
    type Error = TproxyError<error::ChannelManager>;

    fn get_negotiated_extensions_with_server(
        &self,
        _server_id: Option<usize>,
    ) -> Result<Vec<u16>, Self::Error> {
        self.negotiated_extensions
            .get()
            .map_err(TproxyError::shutdown)
    }

    async fn handle_open_standard_mining_channel_success(
        &mut self,
        _server_id: Option<usize>,
        m: OpenStandardMiningChannelSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        warn!(
            "Ignoring unexpected OpenStandardMiningChannel.Success: Translator Proxy only opens extended SV2 channels"
        );
        Err(TproxyError::log(TproxyErrorKind::UnexpectedMessage(
            0,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
        )))
    }

    async fn handle_open_extended_mining_channel_success(
        &mut self,
        _server_id: Option<usize>,
        m: OpenExtendedMiningChannelSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);

        // In aggregated mode the only request tProxy sends upstream is its own, for the shared
        // channel; miners are served from that channel. A success for any other request answers
        // a request that was never sent upstream: it is dropped, and the miner requests waiting
        // for the shared channel keep waiting.
        if self.mode.is_aggregated() && m.request_id != OWN_CHANNEL_REQUEST_ID {
            warn!(
                request_id = m.request_id,
                "Ignoring OpenExtendedMiningChannelSuccess for a request tProxy did not send to the SV2 server"
            );
            return Err(TproxyError::log(TproxyErrorKind::PendingChannelNotFound(
                m.request_id,
            )));
        }

        // In non-aggregated mode, tProxy's own channel serves no miner: only its IDs are kept, and
        // a target easier than requested is no reason to fall back.
        if let Some(request) = self.idle_channel_request(m.request_id)? {
            let max_target = Target::from_le_bytes(request.max_target.to_array());
            let target = Target::from_le_bytes(m.target.to_array());
            if target > max_target {
                warn!(
                    channel_id = m.channel_id,
                    %target,
                    %max_target,
                    "tProxy's own SV2 channel opened with a target easier than the requested max_target"
                );
            }
            info!("tProxy's own SV2 channel {} is open", m.channel_id);
            return self
                .idle_channel_answered(Some((m.channel_id, m.group_channel_id)))
                .await;
        }

        // Retrieve the pending channel request data.
        // Both aggregated and non-aggregated modes store data in pending_downstream_channels, keyed
        // by request_id, so the lookup is identical for both.
        let PendingChannelRequest {
            user_identity,
            nominal_hashrate,
            min_extranonce_size: downstream_extranonce_len,
            max_target,
        } = self
            .pending_downstream_channels
            .remove(&m.request_id)
            .ok_or_else(|| {
                error!(
                    request_id = m.request_id,
                    "No pending channel found for request ID"
                );
                TproxyError::log(TproxyErrorKind::PendingChannelNotFound(m.request_id))
            })?
            .1;

        if let Some(conflicting_id) = self.colliding_channel_id(m.channel_id, m.group_channel_id) {
            warn!(
                channel_id = m.channel_id,
                group_channel_id = m.group_channel_id,
                "Rejecting OpenExtendedMiningChannelSuccess with a colliding channel ID"
            );
            return Err(TproxyError::fallback(
                TproxyErrorKind::ChannelIdAlreadyInUse(conflicting_id),
            ));
        }

        // The spec requires the initial target not to exceed the requested `max_target`; a server
        // that cannot satisfy it must reject the open instead.
        let initial_target = Target::from_le_bytes(m.target.to_array());
        if initial_target > max_target {
            warn!(
                channel_id = m.channel_id,
                %initial_target,
                %max_target,
                "Rejecting OpenExtendedMiningChannelSuccess with a target easier than the requested max_target"
            );
            return Err(TproxyError::fallback(
                TproxyErrorKind::InitialTargetAboveMaxTarget,
            ));
        }
        self.upstream_max_targets.insert(
            self.upstream_max_target_key(m.channel_id),
            UpstreamMaxTarget::new(max_target),
        );
        // In non-aggregated mode the SV1 server announces each channel with its SV1 client.
        if self.mode.is_aggregated() {
            info!(
                "SV2 channel {} opened, mining as {}",
                m.channel_id,
                aggregated_upstream_user_identity(&user_identity)
            );
        }

        let success = {
            let full_extranonce_size = m.extranonce_size as usize + m.extranonce_prefix.len();

            self.group_channels.with_mut_or_insert_with(
                m.group_channel_id,
                || GroupChannel::new(m.group_channel_id),
                |group_channel| {
                    group_channel
                        .add_channel_id(m.channel_id, full_extranonce_size)
                        .map_err(|e| {
                            warn!(
                                error = ?e,
                                channel_id = m.channel_id,
                                group_channel_id = m.group_channel_id,
                                "Failed to add channel ID to group channel"
                            );
                            TproxyError::fallback(
                                TproxyErrorKind::FailedToAddChannelIdToGroupChannel(e),
                            )
                        })
                },
            )?;

            let upstream_prefix_bytes = m.extranonce_prefix.to_owned_bytes();
            let target = Target::from_le_bytes(m.target.to_array());
            let version_rolling = true; // we assume this is always true on extended channels

            if self.mode.is_aggregated() {
                // Aggregated: we asked upstream for `downstream_extranonce_len
                // + AGGREGATED_TPROXY_LOCAL_PREFIX_BYTES` so the allocator's
                // `local_index` has room to uniquely address each multiplexed
                // downstream. Build the allocator with `max_channels =
                // AGGREGATED_TPROXY_MAX_CHANNELS` (2-byte index) and absorb
                // any extra slack upstream granted on top as zero-padding in
                // `local_prefix_bytes`.
                //
                // Resulting layout:
                //   [ upstream_prefix ][ local_prefix (padding) ][ local_index ][ rollable ]
                //        upstream              caller                 allocator     miner
                if (m.extranonce_size as usize)
                    < AGGREGATED_TPROXY_LOCAL_PREFIX_BYTES as usize + downstream_extranonce_len
                {
                    warn!(
                        granted_extranonce_size = m.extranonce_size,
                        required_min_size = AGGREGATED_TPROXY_LOCAL_PREFIX_BYTES as usize
                            + downstream_extranonce_len,
                        "Upstream-granted rollable extranonce size is smaller than required minimum in aggregated mode"
                    );
                    return Err(TproxyError::fallback(
                        TproxyErrorKind::OpenMiningChannelError,
                    ));
                }
                let full_extranonce_size =
                    upstream_prefix_bytes.len() as u8 + m.extranonce_size as u8;
                let local_index_bytes = bytes_needed(AGGREGATED_TPROXY_MAX_CHANNELS) as usize;
                let local_prefix_padding_len =
                    (m.extranonce_size as usize) - local_index_bytes - downstream_extranonce_len;
                let allocator = ExtranonceAllocator::from_upstream_prefix(
                    upstream_prefix_bytes,
                    vec![0u8; local_prefix_padding_len],
                    full_extranonce_size,
                    AGGREGATED_TPROXY_MAX_CHANNELS,
                    TPROXY_RANDOM_BYTES,
                    stratum_apps::utils::extranonce_allocator_seed(),
                )
                .map_err(|e| {
                    warn!(error = ?e, "Failed to create ExtranonceAllocator from upstream prefix");
                    TproxyError::fallback(TproxyErrorKind::OpenMiningChannelError)
                })?;

                // Store the upstream extended channel under AGGREGATED_CHANNEL_ID.
                // Other parts of the translator (job forwarding, target
                // updates, etc.) look up the upstream channel via this key.
                //
                // `expect` is safe: `allocator.upstream_prefix()` is bounded
                // by the allocator's `total_extranonce_len`, which is in
                // turn bounded by `MAX_EXTRANONCE_LEN` (checked at
                // allocator construction).
                let upstream_extranonce_prefix =
                    ExtranoncePrefix::from_wire(allocator.upstream_prefix().to_vec())
                        .expect("allocator upstream prefix is bounded by MAX_EXTRANONCE_LEN");
                let upstream_user_identity = aggregated_upstream_user_identity(&user_identity);
                let upstream_channel = ExtendedChannel::new(
                    m.channel_id,
                    upstream_user_identity,
                    upstream_extranonce_prefix,
                    target,
                    nominal_hashrate,
                    version_rolling,
                    m.extranonce_size,
                    self.max_past_jobs,
                )
                .map_err(|e| {
                    // an upstream that hands out a target no share can meet is misbehaving, so
                    // fall back
                    warn!(error = ?e, "Upstream OpenExtendedMiningChannel.Success rejected by channel manager");
                    TproxyError::fallback(TproxyErrorKind::OpenMiningChannelError)
                })?;
                self.extended_channels
                    .insert(AGGREGATED_CHANNEL_ID, upstream_channel);

                // Keep the allocator alive; subsequent downstream channels in
                // this aggregated upstream draw from the same allocator and
                // share rewriting reads `upstream_prefix_len()` from it.
                self.aggregated_extranonce_allocator
                    .set(Some(allocator))
                    .map_err(TproxyError::shutdown)?;
                self.aggregated_channel_state
                    .set(AggregatedState::Connected);

                // The shared channel answers no miner itself; the miners waiting for it are
                // served below.
                Ok::<Option<OpenExtendedMiningChannelSuccessOwned>, Self::Error>(None)
            } else {
                // Non-aggregated: we asked upstream for exactly
                // `downstream_extranonce_len` (no widening, since each
                // downstream has its own upstream channel and there is
                // nothing to multiplex).
                //
                // If upstream granted exactly what we asked
                // (`m.extranonce_size == downstream_extranonce_len`), there
                // is no slack to absorb: skip the allocator entirely, use the
                // upstream prefix verbatim as the downstream's extranonce1,
                // and let share rewriting be a no-op (the miner's
                // `extranonce2` already matches what upstream expects).
                //
                // If upstream granted more, build a `max_channels = 1`
                // allocator and absorb the slack as zero-padding so the miner
                // still rolls exactly `downstream_extranonce_len` bytes.
                if (m.extranonce_size as usize) < downstream_extranonce_len {
                    warn!(
                        granted_extranonce_size = m.extranonce_size,
                        requested_size = downstream_extranonce_len,
                        "Upstream-granted rollable size is smaller than requested in non-aggregated mode"
                    );
                    return Err(TproxyError::fallback(
                        TproxyErrorKind::OpenMiningChannelError,
                    ));
                }

                let (downstream_prefix, downstream_prefix_bytes_for_success) = if (m.extranonce_size
                    as usize)
                    == downstream_extranonce_len
                {
                    // No slack: forward `upstream_prefix` directly to the
                    // downstream. Its length equals the full prefix length,
                    // leaving no `local_prefix | local_index` bytes for share
                    // rewriting.
                    let prefix = ExtranoncePrefix::from_wire(upstream_prefix_bytes.clone())
                        .map_err(|e| {
                            error!(error = ?e, "Upstream extranonce prefix rejected by from_wire");
                            TproxyError::shutdown(TproxyErrorKind::OpenMiningChannelError)
                        })?;
                    (prefix, upstream_prefix_bytes)
                } else {
                    let local_index_bytes =
                        bytes_needed(NON_AGGREGATED_TPROXY_MAX_CHANNELS) as usize;
                    if (m.extranonce_size as usize) < local_index_bytes + downstream_extranonce_len
                    {
                        warn!(
                            granted_extranonce_size = m.extranonce_size,
                            "Upstream-granted rollable size leaves no room for allocator local index in non-aggregated mode"
                        );
                        return Err(TproxyError::fallback(
                            TproxyErrorKind::OpenMiningChannelError,
                        ));
                    }
                    let full_extranonce_size =
                        upstream_prefix_bytes.len() as u8 + m.extranonce_size as u8;
                    let local_prefix_padding_len = (m.extranonce_size as usize)
                        - local_index_bytes
                        - downstream_extranonce_len;
                    // The allocator is a throwaway:
                    // `max_channels = NON_AGGREGATED_TPROXY_MAX_CHANNELS` (== 1),
                    // so it mints exactly one prefix and then becomes
                    // useless. Drop it right after `allocate_extended`.
                    // The prefix carries its own `upstream_prefix_len`
                    // (recorded at allocation time), which share rewriting
                    // reads back via `channel.upstream_prefix_len()` on the
                    // hot path, so no per-channel allocator state needs to
                    // persist.
                    let mut allocator = ExtranonceAllocator::from_upstream_prefix(
                        upstream_prefix_bytes,
                        vec![0u8; local_prefix_padding_len],
                        full_extranonce_size,
                        NON_AGGREGATED_TPROXY_MAX_CHANNELS,
                        TPROXY_RANDOM_BYTES,
                        stratum_apps::utils::extranonce_allocator_seed(),
                    )
                    .map_err(|e| {
                        warn!(error = ?e, "Failed to create ExtranonceAllocator from upstream prefix");
                        TproxyError::fallback(TproxyErrorKind::OpenMiningChannelError)
                    })?;
                    let prefix = allocator
                        .allocate_extended(downstream_extranonce_len)
                        .map_err(|e| {
                            warn!(error = ?e, "Failed to allocate extended extranonce prefix");
                            TproxyError::fallback(TproxyErrorKind::OpenMiningChannelError)
                        })?;
                    let wire_bytes = prefix.as_bytes().to_vec();
                    // Widen the allocator-minted prefix to match the
                    // wire-sourced branch's `ExtranoncePrefix`; the
                    // `AllocatedExtranoncePrefix`'s allocation record is
                    // preserved through the conversion so the Drop-based
                    // bitmap release still fires (as a no-op here, since
                    // the throwaway allocator is dropped immediately).
                    (prefix.into(), wire_bytes)
                };

                let new_downstream_extended_channel = ExtendedChannel::new(
                    m.channel_id,
                    user_identity.clone(),
                    downstream_prefix,
                    target,
                    nominal_hashrate,
                    version_rolling,
                    downstream_extranonce_len as u16,
                    self.max_past_jobs,
                )
                .map_err(|e| {
                    // an upstream that hands out a target no share can meet is misbehaving, so
                    // fall back
                    warn!(error = ?e, "Upstream OpenExtendedMiningChannel.Success rejected by channel manager");
                    TproxyError::fallback(TproxyErrorKind::OpenMiningChannelError)
                })?;
                self.extended_channels
                    .insert(m.channel_id, new_downstream_extended_channel);

                let new_open_extended_mining_channel_success =
                    OpenExtendedMiningChannelSuccessOwned {
                        request_id: m.request_id,
                        channel_id: m.channel_id,
                        extranonce_prefix: downstream_prefix_bytes_for_success
                            .try_into()
                            .map_err(TproxyError::shutdown)?,
                        extranonce_size: downstream_extranonce_len as u16,
                        target: m.target.clone(),
                        group_channel_id: m.group_channel_id,
                    };
                Ok::<Option<OpenExtendedMiningChannelSuccessOwned>, Self::Error>(Some(
                    new_open_extended_mining_channel_success,
                ))
            }
        }?;

        if let Some(success) = success {
            self.channel_manager_io
                .sv1_server_sender
                .send(MiningOwned::OpenExtendedMiningChannelSuccess(
                    success.clone(),
                ))
                .await
                .map_err(|e| {
                    debug!(error = ?e, "Failed to forward message (channel closed)");
                    TproxyError::shutdown(TproxyErrorKind::ChannelErrorSender)
                })?;
            self.sv1_advertised_extranonce_prefixes.insert(
                success.channel_id,
                success.extranonce_prefix.to_owned_bytes(),
            );
        }

        // In aggregated mode, serve downstream requests buffered while the upstream channel was
        // being established.
        if self.mode.is_aggregated() {
            self.open_pending_aggregated_downstream_channels().await?;
        }

        Ok(())
    }

    /// Falls back to the next upstream when the upstream rejects a channel open.
    ///
    /// This applies in both modes. In aggregated mode the rejected channel is the one every miner
    /// shares. In non-aggregated mode it belongs to a single miner, yet every miner is
    /// disconnected: a rejection usually comes from the upstream, such as its capacity or its
    /// user identity policy, and the next upstream may accept the same request. Rejecting only
    /// the affected miner was considered and not adopted, as tProxy trusts its miners; see
    /// "Upstream Fallback" in the README.
    ///
    /// The exception is tProxy's own channel in non-aggregated mode, which only keeps the
    /// connection: tProxy carries on without it, and sends the miner requests that waited for it.
    async fn handle_open_mining_channel_error(
        &mut self,
        _server_id: Option<usize>,
        m: OpenMiningChannelErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        if self.idle_channel_request(m.request_id)?.is_some() {
            warn!(
                error_code = %m.error_code.as_str(),
                "SV2 server refused tProxy's own SV2 channel; carrying on without it"
            );
            return self.idle_channel_answered(None).await;
        }
        warn!(
            error_code = %m.error_code.as_str(),
            "SV2 server refused to open an SV2 channel; disconnecting all SV1 clients"
        );
        Err(TproxyError::fallback(
            TproxyErrorKind::OpenMiningChannelError,
        ))
    }

    async fn handle_update_channel_error(
        &mut self,
        _server_id: Option<usize>,
        m: UpdateChannelErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        let error_code = m.error_code.as_str();
        warn!(
            channel_id = m.channel_id,
            error_code = %error_code,
            "SV2 server rejected UpdateChannel; keeping previous target"
        );
        // The upstream rejected a `max_target` change, so a value it accepted stays in force.
        let key = self.upstream_max_target_key(m.channel_id);
        self.upstream_max_targets.with_mut(&key, |bound| {
            bound.on_update_channel_error(Instant::now(), self.max_target_grace_period)
        });
        Ok(())
    }

    async fn handle_close_channel(
        &mut self,
        _server_id: Option<usize>,
        m: CloseChannelOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        // are we working in aggregated mode?
        if self.mode.is_aggregated() {
            // even if aggregated channel_id != m.channel_id, we should trigger fallback
            // because why would a sane server send a CloseChannel message to a different
            // channel?
            warn!(
                channel_id = m.channel_id,
                reason_code = %m.reason_code.as_str(),
                "SV2 server closed SV2 channel; disconnecting all SV1 clients"
            );
            return Err(TproxyError::fallback(
                TproxyErrorKind::AggregatedChannelClosed,
            ));
        }

        // tProxy's own channel serves no miner, so its close reaches none.
        let closes_idle_channel = self
            .idle_channel
            .with(|idle| match idle.state {
                IdleChannelState::Open {
                    channel_id,
                    group_channel_id,
                } if m.channel_id == channel_id || m.channel_id == group_channel_id => {
                    idle.state = IdleChannelState::Closed;
                    true
                }
                _ => false,
            })
            .map_err(TproxyError::shutdown)?;
        if closes_idle_channel {
            warn!(
                channel_id = m.channel_id,
                "The upstream closed tProxy's own channel, tProxy carries on without it"
            );
            return Ok(());
        }

        let group_channel = self.group_channels.remove(&m.channel_id);
        let closed_channel_ids;

        // we're not in aggregated mode
        // was the message sent to a group channel?
        if let Some((_, group_channel)) = group_channel {
            closed_channel_ids = group_channel.get_channel_ids().copied().collect::<Vec<_>>();
            for channel_id in &closed_channel_ids {
                self.extended_channels.remove(channel_id);
            }
        // if the message was not sent to a group channel, and we're not working in
        // aggregated mode,
        } else if self.extended_channels.remove(&m.channel_id).is_some() {
            closed_channel_ids = vec![m.channel_id];
            self.remove_channel_from_groups(m.channel_id);
        } else {
            debug!(
                channel_id = m.channel_id,
                "Ignoring CloseChannel for unknown channel ID"
            );
            return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
        }

        // SV1 has no channel-level close message. Forward one close per affected extended channel
        // so Sv1Server can terminate the corresponding TCP connection instead of leaving a miner
        // submitting shares for a channel that no longer exists upstream.
        for channel_id in closed_channel_ids {
            self.sv1_advertised_extranonce_prefixes.remove(&channel_id);
            // Each non-aggregated channel owns the share sequence counter and `max_target` bound
            // keyed by its ID.
            self.share_sequence_counters.remove(&channel_id);
            self.upstream_max_targets.remove(&channel_id);
            let mut close = m.clone();
            close.channel_id = channel_id;
            self.channel_manager_io
                .sv1_server_sender
                .send(MiningOwned::CloseChannel(close))
                .await
                .map_err(|error| {
                    debug!(error = ?error, channel_id, "Failed to forward message (channel closed)");
                    TproxyError::shutdown(TproxyErrorKind::ChannelErrorSender)
                })?;
        }
        self.reopen_idle_channel_without_miners().await?;

        Ok(())
    }

    async fn handle_set_extranonce_prefix(
        &mut self,
        _server_id: Option<usize>,
        m: SetExtranoncePrefixOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        if self.addresses_idle_channel(m.channel_id)? {
            debug!(
                "Ignoring SetExtranoncePrefix for tProxy's own SV2 channel, which serves no miner"
            );
            return Ok(());
        }

        let new_upstream_prefix = m.extranonce_prefix.to_owned_bytes();

        if self.mode.is_aggregated() {
            let (upstream_channel_id, upstream_rollable_extranonce_size) = self
                .extended_channels
                .with(&AGGREGATED_CHANNEL_ID, |channel| {
                    (
                        channel.get_channel_id(),
                        channel.get_rollable_extranonce_size(),
                    )
                })
                .ok_or_else(|| TproxyError::shutdown(TproxyErrorKind::ChannelNotFound))?;
            if m.channel_id != upstream_channel_id {
                debug!(
                    channel_id = m.channel_id,
                    upstream_channel_id,
                    "Ignoring SetExtranoncePrefix for unknown aggregated channel"
                );
                return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
            }

            let prefix_len = new_upstream_prefix.len();
            // Validate the aggregate layout before mutating the shared allocator and channels.
            // The wire prefix and u16 rollable size are bounded, so their sum cannot overflow.
            let total_extranonce_len = prefix_len + upstream_rollable_extranonce_size as usize;
            if total_extranonce_len > MAX_EXTRANONCE_LEN as usize {
                return Err(TproxyError::fallback(
                    TproxyErrorKind::InvalidExtranonceSize {
                        prefix_len,
                        rollable_size: upstream_rollable_extranonce_size,
                    },
                ));
            }

            self.aggregated_extranonce_allocator
                .with(|allocator| {
                    allocator
                        .as_mut()
                        .ok_or_else(|| {
                            TproxyError::shutdown(
                                TproxyErrorKind::MissingAggregatedExtranonceAllocator,
                            )
                        })?
                        .set_upstream_prefix(new_upstream_prefix.clone())
                        .map_err(|error| {
                            TproxyError::fallback(
                                TproxyErrorKind::AggregatedExtranonceAllocatorUpdateFailed(error),
                            )
                        })
                })
                .map_err(TproxyError::shutdown)??;

            // This sentinel channel stores the upstream wire value directly, so updating its
            // upstream-owned region replaces the whole prefix.
            self.extended_channels
                .with_mut(&AGGREGATED_CHANNEL_ID, |channel| {
                    channel.set_upstream_extranonce_prefix(&new_upstream_prefix)
                })
                .ok_or_else(|| TproxyError::shutdown(TproxyErrorKind::ChannelNotFound))?
                .map_err(|error| {
                    TproxyError::fallback(TproxyErrorKind::UpstreamExtranoncePrefixUpdateFailed {
                        channel_id: upstream_channel_id,
                        error,
                    })
                })?;

            let mut downstream_channel_ids = Vec::new();
            self.extended_channels.for_each(|channel_id, _| {
                if channel_id != AGGREGATED_CHANNEL_ID {
                    downstream_channel_ids.push(channel_id);
                }
            });

            for channel_id in downstream_channel_ids {
                let Some(update_result) = self.extended_channels.with_mut(
                    &channel_id,
                    |channel| -> TproxyResult<(), error::ChannelManager> {
                        // Allocated child channels keep `local_prefix | local_index` and their
                        // bitmap reservation while replacing only `upstream_prefix`.
                        channel
                            .set_upstream_extranonce_prefix(&new_upstream_prefix)
                            .map_err(|error| {
                                TproxyError::shutdown(
                                    TproxyErrorKind::UpstreamExtranoncePrefixUpdateFailed {
                                        channel_id,
                                        error,
                                    },
                                )
                            })?;
                        Ok(())
                    },
                ) else {
                    continue;
                };
                update_result?;
            }
            // Existing jobs retain their captured prefixes. The corresponding SV1 notifications
            // are emitted immediately before the first job that uses each new downstream prefix.
            return Ok(());
        }

        let channel_id = m.channel_id;
        let Some(update_result) = self.extended_channels.with_mut(
            &channel_id,
            |channel| -> TproxyResult<(), error::ChannelManager> {
                // The setter validates the complete extranonce transactionally, including
                // the preserved local suffix. No separate application-level size check is needed.
                // channels_sv2 replaces `upstream_prefix` while preserving any
                // `local_prefix | local_index` regions.
                channel
                    .set_upstream_extranonce_prefix(&new_upstream_prefix)
                    .map_err(|error| {
                        TproxyError::fallback(
                            TproxyErrorKind::UpstreamExtranoncePrefixUpdateFailed {
                                channel_id,
                                error,
                            },
                        )
                    })?;

                Ok(())
            },
        ) else {
            debug!(
                channel_id,
                "Ignoring SetExtranoncePrefix for unknown channel"
            );
            return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
        };

        update_result?;
        // Defer mining.set_extranonce until the exact job carrying this prefix is forwarded.

        Ok(())
    }

    async fn handle_submit_shares_success(
        &mut self,
        _server_id: Option<usize>,
        m: SubmitSharesSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);

        // In aggregated mode, the Pool responds with the upstream channel ID, but the
        // channel is stored under AGGREGATED_CHANNEL_ID in the shared channel map.
        // In non-aggregated mode, m.channel_id matches the shared channel map key directly.
        let key = if self.mode.is_aggregated() {
            AGGREGATED_CHANNEL_ID
        } else {
            m.channel_id
        };

        // if None, the channel may be closed/missing, so we ignore this accounting update
        self.extended_channels.with_mut(&key, |ch| {
            ch.on_share_acknowledgement(m.new_submits_accepted_count, m.new_shares_sum);
        });

        Ok(())
    }

    async fn handle_submit_shares_error(
        &mut self,
        _server_id: Option<usize>,
        m: SubmitSharesErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        let error_code = m.error_code.as_str();
        if error_code == "stale-share" {
            info!(
                "SV2 server rejected a stale share on SV2 channel {}",
                m.channel_id
            );
        } else {
            warn!(
                channel_id = m.channel_id,
                error_code = %error_code,
                "SV2 server rejected a share"
            );
        }

        let key = if self.mode.is_aggregated() {
            AGGREGATED_CHANNEL_ID
        } else {
            m.channel_id
        };

        // if None, the channel may be closed/missing, so we ignore this accounting update
        self.extended_channels.with_mut(&key, |ch| {
            ch.on_share_rejection(error_code);
        });

        Ok(())
    }

    async fn handle_new_mining_job(
        &mut self,
        _server_id: Option<usize>,
        m: NewMiningJobOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        warn!("NewMiningJob ignored: Translator Proxy only supports extended mining jobs");
        Ok(())
    }

    async fn handle_new_extended_mining_job(
        &mut self,
        _server_id: Option<usize>,
        m: NewExtendedMiningJobOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        if self.addresses_idle_channel(m.channel_id)? {
            debug!(
                "Ignoring NewExtendedMiningJob for tProxy's own SV2 channel, which serves no miner"
            );
            return Ok(());
        }

        // tProxy declares version rolling as required in SetupConnection. Most SV1 miners need it
        // to produce usable shares, so forwarding a job that disables it would make tProxy discard
        // otherwise valid miner work during local validation. Treat the inconsistent upstream
        // response as a connection failure before exposing the job to any downstream.
        if !m.version_rolling_allowed {
            warn!(
                channel_id = m.channel_id,
                "Upstream sent NewExtendedMiningJob with version rolling disabled after accepting it as a required feature"
            );
            return Err(TproxyError::fallback(
                TproxyErrorKind::VersionRollingNotAllowed,
            ));
        }

        let (channels, _, prev_hash) = self.describe_job_target(m.channel_id);
        match (m.is_future(), prev_hash) {
            (true, _) => info!(
                "Future job {} received from the SV2 server for {channels}, waiting for its previous block hash",
                m.job_id
            ),
            (false, Some(prev_hash)) => info!(
                "Job {} received from the SV2 server for {channels} (previous block hash {prev_hash})",
                m.job_id
            ),
            (false, None) => info!(
                "Job {} received from the SV2 server for {channels}",
                m.job_id
            ),
        }

        let m_static = m.clone();

        // we update the channel states and keep track of the messages that need to be sent to the
        // SV1Server
        let new_extended_mining_job_messages_sv1_server = {
            let mut new_extended_mining_job_messages = Vec::new();

            // are we in aggregated mode?
            if self.mode.is_aggregated() {
                // Validate that the message is for the aggregated channel or its group
                let (aggregated_channel_id, full_extranonce_size) = self
                    .extended_channels
                    .with(&AGGREGATED_CHANNEL_ID, |aggregated_channel| {
                        (
                            aggregated_channel.get_channel_id(),
                            aggregated_channel.get_full_extranonce_size(),
                        )
                    })
                    .ok_or(TproxyError::fallback(TproxyErrorKind::ChannelNotFound))?;

                // here, we are assuming that since we are in aggregated mode, there should
                // be only one single group channel and the
                // aggregated channel must belong to it
                let mut group_channel_id = None;
                self.group_channels.for_each(|channel_id, _| {
                    group_channel_id.get_or_insert(channel_id);
                });
                let Some(group_channel_id) = group_channel_id else {
                    warn!(
                        aggregated_channel_id,
                        "Aggregated channel does not belong to any group channel"
                    );
                    return Err(TproxyError::fallback(TproxyErrorKind::ChannelNotFound));
                };

                // was the message sent to the aggregated channel?
                if aggregated_channel_id == m_static.channel_id
                    || group_channel_id == m_static.channel_id
                {
                    self.verify_payout_distribution(&m_static, full_extranonce_size)?;

                    self.extended_channels
                        .try_for_each_mut(|_, extended_channel| {
                            extended_channel
                                .on_new_extended_mining_job(m_static.clone())
                                .map_err(|e| {
                                    warn!(
                                        error = ?e,
                                        channel_id = m_static.channel_id,
                                        "Failed to process new extended mining job"
                                    );
                                    TproxyError::fallback(
                                        TproxyErrorKind::FailedToProcessNewExtendedMiningJob,
                                    )
                                })
                        })?;

                    // only send this message to the SV1Server if it's not a future job
                    if !m_static.is_future() {
                        let mut new_extended_mining_job_message = m_static.clone();
                        new_extended_mining_job_message.channel_id = AGGREGATED_CHANNEL_ID; // this is done so that every aggregated downstream
                        // will receive the NewExtendedMiningJob message
                        new_extended_mining_job_messages.push(new_extended_mining_job_message);
                    }
                } else {
                    // we got a nonsense channel id, we should log an error and ignore the
                    // message
                    debug!(
                        channel_id = m_static.channel_id,
                        "Ignoring NewExtendedMiningJob for unknown channel"
                    );
                    return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
                }
            // we're not in aggregated mode
            // was the message sent to a group channel?
            } else if let Some(messages) =
                self.group_channels
                    .with_mut(&m.channel_id, |group_channel| {
                        let full_extranonce_size =
                            group_channel.get_full_extranonce_size().ok_or_else(|| {
                                warn!(
                                    group_channel_id = m.channel_id,
                                    "Group channel has no full extranonce size"
                                );
                                TproxyError::fallback(TproxyErrorKind::ChannelNotFound)
                            })?;
                        self.verify_payout_distribution(&m_static, full_extranonce_size)?;

                        // update group channel state
                        group_channel.on_new_extended_mining_job(m_static.clone());
                        let channel_ids: Vec<_> =
                            group_channel.get_channel_ids().copied().collect();
                        let mut messages = Vec::new();

                        // process the message for each individual channel on the group
                        for channel_id in channel_ids {
                            let message = self
                                .extended_channels
                                .with_mut(&channel_id, |channel| {
                                    let mut job = m_static.clone();
                                    job.channel_id = channel_id;

                                    // update each channel state
                                    channel.on_new_extended_mining_job(job.clone()).map_err(
                                        |e| {
                                            warn!(
                                                error = ?e,
                                                channel_id,
                                                "Failed to process new extended mining job"
                                            );
                                            TproxyError::fallback(
                                            TproxyErrorKind::FailedToProcessNewExtendedMiningJob,
                                        )
                                        },
                                    )?;

                                    Ok::<_, Self::Error>(if !job.is_future() {
                                        Some(job)
                                    } else {
                                        None
                                    })
                                })
                                .ok_or(TproxyError::fallback(TproxyErrorKind::ChannelNotFound))??;
                            if let Some(message) = message {
                                messages.push(message);
                            }
                        }
                        Ok::<_, Self::Error>(messages)
                    })
            {
                new_extended_mining_job_messages.extend(messages?);
            // if the message was not sent to a group channel, we need to check if we're
            // working in aggregated mode
            } else {
                let message = self
                    .extended_channels
                    .with_mut(&m_static.channel_id, |channel| {
                        self.verify_payout_distribution(
                            &m_static,
                            channel.get_full_extranonce_size(),
                        )?;

                        // update channel state
                        channel
                            .on_new_extended_mining_job(m_static.clone())
                            .map_err(|e| {
                                warn!(
                                    error = ?e,
                                    channel_id = m_static.channel_id,
                                    "Failed to process new extended mining job"
                                );
                                TproxyError::fallback(
                                    TproxyErrorKind::FailedToProcessNewExtendedMiningJob,
                                )
                            })?;

                        Ok::<_, Self::Error>(if !m_static.is_future() {
                            Some(m_static.clone())
                        } else {
                            None
                        })
                    });
                let Some(message) = message else {
                    debug!(
                        channel_id = m_static.channel_id,
                        "Ignoring NewExtendedMiningJob for unknown channel"
                    );
                    return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
                };

                // only send this message to the SV1Server if it's not a future job
                if let Some(message) = message? {
                    new_extended_mining_job_messages.push(message);
                }
            }
            Ok::<Vec<NewExtendedMiningJobOwned>, Self::Error>(new_extended_mining_job_messages)
        }?;

        // now we need to send the NewExtendedMiningJob message(s) to the SV1Server
        for message in new_extended_mining_job_messages_sv1_server {
            self.forward_job_to_sv1_server(message).await?;
        }
        Ok(())
    }

    async fn handle_set_new_prev_hash(
        &mut self,
        _server_id: Option<usize>,
        m: SetNewPrevHashOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        if self.addresses_idle_channel(m.channel_id)? {
            debug!("Ignoring SetNewPrevHash for tProxy's own SV2 channel, which serves no miner");
            return Ok(());
        }
        let (channels, plural, _) = self.describe_job_target(m.channel_id);
        info!(
            "New previous block hash {} from the SV2 server, {channels} {} job {}",
            format_prev_hash(&m.prev_hash.to_array()),
            if plural { "start" } else { "starts" },
            m.job_id
        );
        let mut m_static = m.clone();

        // we update the channel states and keep track of the messages that need to be sent to the
        // SV1Server
        let (set_new_prev_hash_messages_sv1_server, new_extended_mining_job_messages_sv1_server) =
            {
                let mut set_new_prev_hash_messages = Vec::new();
                let mut new_extended_mining_job_messages = Vec::new();

                if self.mode.is_aggregated() {
                    // Validate that the message is for the aggregated channel or its group
                    let aggregated_channel_id = self
                        .extended_channels
                        .with(&AGGREGATED_CHANNEL_ID, |channel| channel.get_channel_id())
                        .ok_or(TproxyError::fallback(TproxyErrorKind::ChannelNotFound))?;

                    // does aggregated channel belong to some group channel?
                    // here, we are assuming that since we are in aggregated mode, there
                    // should be only one single group channel
                    // and the aggregated channel must belong to it
                    let mut group_channel_id = None;
                    self.group_channels.for_each(|channel_id, _| {
                        group_channel_id.get_or_insert(channel_id);
                    });
                    let Some(group_channel_id) = group_channel_id else {
                        warn!(
                            aggregated_channel_id,
                            "Aggregated channel does not belong to any group channel"
                        );
                        return Err(TproxyError::fallback(TproxyErrorKind::ChannelNotFound));
                    };

                    // was the message sent to the aggregated channel?
                    if aggregated_channel_id == m.channel_id || group_channel_id == m.channel_id {
                        // No share has been accepted on the new `prev_hash` yet, and downstream
                        // channels are only given jobs on it from here on. The allocator keeps
                        // the extranonce prefix of a closed channel reserved while a `prev_hash`
                        // that channel worked on can still come back.
                        self.aggregated_extranonce_allocator
                            .with(|allocator| {
                                if let Some(allocator) = allocator {
                                    allocator.set_prev_hash(m.prev_hash.clone());
                                }
                            })
                            .map_err(TproxyError::shutdown)?;

                        // update all extended channel states
                        self.extended_channels
                            .try_for_each_mut(|_, extended_channel| {
                                extended_channel
                                    .on_set_new_prev_hash(m_static.clone())
                                    .map_err(|e| {
                                        warn!(
                                            error = ?e,
                                            channel_id = m.channel_id,
                                            "Failed to set new previous hash"
                                        );
                                        TproxyError::fallback(
                                            TproxyErrorKind::FailedToProcessSetNewPrevHash,
                                        )
                                    })
                            })?;

                        // make sure the SetNewPrevHash message is sent to the aggregated
                        // channel
                        m_static.channel_id = AGGREGATED_CHANNEL_ID;
                        set_new_prev_hash_messages.push(m_static.clone());

                        // for the aggregated channel, send one NewExtendedMiningJob message
                        // to the SV1Server (get active job after updating all channels)
                        let mut new_extended_mining_job_message = self
                            .extended_channels
                            .with(&AGGREGATED_CHANNEL_ID, |channel| {
                                channel
                                    .get_active_job()
                                    .expect("active job must exist")
                                    .clone()
                            })
                            .expect("aggregated channel must exist");
                        new_extended_mining_job_message.job_message.channel_id =
                            AGGREGATED_CHANNEL_ID;
                        new_extended_mining_job_messages
                            .push(new_extended_mining_job_message.job_message);
                    } else {
                        // we got a nonsense channel id, we should log an error and ignore
                        // the message
                        debug!(
                            channel_id = m_static.channel_id,
                            "Ignoring SetNewPrevHash for unknown channel"
                        );
                        return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
                    }
                // we are not in aggregated mode.. was the message sent to a group channel?
                } else if let Some(messages) =
                    self.group_channels
                        .with_mut(&m.channel_id, |group_channel| {
                            // update group channel state
                            group_channel
                                .on_set_new_prev_hash(m_static.clone())
                                .map_err(|e| {
                                    warn!(
                                        error = ?e,
                                        group_channel_id = m.channel_id,
                                        "Failed to set new previous hash on group channel"
                                    );
                                    TproxyError::fallback(
                                        TproxyErrorKind::FailedToProcessSetNewPrevHash,
                                    )
                                })?;
                            let channel_ids: Vec<_> =
                                group_channel.get_channel_ids().copied().collect();
                            let mut set_new_prev_hash_messages = Vec::new();
                            let mut new_extended_mining_job_messages = Vec::new();

                            // there's no aggregated channel, so we need to process the message for
                            // each individual channel on the group
                            for channel_id in channel_ids {
                                let new_extended_mining_job_message = self
                                    .extended_channels
                                    .with_mut(&channel_id, |channel| {
                                        channel.on_set_new_prev_hash(m_static.clone()).map_err(
                                            |e| {
                                                warn!(
                                                    error = ?e,
                                                    channel_id,
                                                    "Failed to set new previous hash on channel"
                                                );
                                                TproxyError::fallback(
                                                    TproxyErrorKind::FailedToProcessSetNewPrevHash,
                                                )
                                            },
                                        )?;

                                        let new_extended_mining_job_message = channel
                                            .get_active_job()
                                            .expect("active job must exist")
                                            .clone();
                                        Ok::<_, Self::Error>(
                                            new_extended_mining_job_message.job_message,
                                        )
                                    })
                                    .ok_or(TproxyError::fallback(
                                        TproxyErrorKind::ChannelNotFound,
                                    ))??;

                                // for each extended channel, send one SetNewPrevHash message to
                                // the SV1Server
                                let mut set_new_prev_hash_message = m_static.clone();
                                set_new_prev_hash_message.channel_id = channel_id;
                                set_new_prev_hash_messages.push(set_new_prev_hash_message);
                                new_extended_mining_job_messages
                                    .push(new_extended_mining_job_message);
                            }

                            Ok::<_, Self::Error>((
                                set_new_prev_hash_messages,
                                new_extended_mining_job_messages,
                            ))
                        })
                {
                    let messages = messages?;
                    set_new_prev_hash_messages.extend(messages.0);
                    new_extended_mining_job_messages.extend(messages.1);
                // if the message was not sent to a group channel, and we're not in aggregated
                // mode, we need to process the message for a specific channel
                } else {
                    let messages =
                        self.extended_channels
                            .with_mut(&m_static.channel_id, |channel| {
                                channel
                                    .on_set_new_prev_hash(m_static.clone())
                                    .map_err(|e| {
                                        warn!(
                                            error = ?e,
                                            channel_id = m_static.channel_id,
                                            "Failed to set new previous hash"
                                        );
                                        TproxyError::fallback(
                                            TproxyErrorKind::FailedToProcessSetNewPrevHash,
                                        )
                                    })?;

                                let new_extended_mining_job_message = channel
                                    .get_active_job()
                                    .expect("active job must exist")
                                    .clone();
                                Ok::<_, Self::Error>(new_extended_mining_job_message.job_message)
                            });
                    let Some(new_extended_mining_job_message) = messages else {
                        // we got a nonsense channel id, we should log an error and ignore the
                        // message
                        debug!(
                            channel_id = m_static.channel_id,
                            "Ignoring SetNewPrevHash for unknown channel"
                        );
                        return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
                    };

                    // make sure the SetNewPrevHash message is sent to the channel
                    set_new_prev_hash_messages.push(m_static.clone());

                    // for the channel, send one NewExtendedMiningJob message to the SV1Server
                    new_extended_mining_job_messages.push(new_extended_mining_job_message?);
                }
                Ok::<(Vec<SetNewPrevHashOwned>, Vec<NewExtendedMiningJobOwned>), Self::Error>((
                    set_new_prev_hash_messages,
                    new_extended_mining_job_messages,
                ))
            }?;

        // we need to send the SetNewPrevHash message(s) to the SV1Server
        for message in set_new_prev_hash_messages_sv1_server {
            self.channel_manager_io
                .sv1_server_sender
                .send(MiningOwned::SetNewPrevHash(message))
                .await
                .map_err(|e| {
                    debug!(error = ?e, "Failed to forward message (channel closed)");
                    TproxyError::shutdown(TproxyErrorKind::ChannelErrorSender)
                })?;
        }

        // we need to send the NewExtendedMiningJob message(s) to the SV1Server
        for message in new_extended_mining_job_messages_sv1_server {
            self.forward_job_to_sv1_server(message).await?;
        }

        Ok(())
    }

    async fn handle_set_custom_mining_job_success(
        &mut self,
        _server_id: Option<usize>,
        m: SetCustomMiningJobSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        warn!(
            "Ignoring unexpected SetCustomMiningJob.Success: Translator Proxy does not support custom mining jobs"
        );
        Err(TproxyError::log(TproxyErrorKind::UnexpectedMessage(
            0,
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS,
        )))
    }

    async fn handle_set_custom_mining_job_error(
        &mut self,
        _server_id: Option<usize>,
        m: SetCustomMiningJobErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        warn!(
            "Ignoring unexpected SetCustomMiningJob.Error: Translator Proxy does not support custom mining jobs"
        );
        Err(TproxyError::log(TproxyErrorKind::UnexpectedMessage(
            0,
            MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR,
        )))
    }

    /// Applies an upstream `SetTarget` to the channels it addresses and forwards it to the SV1
    /// server.
    ///
    /// The target is first checked against the `max_target` bound of every upstream channel it
    /// applies to: the addressed channel, every member of an addressed group, or the aggregated
    /// channel. A target the upstream is not allowed to send triggers fallback before any channel
    /// changes.
    async fn handle_set_target(
        &mut self,
        _server_id: Option<usize>,
        m: SetTargetOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);
        if self.addresses_idle_channel(m.channel_id)? {
            let target = Target::from_le_bytes(m.target.to_array());
            let max_target = self
                .idle_channel
                .with(|idle| {
                    idle.request
                        .as_ref()
                        .map(|request| Target::from_le_bytes(request.max_target.to_array()))
                })
                .map_err(TproxyError::shutdown)?;
            match max_target {
                Some(max_target) if target > max_target => warn!(
                    channel_id = m.channel_id,
                    %target,
                    %max_target,
                    "SV2 server set tProxy's own SV2 channel to a target easier than the requested max_target"
                ),
                _ => {
                    debug!("Ignoring SetTarget for tProxy's own SV2 channel, which serves no miner")
                }
            }
            return Ok(());
        }

        let m_static = m.clone();
        let new_target = Target::from_le_bytes(m.target.to_array());

        // Update the channel targets in the channel manager
        let set_target_messages_sv1_server = {
            let mut set_target_messages = Vec::new();

            // are in aggregated mode?
            if self.mode.is_aggregated() {
                let aggregated_channel_id = self
                    .extended_channels
                    .with(&AGGREGATED_CHANNEL_ID, |channel| channel.get_channel_id())
                    .ok_or(TproxyError::fallback(TproxyErrorKind::ChannelNotFound))?;

                // does aggregated channel belong to some group channel?
                // here, we are assuming that since we are in aggregated mode, there should
                // be only one single group channel and the
                // aggregated channel must belong to it
                let mut group_channel_id = None;
                self.group_channels.for_each(|channel_id, _| {
                    group_channel_id.get_or_insert(channel_id);
                });
                let Some(group_channel_id) = group_channel_id else {
                    warn!(
                        aggregated_channel_id,
                        "Aggregated channel does not belong to any group channel"
                    );
                    return Err(TproxyError::fallback(TproxyErrorKind::ChannelNotFound));
                };

                // was the message sent to the aggregated channel?
                if aggregated_channel_id == m.channel_id || group_channel_id == m.channel_id {
                    self.check_set_target_bounds(&[AGGREGATED_CHANNEL_ID], new_target)?;
                    // Update target for all extended channels (including AGGREGATED_CHANNEL_ID);
                    // an upstream that hands out a target no share can meet is misbehaving, so
                    // fall back
                    self.extended_channels.try_for_each_mut(|_, channel| {
                        channel
                            .set_target(Target::from_le_bytes(m.target.to_array()))
                            .map_err(|e| {
                                warn!(error = ?e, "Upstream SetTarget rejected by channel manager");
                                TproxyError::fallback(TproxyErrorKind::FailedToProcessSetTarget)
                            })
                    })?;

                    let mut message = m_static.clone();
                    message.channel_id = AGGREGATED_CHANNEL_ID;
                    set_target_messages.push(message);
                } else {
                    // we got a nonsense channel id, we should log an error and ignore the
                    // message
                    debug!(
                        channel_id = m_static.channel_id,
                        "Ignoring SetTarget for unknown channel"
                    );
                    return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
                }

            // we are not in aggregated mode... was the message sent to a group channel?
            } else if let Some(channel_ids) =
                self.group_channels.with(&m.channel_id, |group_channel| {
                    group_channel.get_channel_ids().copied().collect::<Vec<_>>()
                })
            {
                // The bound applies to each channel in the group.
                self.check_set_target_bounds(&channel_ids, new_target)?;
                // process the message for each individual channel on the group
                for channel_id in channel_ids {
                    self.extended_channels
                        .with_mut(&channel_id, |channel| {
                            channel.set_target(Target::from_le_bytes(m.target.to_array()))
                        })
                        .ok_or(TproxyError::fallback(TproxyErrorKind::ChannelNotFound))?
                        .map_err(|e| {
                            warn!(error = ?e, channel_id, "Upstream SetTarget rejected by channel manager");
                            TproxyError::fallback(TproxyErrorKind::FailedToProcessSetTarget)
                        })?;

                    let mut message = m_static.clone();
                    message.channel_id = channel_id;
                    set_target_messages.push(message);
                }
            // if the message was not sent to a group channel, and we're not in aggregated
            // mode, we need to process the message for a specific channel
            } else {
                self.check_set_target_bounds(&[m.channel_id], new_target)?;
                let Some(res) = self.extended_channels.with_mut(&m.channel_id, |channel| {
                    channel.set_target(Target::from_le_bytes(m.target.to_array()))
                }) else {
                    // we got a nonsense channel id, we should log an error and ignore the
                    // message
                    debug!(
                        channel_id = m_static.channel_id,
                        "Ignoring SetTarget for unknown channel"
                    );
                    return Err(TproxyError::log(TproxyErrorKind::ChannelNotFound));
                };
                res.map_err(|e| {
                    warn!(error = ?e, channel_id = m.channel_id, "Upstream SetTarget rejected by channel manager");
                    TproxyError::fallback(TproxyErrorKind::FailedToProcessSetTarget)
                })?;

                set_target_messages.push(m_static.clone());
            }

            Ok::<Vec<SetTargetOwned>, Self::Error>(set_target_messages)
        }?;

        // now we need to send the SetTarget message(s) to the SV1Server
        for message in set_target_messages_sv1_server {
            self.channel_manager_io
                .sv1_server_sender
                .send(MiningOwned::SetTarget(message))
                .await
                .map_err(|e| {
                    debug!(error = ?e, "Failed to forward message (channel closed)");
                    TproxyError::shutdown(TproxyErrorKind::ChannelErrorSender)
                })?;
        }

        Ok(())
    }

    async fn handle_set_group_channel(
        &mut self,
        _server_id: Option<usize>,
        m: SetGroupChannelOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        debug!("Received from SV2 server: {}", m);

        if m.group_channel_id == AGGREGATED_CHANNEL_ID {
            warn!(
                group_channel_id = m.group_channel_id,
                "Rejecting SetGroupChannel that uses tProxy's reserved broadcast identifier"
            );
            return Err(TproxyError::fallback(
                TproxyErrorKind::ChannelIdAlreadyInUse(m.group_channel_id),
            ));
        }

        // tProxy's own channel in non-aggregated mode serves no miner, so it joins no group.
        let mut new_channel_ids = Vec::new();
        for channel_id in m.channel_ids.clone().into_inner() {
            if !self.addresses_idle_channel(channel_id)? {
                new_channel_ids.push(channel_id);
            }
        }
        let aggregated_channel = if self.mode.is_aggregated() {
            Some(
                self.extended_channels
                    .with(&AGGREGATED_CHANNEL_ID, |channel| {
                        (channel.get_channel_id(), channel.get_full_extranonce_size())
                    })
                    .ok_or_else(|| TproxyError::fallback(TproxyErrorKind::ChannelNotFound))?,
            )
        } else {
            None
        };

        // Validate the complete replacement before changing any existing group. In aggregated
        // mode, SetGroupChannel carries the real upstream channel ID, while the corresponding
        // local channel state is stored under AGGREGATED_CHANNEL_ID.
        if let Some((aggregated_channel_id, _)) = aggregated_channel {
            if m.group_channel_id == aggregated_channel_id {
                return Err(TproxyError::fallback(
                    TproxyErrorKind::ChannelIdAlreadyInUse(aggregated_channel_id),
                ));
            }
        } else if self.extended_channels.contains_key(&m.group_channel_id) {
            warn!(
                group_channel_id = m.group_channel_id,
                "Rejecting SetGroupChannel that reinterprets an extended channel ID"
            );
            return Err(TproxyError::fallback(
                TproxyErrorKind::ChannelIdAlreadyInUse(m.group_channel_id),
            ));
        }

        let mut replacement_group = GroupChannel::new(m.group_channel_id);
        for channel_id in &new_channel_ids {
            if *channel_id == AGGREGATED_CHANNEL_ID {
                return Err(TproxyError::fallback(
                    TproxyErrorKind::ChannelIdAlreadyInUse(AGGREGATED_CHANNEL_ID),
                ));
            }

            let full_extranonce_size = match aggregated_channel {
                Some((aggregated_channel_id, full_extranonce_size))
                    if *channel_id == aggregated_channel_id =>
                {
                    full_extranonce_size
                }
                Some(_) => {
                    return Err(TproxyError::fallback(TproxyErrorKind::ChannelNotFound));
                }
                None => self
                    .extended_channels
                    .with(channel_id, |channel| channel.get_full_extranonce_size())
                    .ok_or_else(|| TproxyError::fallback(TproxyErrorKind::ChannelNotFound))?,
            };
            replacement_group
                .add_channel_id(*channel_id, full_extranonce_size)
                .map_err(|error| {
                    warn!(
                        error = ?error,
                        channel_id = *channel_id,
                        group_channel_id = m.group_channel_id,
                        "Failed to add channel ID to group channel"
                    );
                    TproxyError::fallback(TproxyErrorKind::FailedToAddChannelIdToGroupChannel(
                        error,
                    ))
                })?;
        }

        // Validation above makes this mutation phase infallible. Move the listed channels out of
        // their previous groups, remove the old definition of the target group, then install the
        // validated replacement.
        let mut groups_to_remove = Vec::new();
        self.group_channels.for_each_mut(|group_id, group| {
            for channel_id in &new_channel_ids {
                group.remove_channel_id(*channel_id);
            }
            if group.is_empty() {
                groups_to_remove.push(group_id);
            }
        });
        for group_id in groups_to_remove {
            self.group_channels.remove(&group_id);
        }
        self.group_channels.remove(&m.group_channel_id);
        if !new_channel_ids.is_empty() {
            self.group_channels
                .insert(m.group_channel_id, replacement_group);
        }

        Ok(())
    }
}

impl ChannelManager {
    /// Returns an ID that would collide when accepting an upstream channel-open success.
    /// Wire channel and group IDs must differ and cannot use the broadcast sentinel. Only
    /// non-aggregated mode stores wire channel IDs directly in the local channel maps; reusing
    /// an existing group is valid, but reinterpreting a channel as a group (or vice versa) is not.
    fn colliding_channel_id(
        &self,
        channel_id: ChannelId,
        group_channel_id: ChannelId,
    ) -> Option<ChannelId> {
        if channel_id == AGGREGATED_CHANNEL_ID || group_channel_id == AGGREGATED_CHANNEL_ID {
            return Some(AGGREGATED_CHANNEL_ID);
        }
        if !self.mode.is_aggregated() && self.extended_channels.contains_key(&group_channel_id) {
            return Some(group_channel_id);
        }
        if channel_id == group_channel_id
            || (!self.mode.is_aggregated()
                && (self.extended_channels.contains_key(&channel_id)
                    || self.group_channels.contains_key(&channel_id)))
        {
            return Some(channel_id);
        }
        None
    }

    #[allow(clippy::result_large_err)]
    fn verify_payout_distribution(
        &self,
        job: &NewExtendedMiningJobOwned,
        full_extranonce_size: usize,
    ) -> Result<(), TproxyError<error::ChannelManager>> {
        if let Some(expected_payout_distribution) = self.expected_payout_distribution() {
            expected_payout_distribution
                .validate_coinbase_tx_parts(
                    job.coinbase_tx_prefix.as_bytes(),
                    job.coinbase_tx_suffix.as_bytes(),
                    full_extranonce_size,
                )
                .map_err(|e| {
                    warn!(error = %e, "NewExtendedMiningJob failed payout verification");
                    TproxyError::fallback(TproxyErrorKind::PayoutVerificationFailed(e.to_string()))
                })?;
        }

        Ok(())
    }

    // Names, for operator-facing log lines, the SV2 channels a message sent to `channel_id`
    // applies to, whether there are several, and the previous block hash they currently mine on.
    //
    // A message sent to a group channel applies to every channel in it; in aggregated mode that
    // is the one aggregated channel.
    fn describe_job_target(&self, channel_id: ChannelId) -> (String, bool, Option<String>) {
        let prev_hash_of = |key: ChannelId| {
            self.extended_channels
                .with(&key, |channel| {
                    channel
                        .get_chain_tip()
                        .map(|tip| format_prev_hash(&tip.prev_hash().to_array()))
                })
                .flatten()
        };
        if self.mode.is_aggregated() {
            let id = self
                .extended_channels
                .with(&AGGREGATED_CHANNEL_ID, |channel| channel.get_channel_id())
                .unwrap_or(channel_id);
            return (
                format!("SV2 channel {id}"),
                false,
                prev_hash_of(AGGREGATED_CHANNEL_ID),
            );
        }
        match self.group_channels.with(&channel_id, |group| {
            group.get_channel_ids().copied().collect::<Vec<_>>()
        }) {
            Some(members) => (
                match members.as_slice() {
                    [member] => format!("SV2 channel {member}"),
                    _ => format!(
                        "{} SV2 channels (group channel {channel_id})",
                        members.len()
                    ),
                },
                members.len() != 1,
                members.first().and_then(|&member| prev_hash_of(member)),
            ),
            None => (
                format!("SV2 channel {channel_id}"),
                false,
                prev_hash_of(channel_id),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TproxyMode, error::Action};
    use async_channel::{Receiver, unbounded};
    use stratum_apps::utils::types::Hashrate;

    fn pending_request(
        user_identity: &str,
        nominal_hashrate: Hashrate,
        min_extranonce_size: usize,
        max_target: Target,
    ) -> PendingChannelRequest {
        PendingChannelRequest {
            user_identity: user_identity.to_string(),
            nominal_hashrate,
            min_extranonce_size,
            max_target,
        }
    }

    fn channel_manager_with_mode(mode: TproxyMode) -> (ChannelManager, Receiver<MiningOwned>) {
        let (upstream_sender, _upstream_receiver_for_test) = unbounded();
        let (_upstream_sender_for_test, upstream_receiver) = unbounded();
        let (sv1_server_sender, sv1_server_receiver_for_test) = unbounded();
        let (_sv1_server_sender_for_test, sv1_server_receiver) = unbounded();

        (
            ChannelManager::new(
                upstream_sender,
                upstream_receiver,
                sv1_server_sender,
                sv1_server_receiver,
                vec![],
                vec![],
                mode,
                None,
                #[cfg(feature = "monitoring")]
                true,
            ),
            sv1_server_receiver_for_test,
        )
    }

    fn channel_manager() -> (ChannelManager, Receiver<MiningOwned>) {
        channel_manager_with_mode(TproxyMode::NonAggregated)
    }

    fn open_success(
        request_id: u32,
        channel_id: u32,
        group_channel_id: u32,
        prefix_byte: u8,
        extranonce_size: u16,
    ) -> OpenExtendedMiningChannelSuccessOwned {
        OpenExtendedMiningChannelSuccessOwned {
            request_id,
            channel_id,
            target: [0xff; 32].into(),
            extranonce_size,
            extranonce_prefix: vec![prefix_byte; 4].try_into().unwrap(),
            group_channel_id,
        }
    }

    fn extended_channel(channel_id: u32) -> ExtendedChannel {
        ExtendedChannel::new(
            channel_id,
            format!("miner-{channel_id}"),
            ExtranoncePrefix::from_wire(vec![channel_id as u8; 4]).unwrap(),
            Target::from_le_bytes([0xff; 32]),
            1.0,
            true,
            4,
            None,
        )
        .unwrap()
    }

    fn assert_collision(error: TproxyError<error::ChannelManager>, channel_id: u32) {
        assert!(matches!(error.action, Action::Fallback));
        assert!(matches!(
            error.kind,
            TproxyErrorKind::ChannelIdAlreadyInUse(id) if id == channel_id
        ));
    }

    #[test]
    fn collision_lookup_preserves_wire_and_local_namespaces() {
        for mode in [TproxyMode::Aggregated, TproxyMode::NonAggregated] {
            let (manager, _) = channel_manager_with_mode(mode);
            manager.extended_channels.insert(7, extended_channel(7));
            manager.group_channels.insert(100, GroupChannel::new(100));

            let local_collision = |id| (!manager.mode.is_aggregated()).then_some(id);
            for (channel_id, group_id, expected) in [
                (8, 200, None),
                (8, 100, None), // Another channel may join the existing group.
                (8, 8, Some(8)),
                (7, 7, Some(7)),
                (7, 100, local_collision(7)),
                (100, 200, local_collision(100)),
                (8, 7, local_collision(7)),
                (100, 7, local_collision(7)), // Report the conflicting group ID first.
                (AGGREGATED_CHANNEL_ID, 7, Some(AGGREGATED_CHANNEL_ID)),
                (7, AGGREGATED_CHANNEL_ID, Some(AGGREGATED_CHANNEL_ID)),
            ] {
                assert_eq!(
                    manager.colliding_channel_id(channel_id, group_id),
                    expected,
                    "channel {channel_id}, group {group_id}, aggregated {}",
                    manager.mode.is_aggregated()
                );
            }
        }
    }

    #[tokio::test]
    async fn rejects_open_success_easier_than_the_requested_max_target() {
        for mode in [TproxyMode::NonAggregated, TproxyMode::Aggregated] {
            let (mut manager, sv1_server_receiver) = channel_manager_with_mode(mode);
            let max_target = Target::from_le_bytes([0x11; 32]);
            let request_id = if mode.is_aggregated() {
                OWN_CHANNEL_REQUEST_ID
            } else {
                1
            };
            manager
                .pending_downstream_channels
                .insert(request_id, pending_request("miner", 1.0, 4, max_target));
            // `open_success` assigns the easiest possible target.
            let error = manager
                .handle_open_extended_mining_channel_success(
                    None,
                    open_success(request_id, 7, 100, 0xaa, 4),
                    None,
                )
                .await
                .unwrap_err();

            assert!(matches!(error.action, Action::Fallback));
            assert!(matches!(
                error.kind,
                TproxyErrorKind::InitialTargetAboveMaxTarget
            ));
            assert!(!manager.extended_channels.contains_key(&7));
            assert!(!manager.group_channels.contains_key(&100));
            assert!(sv1_server_receiver.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn accepts_open_success_within_the_requested_max_target() {
        let (mut manager, sv1_server_receiver) = channel_manager();
        let max_target = Target::from_le_bytes([0x11; 32]);
        let harder_target = Target::from_le_bytes([0x01; 32]);
        for (request_id, channel_id, target) in [(1, 7, max_target), (2, 8, harder_target)] {
            manager
                .pending_downstream_channels
                .insert(request_id, pending_request("miner", 1.0, 4, max_target));
            let mut success = open_success(request_id, channel_id, 100, 0xaa, 4);
            success.target = target.to_le_bytes().into();
            manager
                .handle_open_extended_mining_channel_success(None, success, None)
                .await
                .unwrap();
            assert!(matches!(
                sv1_server_receiver.try_recv(),
                Ok(MiningOwned::OpenExtendedMiningChannelSuccess(success)) if success.channel_id == channel_id
            ));
        }
    }

    // The shared channel that aggregated mode opens before any miner connects answers no miner,
    // and a miner whose request waited for it gets the first downstream channel once it opens.
    #[tokio::test]
    async fn aggregated_channel_opened_without_a_miner_serves_waiting_miners() {
        let (mut manager, sv1_server_receiver) = channel_manager_with_mode(TproxyMode::Aggregated);
        let max_target = Target::from_le_bytes([0xff; 32]);
        manager
            .aggregated_channel_state
            .set(AggregatedState::Pending);
        manager.pending_downstream_channels.insert(
            OWN_CHANNEL_REQUEST_ID,
            pending_request("user", 1.0, 4, max_target),
        );
        manager
            .pending_downstream_channels
            .insert(1, pending_request("user.miner1", 1.0, 4, max_target));

        manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(OWN_CHANNEL_REQUEST_ID, 7, 100, 0xaa, 12),
                None,
            )
            .await
            .unwrap();

        assert!(manager.aggregated_channel_state.get() == AggregatedState::Connected);
        assert_eq!(
            manager
                .extended_channels
                .with(&AGGREGATED_CHANNEL_ID, |channel| channel.get_channel_id()),
            Some(7)
        );
        assert!(manager.pending_downstream_channels.is_empty());
        let mut successes = Vec::new();
        while let Ok(message) = sv1_server_receiver.try_recv() {
            if let MiningOwned::OpenExtendedMiningChannelSuccess(success) = message {
                successes.push((success.request_id, success.channel_id));
            }
        }
        assert_eq!(successes, vec![(1, 1)]);
    }

    // In aggregated mode a miner's request waits for the shared channel and is never sent
    // upstream, so a success carrying its request ID is dropped without touching any state, and
    // the miner is still served once the shared channel opens.
    #[tokio::test]
    async fn aggregated_mode_ignores_open_success_for_a_request_not_sent_upstream() {
        let (mut manager, sv1_server_receiver) = channel_manager_with_mode(TproxyMode::Aggregated);
        let max_target = Target::from_le_bytes([0xff; 32]);
        manager
            .aggregated_channel_state
            .set(AggregatedState::Pending);
        manager.pending_downstream_channels.insert(
            OWN_CHANNEL_REQUEST_ID,
            pending_request("user", 1.0, 4, max_target),
        );
        manager
            .pending_downstream_channels
            .insert(1, pending_request("user.miner1", 1.0, 4, max_target));

        let error = manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(1, 7, 100, 0xaa, 12),
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(error.action, Action::Log));
        assert!(matches!(
            error.kind,
            TproxyErrorKind::PendingChannelNotFound(1)
        ));
        assert!(manager.aggregated_channel_state.get() == AggregatedState::Pending);
        assert_eq!(manager.pending_downstream_channels.len(), 2);
        assert!(manager.extended_channels.is_empty());
        assert!(manager.group_channels.is_empty());
        assert!(sv1_server_receiver.try_recv().is_err());

        manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(OWN_CHANNEL_REQUEST_ID, 8, 100, 0xaa, 12),
                None,
            )
            .await
            .unwrap();

        assert!(manager.aggregated_channel_state.get() == AggregatedState::Connected);
        assert!(manager.pending_downstream_channels.is_empty());
        let mut successes = Vec::new();
        while let Ok(message) = sv1_server_receiver.try_recv() {
            if let MiningOwned::OpenExtendedMiningChannelSuccess(success) = message {
                successes.push((success.request_id, success.channel_id));
            }
        }
        assert_eq!(successes, vec![(1, 1)]);
    }

    #[tokio::test]
    async fn rejects_open_success_that_reuses_a_live_channel_id() {
        let (mut manager, sv1_server_receiver) = channel_manager();
        manager.pending_downstream_channels.insert(
            1,
            pending_request("first-miner", 1.0, 4, Target::from_le_bytes([0xff; 32])),
        );
        manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(1, 7, 100, 0xaa, 4),
                None,
            )
            .await
            .unwrap();
        sv1_server_receiver.recv().await.unwrap();

        manager.pending_downstream_channels.insert(
            2,
            pending_request("second-miner", 1.0, 6, Target::from_le_bytes([0xff; 32])),
        );
        let error = manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(2, 7, 200, 0xbb, 6),
                None,
            )
            .await
            .unwrap_err();

        assert_collision(error, 7);
        assert_eq!(
            manager
                .extended_channels
                .with(&7, |channel| channel.get_full_extranonce_size()),
            Some(8)
        );
        assert!(
            manager
                .group_channels
                .with(&100, |group| group.has_channel_id(7))
                .unwrap_or(false)
        );
        assert!(!manager.group_channels.contains_key(&200));
        assert!(sv1_server_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejects_open_success_that_reinterprets_its_channel_as_a_group() {
        let (mut manager, sv1_server_receiver) = channel_manager();
        manager.pending_downstream_channels.insert(
            1,
            pending_request("miner", 1.0, 4, Target::from_le_bytes([0xff; 32])),
        );

        let error = manager
            .handle_open_extended_mining_channel_success(None, open_success(1, 7, 7, 0xaa, 4), None)
            .await
            .unwrap_err();

        assert_collision(error, 7);
        assert!(!manager.extended_channels.contains_key(&7));
        assert!(!manager.group_channels.contains_key(&7));
        assert!(sv1_server_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejects_open_success_that_shadows_a_live_group() {
        let (mut manager, sv1_server_receiver) = channel_manager();
        manager.group_channels.insert(7, GroupChannel::new(7));
        manager.pending_downstream_channels.insert(
            1,
            pending_request("miner", 1.0, 4, Target::from_le_bytes([0xff; 32])),
        );

        let error = manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(1, 7, 100, 0xaa, 4),
                None,
            )
            .await
            .unwrap_err();

        assert_collision(error, 7);
        assert!(manager.group_channels.contains_key(&7));
        assert!(!manager.group_channels.contains_key(&100));
        assert!(!manager.extended_channels.contains_key(&7));
        assert!(sv1_server_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejects_group_id_that_shadows_a_live_extended_channel() {
        let (mut manager, _sv1_server_receiver) = channel_manager();
        manager.extended_channels.insert(7, extended_channel(7));
        manager.extended_channels.insert(8, extended_channel(8));

        let error = manager
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 7,
                    channel_ids: vec![8].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap_err();

        assert_collision(error, 7);
        assert!(!manager.group_channels.contains_key(&7));
        assert!(manager.extended_channels.contains_key(&7));
        assert!(manager.extended_channels.contains_key(&8));
    }

    #[tokio::test]
    async fn rejects_reserved_channel_id_in_aggregated_mode() {
        let (mut manager, sv1_server_receiver) = channel_manager_with_mode(TproxyMode::Aggregated);
        manager.pending_downstream_channels.insert(
            OWN_CHANNEL_REQUEST_ID,
            pending_request("miner", 1.0, 4, Target::from_le_bytes([0xff; 32])),
        );

        let error = manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(OWN_CHANNEL_REQUEST_ID, AGGREGATED_CHANNEL_ID, 100, 0xaa, 4),
                None,
            )
            .await
            .unwrap_err();

        assert_collision(error, AGGREGATED_CHANNEL_ID);
        assert!(manager.extended_channels.is_empty());
        assert!(manager.group_channels.is_empty());
        assert!(sv1_server_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn rejects_reserved_group_id() {
        let (mut manager, sv1_server_receiver) = channel_manager();
        manager.pending_downstream_channels.insert(
            1,
            pending_request("miner", 1.0, 4, Target::from_le_bytes([0xff; 32])),
        );

        let error = manager
            .handle_open_extended_mining_channel_success(
                None,
                open_success(1, 7, AGGREGATED_CHANNEL_ID, 0xaa, 4),
                None,
            )
            .await
            .unwrap_err();

        assert_collision(error, AGGREGATED_CHANNEL_ID);
        assert!(manager.extended_channels.is_empty());
        assert!(manager.group_channels.is_empty());
        assert!(sv1_server_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn invalid_set_group_channel_does_not_mutate_existing_groups() {
        let (mut manager, _sv1_server_receiver) = channel_manager();
        manager.extended_channels.insert(7, extended_channel(7));
        let mut original_group = GroupChannel::new(100);
        original_group.add_channel_id(7, 8).unwrap();
        manager.group_channels.insert(100, original_group);

        let error = manager
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 200,
                    channel_ids: vec![7, 999].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(error.action, Action::Fallback));
        assert!(matches!(error.kind, TproxyErrorKind::ChannelNotFound));
        assert!(
            manager
                .group_channels
                .with(&100, |group| group.has_channel_id(7))
                .unwrap_or(false)
        );
        assert!(!manager.group_channels.contains_key(&200));
    }

    #[tokio::test]
    async fn aggregated_set_group_channel_uses_the_wire_channel_id() {
        let (mut manager, _sv1_server_receiver) = channel_manager_with_mode(TproxyMode::Aggregated);
        manager
            .extended_channels
            .insert(AGGREGATED_CHANNEL_ID, extended_channel(7));
        let mut original_group = GroupChannel::new(100);
        original_group.add_channel_id(7, 8).unwrap();
        manager.group_channels.insert(100, original_group);

        manager
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 200,
                    channel_ids: vec![7].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap();

        assert!(!manager.group_channels.contains_key(&100));
        assert!(
            manager
                .group_channels
                .with(&200, |group| group.has_channel_id(7))
                .unwrap_or(false)
        );
    }

    #[tokio::test]
    async fn invalid_aggregated_set_group_channel_preserves_existing_group() {
        let (mut manager, _sv1_server_receiver) = channel_manager_with_mode(TproxyMode::Aggregated);
        manager
            .extended_channels
            .insert(AGGREGATED_CHANNEL_ID, extended_channel(7));
        let mut original_group = GroupChannel::new(100);
        original_group.add_channel_id(7, 8).unwrap();
        manager.group_channels.insert(100, original_group);

        let error = manager
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: 200,
                    channel_ids: vec![8].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(error.action, Action::Fallback));
        assert!(matches!(error.kind, TproxyErrorKind::ChannelNotFound));
        assert!(
            manager
                .group_channels
                .with(&100, |group| group.has_channel_id(7))
                .unwrap_or(false)
        );
        assert!(!manager.group_channels.contains_key(&200));
    }

    #[tokio::test]
    async fn aggregated_set_group_channel_rejects_reserved_group_id_without_mutation() {
        let (mut manager, _sv1_server_receiver) = channel_manager_with_mode(TproxyMode::Aggregated);
        manager
            .extended_channels
            .insert(AGGREGATED_CHANNEL_ID, extended_channel(7));
        let mut original_group = GroupChannel::new(100);
        original_group.add_channel_id(7, 8).unwrap();
        manager.group_channels.insert(100, original_group);

        let error = manager
            .handle_set_group_channel(
                None,
                SetGroupChannelOwned {
                    group_channel_id: AGGREGATED_CHANNEL_ID,
                    channel_ids: vec![7].try_into().unwrap(),
                },
                None,
            )
            .await
            .unwrap_err();

        assert_collision(error, AGGREGATED_CHANNEL_ID);
        assert!(
            manager
                .group_channels
                .with(&100, |group| group.has_channel_id(7))
                .unwrap_or(false)
        );
        assert!(!manager.group_channels.contains_key(&AGGREGATED_CHANNEL_ID));
    }
}
