//! Mining on an extended channel. Jobs arrive as `NewExtendedMiningJob`, addressed to the
//! channel or to its group. The extranonce is kept at zero and the merkle root computed once
//! per job, so only nonce and ntime are rolled.

use crate::error::CpuMinerSv2Error;
use stratum_apps::{
    stratum_core::{
        bitcoin::{
            CompactTarget, Target,
            blockdata::block::{Header, Version},
            hashes::sha256d::Hash,
        },
        channels_sv2::{
            MAX_FUTURE_BLOCK_TIME,
            client::{extended::ExtendedChannel, share_accounting::ShareValidationResult},
            extranonce_manager::ExtranoncePrefix,
            merkle_root::merkle_root_from_path,
            target::u256_to_block_hash,
        },
        mining_sv2::{NewExtendedMiningJobOwned, SetNewPrevHashOwned, SubmitSharesExtendedOwned},
        parsers_sv2::MiningOwned,
    },
    sync::SharedRw,
    utils::types::{Message, OutboundFrame},
};

use super::CPU_THROTTLE_WINDOW_MS;

use std::time::{SystemTime, UNIX_EPOCH};
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// An extended channel and the task hashing on its active job. A new active job or prev hash
/// replaces the task.
pub struct ExtendedChannelMiner {
    extended_channel: SharedRw<ExtendedChannel>,
    upstream_sender: async_channel::Sender<OutboundFrame>,
    global_cancellation_token: CancellationToken,
    miner_cancellation_token: CancellationToken,
    single_submit_cancellation_token: Option<CancellationToken>,
    cpu_usage_percent: u64,
}

// The mining task holds its own handles to the channel and to the connection, so it would keep
// submitting shares after the channel is closed unless it is cancelled here.
impl Drop for ExtendedChannelMiner {
    fn drop(&mut self) {
        self.miner_cancellation_token.cancel();
    }
}

impl ExtendedChannelMiner {
    pub fn new(
        extended_channel: ExtendedChannel,
        cpu_usage_percent: u64,
        single_submit: bool,
        upstream_sender: async_channel::Sender<OutboundFrame>,
        global_cancellation_token: CancellationToken,
    ) -> Self {
        let miner_cancellation_token = CancellationToken::new();
        let single_submit_cancellation_token = if single_submit {
            Some(CancellationToken::new())
        } else {
            None
        };
        Self {
            extended_channel: SharedRw::new(extended_channel),
            upstream_sender,
            global_cancellation_token,
            miner_cancellation_token,
            single_submit_cancellation_token,
            cpu_usage_percent,
        }
    }

    /// Full extranonce size of this channel, which every member of a group must share.
    pub fn full_extranonce_size(&self) -> Result<usize, CpuMinerSv2Error> {
        Ok(self
            .extended_channel
            .read(|channel| channel.get_full_extranonce_size())?)
    }

    pub fn set_extranonce_prefix(
        &mut self,
        extranonce_prefix: ExtranoncePrefix,
    ) -> Result<(), CpuMinerSv2Error> {
        self.extended_channel
            .write(|channel| channel.set_extranonce_prefix(extranonce_prefix))??;
        Ok(())
    }

    /// Stores the job. If it is already active, that is, it carries a `ntime_start`, mining
    /// restarts on it at once.
    pub fn on_new_extended_mining_job(
        &mut self,
        new_extended_mining_job: NewExtendedMiningJobOwned,
    ) -> Result<(), CpuMinerSv2Error> {
        self.extended_channel.write(|channel| {
            channel.on_new_extended_mining_job(new_extended_mining_job.clone())
        })??;

        // this is a non-future job
        // we should start mining immediately
        if let Some(_ntime_start) = new_extended_mining_job.ntime_start.into_inner() {
            if !self.miner_cancellation_token.is_cancelled() {
                // trigger miner cancellation token to kill task of past job
                self.miner_cancellation_token.cancel();
            }
            self.miner_cancellation_token = CancellationToken::new();

            let upstream_sender = self.upstream_sender.clone();
            let global_cancellation_token = self.global_cancellation_token.clone();
            let miner_cancellation_token = self.miner_cancellation_token.clone();
            let extended_channel = self.extended_channel.clone();
            let cpu_usage_percent = self.cpu_usage_percent;
            let single_submit_cancellation_token = self.single_submit_cancellation_token.clone();

            tokio::spawn(async move {
                mine_job(
                    extended_channel,
                    upstream_sender,
                    global_cancellation_token,
                    miner_cancellation_token,
                    single_submit_cancellation_token,
                    cpu_usage_percent,
                )
                .await;
            });
        }

        Ok(())
    }

