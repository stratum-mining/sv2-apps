use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, AtomicUsize},
    },
};
use stratum_apps::stratum_core::{
    mining_sv2::{SetTargetOwned, SubmitSharesSuccessOwned},
    parsers_sv2::{MiningOwned, TemplateDistributionOwned},
};

use async_channel::{Receiver, RecvError, Sender, unbounded};
use core::sync::atomic::Ordering;
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    channel_utils::ReceiverCleanup,
    coinbase_output_constraints::coinbase_output_constraints_message_with_offset,
    config_helpers::CoinbaseRewardScript,
    network_helpers::{ResponderCredentials, accept_noise_connection},
    stratum_core::{
        bitcoin::{Amount, TxOut},
        channels_sv2::{
            Vardiff, VardiffState,
            extranonce_manager::{ExtranonceAllocator, bytes_needed},
            server::{
                error::GroupChannelError, extended::ExtendedChannel, group::GroupChannel,
                share_accounting::ShareAccounting, standard::StandardChannel,
            },
        },
        handlers_sv2::{
            HandleMiningMessagesFromClientOwnedAsync,
            HandleTemplateDistributionMessagesFromServerOwnedAsync,
        },
        parsers_sv2::Tlv,
        template_distribution_sv2::{NewTemplateOwned, SetNewPrevHashOwned},
    },
    sync::{SharedLock, SharedMap},
    task_manager::TaskManager,
    utils::types::{
        ChannelId, DownstreamId, SHARE_ACKNOWLEDGMENT_PERIOD, SharesPerMinute, VardiffKey,
    },
};
use tokio::{net::TcpListener, select};
use tracing::{debug, error, info, warn};

use jd_server_sv2::job_declarator::JobDeclarator;

use crate::{
    config::PoolConfig,
    downstream::Downstream,
    error::{self, Action, LoopControl, PoolError, PoolErrorKind, PoolResult},
    utils::DownstreamMessage,
};

mod mining_message_handler;
mod template_distribution_message_handler;

// Size of the static identifier for this pool server, placed at the start of the pool's
// extranonce allocation. One byte covers up to 256 distinct pool servers.
const POOL_SERVER_BYTES: u8 = 1;
// Maximum number of channels the pool can have, counting the closed ones whose extranonce prefix
// the allocator still keeps reserved. Determines [`POOL_LOCAL_PREFIX_BYTES`] via
// [`bytes_needed`]. The internal allocation bitmaps use up to `POOL_MAX_CHANNELS * 3 / 4` bytes
// of RAM.
const POOL_MAX_CHANNELS: u32 = 16_777_216;
// Bytes consumed by the per-channel `local_index`. Derived from
// [`POOL_MAX_CHANNELS`] so the two stay in sync.
const POOL_LOCAL_PREFIX_BYTES: u8 = bytes_needed(POOL_MAX_CHANNELS);
// Random bytes the allocator adds to every extranonce prefix, so that a client cannot open
// channels until it is assigned a prefix whose space it has already searched: each time an
// index is allocated, such a prefix comes up with a probability of one in 2^32.
const POOL_RANDOM_BYTES: u8 = 4;
const POOL_ALLOCATION_BYTES: u8 = POOL_SERVER_BYTES + POOL_LOCAL_PREFIX_BYTES + POOL_RANDOM_BYTES;
const CLIENT_SEARCH_SPACE_BYTES: u8 = 16;
pub const FULL_EXTRANONCE_SIZE: u8 = POOL_ALLOCATION_BYTES + CLIENT_SEARCH_SPACE_BYTES;

#[derive(Clone)]
pub struct ChannelManagerIo {
    tp_sender: Sender<TemplateDistributionOwned>,
    tp_receiver: Receiver<TemplateDistributionOwned>,
    downstream_sender: SharedMap<DownstreamId, Sender<DownstreamMessage>>,
    downstream_receiver: Receiver<(usize, MiningOwned, Option<Vec<Tlv>>)>,
}

impl ChannelManagerIo {
    fn close(&self) {
        self.tp_sender.close();
        self.tp_receiver.close_and_drain();
        self.downstream_receiver.close_and_drain();
        self.downstream_sender.for_each(|_, sender| sender.close());
        self.downstream_sender.clear();
    }
}

