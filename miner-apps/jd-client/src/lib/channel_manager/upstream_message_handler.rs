use std::sync::atomic::Ordering;
use stratum_apps::stratum_core::mining_sv2::{
    CloseChannelOwned, NewExtendedMiningJobOwned, NewMiningJobOwned,
    OpenExtendedMiningChannelSuccessOwned, OpenMiningChannelErrorOwned,
    OpenStandardMiningChannelSuccessOwned, SetCustomMiningJobErrorOwned,
    SetCustomMiningJobSuccessOwned, SetExtranoncePrefixOwned, SetGroupChannelOwned,
    SetNewPrevHashOwned, SetTargetOwned, SubmitSharesErrorOwned, SubmitSharesSuccessOwned,
    UpdateChannelErrorOwned,
};

use std::time::Instant;
use stratum_apps::{
    stratum_core::{
        bitcoin::Target,
        channels_sv2::{
            client::{error::ExtendedChannelError, extended::ExtendedChannel},
            extranonce_manager::{ExtranonceAllocator, ExtranoncePrefix, MAX_EXTRANONCE_LEN},
            server::jobs::factory::JobFactory,
        },
        handlers_sv2::{
            HandleMiningMessagesFromClientOwnedAsync, HandleMiningMessagesFromServerOwnedAsync,
        },
        mining_sv2::*,
        parsers_sv2::{AnyMessageOwned, MiningOwned, Tlv},
    },
    upstream_channel::{MAX_TARGET_GRACE_PERIOD, UpstreamMaxTarget},
    utils::types::OutboundFrame,
};
use tracing::{debug, error, info, warn};

use crate::{
    channel_manager::{
        ChannelManager, CustomJobStage, JDC_LOCAL_PREFIX_BYTES, JDC_MAX_CHANNELS, JDC_RANDOM_BYTES,
        downstream_message_handler::RouteMessageTo,
    },
    error::{self, Action, JDCError, JDCErrorKind},
    utils::{UpstreamState, create_close_channel_msg, validate_cached_share},
};

#[cfg_attr(not(test), hotpath::measure_all)]
impl HandleMiningMessagesFromServerOwnedAsync for ChannelManager {
    type Error = JDCError<error::ChannelManager>;

    fn get_negotiated_extensions_with_server(
        &self,
        _server_id: Option<usize>,
    ) -> Result<Vec<u16>, Self::Error> {
        self.negotiated_extensions
            .with(|data| data.clone())
            .map_err(JDCError::stop_mining)
    }