    /// Activates the referenced future job and restarts mining on the new chain tip.
    pub fn on_set_new_prev_hash(
        &mut self,
        set_new_prev_hash: SetNewPrevHashOwned,
    ) -> Result<(), CpuMinerSv2Error> {
        self.extended_channel
            .write(|channel| channel.on_set_new_prev_hash(set_new_prev_hash.clone()))??;

        if !self.miner_cancellation_token.is_cancelled() {
            // trigger miner cancellation token to kill task of past job
            self.miner_cancellation_token.cancel();
        }
        self.miner_cancellation_token = CancellationToken::new();

        // Extract needed values from self before spawning
        let upstream_sender = self.upstream_sender.clone();
        let global_cancellation_token = self.global_cancellation_token.clone();
        let miner_cancellation_token = self.miner_cancellation_token.clone();
        let extended_channel = self.extended_channel.clone();
        let cpu_usage_percent = self.cpu_usage_percent;
        let single_submit_cancellation_token = self.single_submit_cancellation_token.clone();

        tokio::spawn(async move {
            mine_job(
                extended_channel,
                upstream_sender,
                global_cancellation_token,
                miner_cancellation_token,
                single_submit_cancellation_token,
                cpu_usage_percent,
            )
            .await;
        });

        Ok(())
    }

    pub fn set_target(&mut self, target: Target) -> Result<(), CpuMinerSv2Error> {
        self.extended_channel
            .write(|channel| channel.set_target(target))??;
        Ok(())
    }

    /// Records a `SubmitShares.Success` batch on the channel's share accounting.
    /// Returns the updated totals: (acknowledged shares, acknowledged work sum).
    pub fn on_share_acknowledgement(
        &mut self,
        new_submits_accepted_count: u32,
        new_shares_sum: u64,
    ) -> Result<(u32, u64), CpuMinerSv2Error> {
        Ok(self.extended_channel.write(|channel| {
            channel.on_share_acknowledgement(new_submits_accepted_count, new_shares_sum);
            let share_accounting = channel.get_share_accounting();
            (
                share_accounting.get_acknowledged_shares(),
                share_accounting.get_acknowledged_work_sum(),
            )
        })?)
    }

    /// Records a `SubmitShares.Error` on the channel's share accounting.
    /// Returns the updated total of rejected shares.
    pub fn on_share_rejection(&mut self, error_code: &str) -> Result<u32, CpuMinerSv2Error> {
        Ok(self.extended_channel.write(|channel| {
            channel.on_share_rejection(error_code);
            channel.get_share_accounting().get_rejected_shares_count()
        })?)
    }
}