/// Contains all the state of mutable and immutable data required
/// by channel manager to process its task along with channels
/// to perform message traversal.
#[derive(Clone)]
pub struct ChannelManager {
    // Mapping of `downstream_id` -> `Downstream` object,
    // used by the channel manager to locate and interact with downstream clients.
    pub(crate) downstreams: SharedMap<DownstreamId, Downstream>,
    // Unified extranonce prefix allocator, shared by standard and extended
    // downstream channels. The allocated [`ExtranoncePrefix`] is stored on the
    // channel itself, and the allocator keeps the slot of a dropped channel reserved for a
    // few chain tips.
    pub(crate) extranonce_allocator: SharedLock<ExtranonceAllocator>,
    // Factory that assigns a unique ID to each new downstream connection.
    downstream_id_factory: Arc<AtomicUsize>,
    // Mapping of `(downstream_id, channel_id)` -> vardiff controller.
    // Each entry manages variable difficulty for a specific downstream channel.
    pub(crate) vardiff: SharedMap<VardiffKey, VardiffState>,
    // Coinbase outputs.
    pub(crate) coinbase_outputs: Vec<u8>,
    // Last new prevhash.
    pub(crate) last_new_prev_hash: SharedLock<Option<SetNewPrevHashOwned>>,
    // Last future template.
    pub(crate) last_future_template: SharedLock<Option<NewTemplateOwned>>,
    channel_manager_io: ChannelManagerIo,
    pool_tag_string: String,
    share_batch_size: usize,
    shares_per_minute: SharesPerMinute,
    /// Past jobs retained per channel; `None` uses the `channels_sv2` default.
    max_past_jobs: Option<usize>,
    coinbase_reward_script: CoinbaseRewardScript,
    /// Protocol extensions that the pool supports (will accept if requested by clients).
    supported_extensions: Vec<u16>,
    /// Protocol extensions that the pool requires (clients must support these).
    required_extensions: Vec<u16>,
    /// Embedded Job Declaration engine (present when `[jds]` config is set).
    job_declarator: Option<JobDeclarator>,
    /// Blocks found by this process. Per-channel counts are dropped with their channel, so
    /// the total is kept here to stay monotonic.
    blocks_found_total: Arc<AtomicU64>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl ChannelManager {
    fn handle_error_action(
        &self,
        context: &str,
        e: &PoolError<error::ChannelManager>,
        cancellation_token: &CancellationToken,
    ) -> LoopControl {
        if cancellation_token.is_cancelled() {
            debug!(
                error_kind = ?e.kind,
                "{context} returned an error after shutdown was requested"
            );
            return LoopControl::Continue;
        }
        match e.action {
            Action::Log => {
                warn!(error_kind = ?e.kind, "{context} returned a log-only error");
                LoopControl::Continue
            }
            Action::Disconnect(downstream_id) => {
                warn!(
                    downstream_id,
                    error_kind = %e.kind,
                    "{context} requested downstream disconnect"
                );
                self.remove_downstream(downstream_id);
                LoopControl::Continue
            }
            Action::Shutdown => {
                warn!(error_kind = ?e.kind, "{context} requested shutdown");
                cancellation_token.cancel();
                LoopControl::Break
            }
        }
    }

    /// Constructor method used to instantiate the ChannelManager
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        config: PoolConfig,
        tp_sender: Sender<TemplateDistributionOwned>,
        tp_receiver: Receiver<TemplateDistributionOwned>,
        downstream_receiver: Receiver<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
        coinbase_outputs: Vec<u8>,
        job_declarator: Option<JobDeclarator>,
    ) -> PoolResult<Self, error::ChannelManager> {
        // Simulating a scenario where there are multiple mining servers,
        // `server_id` is used as `local_prefix_bytes` so each pool instance
        // allocates extranonce prefixes in its own distinct namespace.
        let local_prefix_bytes = config.server_id().to_be_bytes().to_vec();

        let extranonce_allocator = ExtranonceAllocator::new(
            local_prefix_bytes,
            FULL_EXTRANONCE_SIZE,
            POOL_MAX_CHANNELS,
            POOL_RANDOM_BYTES,
            stratum_apps::utils::extranonce_allocator_seed(),
        )
        .map_err(PoolError::shutdown)?;

        let channel_manager_io = ChannelManagerIo {
            tp_sender,
            tp_receiver,
            downstream_sender: SharedMap::new(),
            downstream_receiver,
        };

        // Record the cap actually in force. When unset it comes from the `channels_sv2`
        // default, so it appears nowhere in this application's own config and is
        // otherwise not recoverable from a running pool.
        match config.max_past_jobs() {
            Some(n) if n > 0 => info!(max_past_jobs = n, "past-jobs retention cap configured"),
            _ => info!("past-jobs retention cap: using channels_sv2 default"),
        }

        let channel_manager = ChannelManager {
            downstreams: SharedMap::new(),
            extranonce_allocator: SharedLock::new(extranonce_allocator),
            downstream_id_factory: Arc::new(AtomicUsize::new(1)),
            vardiff: SharedMap::new(),
            coinbase_outputs,
            last_future_template: SharedLock::new(None),
            last_new_prev_hash: SharedLock::new(None),
            channel_manager_io,
            share_batch_size: config.share_batch_size(),
            shares_per_minute: config.shares_per_minute(),
            max_past_jobs: config.max_past_jobs(),
            pool_tag_string: config.pool_signature().to_string(),
            coinbase_reward_script: config.coinbase_reward_script().clone(),
            supported_extensions: config.supported_extensions().to_vec(),
            required_extensions: config.required_extensions().to_vec(),
            job_declarator,
            blocks_found_total: Arc::new(AtomicU64::new(0)),
        };

        Ok(channel_manager)
    }

    // Bootstraps the group channel of a new downstream from the cached template and prev-hash.
    //
    // Returns a disconnect error if the two do not belong together, and a shutdown error for any
    // other failure.
    //
    // To be called before calling Downstream::new.
    #[allow(clippy::result_large_err)]
    fn bootstrap_group_channel(
        &self,
        channel_id: ChannelId,
        downstream_id: DownstreamId,
    ) -> PoolResult<GroupChannel, error::ChannelManager> {
        let last_future_template = self
            .last_future_template
            .get()
            .map_err(PoolError::shutdown)?
            .expect("No future template found after readiness check");

        let last_set_new_prev_hash = self
            .last_new_prev_hash
            .get()
            .map_err(PoolError::shutdown)?
            .expect("No new prevhash found after readiness check");

        let mut group_channel = GroupChannel::new_for_pool(
            channel_id,
            FULL_EXTRANONCE_SIZE as usize,
            // the extended channels importing the group's jobs are opened with rolling allowed
            true,
            self.pool_tag_string.clone(),
        )
        .map_err(PoolError::shutdown)?;

        let coinbase_output = TxOut {
            value: Amount::from_sat(last_future_template.coinbase_tx_value_remaining),
            script_pubkey: self.coinbase_reward_script.script_pubkey(),
        };

        group_channel
            .on_new_template(last_future_template, vec![coinbase_output])
            .map_err(PoolError::shutdown)?;

        group_channel
            .on_set_new_prev_hash(last_set_new_prev_hash)
            .map_err(|e| match e {
                // the cached prev-hash does not belong to the cached template yet
                GroupChannelError::TemplateIdNotFound => PoolError::disconnect(e, downstream_id),
                _ => PoolError::shutdown(e),
            })?;

        Ok(group_channel)
    }