    // Handles an unexpected `OpenStandardMiningChannelSuccess` message from the upstream.
    //
    // The Job Declarator Client (JDC) only supports extended channel when
    // communicating with upstream peer. A standard channel success answers
    // nothing JDC asked for, so JDC cannot use this upstream and falls back.
    async fn handle_open_standard_mining_channel_success(
        &mut self,
        _server_id: Option<usize>,
        msg: OpenStandardMiningChannelSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);
        info!(
            "⚠️ JDC can only open extended channels with the upstream server, preparing fallback."
        );
        Err(JDCError::fallback(
            JDCErrorKind::OpenStandardMiningChannelError,
        ))
    }

    // Handles `OpenExtendedMiningChannelSuccess` messages from upstream.
    //
    // Only the answer to the open JDC is waiting for is acted on (see `pending_upstream_open`),
    // and any other success is ignored and logged. That answer establishes a client-side extended
    // channel, with the hashrate JDC asked for:
    // - With no downstream waiting for it, the channel is closed and the upstream state goes back
    //   from `Pending` to `NoChannel`.
    // - A channel JDC can't use makes JDC fall back before anything is installed: an extranonce too
    //   small for JDC's prefix and the rollable bytes it reserves, or longer than
    //   `MAX_EXTRANONCE_LEN` with its prefix, a target easier than the `max_target` JDC asked for,
    //   a layout JDC can't build its extranonce allocator from, a full extranonce too large for the
    //   coinbase scriptSig, or one `ExtendedChannel` refuses, such as a target no share can meet.
    // - Otherwise, we configure the extranonce factory, start tracking the `max_target` the
    //   channel's `SetTarget` is bound by, create a new `ExtendedChannel` and `JobFactory`, and
    //   update the upstream state from `Pending` to `Connected`.
    //
    // Once the upstream state transitions to `Connected`, all pending downstream requests are
    // processed, and downstream channels are opened accordingly.
    async fn handle_open_extended_mining_channel_success(
        &mut self,
        _server_id: Option<usize>,
        msg: OpenExtendedMiningChannelSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);

        // Only the answer to the open JDC is waiting for sets up the upstream channel. Any other
        // success, such as a replay of one already handled, answers nothing JDC asked for, so it
        // is ignored before it can change the channel JDC has or is opening.
        let Some(requested) = self.pending_upstream_open(msg.request_id)? else {
            warn!(
                request_id = msg.request_id,
                channel_id = msg.channel_id,
                "Ignoring OpenExtendedMiningChannel.Success for a channel open JDC is not waiting for"
            );
            return Ok(());
        };

        let reserved_downstream_rollable = self.reserved_downstream_rollable_extranonce_size;
        let min_extranonce_size = self.upstream_min_extranonce_size();
        if msg.extranonce_size < min_extranonce_size {
            warn!(
                "Pool granted extranonce_size={} but JDC requires at least {} \
                 ({} bytes for its prefix + {} reserved rollable bytes for downstream), \
                 preparing fallback.",
                msg.extranonce_size,
                min_extranonce_size,
                JDC_LOCAL_PREFIX_BYTES,
                reserved_downstream_rollable,
            );
            return Err(JDCError::fallback(JDCErrorKind::ExtranonceSizeTooSmall));
        }

        // Both sizes are the Pool's, so their sum is checked before it is narrowed to the `u8` the
        // allocator takes.
        let prefix_len = msg.extranonce_prefix.len();
        let total_len = prefix_len + msg.extranonce_size as usize;
        if total_len > MAX_EXTRANONCE_LEN as usize {
            warn!(
                prefix_len,
                extranonce_size = msg.extranonce_size,
                "Pool granted an extranonce longer than {MAX_EXTRANONCE_LEN} bytes, preparing fallback"
            );
            return Err(JDCError::fallback(JDCErrorKind::ExtranonceSizeTooLarge));
        }

        let no_downstream_waiting = self
            .pending_downstream_requests
            .with(|pending| pending.is_empty())
            .map_err(JDCError::stop_mining)?;
        if no_downstream_waiting {
            self.upstream_state.set(UpstreamState::NoChannel);
            let close_channel =
                create_close_channel_msg(msg.channel_id, "downstream not available");
            let close_channel = MiningOwned::CloseChannel(close_channel);
            let sv2_frame = OutboundFrame::from_message(AnyMessageOwned::Mining(close_channel))
                .map_err(JDCError::stop_mining)?;
            self.channel_manager_io
                .upstream_sender
                .send(sv2_frame)
                .await
                .map_err(|_e| JDCError::fallback(JDCErrorKind::ChannelErrorSender))?;
            return Ok(());
        }

        // The target the Pool assigns must not be easier than the `max_target` JDC asked for, and a
        // Pool that can't meet it must refuse the open (sv2-spec 05,
        // `OpenExtendedMiningChannel.Success`). A Pool that breaks this is left before any channel
        // state is installed.
        let initial_target = Target::from_le_bytes(*msg.target.as_array());
        let requested_max_target = Target::from_le_bytes(requested.max_target.to_array());
        if initial_target > requested_max_target {
            warn!(
                channel_id = msg.channel_id,
                %initial_target,
                %requested_max_target,
                "Pool opened the upstream channel with a target easier than the requested max_target, preparing fallback"
            );
            return Err(JDCError::fallback(
                JDCErrorKind::InitialTargetAboveMaxTarget,
            ));
        }

        debug!(
            prefix_len,
            extranonce_size = msg.extranonce_size,
            total_len,
            "Calculated extranonce ranges"
        );

        // The Pool chose the extranonce layout, so one JDC can't allocate downstream extranonces
        // from makes JDC fall back from the Pool.
        let mut extranonce_allocator = ExtranonceAllocator::from_upstream_prefix(
            msg.extranonce_prefix.to_owned_bytes(),
            Vec::new(),
            total_len as u8,
            JDC_MAX_CHANNELS,
            JDC_RANDOM_BYTES,
            stratum_apps::utils::extranonce_allocator_seed(),
        )
        .map_err(|e| {
            warn!("Pool granted an extranonce layout JDC can't allocate from, preparing fallback: {e:?}");
            JDCError::fallback(e)
        })?;

        let pool_tag_string = self.pool_tag_string.get().map_err(JDCError::stop_mining)?;
        let job_factory =
            JobFactory::new(true, pool_tag_string, Some(self.miner_tag_string.clone()));
        let extranonce_prefix = ExtranoncePrefix::from_wire(msg.extranonce_prefix.to_owned_bytes())
            .expect("prefix length already validated by allocator");
        let mut extended_channel = match ExtendedChannel::new(
            msg.channel_id,
            self.user_identity().to_string(),
            extranonce_prefix,
            Target::from_le_bytes(*msg.target.as_array()),
            requested.nominal_hash_rate,
            true,
            msg.extranonce_size,
            self.max_past_jobs,
        ) {
            Ok(channel) => channel,
            Err(e) => {
                // an upstream that hands out a target no share can meet is misbehaving, so
                // fall back
                warn!("Upstream OpenExtendedMiningChannelSuccess rejected: {e:?}");
                return Err(JDCError::fallback(e));
            }
        };

        // Every downstream group channel builds its coinbases with the same tags as `job_factory`,
        // so a full extranonce this factory can't fit in the coinbase scriptSig is one no group
        // can take. The Pool chose its size, so JDC falls back from the Pool before anything is
        // installed, rather than leave the groups to refuse it.
        let full_extranonce_size = extended_channel.get_full_extranonce_size();
        if !job_factory.fits_script_sig_budget(full_extranonce_size) {
            warn!(
                full_extranonce_size,
                "Pool granted a full extranonce too large for the coinbase scriptSig, preparing fallback"
            );
            return Err(JDCError::fallback(JDCErrorKind::ExtranonceSizeTooLarge));
        }

        if let Some(prevhash) = self
            .last_new_prev_hash
            .get()
            .map_err(JDCError::stop_mining)?
        {
            // downstream channels already work on this `prev_hash`
            extranonce_allocator.set_prev_hash(prevhash.prev_hash.clone());
            _ = extended_channel.on_chain_tip_update(prevhash.into());
            debug!("Applied last_new_prev_hash to new extended channel");
        }

        self.extranonce_allocator
            .set(extranonce_allocator)
            .map_err(JDCError::stop_mining)?;
        // Set before the upstream channel: without it, no `UpdateChannel` goes out.
        self.upstream_max_target
            .set(Some(UpstreamMaxTarget::new(requested_max_target)))
            .map_err(JDCError::stop_mining)?;
        self.upstream_channel
            .set(Some(extended_channel))
            .map_err(JDCError::stop_mining)?;
        self.job_factory
            .set(Some(job_factory))
            .map_err(JDCError::stop_mining)?;
        self.upstream_state.set(UpstreamState::Connected);

        let template = self
            .last_future_template
            .get()
            .map_err(JDCError::stop_mining)?;
        self.downstream.try_for_each(|_, downstream| {
            // the outer Result is the lock guard, the inner one is the group channel rejecting a
            // `full_extranonce_size` that would overflow the coinbase scriptSig budget, which the
            // check above rules out
            downstream
                .group_channel
                .with(|group_channel| group_channel.set_full_extranonce_size(full_extranonce_size))
                .map_err(JDCError::stop_mining)?
                .map_err(JDCError::stop_mining)
        })?;

        info!("Extended mining channel successfully initialized");
        let channel_state = self.upstream_state.get();

        if channel_state == UpstreamState::Connected {
            if self.mode.is_full_template() {
                if let Some(template) = &template {
                    self.request_transaction_data(template).await?;
                }
            }

            // The downstreams waiting below are handed a job for the chain tip as their channels
            // open, and in coinbase-only mode their shares on it go upstream under a custom job
            // for that same template, so the custom job goes out first.
            let custom_job = match &template {
                Some(template) if self.mode.is_coinbase_only() => {
                    self.build_coinbase_only_custom_job(template).await?
                }
                _ => None,
            };
            if let Some(custom_job) = custom_job {
                let set_custom_job = MiningOwned::SetCustomMiningJob(custom_job);
                let sv2_frame =
                    OutboundFrame::from_message(AnyMessageOwned::Mining(set_custom_job))
                        .map_err(JDCError::stop_mining)?;
                self.channel_manager_io
                    .upstream_sender
                    .send(sv2_frame)
                    .await
                    .map_err(|_e| JDCError::fallback(JDCErrorKind::ChannelErrorSender))?;
                _ = self.allocate_tokens(1).await;
            }

            let pending_downstreams = self
                .pending_downstream_requests
                .with(std::mem::take)
                .map_err(JDCError::stop_mining)?;

            // Each request belongs to its own downstream, so one that fails for its downstream
            // alone, such as a downstream that disconnected while waiting, costs that downstream
            // its request and the rest still get their channels. Any other failure stops here.
            for pending_downstream_message in pending_downstreams {
                let downstream_id = pending_downstream_message.downstream_id();
                let message = pending_downstream_message.message();
                if let Err(e) = self
                    .handle_mining_message_from_client(Some(downstream_id), message, None)
                    .await
                {
                    let Action::Disconnect(downstream_id) = e.action else {
                        return Err(e);
                    };
                    warn!(
                        downstream_id,
                        error_kind = ?e.kind,
                        "Dropping a waiting channel request, disconnecting its downstream"
                    );
                    self.remove_downstream(downstream_id);
                }
            }
        }

        Ok(())
    }

    // Handles `OpenMiningChannelError` messages received from upstream.
    //
    // A refusal of the open JDC is waiting for (see `pending_upstream_open`) leaves JDC without
    // an upstream channel, so it falls back. Any other error is ignored and logged.
    async fn handle_open_mining_channel_error(
        &mut self,
        _server_id: Option<usize>,
        msg: OpenMiningChannelErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {}", msg);

        // Only a refusal of the open JDC is waiting for ends it. Any other error, such as a
        // replay, answers nothing JDC asked for, so it is ignored before it can make JDC fall
        // back from the channel it has or is opening.
        if self.pending_upstream_open(msg.request_id)?.is_none() {
            warn!(
                request_id = msg.request_id,
                "Ignoring OpenMiningChannel.Error for a channel open JDC is not waiting for"
            );
            return Ok(());
        }

        warn!("⚠️ Cannot open extended channel with the upstream server, preparing fallback.");

        Err(JDCError::fallback(JDCErrorKind::OpenMiningChannelError))
    }

    // Handles `UpdateChannelError` messages from upstream: takes back the `max_target` change the
    // upstream refused, as far as it can be told which one (see
    // `UpstreamMaxTarget::on_update_channel_error`).
    async fn handle_update_channel_error(
        &mut self,
        _server_id: Option<usize>,
        msg: UpdateChannelErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {}", msg);
        self.upstream_max_target
            .with(|bound| {
                if let Some(bound) = bound.as_mut() {
                    bound.on_update_channel_error(Instant::now(), MAX_TARGET_GRACE_PERIOD);
                }
            })
            .map_err(JDCError::stop_mining)
    }

    // Handles `CloseChannel` messages from upstream.
    //
    // Upon receiving this message, the upstream channel is immediately closed and
    // the system transitions into the upstream shutdown fallback state.
    async fn handle_close_channel(
        &mut self,
        _server_id: Option<usize>,
        msg: CloseChannelOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);

        self.upstream_channel
            .set(None)
            .map_err(JDCError::fallback)?;
        Err(JDCError::fallback(JDCErrorKind::CloseChannel))
    }

    // Handles `SetExtranoncePrefix` messages from upstream.
    //
    // When received, this updates the current extranonce prefix. Each active downstream channel is
    // then assigned a new extranonce prefix, and a corresponding `SetExtranoncePrefix` message
    // is sent downstream to synchronize state.
    //
    // A prefix of another length changes the full extranonce size, which every downstream group
    // channel builds its jobs for, so each group channel is given the new size along with its
    // channels. A size the coinbase scriptSig has no room for makes JDC fall back before any
    // downstream state is changed.
    async fn handle_set_extranonce_prefix(
        &mut self,
        _server_id: Option<usize>,
        msg: SetExtranoncePrefixOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);
        let mut messages_results: Vec<Result<RouteMessageTo, Self::Error>> = vec![];
        self.upstream_channel
            .with(|upstream_channel| -> Result<(), Self::Error> {
                if let Some(upstream_channel) = upstream_channel.as_mut() {
                    // Wire-sourced prefix: upstream could legitimately
                    // send a malformed (over-size) value. Treat as a
                    // protocol-level error and fall back.
                    let new_extranonce_prefix =
                        match ExtranoncePrefix::from_wire(msg.extranonce_prefix.to_owned_bytes()) {
                            Ok(p) => p,
                            Err(e) => {
                                warn!("Upstream SetExtranoncePrefix rejected: {e:?}");
                                return Err(JDCError::fallback(
                                    JDCErrorKind::ExtranonceSizeTooLarge,
                                ));
                            }
                        };
                    if let Err(e) = upstream_channel.set_extranonce_prefix(new_extranonce_prefix) {
                        return Err(JDCError::fallback(e));
                    }

                    let new_prefix_len = msg.extranonce_prefix.len();
                    let rollable_extranonce_size = upstream_channel.get_rollable_extranonce_size();
                    let full_extranonce_size = new_prefix_len + rollable_extranonce_size as usize;
                    if full_extranonce_size > MAX_EXTRANONCE_LEN as usize {
                        return Err(JDCError::fallback(JDCErrorKind::ExtranonceSizeTooLarge));
                    }
                    // Every downstream channel and group channel builds its coinbases with the
                    // same tags as `job_factory`, so a full extranonce this factory can't fit in
                    // the coinbase scriptSig is one none of them can take.
                    let fits_script_sig = self
                        .job_factory
                        .with(|job_factory| {
                            job_factory.as_ref().is_none_or(|job_factory| {
                                job_factory.fits_script_sig_budget(full_extranonce_size)
                            })
                        })
                        .map_err(JDCError::stop_mining)?;
                    if !fits_script_sig {
                        warn!(
                            full_extranonce_size,
                            "Pool set a prefix that makes the full extranonce too large for the coinbase scriptSig, preparing fallback"
                        );
                        return Err(JDCError::fallback(JDCErrorKind::ExtranonceSizeTooLarge));
                    }

                    debug!(
                        new_prefix_len,
                        rollable_extranonce_size,
                        full_extranonce_size,
                        "Calculated extranonce ranges"
                    );
                    // `ExtranonceAllocator::from_upstream_prefix` validates on
                    // its own that the new upstream prefix leaves room for
                    // JDC's `local_index` (and therefore for downstream
                    // allocation). If it doesn't, we fall back.
                    let mut extranonce_allocator = match ExtranonceAllocator::from_upstream_prefix(
                        msg.extranonce_prefix.to_owned_bytes(),
                        Vec::new(),
                        full_extranonce_size as u8,
                        JDC_MAX_CHANNELS,
                        JDC_RANDOM_BYTES,
                        stratum_apps::utils::extranonce_allocator_seed(),
                    ) {
                        Ok(e) => e,
                        Err(e) => {
                            warn!(
                                "Failed to build extranonce allocator from SetExtranoncePrefix \
                                     (new_prefix_len={}, full_extranonce_size={}): {e:?}",
                                new_prefix_len, full_extranonce_size
                            );
                            return Err(JDCError::fallback(e));
                        }
                    };
                    // downstream channels already work on this `prev_hash`
                    if let Some(prev_hash) = self
                        .last_new_prev_hash
                        .get()
                        .map_err(JDCError::stop_mining)?
                    {
                        extranonce_allocator.set_prev_hash(prev_hash.prev_hash);
                    }

                    self.extranonce_allocator
                        .set(extranonce_allocator)
                        .map_err(JDCError::stop_mining)?;

                    self.downstream.try_for_each(|downstream_id, downstream| {
                        // The group channel drops its channels when its size changes, so the
                        // ones that take a prefix of the new size are collected here and added
                        // back below. The outer Result is the lock guard, the inner one is the
                        // group channel refusing a size the coinbase scriptSig has no room for,
                        // which the check above rules out.
                        downstream
                            .group_channel
                            .with(|group_channel| {
                                group_channel.set_full_extranonce_size(full_extranonce_size)
                            })
                            .map_err(JDCError::stop_mining)?
                            .map_err(JDCError::stop_mining)?;
                        let mut grouped_channel_ids = Vec::new();
                        let requires_standard_jobs =
                            downstream.require_std_job.load(Ordering::Relaxed);

                        downstream.standard_channels.for_each_mut(
                            |channel_id, standard_channel| match self
                                .extranonce_allocator
                                .with(|allocator| allocator.allocate_standard())
                            {
                                Ok(Ok(prefix)) => {
                                    let prefix_bytes = prefix.as_bytes().to_vec();
                                    if let Err(e) = standard_channel.set_extranonce_prefix(prefix) {
                                        messages_results.push(Err(JDCError::stop_mining(e)));
                                        return;
                                    }
                                    // a standard channel is in the group unless its downstream
                                    // asked for standard jobs
                                    if !requires_standard_jobs {
                                        grouped_channel_ids.push(channel_id);
                                    }
                                    let extranonce_prefix = match prefix_bytes.try_into() {
                                        Ok(p) => p,
                                        Err(e) => {
                                            messages_results.push(Err(JDCError::stop_mining(e)));
                                            return;
                                        }
                                    };
                                    messages_results.push(Ok((
                                        downstream_id,
                                        MiningOwned::SetExtranoncePrefix(
                                            SetExtranoncePrefixOwned {
                                                channel_id,
                                                extranonce_prefix,
                                            },
                                        ),
                                    )
                                        .into()));
                                }
                                Ok(Err(e)) => {
                                    messages_results
                                        .push(Err(JDCError::disconnect(e, downstream_id)));
                                }
                                Err(e) => {
                                    messages_results.push(Err(JDCError::stop_mining(e)));
                                }
                            },
                        );
                        downstream.extended_channels.for_each_mut(
                            |channel_id, extended_channel| match self.extranonce_allocator.with(
                                |allocator| {
                                    allocator.allocate_extended(
                                        extended_channel.get_rollable_extranonce_size() as usize,
                                    )
                                },
                            ) {
                                Ok(Ok(prefix)) => {
                                    let prefix_bytes = prefix.as_bytes().to_vec();
                                    if let Err(e) = extended_channel.set_extranonce_prefix(prefix) {
                                        messages_results.push(Err(JDCError::stop_mining(e)));
                                        return;
                                    }
                                    grouped_channel_ids.push(channel_id);

                                    let extranonce_prefix = match prefix_bytes.try_into() {
                                        Ok(p) => p,
                                        Err(e) => {
                                            messages_results.push(Err(JDCError::stop_mining(e)));
                                            return;
                                        }
                                    };
                                    messages_results.push(Ok((
                                        downstream_id,
                                        MiningOwned::SetExtranoncePrefix(
                                            SetExtranoncePrefixOwned {
                                                channel_id,
                                                extranonce_prefix,
                                            },
                                        ),
                                    )
                                        .into()));
                                }
                                Ok(Err(e)) => {
                                    messages_results
                                        .push(Err(JDCError::disconnect(e, downstream_id)));
                                }
                                Err(e) => {
                                    messages_results.push(Err(JDCError::stop_mining(e)));
                                }
                            },
                        );

                        downstream
                            .group_channel
                            .with(|group_channel| {
                                grouped_channel_ids.into_iter().try_for_each(|channel_id| {
                                    group_channel.add_channel_id(channel_id, full_extranonce_size)
                                })
                            })
                            .map_err(JDCError::stop_mining)?
                            .map_err(JDCError::stop_mining)
                    })?;
                }
                Ok(())
            })
            .map_err(JDCError::stop_mining)??;

        for message in messages_results.into_iter().flatten() {
            // A send can only fail if the receiver side of the channel is closed.
            // Since this is an unbounded channel, it cannot fail due to capacity
            // limits (which would only apply to bounded channels).
            if let Err(e) = message.forward(&self.channel_manager_io).await {
                tracing::error!("Failed to forward message {e:?}");
            }
        }
        Ok(())
    }

    // Handles `SubmitSharesSuccess` messages from upstream.
    async fn handle_submit_shares_success(
        &mut self,
        _server_id: Option<usize>,
        msg: SubmitSharesSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {} ✅", msg);

        self.upstream_channel
            .with(|upstream_channel| {
                if let Some(upstream_channel) = upstream_channel.as_mut() {
                    upstream_channel.on_share_acknowledgement(
                        msg.new_submits_accepted_count,
                        msg.new_shares_sum,
                    );
                }
            })
            .map_err(JDCError::stop_mining)?;

        Ok(())
    }

    // Handles `SubmitSharesError` messages from upstream.
    async fn handle_submit_shares_error(
        &mut self,
        _server_id: Option<usize>,
        msg: SubmitSharesErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {} ❌", msg);
        let error_code = msg.error_code.as_str();

        self.upstream_channel
            .with(|upstream_channel| {
                if let Some(upstream_channel) = upstream_channel.as_mut() {
                    upstream_channel.on_share_rejection(error_code);
                }
            })
            .map_err(JDCError::stop_mining)?;

        Ok(())
    }

    // Handles `NewMiningJob` messages from upstream. JDC ignores it.
    async fn handle_new_mining_job(
        &mut self,
        _server_id: Option<usize>,
        msg: NewMiningJobOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {}", msg);
        warn!("⚠️ JDC does not expect jobs from the upstream server — ignoring.");
        Ok(())
    }

    // Handles `NewExtendedMiningJob` messages from upstream. JDC ignores it.
    async fn handle_new_extended_mining_job(
        &mut self,
        _server_id: Option<usize>,
        msg: NewExtendedMiningJobOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {}", msg);
        warn!("⚠️ JDC does not expect jobs from the upstream server — ignoring.");
        Ok(())
    }

    // Handles `SetNewPrevHash` messages from upstream. JDC ignores it.
    async fn handle_set_new_prev_hash(
        &mut self,
        _server_id: Option<usize>,
        msg: SetNewPrevHashOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {}", msg);
        warn!("⚠️ JDC does not expect prevhash updates from the upstream server — ignoring.");
        Ok(())
    }

    // Handles `SetCustomMiningJobSuccess` messages from upstream.
    //
    // Only a custom job JDC proposed on the channel the message names, and the Pool hasn't
    // answered yet, is acknowledged, once. A success naming another channel than its custom job
    // went on is one JDC can't use, and makes it fall back. Any other success answers nothing JDC
    // is waiting for, and is ignored and logged. On success:
    // - Updates the channel state accordingly.
    // - Keeps the job as acknowledged, with the upstream job ID its shares go upstream with.
    // - Sends the shares cached for its template upstream.
    async fn handle_set_custom_mining_job_success(
        &mut self,
        _server_id: Option<usize>,
        msg: SetCustomMiningJobSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {} ✅", msg);

        let mut shares_to_submit_upstream = Vec::new();

        let Some((mut job, set_custom_job)) = self
            .custom_jobs
            .with(|jobs| jobs.proposal_answered(msg.request_id, msg.channel_id))
            .map_err(JDCError::stop_mining)?
            .into_proposed("SetCustomMiningJob.Success", msg.request_id, msg.channel_id)?
        else {
            return Ok(());
        };

        let template_id = job.template.template_id;
        let job_id = msg.job_id;
        let cached_shares = self
            .cached_shares
            .remove(&template_id)
            .map(|(_, shares)| shares);
        let prev_hash = self
            .last_new_prev_hash
            .get()
            .map_err(JDCError::stop_mining)?;

        self.upstream_channel
            .with(|upstream_channel| -> Result<(), Self::Error> {
                let Some(upstream_channel) = upstream_channel.as_mut() else {
                    debug!("No upstream channel available");
                    return Err(JDCError::log(JDCErrorKind::UpstreamNotFound));
                };

                let set_custom_job_success = SetCustomMiningJobSuccess {
                    channel_id: msg.channel_id,
                    request_id: msg.request_id,
                    job_id: msg.job_id,
                };
                if let Err(e) = upstream_channel
                    .on_set_custom_mining_job_success(set_custom_job, set_custom_job_success)
                {
                    error!("SetCustomMiningJob.Success validation failed: {e:#?}");
                    return match e {
                        ExtendedChannelError::ChainTipMismatch => Err(JDCError::log(e)),
                        _ => Err(JDCError::fallback(e)),
                    };
                }

                if let (Some(prev_hash), Some(cached_shares)) = (prev_hash.as_ref(), cached_shares)
                {
                    debug!(
                        "Handling {} cached shares for template_id={}",
                        cached_shares.len(),
                        template_id
                    );
                    for mut share in cached_shares {
                        share.share.job_id = job_id;
                        validate_cached_share(
                            share.share,
                            upstream_channel,
                            prev_hash,
                            &self.sequence_number_factory,
                            &mut shares_to_submit_upstream,
                        );
                    }
                }
                Ok(())
            })
            .map_err(JDCError::stop_mining)??;

        job.stage = CustomJobStage::Acknowledged {
            upstream_job_id: job_id,
        };
        self.custom_jobs
            .with(|jobs| jobs.insert(job))
            .map_err(JDCError::stop_mining)?;

        // The result can be safely ignored. A send failure usually means the channel
        // endpoint has been dropped (e.g., during disconnect or shutdown).
        // Lifecycle and error handling are managed elsewhere.
        for msg in shares_to_submit_upstream {
            _ = msg.forward(&self.channel_manager_io).await;
        }

        Ok(())
    }

    // Handles a `SetCustomMiningJobError` from upstream.
    //
    // An upstream that rejects JDC's custom job is one JDC cannot use, so most of
    // these errors trigger the fallback mechanism. However, `stale-chain-tip` can
    // happen during benign JD races when the chain tip changes between
    // declaration and custom job submission, so it is treated as non-fatal.
    async fn handle_set_custom_mining_job_error(
        &mut self,
        _server_id: Option<usize>,
        msg: SetCustomMiningJobErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {}", msg);

        // Only a custom job JDC proposed on the channel the message names, and the Pool hasn't
        // answered yet, can be rejected. An error naming another channel than its custom job went
        // on is one JDC can't use, and makes it fall back. Any other error answers nothing JDC is
        // waiting for.
        let Some((rejected, _)) = self
            .custom_jobs
            .with(|jobs| jobs.proposal_answered(msg.request_id, msg.channel_id))
            .map_err(JDCError::stop_mining)?
            .into_proposed("SetCustomMiningJob.Error", msg.request_id, msg.channel_id)?
        else {
            return Ok(());
        };

        let error_code = msg.error_code.as_str();
        if error_code == ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP {
            warn!(
                "Received non-fatal SetCustomMiningJobError from upstream: stale-chain-tip (request_id={})",
                msg.request_id
            );
            self.cached_shares.remove(&rejected.template.template_id);
            return Ok(());
        }

        warn!(
            "⚠️ Upstream rejected the custom job with a SetCustomMiningJobError ❌. Starting fallback mechanism."
        );
        Err(JDCError::fallback(JDCErrorKind::CustomJobError))
    }

    // Handles a `SetTarget` message from upstream.
    //
    // A target easier than the `max_target` the upstream is bound by (see `UpstreamMaxTarget`)
    // makes JDC fall back before anything changes. Otherwise it updates the upstream channel's
    // target, gives every downstream channel its target for it (see `set_upstream_target`),
    // and sends a `SetTarget` to each one whose target changed.
    async fn handle_set_target(
        &mut self,
        _server_id: Option<usize>,
        msg: SetTargetOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);
        let target = Target::from_le_bytes(msg.target.to_array());
        let checked = self
            .upstream_max_target
            .with(|bound| {
                bound.as_mut().map(|bound| {
                    bound.on_set_target(target, Instant::now(), MAX_TARGET_GRACE_PERIOD)
                })
            })
            .map_err(JDCError::stop_mining)?;
        match checked {
            // The bound is set together with the upstream channel.
            None => return Ok(()),
            Some(Err(violation)) => {
                warn!(
                    target = %violation.target,
                    bound = %violation.bound,
                    "Upstream SetTarget exceeds the max_target it is bound by, preparing fallback"
                );
                return Err(JDCError::fallback(JDCErrorKind::SetTargetAboveMaxTarget));
            }
            Some(Ok(())) => {}
        }
        self.upstream_channel
            .with(|upstream_channel| -> Result<(), Self::Error> {
                if let Some(upstream) = upstream_channel.as_mut() {
                    upstream.set_target(target).map_err(|e| {
                        // an upstream that hands out a target no share can meet is
                        // misbehaving, so fall back
                        warn!("Upstream SetTarget rejected: {e:?}");
                        JDCError::fallback(e)
                    })?;
                }
                Ok(())
            })
            .map_err(JDCError::stop_mining)??;

        let mut messages: Vec<RouteMessageTo> = Vec::new();
        let mut push_set_target = |downstream_id, channel_id, target: &Target| {
            messages.push(
                (
                    downstream_id,
                    MiningOwned::SetTarget(SetTargetOwned {
                        channel_id,
                        target: target.to_le_bytes().into(),
                    }),
                )
                    .into(),
            );
        };
        self.downstream.for_each(|downstream_id, downstream| {
            downstream
                .standard_channels
                .for_each_mut(|channel_id, channel| {
                    if channel.set_upstream_target(Some(target)) {
                        push_set_target(downstream_id, channel_id, channel.get_target());
                    }
                });
            downstream
                .extended_channels
                .for_each_mut(|channel_id, channel| {
                    if channel.set_upstream_target(Some(target)) {
                        push_set_target(downstream_id, channel_id, channel.get_target());
                    }
                });
        });
        for message in messages {
            // A send can only fail if the receiver side of the channel is closed.
            // Since this is an unbounded channel, it cannot fail due to capacity
            // limits (which would only apply to bounded channels).
            if let Err(e) = message.forward(&self.channel_manager_io).await {
                tracing::error!("Failed to forward message {e:?}");
            }
        }
        Ok(())
    }

    // Handles `SetGroupChannel` messages from upstream. JDC ignores it.
    async fn handle_set_group_channel(
        &mut self,
        _server_id: Option<usize>,
        msg: SetGroupChannelOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        warn!("Received: {}", msg);
        warn!("⚠️ JDC does not expect group channel updates from the upstream server — ignoring.");
        Ok(())
    }
}
