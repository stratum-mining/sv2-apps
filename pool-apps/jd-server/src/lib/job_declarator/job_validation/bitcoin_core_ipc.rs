//! Module for validating and propagating solutions for Custom Jobs using Bitcoin Core over IPC.

use crate::{
    error::JDSErrorKind,
    job_declarator::{
        ALLOCATED_TOKEN_TIMEOUT_SECS, JANITOR_INTERVAL_SECS,
        job_validation::{DeclareMiningJobResult, JobValidationEngine, SetCustomMiningJobResult},
    },
};
use std::{
    collections::HashMap,
    path::PathBuf,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use stratum_apps::{
    bitcoin_core_sv2::runtime_api::{
        BitcoinCoreVersion,
        job_declaration_protocol::{
            self, CancellationToken,
            io::{JdRequest, JdResponse, ValidationContext},
        },
    },
    stratum_core::{
        bitcoin::{
            self, Amount, Block, BlockHash, CompactTarget, Script, Transaction, TxMerkleNode,
            Wtxid,
            block::{Header, Version},
            consensus::{Decodable, Encodable},
            hashes::Hash,
        },
        channels_sv2::{
            MAX_FUTURE_BLOCK_TIME, VERSION_ROLLING_MASK, merkle_root::merkle_root_from_path_,
        },
        job_declaration_sv2::{
            DeclareMiningJobOwned, ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
            ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX,
            ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX_INPUT,
            ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP, ProvideMissingTransactionsSuccessOwned,
            PushSolutionOwned,
        },
        mining_sv2::{
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_PREFIX,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_INPUT_N_SEQUENCE,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_LOCKTIME,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_OUTPUTS,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_VERSION,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MERKLE_PATH,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_NBITS,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_NTIME_START,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_VERSION,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_JOB_NOT_YET_VALIDATED,
            ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP, SetCustomMiningJobOwned,
        },
    },
    sync::{SharedLock, SharedMap},
    tp_type::BitcoinNetwork,
    utils::types::{DownstreamId, JdToken, RequestId},
};
use tracing::{debug, error, warn};

/// Snapshot of a previously declared mining job, stored after a `DeclareMiningJob` is
/// successfully validated (or while waiting for missing transactions).
///
/// Used by [`BitcoinCoreIPCEngine::handle_set_custom_mining_job`] to cross-check that a
/// subsequent `SetCustomMiningJob` matches the original declaration.
#[derive(Clone)]
struct DeclaredCustomJob {
    declare_mining_job: DeclareMiningJobOwned,
    validation_context: ValidationContext, // committed at the time we receive DeclareMiningJob
    merkle_path: Vec<TxMerkleNode>,        // populated only on JdResponse::Success
    // The lowest time the declared block may carry. Populated only on JdResponse::Success, and
    // only when Bitcoin Core told it, which takes v32.x or later.
    min_ntime: Option<u32>,
    validated: bool,
}

/// A downstream's most recent `DeclareMiningJob.Success` with its non-coinbase transactions,
/// which [`BitcoinCoreIPCEngine::handle_push_solution`] rebuilds a solved block from.
struct SolvableJob {
    job: DeclaredCustomJob,
    txdata: Vec<Transaction>,
}

#[derive(Clone, Copy)]
struct AllocatedTokenEntry {
    request_id: RequestId,
    inserted_at: Instant,
}

/// Per-downstream client state for declared custom jobs and their token entries.
///
/// A `PushSolution` is rebuilt from the downstream's most recent `DeclareMiningJob.Success`, the
/// only job whose transactions are kept, since they are a block's worth of memory. It stays until
/// a newer success replaces it, whatever happens to its `SetCustomMiningJob` or its token. An
/// older job keeps its coinbase merkle branch, the only part of its transactions
/// `SetCustomMiningJob` validation compares, so it is still accepted, and a solution found on it is
/// propagated by the client alone.
#[derive(Default)]
struct DownstreamState {
    declared_custom_jobs: HashMap<RequestId, DeclaredCustomJob>,
    allocated_token_entries: HashMap<JdToken, AllocatedTokenEntry>,
    most_recent_success: Option<SolvableJob>,
}

impl DownstreamState {
    /// Stores a DeclaredCustomJob and its corresponding allocated token.
    ///
    /// A token stays allocated until a declaration made with it succeeds, so it can be declared
    /// with again under a new request id, and the job it pointed at before goes, since no token
    /// reaches it any more.
    fn insert_declared_custom_job(
        &mut self,
        request_id: RequestId,
        allocated_token: JdToken,
        declared_custom_job: DeclaredCustomJob,
    ) {
        self.declared_custom_jobs
            .insert(request_id, declared_custom_job);
        let previous = self.allocated_token_entries.insert(
            allocated_token,
            AllocatedTokenEntry {
                request_id,
                inserted_at: Instant::now(),
            },
        );
        if let Some(previous) = previous.filter(|previous| previous.request_id != request_id) {
            self.declared_custom_jobs.remove(&previous.request_id);
        }
    }

    /// Removes both the DeclaredCustomJob and its corresponding allocated token.
    fn remove_declared_custom_job(&mut self, request_id: RequestId, allocated_token: JdToken) {
        self.declared_custom_jobs.remove(&request_id);
        self.allocated_token_entries.remove(&allocated_token);
    }

    /// Atomically removes and returns a declared custom job by its token.
    fn take_declared_custom_job(&mut self, allocated_token: JdToken) -> Option<DeclaredCustomJob> {
        let entry = self.allocated_token_entries.remove(&allocated_token)?;
        let job = self.declared_custom_jobs.remove(&entry.request_id)?;
        Some(job)
    }

    /// Removes expired allocated tokens and their corresponding DeclaredCustomJob.
    /// Returns a list of expired `(token, request_id)` pairs for logging.
    fn prune_expired_allocations(
        &mut self,
        now: Instant,
        token_timeout: Duration,
    ) -> Vec<(JdToken, RequestId)> {
        let mut expired = Vec::new();
        self.allocated_token_entries.retain(|token, entry| {
            let keep = now.saturating_duration_since(entry.inserted_at) <= token_timeout;
            if !keep {
                self.declared_custom_jobs.remove(&entry.request_id);
                expired.push((*token, entry.request_id));
            }
            keep
        });

        expired
    }

    /// Looks up the ValidationContext for a given RequestId.
    fn validation_context_for_request(&self, request_id: RequestId) -> Option<ValidationContext> {
        self.declared_custom_jobs
            .get(&request_id)
            .map(|job| job.validation_context)
    }
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl DeclaredCustomJob {
    /// Returns the block version from the original `DeclareMiningJob`.
    fn get_version(&self) -> u32 {
        self.declare_mining_job.version
    }

    /// Returns `nbits` (difficulty target).
    fn get_nbits(&self) -> u32 {
        self.validation_context.nbits.to_consensus()
    }

    /// Returns `prev_hash`.
    fn get_prev_hash(&self) -> BlockHash {
        self.validation_context.prev_hash
    }

    /// The coinbase merkle branch of the declared job, to compare with a
    /// `SetCustomMiningJob.merkle_path`.
    ///
    /// Errors only while the job is not validated yet, so error_code =
    /// "declared-job-not-yet-validated" and the () error type is sufficient.
    fn get_merkle_path(&self) -> Result<Vec<TxMerkleNode>, ()> {
        if !self.validated {
            return Err(());
        }
        Ok(self.merkle_path.clone())
    }
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl SolvableJob {
    /// Rebuilds the block a `PushSolution` solved on this job, with the solved extranonce
    /// spliced into the declared coinbase and the merkle root recomputed, and returns it only
    /// if its header hash meets the target. A solution found on a different job at the same
    /// chain tip passes every field check `PushSolution` allows and fails only here, so the
    /// header is checked before the transactions are touched.
    ///
    /// Only the coinbase leaf of the merkle tree depends on the extranonce, so the root is
    /// folded from the solved coinbase txid and the branch kept since the declaration, and the
    /// other transactions are not hashed again.
    fn solved_block(
        &self,
        downstream_id: DownstreamId,
        push_solution: &PushSolutionOwned,
    ) -> Option<Block> {
        let coinbase_tx = match declared_coinbase_tx(
            &self.job.declare_mining_job,
            Some(push_solution.extranonce.as_ref()),
        ) {
            Ok(coinbase_tx) => coinbase_tx,
            Err(error) => {
                tracing::error!(
                    downstream_id,
                    ?error,
                    "Failed to reconstruct solved coinbase transaction"
                );
                return None;
            }
        };

        let merkle_root = merkle_root_from_path_(
            coinbase_tx.compute_txid().to_byte_array(),
            &self.job.merkle_path,
        );

        let header = Header {
            version: Version::from_consensus(push_solution.version as i32),
            prev_blockhash: self.job.get_prev_hash(),
            merkle_root: TxMerkleNode::from_byte_array(merkle_root),
            time: push_solution.ntime,
            bits: CompactTarget::from_consensus(push_solution.nbits),
            nonce: push_solution.nonce,
        };
        header.validate_pow(header.target()).ok()?;

        Some(Block {
            header,
            txdata: std::iter::once(coinbase_tx)
                .chain(self.txdata.iter().cloned())
                .collect(),
        })
    }
}

/// Why [`declared_coinbase_tx`] refuses a declared coinbase transaction.
#[derive(Debug, PartialEq)]
enum DeclaredCoinbaseError {
    /// It does not have exactly one input spending the null outpoint.
    Input,
    /// Its scriptSig length is not one consensus allows a coinbase.
    ScriptSigLen(u64),
    /// Its bytes do not decode, for the reason rust-bitcoin gives. It is the error's `Debug`
    /// form: `Display` leaves out what kind of I/O error cut the read short.
    Decode(String),
    /// Its prefix is shorter than the fixed-size bytes before the scriptSig length, or carries
    /// more of the scriptSig than that length.
    Malformed,
    /// The extranonce to splice in is not as long as the declared coinbase leaves room for.
    ExtranonceLen { expected: usize, got: usize },
}

/// The bytes a coinbase transaction has before its scriptSig length: version (4), input count
/// (1) and the input's outpoint (36). A SegWit one has [`SEGWIT_MARKER_AND_FLAG`] on top.
const COINBASE_SCRIPT_SIG_LEN_OFFSET: usize = 41;

/// What a SegWit transaction carries between its version and its input count (BIP144).
const SEGWIT_MARKER_AND_FLAG: [u8; 2] = [0x00, 0x01];

/// The lengths consensus allows a coinbase scriptSig.
const COINBASE_SCRIPT_SIG_LEN: std::ops::RangeInclusive<u64> = 2..=100;

/// The scriptSig bytes a `DeclareMiningJob` carries in its `coinbase_tx_prefix`, and the size of
/// the extranonce it leaves room for: whatever those bytes leave of the scriptSig length it
/// declares.
///
/// The prefix comes from the client as it sent it. It is read only as far as it is long, the
/// scriptSig length is held to its consensus bounds before anything is sized from it, and a
/// transaction that is not a coinbase is refused. The coinbase may be a SegWit transaction or
/// not: `DeclareMiningJob` carries either unstripped.
fn declared_script_sig_parts(
    declare_mining_job: &DeclareMiningJobOwned,
) -> Result<(&[u8], usize), DeclaredCoinbaseError> {
    use DeclaredCoinbaseError::{Decode, Input, Malformed, ScriptSigLen};

    let prefix: &[u8] = declare_mining_job.coinbase_tx_prefix.as_ref();

    // The marker is where a transaction without SegWit fields has its input count, and no
    // transaction has zero inputs, so it tells the two layouts apart.
    let segwit = prefix.get(4..6) == Some(&SEGWIT_MARKER_AND_FLAG);
    let marker_len = if segwit {
        SEGWIT_MARKER_AND_FLAG.len()
    } else {
        0
    };
    // `head` is the fixed-size part before the scriptSig length, `script_sig` what follows it.
    let (head, mut script_sig) = prefix
        .split_at_checked(COINBASE_SCRIPT_SIG_LEN_OFFSET + marker_len)
        .ok_or(Malformed)?;
    // One input, spending the null outpoint: an all-zero txid and index 0xffffffff.
    let input = &head[4 + marker_len..];
    if input[0] != 1 || input[1..33] != [0x00; 32] || input[33..] != [0xff; 4] {
        return Err(Input);
    }

    // Decoding moves `script_sig` past the length, to the scriptSig bytes the prefix carries.
    let script_sig_len = bitcoin::VarInt::consensus_decode(&mut script_sig)
        .map_err(|error| Decode(format!("{error:?}")))?
        .0;
    if !COINBASE_SCRIPT_SIG_LEN.contains(&script_sig_len) {
        return Err(ScriptSigLen(script_sig_len));
    }
    let extranonce_len = (script_sig_len as usize)
        .checked_sub(script_sig.len())
        .ok_or(Malformed)?;
    Ok((script_sig, extranonce_len))
}

/// Reconstructs the coinbase transaction of a `DeclareMiningJob` from its `coinbase_tx_prefix`,
/// the extranonce and its `coinbase_tx_suffix`. `None` fills the extranonce with zeros, which
/// is what validation needs, and a `PushSolution` passes the solved one, which has to be the
/// size [`declared_script_sig_parts`] tells.
#[cfg_attr(not(test), hotpath::measure)]
fn declared_coinbase_tx(
    declare_mining_job: &DeclareMiningJobOwned,
    extranonce: Option<&[u8]>,
) -> Result<Transaction, DeclaredCoinbaseError> {
    let prefix: &[u8] = declare_mining_job.coinbase_tx_prefix.as_ref();
    let suffix: &[u8] = declare_mining_job.coinbase_tx_suffix.as_ref();

    let (_, extranonce_len) = declared_script_sig_parts(declare_mining_job)?;
    if let Some(extranonce) = extranonce
        && extranonce.len() != extranonce_len
    {
        return Err(DeclaredCoinbaseError::ExtranonceLen {
            expected: extranonce_len,
            got: extranonce.len(),
        });
    }

    let mut bytes = Vec::with_capacity(prefix.len() + extranonce_len + suffix.len());
    bytes.extend_from_slice(prefix);
    match extranonce {
        Some(extranonce) => bytes.extend_from_slice(extranonce),
        None => bytes.resize(prefix.len() + extranonce_len, 0),
    }
    bytes.extend_from_slice(suffix);

    bitcoin::consensus::deserialize(&bytes)
        .map_err(|error| DeclaredCoinbaseError::Decode(format!("{error:?}")))
}

/// Computes the coinbase merkle branch of a block whose non-coinbase transactions are `txdata`,
/// in order: the sibling hash at each level from the coinbase leaf (index 0) up to the root.
///
/// The coinbase itself is never its own sibling, so the branch does not depend on it and a
/// placeholder stands in at index 0.
fn coinbase_merkle_path(txdata: &[Transaction]) -> Vec<TxMerkleNode> {
    let mut hashes: Vec<TxMerkleNode> = Vec::with_capacity(1 + txdata.len());
    hashes.push(TxMerkleNode::all_zeros());
    for tx in txdata {
        hashes.push(tx.compute_txid().into());
    }

    let mut branch = Vec::new();

    while hashes.len() > 1 {
        branch.push(hashes[1]);

        let half = hashes.len().div_ceil(2);
        let mut next_level = Vec::with_capacity(half);
        for idx in 0..half {
            let left = hashes[2 * idx];
            let right = hashes[std::cmp::min(2 * idx + 1, hashes.len() - 1)];
            let mut engine = TxMerkleNode::engine();
            left.consensus_encode(&mut engine)
                .expect("in-memory writers don't error");
            right
                .consensus_encode(&mut engine)
                .expect("in-memory writers don't error");
            next_level.push(TxMerkleNode::from_engine(engine));
        }
        hashes = next_level;
    }

    branch
}

/// Engine for validating and propagating solutions for Custom Jobs using Bitcoin Core over IPC.
///
/// Implements the [`JobValidationEngine`] trait.
#[derive(Clone)]
pub struct BitcoinCoreIPCEngine {
    request_sender: async_channel::Sender<JdRequest>,
    downstream_states: SharedMap<DownstreamId, DownstreamState>,
    // The chain tip the latest declaration, from any downstream, was validated at.
    latest_prev_hash: SharedLock<Option<BlockHash>>,
    cancellation_token: CancellationToken,
    jdp_thread_handle: SharedLock<Option<JoinHandle<()>>>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl BitcoinCoreIPCEngine {
    /// Creates a new [`BitcoinCoreIPCEngine`] instance.
    ///
    /// Spawns a dedicated thread running BitcoinCoreSv2JDP in a LocalSet for handling
    /// the !Send Cap'n Proto client.
    ///
    /// `version` selects the Bitcoin Core IPC schema family (v30.x, v31.x or v32.x).
    ///
    /// Blocks until the JDP runtime has bootstrapped and is ready to process requests.
    pub async fn new(
        version: BitcoinCoreVersion,
        network: BitcoinNetwork,
        data_dir: Option<PathBuf>,
        cancellation_token: CancellationToken,
    ) -> Result<Self, JDSErrorKind> {
        // Construct the Bitcoin Core Unix socket path
        let unix_socket_path = {
            let base_dir = match data_dir {
                Some(dir) => dir,
                None => {
                    // Use OS default Bitcoin data directory
                    let home = std::env::var("HOME").map_err(|e| {
                        JDSErrorKind::BitcoinCoreIPC(format!("Cannot get HOME directory: {e}"))
                    })?;

                    #[cfg(target_os = "macos")]
                    let base = PathBuf::from(home).join("Library/Application Support/Bitcoin");

                    #[cfg(target_os = "linux")]
                    let base = PathBuf::from(home).join(".bitcoin");

                    #[cfg(not(any(target_os = "macos", target_os = "linux",)))]
                    return Err(JDSErrorKind::BitcoinCoreIPC("Unsupported OS".to_string()));

                    base
                }
            };

            // Add network subdirectory if not mainnet
            let socket_dir = match network {
                BitcoinNetwork::Mainnet => base_dir,
                BitcoinNetwork::Testnet4 => base_dir.join("testnet4"),
                BitcoinNetwork::Signet => base_dir.join("signet"),
                BitcoinNetwork::Regtest => base_dir.join("regtest"),
            };

            socket_dir.join("node.sock")
        };

        // Create channel for communicating with BitcoinCoreSv2JDP
        let (request_sender, request_receiver) = async_channel::unbounded::<JdRequest>();

        // Create oneshot channel for readiness signaling
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

        let cancellation_token_clone = cancellation_token.clone();

        // Spawn dedicated thread for BitcoinCoreSv2JDP (requires !Send Cap'n Proto client)
        let jdp_thread_handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new()
                .expect("Failed to create tokio runtime for BitcoinCoreSv2JDP");

            rt.block_on(async {
                let local_set = tokio::task::LocalSet::new();

                local_set
                    .run_until(async {
                        let bitcoin_core_sv2_jdp = match job_declaration_protocol::new(
                            version,
                            unix_socket_path,
                            request_receiver,
                            cancellation_token_clone.clone(),
                            ready_tx,
                        )
                        .await
                        {
                            Ok(client) => client,
                            Err(e) => {
                                if e.is_cancelled() {
                                    debug!("BitcoinCoreSv2JDP bootstrap gave way to cancellation");
                                } else {
                                    error!(error = ?e, "Failed to create BitcoinCoreSv2JDP client");
                                }
                                // ready_tx dropped here, signaling failure to ready_rx
                                return;
                            }
                        };

                        bitcoin_core_sv2_jdp.run().await;
                    })
                    .await;
            });
        });

        // Wait for BitcoinCoreSv2JDP to complete its bootstrap, mirroring the
        // pool's Template Provider startup behavior during IBD.
        // Until `new()` succeeds, this function is still the only owner of the spawned JDP
        // thread handle, so cancellation/bootstrap failure must join here rather than detach it.
        let mut ready_rx = ready_rx;
        loop {
            tokio::select! {
                res = &mut ready_rx => {
                    match res {
                        Ok(()) => break,
                        Err(_) => {
                            if let Err(e) = jdp_thread_handle.join() {
                                warn!(error = ?e, "BitcoinCoreSv2JDP thread join failed");
                            }

                            return Err(JDSErrorKind::BitcoinCoreIPC(
                                "JDP bootstrap did not complete".to_string(),
                            ));
                        }
                    }
                }
                _ = cancellation_token.cancelled() => {
                    tracing::info!("BitcoinCoreIPCEngine stopped before JDP bootstrap completed");
                    if let Err(e) = jdp_thread_handle.join() {
                        warn!(error = ?e, "BitcoinCoreSv2JDP thread join failed during startup cancellation");
                    }
                    return Err(JDSErrorKind::BitcoinCoreIPC(
                        "JDP bootstrap did not complete".to_string(),
                    ));
                }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    warn!("Waiting for initial template and previous block hash from Template Provider (check if Bitcoin node is undergoing IBD)");
                }
            }
        }

        let downstream_states = SharedMap::<DownstreamId, DownstreamState>::new();

        // Spawn janitor task to clean up stale declared jobs that were never
        // consumed by SetCustomMiningJob.
        let janitor_downstream_states = downstream_states.clone();
        let janitor_cancellation = cancellation_token.clone();
        tokio::spawn(async move {
            let janitor_interval = Duration::from_secs(JANITOR_INTERVAL_SECS);
            let token_timeout = Duration::from_secs(ALLOCATED_TOKEN_TIMEOUT_SECS);
            loop {
                tokio::select! {
                    _ = janitor_cancellation.cancelled() => break,
                    _ = tokio::time::sleep(janitor_interval) => {
                        let now = Instant::now();
                        janitor_downstream_states.for_each_mut(|downstream_id, state| {
                            let expired = state.prune_expired_allocations(now, token_timeout);
                            for (token, request_id) in expired {
                                debug!(
                                    downstream_id,
                                    token,
                                    request_id,
                                    "Removed expired declared custom job state"
                                );
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            request_sender,
            downstream_states,
            latest_prev_hash: SharedLock::new(None),
            cancellation_token,
            jdp_thread_handle: SharedLock::new(Some(jdp_thread_handle)),
        })
    }
}

fn validation_context_drifted(
    previous_ctx: ValidationContext,
    current_ctx: ValidationContext,
) -> bool {
    previous_ctx.prev_hash != current_ctx.prev_hash
}

#[cfg_attr(not(test), hotpath::measure_all)]
#[async_trait::async_trait]
impl JobValidationEngine for BitcoinCoreIPCEngine {
    fn shutdown(&self) {
        self.cancellation_token.cancel();
        self.jdp_thread_handle
            .with(|handle| {
                if let Some(handle) = handle.take() {
                    if let Err(e) = handle.join() {
                        warn!(
                            error = ?e,
                            "BitcoinCoreSv2JDP thread join failed during shutdown"
                        );
                    }
                }
            })
            .unwrap_or_else(|_| {
                warn!("BitcoinCoreSv2JDP thread handle lock poisoned during shutdown");
            });
    }

    fn cleanup_downstream(&self, downstream_id: DownstreamId) {
        self.downstream_states.remove(&downstream_id);
    }

    fn cleanup_declaration(
        &self,
        downstream_id: DownstreamId,
        request_id: RequestId,
        allocated_token: JdToken,
    ) {
        self.downstream_states.with_mut(&downstream_id, |state| {
            state.remove_declared_custom_job(request_id, allocated_token);
        });
    }

    fn latest_prev_hash(&self) -> Option<BlockHash> {
        self.latest_prev_hash.get().unwrap_or(None)
    }

    /// Validates a `DeclareMiningJob` by forwarding it to Bitcoin Core over IPC.
    ///
    /// Steps:
    /// 1. Reconstruct and sanity-check the declared coinbase transaction, which has to allocate
    ///    sats, and only to the pool payout script. Outputs without value and the order of them all
    ///    are the client's.
    /// 2. Extract the wtxid list and any missing transactions.
    /// 3. Send a [`JdRequest::DeclareMiningJob`] to the IPC thread.
    /// 4. Map the `JdResponse` to a `DeclareMiningJobResult` and, on success, store a
    ///    `DeclaredCustomJob` for later `SetCustomMiningJob` validation.
    async fn handle_declare_mining_job(
        &self,
        downstream_id: DownstreamId,
        declare_mining_job: DeclareMiningJobOwned,
        provide_missing_transactions_success: Option<ProvideMissingTransactionsSuccessOwned>,
        pool_payout_script: &Script,
    ) -> DeclareMiningJobResult {
        // Extract allocated token from the message
        let allocated_token: JdToken = match declare_mining_job.mining_job_token.try_as_array::<8>()
        {
            Ok(token_bytes) => u64::from_le_bytes(token_bytes),
            Err(_) => {
                return DeclareMiningJobResult::Error(
                    ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN,
                );
            }
        };

        let coinbase_tx = match declared_coinbase_tx(&declare_mining_job, None) {
            Ok(tx) => tx,
            Err(error) => {
                tracing::debug!(downstream_id, ?error, "Refusing the declared coinbase");
                return DeclareMiningJobResult::Error(match error {
                    DeclaredCoinbaseError::Input => {
                        ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX_INPUT
                    }
                    DeclaredCoinbaseError::ScriptSigLen(_)
                    | DeclaredCoinbaseError::Decode(_)
                    | DeclaredCoinbaseError::Malformed
                    | DeclaredCoinbaseError::ExtranonceLen { .. } => {
                        ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX
                    }
                });
            }
        };
        // Every sat the coinbase allocates goes to the pool payout script, and it allocates some.
        // With no other output taking a share, what the job pays the pool is all it pays.
        let refusal = {
            let mut allocating = coinbase_tx
                .output
                .iter()
                .filter(|o| o.value > Amount::ZERO)
                .peekable();
            if allocating.peek().is_none() {
                Some("it allocates no sats")
            } else if allocating.any(|output| output.script_pubkey != *pool_payout_script) {
                Some("it allocates sats to a script that is not the pool payout script")
            } else {
                None
            }
        };
        if let Some(reason) = refusal {
            tracing::debug!(downstream_id, reason, "Refusing the declared coinbase");
            return DeclareMiningJobResult::Error(
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX,
            );
        }
        let declare_mining_job_static = declare_mining_job.clone();

        // Extract wtxid_list from DeclareMiningJob message
        let wtxid_list: Vec<Wtxid> = declare_mining_job
            .wtxid_list
            .iter()
            .map(|u256| Wtxid::from_byte_array(u256.to_array()))
            .collect();

        // Parse missing transactions from ProvideMissingTransactionsSuccess
        let missing_txs: Vec<Transaction> = if let Some(ref pmts) =
            provide_missing_transactions_success
        {
            pmts.transaction_list
                    .iter_bytes()
                    .filter_map(|tx_bytes| {
                        match bitcoin::consensus::Decodable::consensus_decode(&mut &tx_bytes[..]) {
                            Ok(tx) => Some(tx),
                            Err(e) => {
                                debug!(
                                    downstream_id,
                                    error = %e,
                                    "Failed to decode missing transaction provided by downstream (ignoring transaction)"
                                );
                                None
                            }
                        }
                    })
                    .collect()
        } else {
            Vec::new()
        };

        let previous_pending_validation_context =
            provide_missing_transactions_success.as_ref().and_then(|_| {
                self.downstream_states
                    .with(&downstream_id, |state| {
                        state.validation_context_for_request(declare_mining_job.request_id)
                    })
                    .flatten()
            });

        // Ensure downstream state exists before awaiting IPC response.
        // Later writes must use `with_mut` only, so a disconnect cleanup that removes this
        // state cannot be undone by recreating it after the response arrives.
        self.downstream_states
            .with_mut_or_default(downstream_id, |_| {});

        // Create oneshot channel for response
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        // Send request to BitcoinCoreSv2JDP (clone wtxid_list since we need it for error handling)
        let request = JdRequest::DeclareMiningJob {
            version: Version::from_consensus(declare_mining_job.version as i32),
            coinbase_tx,
            wtxid_list: wtxid_list.clone(),
            missing_txs,
            response_tx,
        };

        if let Err(e) = self.request_sender.send(request).await {
            warn!(
                downstream_id,
                error = %e,
                "Failed to send DeclareMiningJob request over IPC"
            );
            // string here is error_code for the DeclareMiningJobError message
            return DeclareMiningJobResult::Error(ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR);
        }

        // Wait for response, or for the engine to shut down (`None`). The thread that answers
        // requests stops on the same token, dropping the one it is working on and leaving the
        // queued ones unanswered, so nothing still waiting here would get a response.
        let response = match self
            .cancellation_token
            .run_until_cancelled(response_rx)
            .await
        {
            Some(Ok(resp)) => resp,
            Some(Err(e)) => {
                tracing::error!("Failed to receive DeclareMiningJob response: {}", e);
                // string here is error_code for the DeclareMiningJobError message
                return DeclareMiningJobResult::Error(ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR);
            }
            None => {
                tracing::debug!("DeclareMiningJob left unanswered by the engine shutting down");
                // string here is error_code for the DeclareMiningJobError message
                return DeclareMiningJobResult::Error(ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR);
            }
        };

        // The tip this declaration was validated at is the latest the backend has seen.
        let prev_hash = match &response {
            JdResponse::Success { prev_hash, .. } => *prev_hash,
            JdResponse::Error {
                validation_context, ..
            }
            | JdResponse::MissingTransactions {
                validation_context, ..
            } => validation_context.prev_hash,
        };
        if self.latest_prev_hash.set(Some(prev_hash)).is_err() {
            tracing::warn!("latest chain tip lock poisoned");
        }

        // Convert JdResponse to DeclareMiningJobResult
        match response {
            JdResponse::Success {
                prev_hash,
                nbits,
                txdata,
                min_ntime,
            } => {
                let declared_custom_job = DeclaredCustomJob {
                    declare_mining_job: declare_mining_job_static,
                    validation_context: ValidationContext { prev_hash, nbits },
                    merkle_path: coinbase_merkle_path(&txdata),
                    min_ntime,
                    validated: true,
                };
                let updated = self.downstream_states.with_mut(&downstream_id, |state| {
                    state.most_recent_success = Some(SolvableJob {
                        job: declared_custom_job.clone(),
                        txdata,
                    });
                    state.insert_declared_custom_job(
                        declare_mining_job.request_id,
                        allocated_token,
                        declared_custom_job,
                    );
                });
                if updated.is_none() {
                    error!(downstream_id, "Internal state missing after IPC response");
                    return DeclareMiningJobResult::Error(
                        ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
                    );
                }
                DeclareMiningJobResult::Success
            }
            JdResponse::Error {
                error_code,
                validation_context,
            } => {
                self.downstream_states.with_mut(&downstream_id, |state| {
                    state
                        .remove_declared_custom_job(declare_mining_job.request_id, allocated_token);
                });

                let tip_drifted = previous_pending_validation_context
                    .map(|previous_ctx| {
                        validation_context_drifted(previous_ctx, validation_context)
                    })
                    .unwrap_or(false);

                if tip_drifted {
                    DeclareMiningJobResult::Error(ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP)
                } else {
                    DeclareMiningJobResult::Error(error_code)
                }
            }
            JdResponse::MissingTransactions {
                missing_wtxids,
                validation_context,
            } => {
                let tip_drifted = previous_pending_validation_context
                    .map(|previous_ctx| {
                        validation_context_drifted(previous_ctx, validation_context)
                    })
                    .unwrap_or(false);

                // If this is a retry after ProvideMissingTransactionsSuccess and context drifted,
                // classify as stale-chain-tip instead of asking for yet another missing-txs round.
                if provide_missing_transactions_success.is_some() && tip_drifted {
                    self.downstream_states.with_mut(&downstream_id, |state| {
                        state.remove_declared_custom_job(
                            declare_mining_job.request_id,
                            allocated_token,
                        );
                    });

                    DeclareMiningJobResult::Error(ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP)
                } else {
                    let declared_custom_job = DeclaredCustomJob {
                        declare_mining_job: declare_mining_job_static,
                        validation_context,
                        merkle_path: Vec::new(),
                        min_ntime: None,
                        validated: false, // this is only set to true on JdResponse::Success
                    };
                    let updated = self.downstream_states.with_mut(&downstream_id, |state| {
                        state.insert_declared_custom_job(
                            declare_mining_job.request_id,
                            allocated_token,
                            declared_custom_job,
                        );
                    });
                    if updated.is_none() {
                        error!(downstream_id, "Internal state missing after IPC response");
                        return DeclareMiningJobResult::Error(
                            ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
                        );
                    }

                    DeclareMiningJobResult::MissingTransactions(missing_wtxids)
                }
            }
        }
    }

    async fn handle_push_solution(
        &self,
        downstream_id: DownstreamId,
        push_solution: PushSolutionOwned,
    ) {
        let prev_hash = BlockHash::from_byte_array(push_solution.prev_hash.to_array());
        let solved_fixed_version_bits = push_solution.version & !VERSION_ROLLING_MASK;

        // The block is rebuilt from the most recent DeclareMiningJob.Success.
        // prev_hash and nbits must match exactly; version is matched on non-rollable bits only.
        // Every job declared at the solved chain tip passes this, so a solution found on another
        // job fails the target check on the rebuilt block instead. That one is propagated by the
        // client alone.
        let block = self
            .downstream_states
            .with(&downstream_id, |state| {
                let Some(solvable) = state.most_recent_success.as_ref() else {
                    tracing::info!(
                        downstream_id,
                        "Not propagating PushSolution: this downstream has no validated job to \
                         rebuild it from"
                    );
                    return None;
                };
                let job = &solvable.job;
                if job.get_prev_hash() != prev_hash
                    || job.get_nbits() != push_solution.nbits
                    || job.get_version() & !VERSION_ROLLING_MASK != solved_fixed_version_bits
                {
                    tracing::info!(
                        downstream_id,
                        got_prev_hash = ?prev_hash,
                        got_nbits = push_solution.nbits,
                        got_fixed_version_bits = solved_fixed_version_bits,
                        "Not propagating PushSolution: it does not match the most recent \
                         successfully declared job"
                    );
                    return None;
                }
                let block = solvable.solved_block(downstream_id, &push_solution);
                if block.is_none() {
                    tracing::info!(
                        downstream_id,
                        "Not propagating PushSolution: the most recent successfully declared job \
                         does not rebuild into a block meeting the target, so it was presumably \
                         found on another one"
                    );
                }
                block
            })
            .unwrap_or_else(|| {
                tracing::info!(
                    downstream_id,
                    "Not propagating PushSolution: downstream state is gone"
                );
                None
            });

        let Some(block) = block else {
            return;
        };

        let request = JdRequest::PushSolution { block };

        if let Err(e) = self.request_sender.send(request).await {
            error!(
                downstream_id,
                error = %e,
                "Failed to send PushSolution request over IPC"
            );
        } else {
            debug!(downstream_id, "PushSolution request sent successfully");
        }
    }

    // we make sure SetCustomMiningJob matches its corresponding DeclareMiningJob with regards to:
    // - prev_hash
    // - nbits
    // - version
    // - coinbase tx
    // - merkle path
    //
    // and that its ntime_start is a time the block it builds on may carry.
    //
    // it's the caller responsability to make sure allocated_token matches the corresponding
    // DeclareMiningJob token.
    async fn handle_set_custom_mining_job(
        &self,
        downstream_id: DownstreamId,
        set_custom_mining_job: SetCustomMiningJobOwned,
        allocated_token: JdToken, // Note: This is the corresponding DeclareMiningJob token
        full_extranonce_size: usize,
    ) -> SetCustomMiningJobResult {
        let declared_custom_job = match self
            .downstream_states
            .with_mut(&downstream_id, |state| {
                state.take_declared_custom_job(allocated_token)
            })
            .flatten()
        {
            Some(declared_custom_job) => declared_custom_job,
            None => {
                debug!(
                    downstream_id,
                    allocated_token,
                    "Provided token is not associated with any DeclareMiningJob request"
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MINING_JOB_TOKEN,
                );
            }
        };

        // Job may be pending retry after missing txs and not fully validated yet.
        if !declared_custom_job.validated {
            debug!(downstream_id, "Declared mining job is not yet validated");
            return SetCustomMiningJobResult::Error(
                ERROR_CODE_SET_CUSTOM_MINING_JOB_JOB_NOT_YET_VALIDATED,
            );
        }

        // Get declared values from stored job
        let declared_prev_hash = declared_custom_job.get_prev_hash();
        let declared_nbits = declared_custom_job.get_nbits();
        let declared_version: u32 = declared_custom_job.get_version();

        // Extract values from SetCustomMiningJob message
        let custom_job_prev_hash = {
            let bytes = set_custom_mining_job.prev_hash.to_array();
            BlockHash::from_byte_array(bytes)
        };
        let custom_job_nbits: u32 = set_custom_mining_job.nbits;
        let custom_job_version: u32 = set_custom_mining_job.version;

        // Validate prev_hash
        {
            if custom_job_prev_hash != declared_prev_hash {
                debug!(
                    "prev_hash mismatch: custom={:?}, declared={:?}",
                    custom_job_prev_hash, declared_prev_hash
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_STALE_CHAIN_TIP,
                );
            }
        }

        // Validate nbits
        {
            if custom_job_nbits != declared_nbits {
                debug!(
                    "nbits mismatch: custom={}, declared={}",
                    custom_job_nbits, declared_nbits
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_NBITS,
                );
            }
        }

        // Validate version
        {
            if custom_job_version != declared_version {
                debug!(
                    "version mismatch: custom={}, declared={}",
                    custom_job_version, declared_version
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_VERSION,
                );
            }
        }

        // validate coinbase tx
        {
            let declare_mining_job = &declared_custom_job.declare_mining_job;
            let (Ok(coinbase_tx), Ok((declared_prefix, extranonce_len))) = (
                declared_coinbase_tx(declare_mining_job, None),
                declared_script_sig_parts(declare_mining_job),
            ) else {
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX,
                );
            };

            if coinbase_tx.version.0 != set_custom_mining_job.coinbase_tx_version as i32 {
                tracing::debug!(
                    "coinbase version mismatch: custom={}, declared={}",
                    set_custom_mining_job.coinbase_tx_version,
                    coinbase_tx.version.0
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_VERSION,
                );
            }

            // The channel's scriptSig is `coinbase_prefix` followed by its full extranonce.
            // That is the declared scriptSig for every extranonce only if the prefix is all the
            // declared one has before its extranonce, and the two extranonces are the same size.
            //
            // The prefix also has to begin with a whole push, the block height one: the declared
            // coinbase was validated with a zeroed extranonce, which says nothing of a height
            // whose last bytes the extranonce takes over.
            let coinbase_prefix = set_custom_mining_job.coinbase_prefix.as_bytes();
            let begins_with_a_whole_push = matches!(
                bitcoin::Script::from_bytes(coinbase_prefix)
                    .instructions()
                    .next(),
                Some(Ok(_))
            );
            if coinbase_prefix != declared_prefix
                || full_extranonce_size != extranonce_len
                || !begins_with_a_whole_push
            {
                tracing::debug!(
                    begins_with_a_whole_push,
                    custom_prefix_len = coinbase_prefix.len(),
                    declared_prefix_len = declared_prefix.len(),
                    channel_extranonce_size = full_extranonce_size,
                    declared_extranonce_size = extranonce_len,
                    "coinbase prefix or extranonce size mismatch"
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_PREFIX,
                );
            }

            if coinbase_tx.input[0].sequence.0 != set_custom_mining_job.coinbase_tx_input_n_sequence
            {
                debug!(
                    "coinbase input sequence mismatch: custom={}, declared={}",
                    set_custom_mining_job.coinbase_tx_input_n_sequence,
                    coinbase_tx.input[0].sequence.0
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_INPUT_N_SEQUENCE,
                );
            }

            let declared_outputs_bytes = bitcoin::consensus::serialize(&coinbase_tx.output);
            if declared_outputs_bytes != set_custom_mining_job.coinbase_tx_outputs.as_bytes() {
                debug!("coinbase outputs mismatch");
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_OUTPUTS,
                );
            }

            if coinbase_tx.lock_time.to_consensus_u32()
                != set_custom_mining_job.coinbase_tx_locktime
            {
                debug!(
                    "coinbase locktime mismatch: custom={}, declared={}",
                    set_custom_mining_job.coinbase_tx_locktime,
                    coinbase_tx.lock_time.to_consensus_u32()
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_TX_LOCKTIME,
                );
            }
        }

        // validate merkle path
        {
            let declared_merkle_path = match declared_custom_job.get_merkle_path() {
                Ok(path) => path,
                Err(_) => {
                    return SetCustomMiningJobResult::Error(
                        ERROR_CODE_SET_CUSTOM_MINING_JOB_JOB_NOT_YET_VALIDATED,
                    );
                }
            };

            let custom_merkle_path: Vec<TxMerkleNode> = set_custom_mining_job
                .merkle_path
                .iter()
                .map(|u256| TxMerkleNode::from_byte_array(u256.to_array()))
                .collect();

            if declared_merkle_path != custom_merkle_path {
                debug!(
                    "merkle path mismatch: custom={:?}, declared={:?}",
                    custom_merkle_path, declared_merkle_path
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MERKLE_PATH,
                );
            }
        }

        // Validate ntime_start
        {
            let ntime_start = set_custom_mining_job.ntime_start;
            // Bitcoin Core v30.x and v31.x do not tell the lowest time, so none is enforced there.
            let too_old = declared_custom_job
                .min_ntime
                .is_some_and(|min_ntime| ntime_start < min_ntime);
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |now| now.as_secs());
            let too_new = u64::from(ntime_start) > now + u64::from(MAX_FUTURE_BLOCK_TIME);

            if too_old || too_new {
                tracing::debug!(
                    too_old,
                    too_new,
                    ntime_start,
                    min_ntime = ?declared_custom_job.min_ntime,
                    "ntime_start is not a time the block may carry"
                );
                return SetCustomMiningJobResult::Error(
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_NTIME_START,
                );
            }
        }

        SetCustomMiningJobResult::Success
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stratum_apps::stratum_core::bitcoin::{
        Amount, OutPoint, ScriptBuf, Sequence, TxIn, TxOut, Txid, Witness, absolute::LockTime,
        transaction::Version as TxVersion,
    };

    const EXTRANONCE_LEN: usize = 8;
    // A target one hash in 2^16 meets: a nonce mined for one merkle root misses it for another,
    // and mining one takes a few tens of thousands of hashes.
    const NBITS: u32 = 0x1f00_ffff;
    const BLOCK_VERSION: u32 = 0x2000_0000;

    /// A job at the shared chain tip whose coinbase pays `payout_tag`, declared with an
    /// `EXTRANONCE_LEN`-byte extranonce hole in its scriptSig and two other transactions, so
    /// the merkle tree has an odd leaf count and a branch of two nodes.
    fn accepted_job(payout_tag: u8) -> SolvableJob {
        let coinbase = Transaction {
            version: TxVersion::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::from_bytes(
                    [vec![0x03, 1, 0, 0], vec![0; EXTRANONCE_LEN]].concat(),
                ),
                sequence: Sequence::MAX,
                witness: Witness::from_slice(&[[0u8; 32]]),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(50_0000_0000),
                script_pubkey: ScriptBuf::from_bytes(vec![0x6a, 0x01, payout_tag]),
            }],
        };
        let txdata: Vec<Transaction> = (1..=2)
            .map(|n| Transaction {
                version: TxVersion::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint::new(Txid::from_byte_array([n; 32]), 0),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                }],
                output: vec![TxOut {
                    value: Amount::from_sat(1),
                    script_pubkey: ScriptBuf::new(),
                }],
            })
            .collect();
        let bytes = bitcoin::consensus::serialize(&coinbase);
        // version(4) + marker and flag(2) + input count(1) + outpoint(36) + scriptSig length(1)
        // + height push(4)
        let extranonce_offset = 4 + 2 + 1 + 36 + 1 + 4;
        let job = DeclaredCustomJob {
            declare_mining_job: DeclareMiningJobOwned {
                request_id: 0,
                mining_job_token: Vec::new().try_into().unwrap(),
                version: BLOCK_VERSION,
                coinbase_tx_prefix: bytes[..extranonce_offset].to_vec().try_into().unwrap(),
                coinbase_tx_suffix: bytes[extranonce_offset + EXTRANONCE_LEN..]
                    .to_vec()
                    .try_into()
                    .unwrap(),
                wtxid_list: Vec::new().try_into().unwrap(),
                excess_data: Vec::new().try_into().unwrap(),
            },
            validation_context: ValidationContext {
                prev_hash: BlockHash::all_zeros(),
                nbits: CompactTarget::from_consensus(NBITS),
            },
            merkle_path: coinbase_merkle_path(&txdata),
            min_ntime: None,
            validated: true,
        };
        SolvableJob { job, txdata }
    }

    /// A `PushSolution` mined on `job`: the header fields every job at the tip shares, with a
    /// nonce that meets the target for this job's merkle root.
    fn solution_on(job: &DeclaredCustomJob) -> PushSolutionOwned {
        let extranonce = [7u8; EXTRANONCE_LEN];
        let coinbase = declared_coinbase_tx(&job.declare_mining_job, Some(&extranonce)).unwrap();
        let mut header = Header {
            version: Version::from_consensus(BLOCK_VERSION as i32),
            prev_blockhash: job.get_prev_hash(),
            merkle_root: TxMerkleNode::from_byte_array(merkle_root_from_path_(
                coinbase.compute_txid().to_byte_array(),
                &job.merkle_path,
            )),
            time: 1,
            bits: CompactTarget::from_consensus(NBITS),
            nonce: 0,
        };
        while header.validate_pow(header.target()).is_err() {
            header.nonce += 1;
        }
        PushSolutionOwned {
            extranonce: extranonce.to_vec().try_into().unwrap(),
            prev_hash: job.get_prev_hash().to_byte_array().into(),
            nonce: header.nonce,
            ntime: header.time,
            nbits: NBITS,
            version: BLOCK_VERSION,
        }
    }

    /// The pool payout script of these tests: what [`accepted_job`]`(1)` pays.
    fn pool_payout_script() -> ScriptBuf {
        ScriptBuf::from_bytes(vec![0x6a, 0x01, 1])
    }

    #[test]
    fn solved_block_tells_jobs_at_one_tip_apart() {
        let older = accepted_job(1);
        let newer = accepted_job(2);
        let solution = solution_on(&older.job);

        let block = older
            .solved_block(0, &solution)
            .expect("the job the solution was found on rebuilds into a valid block");
        assert_eq!(
            block.txdata[0].output[0].script_pubkey.as_bytes(),
            [0x6a, 0x01, 1]
        );
        assert!(block.header.validate_pow(block.header.target()).is_ok());
        assert_eq!(
            block.compute_merkle_root(),
            Some(block.header.merkle_root),
            "the root folded from the stored branch is the root of the rebuilt block"
        );

        assert!(
            newer.solved_block(0, &solution).is_none(),
            "a job that passes every PushSolution field check but was not solved"
        );
    }

    #[test]
    fn a_job_declared_again_under_its_token_replaces_the_one_before() {
        let mut state = DownstreamState::default();
        let mut waiting = accepted_job(1).job;
        waiting.validated = false;
        state.insert_declared_custom_job(1, 7, waiting);
        state.insert_declared_custom_job(2, 7, accepted_job(2).job);
        assert!(!state.declared_custom_jobs.contains_key(&1));
        assert!(state.take_declared_custom_job(7).is_some());
        assert!(state.declared_custom_jobs.is_empty());
    }

    // A declaration the JDS refuses without validating again leaves the engine neither its job
    // nor its token entry.
    #[test]
    fn cleaning_up_a_declaration_leaves_no_entry() {
        let (request_sender, _request_receiver) = async_channel::unbounded();
        let engine = BitcoinCoreIPCEngine {
            request_sender,
            downstream_states: SharedMap::new(),
            latest_prev_hash: SharedLock::new(None),
            cancellation_token: CancellationToken::new(),
            jdp_thread_handle: SharedLock::new(None),
        };
        let mut waiting = accepted_job(1).job;
        waiting.validated = false;
        engine.downstream_states.with_mut_or_default(7, |state| {
            state.insert_declared_custom_job(1, 10, waiting);
        });

        engine.cleanup_declaration(7, 1, 10);

        let left = engine.downstream_states.with(&7, |state| {
            (
                state.declared_custom_jobs.len(),
                state.allocated_token_entries.len(),
            )
        });
        assert_eq!(left, Some((0, 0)));
    }

    /// The prefix and suffix of [`accepted_job`]'s coinbase: a 12-byte scriptSig of which the
    /// prefix carries the first four bytes.
    fn declared_coinbase_parts() -> (Vec<u8>, Vec<u8>) {
        let declared = accepted_job(1).job.declare_mining_job;
        (
            declared.coinbase_tx_prefix.as_ref().to_vec(),
            declared.coinbase_tx_suffix.as_ref().to_vec(),
        )
    }

    /// Where [`accepted_job`]'s coinbase, a SegWit one, has its scriptSig length.
    const SEGWIT_SCRIPT_SIG_LEN_OFFSET: usize =
        COINBASE_SCRIPT_SIG_LEN_OFFSET + SEGWIT_MARKER_AND_FLAG.len();

    /// [`accepted_job`]'s declaration with its coinbase replaced by `prefix` and `suffix`.
    fn declaring(prefix: &[u8], suffix: &[u8]) -> DeclareMiningJobOwned {
        let mut declared = accepted_job(1).job.declare_mining_job;
        declared.coinbase_tx_prefix = prefix.to_vec().try_into().unwrap();
        declared.coinbase_tx_suffix = suffix.to_vec().try_into().unwrap();
        declared
    }

    #[test]
    fn declared_coinbase_tx_fills_or_takes_the_extranonce() {
        let (prefix, suffix) = declared_coinbase_parts();

        let zeroed = declared_coinbase_tx(&declaring(&prefix, &suffix), None).unwrap();
        assert_eq!(
            zeroed.input[0].script_sig.as_bytes(),
            [vec![0x03, 1, 0, 0], vec![0; EXTRANONCE_LEN]].concat()
        );

        let solved =
            declared_coinbase_tx(&declaring(&prefix, &suffix), Some(&[7; EXTRANONCE_LEN])).unwrap();
        assert_eq!(
            solved.input[0].script_sig.as_bytes()[4..],
            [7; EXTRANONCE_LEN]
        );

        assert_eq!(
            declared_coinbase_tx(&declaring(&prefix, &suffix), Some(&[7; EXTRANONCE_LEN + 1])),
            Err(DeclaredCoinbaseError::ExtranonceLen {
                expected: EXTRANONCE_LEN,
                got: EXTRANONCE_LEN + 1
            })
        );
    }

    #[test]
    fn declared_coinbase_tx_takes_a_coinbase_without_segwit_fields() {
        let mut coinbase =
            declared_coinbase_tx(&accepted_job(1).job.declare_mining_job, None).unwrap();
        coinbase.input[0].witness.clear();
        let bytes = bitcoin::consensus::serialize(&coinbase);
        // scriptSig length (1) + height push (4)
        let extranonce_offset = COINBASE_SCRIPT_SIG_LEN_OFFSET + 1 + 4;
        assert_ne!(bytes[4..6], SEGWIT_MARKER_AND_FLAG);

        let declared = declaring(
            &bytes[..extranonce_offset],
            &bytes[extranonce_offset + EXTRANONCE_LEN..],
        );

        assert_eq!(declared_coinbase_tx(&declared, None), Ok(coinbase));
        assert_eq!(
            declared_coinbase_tx(&declaring(&bytes[..40], &[]), None),
            Err(DeclaredCoinbaseError::Malformed)
        );
        let mut spending = bytes[..extranonce_offset].to_vec();
        spending[5] = 1;
        assert_eq!(
            declared_coinbase_tx(&declaring(&spending, &[]), None),
            Err(DeclaredCoinbaseError::Input)
        );
    }

    #[test]
    fn declared_coinbase_tx_holds_the_script_sig_length_to_consensus() {
        let (prefix, suffix) = declared_coinbase_parts();
        // A prefix that stops at the scriptSig length leaves the whole scriptSig to the
        // extranonce.
        let with_len = |len: u8| [&prefix[..SEGWIT_SCRIPT_SIG_LEN_OFFSET], &[len]].concat();

        for len in [2, 100] {
            let tx = declared_coinbase_tx(&declaring(&with_len(len), &suffix), None).unwrap();
            assert_eq!(tx.input[0].script_sig.len(), len as usize);
        }
        for len in [0, 1, 101] {
            assert_eq!(
                declared_coinbase_tx(&declaring(&with_len(len), &suffix), None),
                Err(DeclaredCoinbaseError::ScriptSigLen(len.into())),
                "scriptSig length {len}"
            );
        }
    }

    #[test]
    fn declared_coinbase_tx_refuses_malformed_parts() {
        use DeclaredCoinbaseError::{Decode, Input, Malformed, ScriptSigLen};

        let (prefix, suffix) = declared_coinbase_parts();
        let head = &prefix[..SEGWIT_SCRIPT_SIG_LEN_OFFSET];
        let edited = |at: usize, byte: u8| {
            let mut prefix = prefix.clone();
            prefix[at] = byte;
            prefix
        };

        // The reason a `Decode` carries is rust-bitcoin's wording, so the cases leave it empty
        // and the comparison below drops it.
        let decode = || Decode(String::new());
        let cases: [(&str, Vec<u8>, Vec<u8>, DeclaredCoinbaseError); 12] = [
            ("empty prefix", vec![], suffix.clone(), Malformed),
            (
                "prefix one byte short of the scriptSig length",
                head[..SEGWIT_SCRIPT_SIG_LEN_OFFSET - 1].to_vec(),
                suffix.clone(),
                Malformed,
            ),
            (
                "no scriptSig length",
                head.to_vec(),
                suffix.clone(),
                decode(),
            ),
            (
                "truncated scriptSig length",
                [head, &[0xfd, 0xff]].concat(),
                suffix.clone(),
                decode(),
            ),
            (
                "scriptSig length of 0xffff",
                [head, &[0xfd, 0xff, 0xff]].concat(),
                suffix.clone(),
                ScriptSigLen(0xffff),
            ),
            (
                "scriptSig length below the bytes the prefix carries",
                edited(SEGWIT_SCRIPT_SIG_LEN_OFFSET, 3),
                suffix.clone(),
                Malformed,
            ),
            ("two inputs", edited(6, 2), suffix.clone(), Input),
            (
                "prefix ending inside the SegWit marker",
                prefix[..5].to_vec(),
                suffix.clone(),
                Malformed,
            ),
            (
                "no SegWit flag, which reads as an input count of zero",
                edited(5, 2),
                suffix.clone(),
                Input,
            ),
            (
                "input spending an outpoint",
                edited(7, 1),
                suffix.clone(),
                Input,
            ),
            (
                "input spending index 0",
                edited(39, 0),
                suffix.clone(),
                Input,
            ),
            (
                "bytes after the transaction",
                prefix.clone(),
                [suffix.as_slice(), &[0]].concat(),
                decode(),
            ),
        ];
        for (case, prefix, suffix, error) in cases {
            let refused = declared_coinbase_tx(&declaring(&prefix, &suffix), None).map_err(
                |error| match error {
                    Decode(_) => decode(),
                    error => error,
                },
            );
            assert_eq!(refused, Err(error), "{case}");
        }

        // Whether a scriptSig length of u64::MAX decodes at all depends on the rust-bitcoin
        // version, so it is refused as one or the other.
        assert!(matches!(
            declared_coinbase_tx(&declaring(&[head, &[0xff; 9]].concat(), &suffix), None),
            Err(Decode(_) | ScriptSigLen(u64::MAX))
        ));

        // A `Decode` says what did not decode: a read cut short names the end of input, in the
        // scriptSig length or past it, and bytes after the transaction give another reason.
        let reason = |prefix: &[u8], suffix: &[u8]| match declared_coinbase_tx(
            &declaring(prefix, suffix),
            None,
        ) {
            Err(Decode(reason)) => reason,
            other => panic!("{other:?}"),
        };
        let cut_short = reason(&[head, &[0xfd, 0xff]].concat(), &suffix);
        assert!(cut_short.contains("UnexpectedEof"), "{cut_short}");
        let suffix_cut_short = reason(&prefix, &suffix[..suffix.len() - 1]);
        assert!(
            suffix_cut_short.contains("UnexpectedEof"),
            "{suffix_cut_short}"
        );
        assert_ne!(
            cut_short,
            reason(&prefix, &[suffix.as_slice(), &[0]].concat())
        );
    }

    // A declaration with a malformed coinbase is answered at the engine's entry point, before
    // anything is asked of Bitcoin Core. Nothing is listening for requests here, so one that got
    // as far as asking would be answered with an internal error instead.
    #[tokio::test]
    async fn a_malformed_declared_coinbase_is_refused_before_reaching_bitcoin_core() {
        let (request_sender, _) = async_channel::unbounded();
        let engine = BitcoinCoreIPCEngine {
            request_sender,
            downstream_states: SharedMap::new(),
            latest_prev_hash: SharedLock::new(None),
            cancellation_token: CancellationToken::new(),
            jdp_thread_handle: SharedLock::new(None),
        };
        let (prefix, _) = declared_coinbase_parts();
        let head = &prefix[..SEGWIT_SCRIPT_SIG_LEN_OFFSET];
        let mut two_inputs = prefix.clone();
        two_inputs[6] = 2;
        let mut script_sig_len_below_carried = prefix.clone();
        script_sig_len_below_carried[SEGWIT_SCRIPT_SIG_LEN_OFFSET] = 3;

        for (prefix, error_code) in [
            (
                head[..SEGWIT_SCRIPT_SIG_LEN_OFFSET - 1].to_vec(),
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX,
            ),
            (
                head.to_vec(),
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX,
            ),
            (
                [head, &[0xfd, 0xff, 0xff]].concat(),
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX,
            ),
            (
                script_sig_len_below_carried,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX,
            ),
            (
                two_inputs,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX_INPUT,
            ),
        ] {
            let mut declare_mining_job = accepted_job(1).job.declare_mining_job;
            declare_mining_job.mining_job_token = 10u64.to_le_bytes().to_vec().try_into().unwrap();
            declare_mining_job.coinbase_tx_prefix = prefix.try_into().unwrap();

            let result = engine
                .handle_declare_mining_job(7, declare_mining_job, None, &pool_payout_script())
                .await;

            assert!(matches!(result, DeclareMiningJobResult::Error(code) if code == error_code));
        }
        assert!(engine.downstream_states.is_empty());
    }

    // A declaration nobody answers stops waiting when the engine is shut down. The request stays
    // queued here, as it does when the thread that answers them has just stopped.
    #[tokio::test]
    async fn a_declaration_left_unanswered_ends_with_the_engine() {
        let (request_sender, _request_receiver) = async_channel::unbounded();
        let engine = BitcoinCoreIPCEngine {
            request_sender,
            downstream_states: SharedMap::new(),
            latest_prev_hash: SharedLock::new(None),
            cancellation_token: CancellationToken::new(),
            jdp_thread_handle: SharedLock::new(None),
        };
        let mut declare_mining_job = accepted_job(1).job.declare_mining_job;
        declare_mining_job.mining_job_token = 10u64.to_le_bytes().to_vec().try_into().unwrap();

        let pool_payout_script = pool_payout_script();
        let declaration =
            engine.handle_declare_mining_job(7, declare_mining_job, None, &pool_payout_script);
        tokio::pin!(declaration);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut declaration)
                .await
                .is_err(),
            "the declaration was answered without anyone answering the request"
        );
        engine.shutdown();

        let result = tokio::time::timeout(Duration::from_secs(5), declaration)
            .await
            .expect("the declaration went on waiting after the engine shut down");
        assert!(matches!(
            result,
            DeclareMiningJobResult::Error(code)
                if code == ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR
        ));
    }

    // A declaration reaches Bitcoin Core only if its coinbase allocates sats, and only to the pool
    // payout script, wherever among the outputs that is.
    #[tokio::test]
    async fn a_declared_coinbase_is_accepted_only_if_it_pays_the_pool_alone() {
        let (request_sender, request_receiver) = async_channel::unbounded();
        let engine = BitcoinCoreIPCEngine {
            request_sender,
            downstream_states: SharedMap::new(),
            latest_prev_hash: SharedLock::new(None),
            cancellation_token: CancellationToken::new(),
            jdp_thread_handle: SharedLock::new(None),
        };
        // `accepted_job(1)`'s declaration with the outputs of its coinbase replaced.
        let declaring_outputs = |outputs: Vec<TxOut>| {
            let mut declared = accepted_job(1).job.declare_mining_job;
            declared.mining_job_token = 10u64.to_le_bytes().to_vec().try_into().unwrap();
            let mut coinbase = declared_coinbase_tx(&declared, None).unwrap();
            coinbase.output = outputs;
            let bytes = bitcoin::consensus::serialize(&coinbase);
            let suffix = &bytes[declared.coinbase_tx_prefix.as_ref().len() + EXTRANONCE_LEN..];
            declared.coinbase_tx_suffix = suffix.to_vec().try_into().unwrap();
            declared
        };
        let paying = |script_pubkey: ScriptBuf, sats: u64| TxOut {
            value: Amount::from_sat(sats),
            script_pubkey,
        };
        let another_script = ScriptBuf::from_bytes(vec![0x6a, 0x01, 2]);

        // This Bitcoin Core drops what it is sent, so a declaration that reaches it is answered
        // with an internal error.
        tokio::spawn(async move { while request_receiver.recv().await.is_ok() {} });
        let error_code_for = async |outputs: Vec<TxOut>| {
            let declared = declaring_outputs(outputs);
            match engine
                .handle_declare_mining_job(7, declared, None, &pool_payout_script())
                .await
            {
                DeclareMiningJobResult::Error(error_code) => error_code,
                _ => panic!("no Bitcoin Core to accept or ask for transactions"),
            }
        };

        for outputs in [
            vec![paying(pool_payout_script(), 0)],
            vec![paying(another_script.clone(), 1)],
            vec![
                paying(pool_payout_script(), 1),
                paying(another_script.clone(), 1),
            ],
            // Values a sum of them would overflow on.
            vec![
                paying(pool_payout_script(), 1),
                paying(another_script.clone(), 1 << 63),
                paying(another_script.clone(), 1 << 63),
            ],
        ] {
            assert_eq!(
                error_code_for(outputs).await,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX
            );
        }

        // The pool payout is not the first output, and comes twice.
        let reordered = vec![
            paying(another_script, 0),
            paying(pool_payout_script(), 1),
            paying(pool_payout_script(), 1),
        ];
        assert_eq!(
            error_code_for(reordered).await,
            ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR
        );
    }

    /// The `SetCustomMiningJob` that spends `job` as it was declared, on a channel whose full
    /// extranonce is [`EXTRANONCE_LEN`] long.
    fn custom_job_of(job: &DeclaredCustomJob) -> SetCustomMiningJobOwned {
        let coinbase = declared_coinbase_tx(&job.declare_mining_job, None).unwrap();
        let script_sig = coinbase.input[0].script_sig.as_bytes();
        let merkle_path: Vec<_> = job
            .merkle_path
            .iter()
            .map(|node| node.to_byte_array().into())
            .collect();
        SetCustomMiningJobOwned {
            channel_id: 1,
            request_id: 1,
            token: Vec::new().try_into().unwrap(),
            version: BLOCK_VERSION,
            prev_hash: job.get_prev_hash().to_byte_array().into(),
            ntime_start: 0,
            nbits: NBITS,
            coinbase_tx_version: coinbase.version.0 as u32,
            coinbase_prefix: script_sig[..script_sig.len() - EXTRANONCE_LEN]
                .to_vec()
                .try_into()
                .unwrap(),
            coinbase_tx_input_n_sequence: coinbase.input[0].sequence.0,
            coinbase_tx_outputs: bitcoin::consensus::serialize(&coinbase.output)
                .try_into()
                .unwrap(),
            coinbase_tx_locktime: coinbase.lock_time.to_consensus_u32(),
            merkle_path: merkle_path.try_into().unwrap(),
        }
    }

    // A custom job that matches its declaration is accepted only with an `ntime_start` the block
    // may carry: not below the lowest time Bitcoin Core told for the declared job, which
    // v30.x and v31.x do not, and no more than two hours ahead of the clock.
    #[tokio::test]
    async fn a_custom_job_is_accepted_only_with_a_time_its_block_may_carry() {
        const MIN_NTIME: u32 = 1_000;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;

        for (min_ntime, ntime_start, accepted) in [
            (Some(MIN_NTIME), MIN_NTIME, true),
            (Some(MIN_NTIME), MIN_NTIME - 1, false),
            (Some(MIN_NTIME), now, true),
            (Some(MIN_NTIME), now + 3 * 60 * 60, false),
            (None, 0, true),
            (None, now + 3 * 60 * 60, false),
        ] {
            let (request_sender, _request_receiver) = async_channel::unbounded();
            let engine = BitcoinCoreIPCEngine {
                request_sender,
                downstream_states: SharedMap::new(),
                latest_prev_hash: SharedLock::new(None),
                cancellation_token: CancellationToken::new(),
                jdp_thread_handle: SharedLock::new(None),
            };
            let mut job = accepted_job(1).job;
            job.min_ntime = min_ntime;
            let mut custom_job = custom_job_of(&job);
            custom_job.ntime_start = ntime_start;
            engine.downstream_states.with_mut_or_default(7, |state| {
                state.insert_declared_custom_job(1, 10, job);
            });

            let result = engine
                .handle_set_custom_mining_job(7, custom_job, 10, EXTRANONCE_LEN)
                .await;

            match result {
                SetCustomMiningJobResult::Success => {
                    assert!(accepted, "{min_ntime:?} {ntime_start}")
                }
                SetCustomMiningJobResult::Error(code) => {
                    assert!(!accepted, "{min_ntime:?} {ntime_start}: {code}");
                    assert_eq!(code, ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_NTIME_START);
                }
            }
        }
    }

    // A declared coinbase whose extranonce takes over the last bytes of the block height push
    // passes validation while those bytes are zero. A custom job spending it is refused: its
    // prefix does not begin with a whole push.
    #[tokio::test]
    async fn a_custom_job_is_refused_when_the_extranonce_reaches_into_the_height_push() {
        let (request_sender, _request_receiver) = async_channel::unbounded();
        let engine = BitcoinCoreIPCEngine {
            request_sender,
            downstream_states: SharedMap::new(),
            latest_prev_hash: SharedLock::new(None),
            cancellation_token: CancellationToken::new(),
            jdp_thread_handle: SharedLock::new(None),
        };
        // The declared prefix stops two bytes short of the end of the height push, both zero.
        let mut job = accepted_job(1).job;
        let prefix = job.declare_mining_job.coinbase_tx_prefix.as_ref().to_vec();
        assert_eq!(prefix[prefix.len() - 4..], [0x03, 1, 0, 0]);
        job.declare_mining_job.coinbase_tx_prefix =
            prefix[..prefix.len() - 2].to_vec().try_into().unwrap();
        let mut custom_job = custom_job_of(&accepted_job(1).job);
        custom_job.coinbase_prefix = vec![0x03, 1].try_into().unwrap();
        engine.downstream_states.with_mut_or_default(7, |state| {
            state.insert_declared_custom_job(1, 10, job);
        });

        let result = engine
            .handle_set_custom_mining_job(7, custom_job, 10, EXTRANONCE_LEN + 2)
            .await;

        assert!(matches!(
            result,
            SetCustomMiningJobResult::Error(
                ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_PREFIX
            )
        ));
    }

    // A channel puts `coinbase_prefix` and then its full extranonce in the scriptSig. A custom
    // job is accepted only when that is the declared scriptSig whatever the extranonce, which
    // takes the whole declared prefix and an extranonce of the declared size. A prefix the
    // declared scriptSig merely begins with is refused.
    #[tokio::test]
    async fn a_custom_job_is_accepted_only_with_the_declared_script_sig() {
        let (request_sender, _request_receiver) = async_channel::unbounded();
        let engine = BitcoinCoreIPCEngine {
            request_sender,
            downstream_states: SharedMap::new(),
            latest_prev_hash: SharedLock::new(None),
            cancellation_token: CancellationToken::new(),
            jdp_thread_handle: SharedLock::new(None),
        };
        let job = accepted_job(1).job;
        let declared = custom_job_of(&job);
        let prefix = declared.coinbase_prefix.as_bytes().to_vec();
        // The declared coinbase is validated with a zeroed extranonce, so the declared scriptSig
        // begins with this prefix too.
        let prefix_into_the_extranonce = [prefix.as_slice(), &[0]].concat();

        let mut prefix_with_another_byte = prefix.clone();
        *prefix_with_another_byte.last_mut().unwrap() ^= 1;

        let cases = [
            ("as declared", prefix.clone(), EXTRANONCE_LEN, true),
            ("no prefix", vec![], EXTRANONCE_LEN, false),
            (
                "prefix short of the declared one",
                prefix[..prefix.len() - 1].to_vec(),
                EXTRANONCE_LEN,
                false,
            ),
            (
                "prefix short of the declared one, extranonce making up for it",
                prefix[..prefix.len() - 1].to_vec(),
                EXTRANONCE_LEN + 1,
                false,
            ),
            (
                "prefix of the declared size, last byte differing",
                prefix_with_another_byte,
                EXTRANONCE_LEN,
                false,
            ),
            (
                "prefix reaching into the declared extranonce",
                prefix_into_the_extranonce.clone(),
                EXTRANONCE_LEN - 1,
                false,
            ),
            (
                "prefix reaching into the declared extranonce, channel extranonce as declared",
                prefix_into_the_extranonce,
                EXTRANONCE_LEN,
                false,
            ),
            (
                "extranonce shorter than declared",
                prefix.clone(),
                EXTRANONCE_LEN - 1,
                false,
            ),
            (
                "extranonce longer than declared",
                prefix.clone(),
                EXTRANONCE_LEN + 1,
                false,
            ),
        ];
        for (case, coinbase_prefix, full_extranonce_size, accepted) in cases {
            engine.downstream_states.with_mut_or_default(7, |state| {
                state.insert_declared_custom_job(1, 10, job.clone());
            });
            let mut custom_job = declared.clone();
            custom_job.coinbase_prefix = coinbase_prefix.clone().try_into().unwrap();

            let result = engine
                .handle_set_custom_mining_job(7, custom_job, 10, full_extranonce_size)
                .await;

            match result {
                SetCustomMiningJobResult::Success => assert!(accepted, "{case}"),
                SetCustomMiningJobResult::Error(code) => {
                    assert!(!accepted, "{case}");
                    assert_eq!(
                        code, ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_COINBASE_PREFIX,
                        "{case}"
                    );
                }
            }
            if accepted {
                // What the channel mines on is what a `PushSolution` is rebuilt from.
                let extranonce = [7; EXTRANONCE_LEN];
                let solved =
                    declared_coinbase_tx(&job.declare_mining_job, Some(&extranonce)).unwrap();
                assert_eq!(
                    solved.input[0].script_sig.as_bytes(),
                    [coinbase_prefix.as_slice(), &extranonce].concat()
                );
            }
        }
    }
}