    /// Starts the downstream server, and accepts new connection request.
    pub async fn start_downstream_server(
        self,
        credentials: ResponderCredentials,
        listening_address: SocketAddr,
        task_manager: Arc<TaskManager>,
        cancellation_token: CancellationToken,
        channel_manager_sender: Sender<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
    ) -> PoolResult<(), error::ChannelManager> {
        // todo: let start_downstream_server accept Arc, instead of clone.
        let this = Arc::new(self);

        // Bind before spawning, so that a bind failure is a startup failure the caller can
        // propagate. Everything after this point (waiting for the first template, then accepting)
        // runs in a background task, so bootstrap is never held hostage by the Template Provider.
        info!("Starting downstream server at {listening_address}");
        let (static_public_key, certificate) = credentials.check().await.map_err(|e| {
            PoolError::shutdown(crate::error::PoolErrorKind::Configuration(e.to_string()))
        })?;
        info!(
            static_public_key = %static_public_key,
            not_valid_after = certificate.not_valid_after(),
            "Noise server certificate loaded (not_valid_after is unix time)"
        );
        let server = TcpListener::bind(listening_address)
            .await
            .map_err(|e| {
                error!(error = ?e, "Failed to bind downstream server at {listening_address}");
                e
            })
            .map_err(PoolError::shutdown)?;

        let task_manager_clone = task_manager.clone();
        let cancellation_token_clone = cancellation_token.clone();
        task_manager.spawn(async move {
            // Wait for initial template and prevhash before accepting connections
            let ready = loop {
                let has_required_data = match (
                    this.last_future_template.with(|template| template.is_some()),
                    this.last_new_prev_hash.with(|prevhash| prevhash.is_some()),
                ) {
                    (Ok(has_template), Ok(has_prev_hash)) => has_template && has_prev_hash,
                    _ => {
                        error!("Channel Manager: shared state poisoned while waiting for templates");
                        cancellation_token_clone.cancel();
                        break false;
                    }
                };

                if has_required_data {
                    info!("Required template data received, ready to accept connections");
                    break true;
                }

                warn!("Waiting for initial template and prevhash from Template Provider...");
                warn!("Is the Bitcoin node undergoing IBD?");
                select! {
                    biased;
                    _ = cancellation_token_clone.cancelled() => {
                        info!("Channel Manager: received shutdown while waiting for templates");
                        break false;
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
            };

            if !ready {
                return;
            }

            loop {
                select! {
                    biased;
                    _ = cancellation_token_clone.cancelled() => {
                        info!("Channel Manager: received shutdown signal");
                        break;
                    }
                    res = server.accept() => {
                        match res {
                            Ok((stream, socket_address)) => {
                                info!(%socket_address, "New downstream connection");

                                let this = Arc::clone(&this);
                                let cancellation_token_inner = cancellation_token_clone.clone();
                                let channel_manager_sender_inner = channel_manager_sender.clone();
                                let task_manager_inner = task_manager_clone.clone();
                                let credentials_inner = credentials.clone();

                                task_manager_clone.spawn(async move {
                                    let cancellation_token_clone = cancellation_token_inner.clone();
                                    let noise_stream = tokio::select! {
                                        biased;
                                        _ = cancellation_token_inner.cancelled() => {
                                            info!("Shutdown received during handshake, dropping connection");
                                            return;
                                        }
                                        result = accept_noise_connection(stream, &credentials_inner) => {
                                            match result {
                                                Ok(r) => r,
                                                Err(e) => {
                                                    error!(error = ?e, "Noise handshake failed");
                                                    return;
                                                }
                                            }
                                        }
                                    };

                                    let downstream_id = this
                                        .downstream_id_factory
                                        .fetch_add(1, Ordering::SeqCst);

                                    let channel_id_factory = AtomicU32::new(1);
                                    let group_channel_id = channel_id_factory.fetch_add(1, Ordering::SeqCst);

                                    let group_channel = match this
                                        .bootstrap_group_channel(group_channel_id, downstream_id)
                                    {
                                        Ok(group_channel) => group_channel,
                                        Err(e) => {
                                            // Returning drops the connection, which is not
                                            // registered yet.
                                            _ = this.handle_error_action(
                                                "ChannelManager::bootstrap_group_channel",
                                                &e,
                                                &cancellation_token_clone,
                                            );
                                            return;
                                        }
                                    };

                                    let (channel_manager_sender, channel_manager_receiver) = unbounded();

                                    let downstream = Downstream::new(
                                        downstream_id,
                                        channel_id_factory,
                                        group_channel,
                                        channel_manager_sender_inner,
                                        channel_manager_receiver,
                                        noise_stream,
                                        cancellation_token_inner.clone(),
                                        task_manager_inner.clone(),
                                        this.supported_extensions.clone(),
                                        this.required_extensions.clone(),
                                    );

                                    this.channel_manager_io
                                        .downstream_sender
                                        .insert(downstream_id, channel_manager_sender);

                                    this.downstreams.insert(downstream_id, downstream.clone());

                                    downstream
                                        .start(
                                            cancellation_token_inner,
                                            task_manager_inner,
                                            move |downstream_id| this.remove_downstream(downstream_id)
                                        )
                                        .await;
                                });
                                }

                                Err(e) => {
                                    error!(error = ?e, "Failed to accept new downstream connection");
                                    // accept() fails without consuming the pending connection when descriptors or
                                    // socket buffers run out, so the listener stays readable and an immediate retry
                                    // fails again. Pace the retries so the loop neither spins nor floods the log.
                                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                                }
                            }
                    }
                }
            }
            info!("Downstream server: Unified loop break");
        });
        Ok(())
    }

    /// The central orchestrator of the Channel Manager.  
    ///  
    /// Responsible for receiving messages from all subsystems, processing them,  
    /// and either forwarding them to the appropriate subsystem or updating  
    /// the internal state of the Channel Manager as needed.
    pub async fn start(
        self,
        cancellation_token: CancellationToken,
        task_manager: Arc<TaskManager>,
        coinbase_outputs: Vec<TxOut>,
    ) -> PoolResult<(), error::ChannelManager> {
        self.coinbase_output_constraints(coinbase_outputs).await?;

        task_manager.spawn(async move {
            let cm = self.clone();
            let vardiff_future = self.run_vardiff_loop();
            tokio::pin!(vardiff_future);
            let mut share_acknowledgment_ticker =
                tokio::time::interval(SHARE_ACKNOWLEDGMENT_PERIOD);
            loop {
                let mut cm_template = cm.clone();
                let mut cm_downstreams = cm.clone();
                // Each message arm only receives. A handler runs in its arm's body, where a message
                // on another channel cannot stop it, and shutdown is looked at again once it
                // returns.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        info!("Channel Manager: received shutdown signal");
                        break;
                    }
                    res = &mut vardiff_future => {
                        info!("Vardiff loop completed with: {res:?}");
                    }
                    _ = share_acknowledgment_ticker.tick() => {
                        cm.acknowledge_partial_share_batches().await;
                    }
                    received = cm.channel_manager_io.tp_receiver.recv() => {
                        if let Err(e) = cm_template.handle_message_from_template_provider(received).await {
                            error!(error = ?e, "Error handling Template Receiver message");
                            if let LoopControl::Break = cm.handle_error_action(
                                "ChannelManager::handle_message_from_template_provider",
                                &e,
                                &cancellation_token,
                            ) {
                                break;
                            }
                        }
                    }
                    received = cm.channel_manager_io.downstream_receiver.recv() => {
                        if let Err(e) = cm_downstreams.handle_message_from_downstream(received).await {
                            error!(error = ?e, "Error handling Downstreams message");
                            if let LoopControl::Break = cm.handle_error_action(
                                "ChannelManager::handle_message_from_downstream",
                                &e,
                                &cancellation_token,
                            ) {
                                break;
                            }
                        }
                    }
                }
            }
            self.channel_manager_io.close();
        });
        Ok(())
    }