/// Hashes the channel's active job, rolling nonce and ntime, until cancelled. Works for
/// `cpu_usage_percent` of every throttle window and sleeps for the rest.
async fn mine_job(
    extended_channel: SharedRw<ExtendedChannel>,
    upstream_sender: async_channel::Sender<OutboundFrame>,
    global_cancellation_token: CancellationToken,
    miner_cancellation_token: CancellationToken,
    single_submit_cancellation_token: Option<CancellationToken>,
    cpu_usage_percent: u64,
) {
    if let Some(ref single_submit_cancellation_token) = single_submit_cancellation_token {
        if single_submit_cancellation_token.is_cancelled() {
            info!("Single submit enabled, cancelling miner task");
            return;
        }
    }

    let Ok(mining_context) = extended_channel.read(|channel| {
        // a mining server can activate a job before it sent any SetNewPrevHash
        let chain_tip = channel.get_chain_tip()?;
        Some((
            channel.get_channel_id(),
            channel
                .get_active_job()
                .expect("channel must have active job")
                .clone(),
            *channel.get_target(),
            chain_tip.nbits(),
            u256_to_block_hash(chain_tip.prev_hash()),
            channel.get_rollable_extranonce_size() as usize,
        ))
    }) else {
        error!("Channel lock poisoned, stopping the miner task");
        return;
    };
    let Some((channel_id, active_job, channel_target, nbits, prevhash, extranonce_size)) =
        mining_context
    else {
        error!("No chain tip to mine the active job on, stopping the miner task");
        return;
    };

    let job_id = active_job.job_message.job_id;
    let version = active_job.job_message.version;

    let mut nonce = 0;
    let job_ntime_start = active_job
        .job_message
        .ntime_start
        .clone()
        .into_inner()
        .expect("only active jobs allowed");
    let job_activated_at = std::time::Instant::now();
    // The wall clock is read once and advanced by the monotonic clock from then on, so the
    // hashing loop never queries the system time. A job's ntime_start is where hashing may
    // start, not when the job was built: every job on one chain tip can carry the same one,
    // so on a clock that is not behind it, the header timestamp comes from the clock.
    let unix_time_at_job_activation = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| {
            u32::try_from(since_epoch.as_secs()).unwrap_or(u32::MAX)
        });
    let ntime_at_job_activation = job_ntime_start.max(unix_time_at_job_activation);
    // The channel's share validation has no clock and rejects any ntime further than this
    // from the job's ntime_start, so a job older than that keeps hashing at the bound.
    let job_max_ntime = job_ntime_start.saturating_add(MAX_FUTURE_BLOCK_TIME);

    // Time-based throttling: work for cpu_usage_percent ms, then sleep for
    // (100-cpu_usage_percent)ms in CPU_THROTTLE_WINDOW_MS windows
    let work_duration_ms = cpu_usage_percent;
    let sleep_duration_ms = CPU_THROTTLE_WINDOW_MS - cpu_usage_percent;
    let mut window_start = std::time::Instant::now();

    // avoid rolling extranonce to save CPU hashpower
    // merkle root calculation would introduce overhead
    let extranonce = vec![0; extranonce_size];
    let full_extranonce = [active_job.extranonce_prefix.clone(), extranonce.clone()].concat();
    let Some(merkle_root) = merkle_root_from_path(
        active_job.job_message.coinbase_tx_prefix.as_bytes(),
        active_job.job_message.coinbase_tx_suffix.as_bytes(),
        &full_extranonce,
        active_job.job_message.merkle_path.as_slice(),
    ) else {
        error!(
            "Job {job_id} of channel {channel_id} has no valid coinbase transaction, stopping the miner task"
        );
        return;
    };

    loop {
        tokio::select! {
            _ = global_cancellation_token.cancelled() => {
                debug!("miner task cancelled... channel id: {} job id: {}", channel_id, job_id);
                break;
            }
            _ = miner_cancellation_token.cancelled() => {
                debug!("miner task cancelled... channel id: {} job id: {}", channel_id, job_id);
                break;
            }
            _ = tokio::task::yield_now() => {
                // Time-based CPU throttling
                if cpu_usage_percent < 100 {
                    let elapsed_in_window = window_start.elapsed().as_millis() as u64;
                    if elapsed_in_window >= work_duration_ms {
                        // Time to sleep for the throttle period
                        tokio::time::sleep(Duration::from_millis(sleep_duration_ms)).await;
                        window_start = std::time::Instant::now(); // Reset window
                    }
                }

                // A block header timestamp claims when the header was built, so it follows
                // the clock and only advances as real seconds pass.
                let elapsed_seconds =
                    u32::try_from(job_activated_at.elapsed().as_secs()).unwrap_or(u32::MAX);
                let ntime = ntime_at_job_activation
                    .saturating_add(elapsed_seconds)
                    .min(job_max_ntime);

                let header = Header {
                    version: Version::from_consensus(version as i32),
                    prev_blockhash: prevhash,
                    merkle_root: (*Hash::from_bytes_ref(&merkle_root)).into(),
                    time: ntime,
                    bits: CompactTarget::from_consensus(nbits),
                    nonce,
                };

                // mine the header
                let hash = header.block_hash();

                // convert the header hash to a target type for easy comparison
                let raw_hash: [u8; 32] = *hash.to_raw_hash().as_ref();
                let hash_as_target = Target::from_le_bytes(raw_hash);

                // is share valid?
                if hash_as_target <= channel_target {
                    // log share on channel state
                    let Ok((share, share_validation_result)) = extended_channel.write(|channel| {
                        let sequence_number = channel
                            .get_share_accounting()
                            .get_last_share_sequence_number()
                            + 1;
                        let share = SubmitSharesExtendedOwned {
                            channel_id,
                            sequence_number,
                            job_id,
                            nonce,
                            ntime,
                            version,
                            extranonce: extranonce.clone().try_into().expect("extranonce must be serializable"),
                        };
                        let share_validation_result = channel.validate_share(share.clone());
                        (share, share_validation_result)
                    }) else {
                        error!("Channel lock poisoned, stopping the miner task");
                        return;
                    };

                    // the channel re-derives the share from its own job state and decides
                    // whether it is worth submitting; only validated shares advance the
                    // sequence number
                    match share_validation_result {
                        Err(e) => {
                            warn!("Not submitting share rejected by channel validation: {:?}, share: {}", e, share);
                        }
                        Ok(result) => {
                            if let ShareValidationResult::BlockFound(hash) = result {
                                info!("Block found! hash: {}, share: {}", hash, share);
                            }

                            let submit = async {
                                let frame = OutboundFrame::from_message(Message::Mining(
                                    MiningOwned::SubmitSharesExtended(share.clone()),
                                ))?;
                                upstream_sender.send(frame).await?;
                                Ok::<(), CpuMinerSv2Error>(())
                            };

                            match submit.await {
                                Ok(()) => {
                                    info!("Submitting share: {}", share);
                                    if let Some(ref single_submit_cancellation_token) = single_submit_cancellation_token {
                                        info!("Single submit enabled, cancelling miner task");
                                        single_submit_cancellation_token.cancel();
                                        break;
                                    }
                                }
                                Err(e) => {
                                    error!("Failed to submit share: {}", e);
                                }
                            }
                        }
                    }
                }

                // the search space is nonce by ntime, and ntime advances with the clock, so
                // exhausting the nonce range just starts it again against a later timestamp
                nonce = nonce.wrapping_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use stratum_apps::stratum_core::binary_sv2::Sv2OptionOwned;
    use tokio::time::timeout;

    // A coinbase that parses once a 32-byte full extranonce is inserted, split here as a
    // 28-byte prefix plus 4 rollable bytes. The bytes come from the channels_sv2 client tests.
    const COINBASE_TX_PREFIX: &[u8] = &[
        2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 34, 82, 0,
    ];
    const COINBASE_TX_SUFFIX: &[u8] = &[
        255, 255, 255, 255, 2, 0, 242, 5, 42, 1, 0, 0, 0, 22, 0, 20, 235, 225, 183, 220, 194, 147,
        204, 170, 14, 231, 67, 168, 111, 137, 223, 130, 88, 194, 8, 252, 0, 0, 0, 0, 0, 0, 0, 0,
        38, 106, 36, 170, 33, 169, 237, 226, 246, 28, 63, 113, 209, 222, 253, 63, 169, 153, 223,
        163, 105, 83, 117, 92, 105, 6, 137, 121, 153, 98, 180, 139, 235, 216, 54, 151, 78, 140,
        249, 0, 0, 0, 0,
    ];

    fn channel(channel_target: Target) -> ExtendedChannel {
        ExtendedChannel::new(
            1,
            "user".to_string(),
            ExtranoncePrefix::from_wire(vec![0; 28]).unwrap(),
            channel_target,
            1.0,
            true,
            4,
            None,
        )
        .unwrap()
    }

    /// A miner whose job 1 is active under `channel_target`, with the mining task spawned but
    /// not yet started: a current-thread runtime only runs it once the test awaits.
    fn miner_with_active_job(
        channel_target: Target,
    ) -> (ExtendedChannelMiner, async_channel::Receiver<OutboundFrame>) {
        let (upstream_sender, receiver) = async_channel::unbounded();
        let mut miner = ExtendedChannelMiner::new(
            channel(channel_target),
            100,
            false,
            upstream_sender,
            CancellationToken::new(),
        );
        miner
            .on_new_extended_mining_job(NewExtendedMiningJobOwned {
                channel_id: 1,
                job_id: 1,
                ntime_start: Sv2OptionOwned::new(None),
                version: 536870912,
                version_rolling_allowed: true,
                merkle_path: vec![].try_into().unwrap(),
                coinbase_tx_prefix: COINBASE_TX_PREFIX.to_vec().try_into().unwrap(),
                coinbase_tx_suffix: COINBASE_TX_SUFFIX.to_vec().try_into().unwrap(),
            })
            .unwrap();
        miner
            .on_set_new_prev_hash(SetNewPrevHashOwned {
                channel_id: 1,
                job_id: 1,
                prev_hash: [0u8; 32].into(),
                nbits: 453040064,
                ntime_start: 1745596970,
            })
            .unwrap();
        (miner, receiver)
    }

    /// A NewExtendedMiningJob that carries a ntime_start is already active (sv2-spec 5.3.16), so
    /// mining must restart on it at once instead of waiting for a SetNewPrevHash.
    #[tokio::test]
    async fn a_job_that_arrives_active_restarts_mining_at_once() {
        let (mut miner, _receiver) = miner_with_active_job(Target::from_le_bytes([0xff; 32]));
        let job_1_mining_task_token = miner.miner_cancellation_token.clone();

        miner
            .on_new_extended_mining_job(NewExtendedMiningJobOwned {
                channel_id: 1,
                job_id: 2,
                ntime_start: Sv2OptionOwned::new(Some(1745596980)),
                version: 536870912,
                version_rolling_allowed: true,
                merkle_path: vec![].try_into().unwrap(),
                coinbase_tx_prefix: COINBASE_TX_PREFIX.to_vec().try_into().unwrap(),
                coinbase_tx_suffix: COINBASE_TX_SUFFIX.to_vec().try_into().unwrap(),
            })
            .unwrap();

        assert!(
            job_1_mining_task_token.is_cancelled(),
            "the mining task of job 1 kept running"
        );
        assert!(!miner.miner_cancellation_token.is_cancelled());
        miner.miner_cancellation_token.cancel();
    }

    /// The miner's pre-check uses the channel target, relaxed here after the job became active,
    /// so it finds "shares" at once; the job keeps its unreachable target, so the channel rejects
    /// every one of them and none may be submitted.
    #[tokio::test]
    async fn shares_the_channel_rejects_are_not_submitted() {
        let mut unreachable = [0u8; 32];
        unreachable[0] = 1;
        let (mut miner, receiver) = miner_with_active_job(Target::from_le_bytes(unreachable));
        miner.set_target(Target::from_le_bytes([0xff; 32])).unwrap();

        assert!(
            timeout(Duration::from_millis(300), receiver.recv())
                .await
                .is_err(),
            "a share the channel rejected was submitted"
        );
        miner.miner_cancellation_token.cancel();
    }

    #[test]
    fn poisoned_lock_is_an_error_not_a_panic() {
        let channel = ExtendedChannel::new(
            1,
            "user".to_string(),
            ExtranoncePrefix::from_wire(vec![0; 28]).unwrap(),
            Target::from_le_bytes([0xff; 32]),
            1.0,
            true,
            4,
            None,
        )
        .unwrap();
        let (upstream_sender, _receiver) = async_channel::unbounded();
        let mut miner = ExtendedChannelMiner::new(
            channel,
            100,
            false,
            upstream_sender,
            CancellationToken::new(),
        );

        let poison = catch_unwind(AssertUnwindSafe(|| {
            let _ = miner
                .extended_channel
                .write(|_channel| -> () { panic!("poison") });
        }));
        assert!(poison.is_err());

        assert!(matches!(
            miner.set_target(Target::from_le_bytes([1; 32])),
            Err(CpuMinerSv2Error::PoisonLock)
        ));
        assert!(matches!(
            miner.full_extranonce_size(),
            Err(CpuMinerSv2Error::PoisonLock)
        ));
    }

    // A miner goes away when its channel does, for example because the mining server closed it,
    // and its mining task must go with it.
    #[tokio::test]
    async fn dropping_the_miner_cancels_its_mining_task() {
        let (miner, _receiver) = miner_with_active_job(Target::from_le_bytes([0xff; 32]));
        let mining_task_token = miner.miner_cancellation_token.clone();

        drop(miner);

        assert!(mining_task_token.is_cancelled());
    }

    // A mining server can send an already active job before any SetNewPrevHash. There is nothing
    // to hash yet, so the mining task ends without submitting anything.
    #[tokio::test]
    async fn an_active_job_without_a_chain_tip_ends_the_mining_task() {
        let (upstream_sender, receiver) = async_channel::unbounded();
        let mut miner = ExtendedChannelMiner::new(
            channel(Target::from_le_bytes([0xff; 32])),
            100,
            false,
            upstream_sender.clone(),
            CancellationToken::new(),
        );
        miner
            .on_new_extended_mining_job(NewExtendedMiningJobOwned {
                channel_id: 1,
                job_id: 1,
                ntime_start: Sv2OptionOwned::new(Some(1745596970)),
                version: 536870912,
                version_rolling_allowed: true,
                merkle_path: vec![].try_into().unwrap(),
                coinbase_tx_prefix: COINBASE_TX_PREFIX.to_vec().try_into().unwrap(),
                coinbase_tx_suffix: COINBASE_TX_SUFFIX.to_vec().try_into().unwrap(),
            })
            .unwrap();

        mine_job(
            miner.extended_channel.clone(),
            upstream_sender,
            CancellationToken::new(),
            CancellationToken::new(),
            None,
            100,
        )
        .await;

        assert!(receiver.is_empty());
    }

    // The channel does not check that a job's coinbase parses, so a mining server can activate a
    // job no merkle root can be computed for. The mining task ends without submitting anything.
    #[tokio::test]
    async fn a_job_without_a_valid_merkle_root_ends_the_mining_task() {
        let (upstream_sender, receiver) = async_channel::unbounded();
        let mut miner = ExtendedChannelMiner::new(
            channel(Target::from_le_bytes([0xff; 32])),
            100,
            false,
            upstream_sender.clone(),
            CancellationToken::new(),
        );
        miner
            .on_new_extended_mining_job(NewExtendedMiningJobOwned {
                channel_id: 1,
                job_id: 1,
                ntime_start: Sv2OptionOwned::new(None),
                version: 536870912,
                version_rolling_allowed: true,
                merkle_path: vec![].try_into().unwrap(),
                coinbase_tx_prefix: vec![0; 8].try_into().unwrap(),
                coinbase_tx_suffix: vec![0; 8].try_into().unwrap(),
            })
            .unwrap();
        miner
            .on_set_new_prev_hash(SetNewPrevHashOwned {
                channel_id: 1,
                job_id: 1,
                prev_hash: [0u8; 32].into(),
                nbits: 453040064,
                ntime_start: 1745596970,
            })
            .unwrap();

        timeout(
            Duration::from_secs(5),
            mine_job(
                miner.extended_channel.clone(),
                upstream_sender,
                CancellationToken::new(),
                CancellationToken::new(),
                None,
                100,
            ),
        )
        .await
        .expect("the mining task must end");

        assert!(receiver.is_empty());
    }
}