    /// Record that a block was found. Called at the share-validation site that
    /// recognises a block, so the count survives the channel that produced it.
    pub(crate) fn record_block_found(&self) {
        self.blocks_found_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Cumulative blocks found by this process, monotonic for its lifetime.
    pub fn blocks_found_total(&self) -> u64 {
        self.blocks_found_total.load(Ordering::Relaxed)
    }

    // Removes a Downstream entry from the ChannelManager’s state.
    //
    // Given a `downstream_id`, this method:
    // 1. Removes the corresponding Downstream from the `downstream` map.
    // 2. Removes the channels of the corresponding Downstream from `vardiff` map.
    pub fn remove_downstream(&self, downstream_id: DownstreamId) {
        self.downstreams.remove(&downstream_id);
        self.vardiff
            .retain(|key, _| key.downstream_id != downstream_id);
        self.channel_manager_io
            .downstream_sender
            .remove(&downstream_id);
    }

    // Handles what the `tp_receiver` channel delivered from the TP subsystem.
    //
    // A TemplateDistribution message is forwarded to the template distribution message handler,
    // and a closed channel is ignored.
    async fn handle_message_from_template_provider(
        &mut self,
        received: Result<TemplateDistributionOwned, RecvError>,
    ) -> PoolResult<(), error::ChannelManager> {
        if let Ok(message) = received {
            self.handle_template_distribution_message_from_server(None, message, None)
                .await?;
        }
        Ok(())
    }

    // Handles what the `downstream_receiver` channel delivered from a downstream.
    //
    // A Mining message is forwarded to the mining message handler, and a closed channel is
    // ignored.
    async fn handle_message_from_downstream(
        &mut self,
        received: Result<(DownstreamId, MiningOwned, Option<Vec<Tlv>>), RecvError>,
    ) -> PoolResult<(), error::ChannelManager> {
        if let Ok((downstream_id, message, tlv_fields)) = received {
            let tlv_slice = tlv_fields.as_deref();
            self.handle_mining_message_from_client(Some(downstream_id), message, tlv_slice)
                .await?;
        }

        Ok(())
    }

    // Runs the vardiff on extended channel.
    fn run_vardiff_on_extended_channel(
        downstream_id: DownstreamId,
        channel_id: ChannelId,
        channel_state: &mut ExtendedChannel,
        vardiff_state: &mut VardiffState,
        updates: &mut Vec<RouteMessageTo>,
    ) {
        let (hashrate, target, shares_per_minute) = (
            channel_state.get_nominal_hashrate(),
            channel_state.get_target(),
            channel_state.get_shares_per_minute(),
        );

        let Ok(new_hashrate_opt) = vardiff_state.try_vardiff(hashrate, target, shares_per_minute)
        else {
            debug!("Vardiff computation failed for extended channel {channel_id}");
            return;
        };

        let Some(new_hashrate) = new_hashrate_opt else {
            channel_state.set_stable_hashrate(true);
            return;
        };

        channel_state.set_stable_hashrate(false);

        match channel_state.update_channel(new_hashrate, None) {
            Ok(()) => {
                let updated_target = channel_state.get_target();
                updates.push(
                    (
                        downstream_id,
                        MiningOwned::SetTarget(SetTargetOwned {
                            channel_id,
                            target: updated_target.to_le_bytes().into(),
                        }),
                    )
                        .into(),
                );
                debug!("Updated target for extended channel_id={channel_id} to {updated_target:?}",);
            }
            Err(e) => warn!(
                "Failed to update extended channel channel_id={channel_id} during vardiff {e:?}"
            ),
        }
    }

    // Runs the vardiff on the standard channel.
    fn run_vardiff_on_standard_channel(
        downstream_id: DownstreamId,
        channel_id: ChannelId,
        channel: &mut StandardChannel,
        vardiff_state: &mut VardiffState,
        updates: &mut Vec<RouteMessageTo>,
    ) {
        let hashrate = channel.get_nominal_hashrate();
        let target = channel.get_target();
        let shares_per_minute = channel.get_shares_per_minute();

        let Ok(new_hashrate_opt) = vardiff_state.try_vardiff(hashrate, target, shares_per_minute)
        else {
            debug!("Vardiff computation failed for standard channel {channel_id}");
            return;
        };

        let Some(new_hashrate) = new_hashrate_opt else {
            channel.set_stable_hashrate(true);
            return;
        };

        channel.set_stable_hashrate(false);
        match channel.update_channel(new_hashrate, None) {
            Ok(()) => {
                let updated_target = channel.get_target();
                updates.push(
                    (
                        downstream_id,
                        MiningOwned::SetTarget(SetTargetOwned {
                            channel_id,
                            target: updated_target.to_le_bytes().into(),
                        }),
                    )
                        .into(),
                );
                debug!(
                    "Updated target for standard channel channel_id={channel_id} to {updated_target:?}"
                );
            }
            Err(e) => warn!(
                "Failed to update standard channel channel_id={channel_id} during vardiff {e:?}"
            ),
        }
    }

    // Periodic vardiff task loop.
    //
    // # Purpose
    // - Executes the vardiff cycle every 60 seconds for all downstreams.
    // - Delegates to [`Self::run_vardiff`] on each tick.
    async fn run_vardiff_loop(&self) -> PoolResult<(), error::ChannelManager> {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            ticker.tick().await;
            info!("Starting vardiff loop for downstreams");

            if let Err(e) = self.run_vardiff().await {
                error!(error = ?e, "Vardiff iteration failed");
            }
        }
    }

    // Sends a `SubmitShares.Success` on every channel (both standard and extended) that holds
    // accepted shares not acknowledged yet, covering exactly those shares.
    async fn acknowledge_partial_share_batches(&self) {
        let mut messages: Vec<RouteMessageTo> = vec![];
        self.downstreams.for_each(|downstream_id, downstream| {
            let mut acknowledge = |channel_id, share_accounting: &ShareAccounting| {
                let success = SubmitSharesSuccessOwned {
                    channel_id,
                    last_sequence_number: share_accounting.get_last_share_sequence_number(),
                    new_submits_accepted_count: share_accounting.get_last_batch_accepted(),
                    new_shares_sum: share_accounting.get_last_batch_work_sum(),
                };
                info!("Acknowledging a partial share batch (downstream_id: {downstream_id}): {success} ✅");
                messages.push((downstream_id, MiningOwned::SubmitSharesSuccess(success)).into());
            };
            downstream
                .standard_channels
                .for_each_mut(|channel_id, channel| {
                    if channel.close_partial_share_batch() {
                        acknowledge(channel_id, channel.get_share_accounting());
                    }
                });
            downstream
                .extended_channels
                .for_each_mut(|channel_id, channel| {
                    if channel.close_partial_share_batch() {
                        acknowledge(channel_id, channel.get_share_accounting());
                    }
                });
        });

        for message in messages {
            // A send can only fail if the receiver side of the channel is closed.
            if let Err(e) = message.forward(&self.channel_manager_io).await {
                error!("Failed to forward message {e:?}");
            }
        }
    }

    // Runs vardiff across **all channels** and generates updates.
    //
    // # Purpose
    // - Iterates through all downstream channels (both standard and extended).
    // - Runs vardiff for each channel and collects the resulting updates.
    // - Propagates difficulty changes to downstreams and also sends an `UpdateChannel` message
    //   upstream if applicable.
    async fn run_vardiff(&self) -> PoolResult<(), error::ChannelManager> {
        let mut messages: Vec<RouteMessageTo> = vec![];
        for vardiff_key in self.vardiff.keys() {
            let downstream_id = vardiff_key.downstream_id;
            let channel_id = vardiff_key.channel_id;
            if self
                .downstreams
                .with(&downstream_id, |downstream| {
                    self.vardiff.with_mut(&vardiff_key, |vardiff_state| {
                        downstream
                            .standard_channels
                            .with_mut(&channel_id, |standard_channel| {
                                Self::run_vardiff_on_standard_channel(
                                    downstream_id,
                                    channel_id,
                                    standard_channel,
                                    vardiff_state,
                                    &mut messages,
                                );
                            });
                        downstream
                            .extended_channels
                            .with_mut(&channel_id, |extended_channel| {
                                Self::run_vardiff_on_extended_channel(
                                    downstream_id,
                                    channel_id,
                                    extended_channel,
                                    vardiff_state,
                                    &mut messages,
                                );
                            });
                    });
                })
                .is_none()
            {
                self.vardiff.remove(&vardiff_key);
                continue;
            }
        }

        for message in messages {
            // A send can only fail if the receiver side of the channel is closed.
            // Since this is an unbounded channel, it cannot fail due to capacity
            // limits (which would only apply to bounded channels).
            if let Err(e) = message.forward(&self.channel_manager_io).await {
                error!("Failed to forward message {e:?}");
            }
        }

        info!("Vardiff update cycle complete");
        Ok(())
    }

    /// Sends a CoinbaseOutputConstraints message to the template provider.
    ///
    /// # Purpose
    /// - Calculates the max coinbase output size and sigops for the coinbase outputs.
    /// - Sends the CoinbaseOutputConstraints message to the template provider.
    ///
    /// # Parameters
    /// - `coinbase_outputs`: The coinbase outputs to calculate the max coinbase output size and
    ///   sigops for.
    pub async fn coinbase_output_constraints(
        &self,
        coinbase_outputs: Vec<TxOut>,
    ) -> PoolResult<(), error::ChannelManager> {
        let msg = coinbase_output_constraints_message_with_offset(coinbase_outputs).map_err(|e| {
            error!(error = %e, "Configured coinbase outputs don't fit CoinbaseOutputConstraints");
            PoolError::shutdown(PoolErrorKind::CoinbaseOutputConstraints(e))
        })?;

        self.channel_manager_io
            .tp_sender
            .send(TemplateDistributionOwned::CoinbaseOutputConstraints(msg))
            .await
            .map_err(|e| {
                error!(error = ?e, "Failed to send CoinbaseOutputConstraints message to TP");
                PoolError::shutdown(PoolErrorKind::ChannelErrorSender)
            })?;

        Ok(())
    }

    /// Runs `f` while holding the downstream map entry guard.
    ///
    /// Use this when mutations must only happen if the downstream is still
    /// registered in the ChannelManager. Keep `f` short: do not perform blocking
    /// work, send/forward messages, or re-enter `self.downstreams` inside it.
    ///
    /// Returns the closure result if the downstream is registered. Returns
    /// `DownstreamNotFound` with a disconnect action if the downstream is no
    /// longer registered.
    #[allow(clippy::result_large_err)]
    fn with_registered_downstream<R, F>(
        &self,
        downstream_id: DownstreamId,
        f: F,
    ) -> PoolResult<R, error::ChannelManager>
    where
        F: FnOnce(&Downstream) -> PoolResult<R, error::ChannelManager>,
    {
        match self
            .downstreams
            .with(&downstream_id, |downstream| f(downstream))
        {
            Some(result) => result,
            None => Err({
                PoolError::disconnect(
                    PoolErrorKind::DownstreamNotFound(downstream_id),
                    downstream_id,
                )
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub enum RouteMessageTo {
    /// Route to the template provider subsystem.
    TemplateProvider(TemplateDistributionOwned),
    /// Route to a specific downstream client by ID, along with its mining message.
    Downstream((DownstreamId, MiningOwned)),
}

impl From<TemplateDistributionOwned> for RouteMessageTo {
    fn from(value: TemplateDistributionOwned) -> Self {
        Self::TemplateProvider(value)
    }
}

impl From<(DownstreamId, MiningOwned)> for RouteMessageTo {
    fn from(value: (DownstreamId, MiningOwned)) -> Self {
        Self::Downstream(value)
    }
}

impl RouteMessageTo {
    pub async fn forward(self, channel_manager_io: &ChannelManagerIo) -> Result<(), PoolErrorKind> {
        match self {
            RouteMessageTo::Downstream((downstream_id, message)) => {
                let sender = channel_manager_io
                    .downstream_sender
                    .get_cloned(&downstream_id);

                if let Some(sender) = sender {
                    sender.send((message, None)).await?;
                } else {
                    debug!("Dropping message for downstream {downstream_id}: no longer connected");
                }
            }
            RouteMessageTo::TemplateProvider(message) => {
                channel_manager_io.tp_sender.send(message).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConnectionConfig;
    use std::time::Duration;
    use stratum_apps::{
        network_helpers::ResponderCredentials,
        stratum_core::{
            bitcoin::{Amount, ScriptBuf, consensus::Encodable},
            channels_sv2::PAST_PREV_HASHES,
            mining_sv2::{
                CloseChannelOwned, OpenExtendedMiningChannelOwned, OpenStandardMiningChannelOwned,
                SetCustomMiningJobOwned,
            },
            template_distribution_sv2::{NewTemplateOwned, SetNewPrevHashOwned},
        },
        tp_type::TemplateProviderType,
    };

    const WAIT: Duration = Duration::from_secs(5);

    // What a test drives a running channel manager with.
    struct Running {
        manager: ChannelManager,
        cancellation_token: CancellationToken,
        task_manager: Arc<TaskManager>,
        from_template_provider: Sender<TemplateDistributionOwned>,
        // Kept so the channel the downstreams send on stays open.
        _from_downstreams: Sender<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
        // What downstream 1 is sent. It holds one message, so sending it a second has to wait.
        sent_to_downstream: Receiver<DownstreamMessage>,
    }

    fn test_config() -> PoolConfig {
        let key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";
        PoolConfig::new(
            ConnectionConfig::new("127.0.0.1:0".parse().unwrap(), "test-pool".to_string()),
            TemplateProviderType::Sv2Tp {
                address: "127.0.0.1:0".to_string(),
                public_key: key.parse().unwrap(),
            },
            ResponderCredentials::PreIssued {
                static_private_key: "2Zdzjqd9c7EB4C9FBuqyDNzErruL4DNrJHoL5jhdE6QVArUTR8".parse().unwrap(),
                certificate: "11HpWbvGUzBwSTTVZMX6Dc1bVAupxFfvzkFqWfcQzXwVWWeCFQ6rQTDtrNbv4ncSx11gBb1trRbuhuCuXNptqbQBHnyx4VJKULV9e4AWew".parse().unwrap(),
                authority_public_key: None,
            },
            CoinbaseRewardScript::from_descriptor("raw(51)").unwrap(),
            6.0,
            10,
            1,
            vec![],
            vec![],
            None,
            None,
            None,
        )
    }

    fn future_template(template_id: u64) -> NewTemplateOwned {
        NewTemplateOwned {
            template_id,
            future_template: true,
            version: 536_870_912,
            coinbase_tx_version: 2,
            coinbase_prefix: vec![82, 0].try_into().unwrap(),
            coinbase_tx_input_sequence: u32::MAX,
            coinbase_tx_value_remaining: 5_000_000_000,
            coinbase_tx_outputs_count: 0,
            coinbase_tx_outputs: vec![].try_into().unwrap(),
            coinbase_tx_locktime: 0,
            merkle_path: vec![].try_into().unwrap(),
        }
    }

    // A channel manager with downstream 1 registered, whose cached template and prev-hash carry
    // the given template IDs.
    async fn channel_manager_with_cached(
        template: NewTemplateOwned,
        prev_hash_template_id: u64,
    ) -> ChannelManager {
        let (tp_sender, _) = unbounded();
        let (_, tp_receiver) = unbounded();
        let (_, downstream_receiver) = unbounded();
        let manager = ChannelManager::new(
            test_config(),
            tp_sender,
            tp_receiver,
            downstream_receiver,
            vec![],
            None,
        )
        .await
        .unwrap();
        manager.last_future_template.set(Some(template)).unwrap();
        manager
            .last_new_prev_hash
            .set(Some(SetNewPrevHashOwned {
                template_id: prev_hash_template_id,
                prev_hash: [0; 32].into(),
                ntime_start: 1,
                n_bits: 0x207f_ffff,
                target: [0xff; 32].into(),
            }))
            .unwrap();
        manager.downstreams.insert(1, Downstream::for_test(1));
        manager
    }

    fn open_standard_channel() -> OpenStandardMiningChannelOwned {
        OpenStandardMiningChannelOwned {
            request_id: 1,
            user_identity: "miner".to_string().try_into().unwrap(),
            nominal_hash_rate: 1_000.0,
            max_target: [0xff; 32].into(),
        }
    }

    fn open_extended_channel() -> OpenExtendedMiningChannelOwned {
        OpenExtendedMiningChannelOwned {
            request_id: 1,
            user_identity: "miner".to_string().try_into().unwrap(),
            nominal_hash_rate: 1_000.0,
            max_target: [0xff; 32].into(),
            min_extranonce_size: 4,
        }
    }

    // Until the prev-hash of the latest template arrives, a new connection is dropped.
    #[tokio::test]
    async fn connecting_between_template_and_prev_hash_disconnects() {
        let manager = channel_manager_with_cached(future_template(2), 1).await;

        let error = manager.bootstrap_group_channel(1, 1).unwrap_err();
        assert!(matches!(error.action, Action::Disconnect(1)), "{error}");
    }

    // Until the prev-hash of the latest template arrives, opening a channel is refused, and the
    // downstream stays connected.
    #[tokio::test]
    async fn opening_between_template_and_prev_hash_is_refused() {
        let mut manager = channel_manager_with_cached(future_template(2), 1).await;
        let (to_downstream, sent_to_downstream) = unbounded();
        manager
            .channel_manager_io
            .downstream_sender
            .insert(1, to_downstream);

        manager
            .handle_open_standard_mining_channel(Some(1), open_standard_channel(), None)
            .await
            .unwrap();
        assert_refused(&sent_to_downstream);

        manager
            .handle_open_extended_mining_channel(Some(1), open_extended_channel(), None)
            .await
            .unwrap();
        assert_refused(&sent_to_downstream);

        let open_channels = manager.downstreams.with(&1, |downstream| {
            downstream.standard_channels.len() + downstream.extended_channels.len()
        });
        assert_eq!(open_channels, Some(0));
    }

    // Asserts that the refusal is the only message the downstream was sent.
    fn assert_refused(sent_to_downstream: &Receiver<DownstreamMessage>) {
        let (message, _) = sent_to_downstream.try_recv().unwrap();
        let MiningOwned::OpenMiningChannelError(refusal) = message else {
            panic!("expected OpenMiningChannel.Error, got {message}");
        };
        assert_eq!(refusal.request_id, 1);
        assert_eq!(refusal.error_code.as_str(), "template-not-ready");
        assert!(sent_to_downstream.is_empty());
    }

    #[tokio::test]
    async fn setup_succeeds_when_template_and_prev_hash_match() {
        let mut manager = channel_manager_with_cached(future_template(2), 2).await;

        manager.bootstrap_group_channel(1, 1).unwrap();
        manager
            .handle_open_standard_mining_channel(Some(1), open_standard_channel(), None)
            .await
            .unwrap();
        manager
            .handle_open_extended_mining_channel(Some(1), open_extended_channel(), None)
            .await
            .unwrap();
    }

    // A template no channel can be built from would fail every downstream alike.
    #[tokio::test]
    async fn unusable_template_shuts_down() {
        let mut template = future_template(2);
        template.coinbase_prefix = vec![0; 100].try_into().unwrap();
        let manager = channel_manager_with_cached(template, 2).await;

        let error = manager.bootstrap_group_channel(1, 1).unwrap_err();
        assert!(matches!(error.action, Action::Shutdown), "{error}");
    }

    // Starts a channel manager with no JDS that has taken a SetCustomMiningJob from downstream 1
    // off its queue, and waits to answer it because the downstream's queue is full.
    async fn channel_manager_waiting_to_answer() -> Running {
        let coinbase_outputs = vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new(),
        }];
        let mut encoded_outputs = vec![];
        coinbase_outputs
            .consensus_encode(&mut encoded_outputs)
            .unwrap();
        let (tp_sender, _sent_to_tp) = unbounded();
        let (from_template_provider, tp_receiver) = unbounded();
        let (from_downstreams, downstream_receiver) = unbounded();
        let manager = ChannelManager::new(
            test_config(),
            tp_sender,
            tp_receiver,
            downstream_receiver,
            encoded_outputs,
            None,
        )
        .await
        .unwrap();

        // The downstream declared custom work, so the template handler skips it and the only
        // message it is sent is the answer.
        let downstream = Downstream::for_test(1);
        downstream
            .requires_custom_work
            .store(true, Ordering::SeqCst);
        manager.downstreams.insert(1, downstream);
        let (downstream_sender, sent_to_downstream) = async_channel::bounded(1);
        let empty = || "".to_string().try_into().expect("empty string fits");
        downstream_sender
            .send((
                MiningOwned::CloseChannel(CloseChannelOwned {
                    channel_id: 0,
                    reason_code: empty(),
                }),
                None,
            ))
            .await
            .unwrap();
        manager
            .channel_manager_io
            .downstream_sender
            .insert(1, downstream_sender);

        let cancellation_token = CancellationToken::new();
        let task_manager = Arc::new(TaskManager::new());
        manager
            .clone()
            .start(
                cancellation_token.clone(),
                task_manager.clone(),
                coinbase_outputs,
            )
            .await
            .unwrap();

        let set_custom_mining_job = SetCustomMiningJobOwned {
            channel_id: 1,
            request_id: 7,
            token: vec![].try_into().unwrap(),
            version: 0,
            prev_hash: [0; 32].into(),
            ntime_start: 0,
            nbits: 0,
            coinbase_tx_version: 0,
            coinbase_prefix: vec![].try_into().unwrap(),
            coinbase_tx_input_n_sequence: 0,
            coinbase_tx_outputs: vec![].try_into().unwrap(),
            coinbase_tx_locktime: 0,
            merkle_path: vec![].try_into().unwrap(),
        };
        from_downstreams
            .send((
                1,
                MiningOwned::SetCustomMiningJob(set_custom_mining_job),
                None,
            ))
            .await
            .unwrap();
        tokio::time::timeout(WAIT, async {
            while !from_downstreams.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never took the message off its queue");

        Running {
            manager,
            cancellation_token,
            task_manager,
            from_template_provider,
            _from_downstreams: from_downstreams,
            sent_to_downstream,
        }
    }

    // Makes room in the downstream's queue and returns the answer the channel manager was
    // waiting to send.
    async fn answer_once_there_is_room(running: &Running) -> MiningOwned {
        running.sent_to_downstream.recv().await.unwrap();
        let (answer, _) = tokio::time::timeout(WAIT, running.sent_to_downstream.recv())
            .await
            .expect("the request taken off the queue was never answered")
            .unwrap();
        answer
    }

    // Every `SetNewPrevHash` of the Template Provider reaches the extranonce allocator: the
    // prefix of a closed channel stays reserved for the `prev_hash`es the allocator tracks, and
    // is available again once enough new ones have arrived.
    #[tokio::test]
    async fn new_prev_hashes_release_the_prefix_of_a_closed_channel() {
        let running = channel_manager_waiting_to_answer().await;
        answer_once_there_is_room(&running).await;
        let allocator = &running.manager.extranonce_allocator;
        drop(allocator.with(|a| a.allocate_standard()).unwrap().unwrap());

        for n in 1..=PAST_PREV_HASHES as u8 + 2 {
            let new_prev_hash = SetNewPrevHashOwned {
                template_id: n.into(),
                prev_hash: [n; 32].into(),
                ntime_start: 0,
                n_bits: 0,
                target: [0xff; 32].into(),
            };
            running
                .from_template_provider
                .send(TemplateDistributionOwned::SetNewPrevHash(new_prev_hash))
                .await
                .unwrap();
            tokio::time::timeout(WAIT, async {
                while running
                    .manager
                    .last_new_prev_hash
                    .get()
                    .unwrap()
                    .is_none_or(|tip| tip.template_id != u64::from(n))
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the prev_hash was never handled");
            if n <= PAST_PREV_HASHES as u8 {
                assert_eq!(allocator.with(|a| a.reserved_count()).unwrap(), 1);
            }
        }
        assert_eq!(allocator.with(|a| a.reserved_count()).unwrap(), 0);
    }

    // The loop handles a message it took off a channel to the end, even while the handler waits
    // and the other channel has a message ready: the client gets its one answer, and the
    // template is handled too.
    #[tokio::test]
    async fn loop_finishes_a_waiting_handler_when_the_other_channel_is_ready() {
        let running = channel_manager_waiting_to_answer().await;
        let template = future_template(3);
        running
            .from_template_provider
            .send(TemplateDistributionOwned::NewTemplate(template))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let answer = answer_once_there_is_room(&running).await;
        assert!(matches!(
            answer,
            MiningOwned::SetCustomMiningJobError(m) if m.request_id == 7
        ));
        tokio::time::timeout(WAIT, async {
            while running
                .manager
                .last_future_template
                .get()
                .unwrap()
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the template was never handled");
        assert!(running.sent_to_downstream.is_empty());
    }

    // Shutdown lets a handler that is waiting finish: the client gets its one answer, and the
    // loop exits right after.
    #[tokio::test]
    async fn shutdown_lets_a_waiting_handler_finish() {
        let running = channel_manager_waiting_to_answer().await;
        running.cancellation_token.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let answer = answer_once_there_is_room(&running).await;
        assert!(matches!(
            answer,
            MiningOwned::SetCustomMiningJobError(m) if m.request_id == 7
        ));
        tokio::time::timeout(WAIT, running.task_manager.join_all())
            .await
            .expect("the loop did not exit after shutdown");
    }
}
