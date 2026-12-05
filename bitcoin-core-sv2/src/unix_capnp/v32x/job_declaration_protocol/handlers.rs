//! Handlers for Bitcoin Core v32.x Sv2 Job Declaration Protocol via capnp over UNIX socket.

use crate::{
    runtime_api::job_declaration_protocol::io::{JdResponse, ValidationContext},
    unix_capnp::v32x::job_declaration_protocol::{
        BitcoinCoreSv2JDP, error::BitcoinCoreSv2JDPError,
    },
};
use bitcoin_capnp_types_v32::capnp;
use std::collections::{HashMap, HashSet};
use stratum_core::{
    bitcoin::{
        Block, Transaction, TxMerkleNode, Weight, Wtxid,
        block::{Header, Version},
        consensus::{deserialize, serialize},
        hashes::Hash,
    },
    job_declaration_sv2::{
        ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
        ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX_INPUT,
        ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB, ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP,
    },
};
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

/// Consensus block weight limit, in weight units.
///
/// A declared job that weighs more than this can never be mined, so it is rejected before the
/// block is even assembled.
const MAX_BLOCK_WEIGHT: u64 = Weight::MAX_BLOCK.to_wu();

/// The most transactions a declared job can list.
///
/// Derived from the smallest transaction that can appear in a block, so it sits well above any
/// list a real template produces and only ever catches lists that could not fit in a block.
const MAX_DECLARED_TXS: usize = (MAX_BLOCK_WEIGHT / Weight::MIN_TRANSACTION.to_wu()) as usize;

/// How many declared transactions one `getTransactionsByWitnessID` request asks for.
///
/// Bitcoin Core looks up and serializes everything one request names, with no cap of its own, so
/// the weight budget a declaration is resolved under is applied between requests: a declaration
/// costs at most a block plus one chunk over IPC, however long its list. A smaller chunk tightens
/// that bound and adds round trips to every honest declaration; at this size a full block takes
/// about thirty requests and the overshoot stays within a few dozen megabytes of standard
/// transactions.
const TRANSACTION_LOOKUP_CHUNK: usize = 128;

/// Why the transactions a job declared could not be resolved.
enum ResolveError {
    /// Declared wtxids that resolved to nothing, in declaration order.
    Missing(Vec<Wtxid>),
    /// The transactions resolved so far already outweigh the caller's budget.
    TooHeavy,
    /// Bitcoin Core could not be asked.
    Lookup(BitcoinCoreSv2JDPError),
}

impl BitcoinCoreSv2JDP {
    /// Validates a declared mining job by checking transaction availability and block structure.
    ///
    /// Rejects a coinbase that does not carry exactly one input, rejects a declared wtxid list
    /// that repeats an entry or is longer than a block can hold, stages the client-supplied
    /// transactions locally after checking that every one of them is an ordinary transaction the
    /// job declared and supplied only once, resolves the declared transactions from Bitcoin Core's
    /// mempool and that staging area within a block's weight budget, assembles a test block, sets
    /// IPC thread context, and uses Bitcoin Core's `checkBlock` to validate the block
    /// structure. Nothing a declaration brings outlives it, so a rejected declaration leaves no
    /// state behind. If the chain tip moved while `checkBlock` was in flight, the declaration
    /// is answered with `stale-chain-tip` instead: it was only validated against a tip that no
    /// longer exists. A rejection is classified from the reason Core gives, with no further
    /// IPC: `stale-chain-tip` when Core reports that the tip moved or that the coinbase height
    /// is obsolete, `invalid-job` otherwise. Returns success with current template parameters
    /// or an error if validation fails.
    pub(crate) async fn handle_declare_mining_job(
        &self,
        version: Version,
        coinbase_tx: Transaction,
        wtxid_list: Vec<Wtxid>,
        missing_txs: Vec<Transaction>,
        response_tx: oneshot::Sender<JdResponse>,
    ) {
        info!(
            "Validating DeclareMiningJob - version: {:?}, coinbase inputs: {}, outputs: {}, locktime: {}",
            version,
            coinbase_tx.input.len(),
            coinbase_tx.output.len(),
            coinbase_tx.lock_time.to_consensus_u32()
        );
        debug!(
            "Declared coinbase scriptSig: {:?}",
            coinbase_tx.input.first().map(|input| &input.script_sig)
        );

        // A copy, so the borrow is dropped before the lookup below awaits.
        let next_block_header = self
            .next_block_header
            .borrow()
            .expect("next block header must be set");
        let initial_validation_context = ValidationContext {
            prev_hash: next_block_header.prev_blockhash,
            nbits: next_block_header.bits,
        };
        let ntime = next_block_header.time;
        let min_ntime = *self.next_block_min_time.borrow();

        // A coinbase must carry exactly one input. Reject anything else before assembling the
        // block: a zero-input coinbase re-serializes into bytes Bitcoin Core's deserializer reads
        // as a SegWit marker ("Superfluous witness record"), so `checkBlock` would throw instead
        // of answering.
        if coinbase_tx.input.len() != 1 {
            warn!(
                "Rejecting DeclareMiningJob: declared coinbase has {} inputs, expected exactly 1",
                coinbase_tx.input.len()
            );
            // deliberately ignore potential errors
            // we don't care if the receiver dropped the channel
            let _ = response_tx.send(JdResponse::Error {
                error_code: ERROR_CODE_DECLARE_MINING_JOB_INVALID_COINBASE_TX_INPUT,
                validation_context: initial_validation_context,
            });
            return;
        }

        // Client-supplied transactions are scoped to this declaration: a transaction it never
        // declared, or one supplied more than once, is a protocol violation rather than something
        // to silently drop. The declared list itself is checked first, before anything is looked
        // up: it must not repeat a wtxid and must be short enough to fit in a block.
        let Some(staged_txs) = stage_missing_txs(&wtxid_list, missing_txs) else {
            // deliberately ignore potential errors
            // we don't care if the receiver dropped the channel
            let _ = response_tx.send(JdResponse::Error {
                error_code: ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
                validation_context: initial_validation_context,
            });
            return;
        };

        // A declaration heavier than a block can never be mined, so assembly stops as soon as
        // what it has gathered outweighs one. Bitcoin Core weighs the block itself, header and
        // transaction count included, so its own number is slightly larger than this budget: the
        // difference only makes this the more permissive of the two.
        let weight_budget = MAX_BLOCK_WEIGHT.saturating_sub(coinbase_tx.weight().to_wu());

        let mut txdata = match self
            .resolve_txdata(&wtxid_list, &staged_txs, weight_budget)
            .await
        {
            Ok(txdata) => txdata,
            Err(ResolveError::Missing(missing_wtxids)) => {
                // deliberately ignore potential errors
                // we don't care if the receiver dropped the channel
                let _ = response_tx.send(JdResponse::MissingTransactions {
                    missing_wtxids,
                    validation_context: initial_validation_context,
                });
                return;
            }
            Err(ResolveError::TooHeavy) => {
                warn!(
                    weight_budget,
                    "Rejecting DeclareMiningJob: declared job weighs more than a block can hold"
                );
                // deliberately ignore potential errors
                // we don't care if the receiver dropped the channel
                let _ = response_tx.send(JdResponse::Error {
                    error_code: ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
                    validation_context: initial_validation_context,
                });
                return;
            }
            Err(ResolveError::Lookup(e)) => {
                error!("Failed to look up declared transactions: {e:?}");
                // send error response to the client
                // deliberately ignore potential send errors
                let _ = response_tx.send(JdResponse::Error {
                    error_code: ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
                    validation_context: initial_validation_context,
                });
                // The lookup names what a client declared, so an exception Bitcoin Core throws
                // while serving it, which arrives as `Failed`, only fails this declaration. An
                // error raised locally while building the request or reading the answer is the
                // same variant, so a `Failed` one is scoped the same way. Any other kind says
                // the request could not be served at all, and an answer that does not hold the
                // transactions asked for says the same of the node.
                let core_threw = matches!(
                    &e,
                    BitcoinCoreSv2JDPError::CapnpError(e) if e.kind == capnp::ErrorKind::Failed
                );
                if core_threw {
                    warn!(
                        "Treating the transaction lookup failure as a Bitcoin Core exception; not terminating the IPC connection"
                    );
                } else {
                    warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                    self.cancellation_token.cancel();
                }
                return;
            }
        };

        info!(
            "Using prevhash: {:?}, nbits: {:?}, ntime: {} from the current template",
            initial_validation_context.prev_hash, initial_validation_context.nbits, ntime,
        );

        // `Err` carries the reason Bitcoin Core gave for rejecting the block.
        let check_block_outcome: Result<(), String> = {
            let mut all_transactions = Vec::with_capacity(1 + txdata.len());
            all_transactions.push(coinbase_tx.clone());
            all_transactions.extend(std::mem::take(&mut txdata));

            let num_transactions = all_transactions.len();

            // Use the template ntime as the block timestamp
            // This ensures we meet Bitcoin Core's timestamp validation rules
            let block_time = ntime;

            let header = Header {
                version,
                prev_blockhash: initial_validation_context.prev_hash,
                merkle_root: TxMerkleNode::all_zeros(), // doesn't matter
                time: block_time,
                bits: initial_validation_context.nbits,
                nonce: 0, // doesn't matter
            };

            let block = Block {
                header,
                txdata: all_transactions,
            };

            let block_bytes: Vec<u8> = serialize(&block);
            // The transactions go back to answer `JdResponse::Success` with, minus the coinbase.
            txdata = block.txdata;
            txdata.remove(0);

            debug!(
                "Assembled block for checkBlock: {} bytes, {} transactions",
                block_bytes.len(),
                num_transactions
            );

            let mut check_block_request = self.mining_ipc_client.check_block_request();

            match check_block_request.get().get_context() {
                Ok(mut context) => context.set_thread(self.thread_ipc_client.clone()),
                Err(e) => {
                    error!("Failed to set check block request thread context: {e}");
                    // send error response to the client
                    // deliberately ignore potential send errors
                    let _ = response_tx.send(JdResponse::Error {
                        error_code: ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
                        validation_context: initial_validation_context,
                    });
                    warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                    self.cancellation_token.cancel();
                    return;
                }
            }

            check_block_request.get().set_block(&block_bytes);

            let mut options = match check_block_request.get().get_options() {
                Ok(options) => options,
                Err(e) => {
                    error!("Failed to get check block options: {e}");
                    // send error response to the client
                    // deliberately ignore potential send errors
                    let _ = response_tx.send(JdResponse::Error {
                        error_code: ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
                        validation_context: initial_validation_context,
                    });
                    warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                    self.cancellation_token.cancel();
                    return;
                }
            };
            options.set_check_merkle_root(false);
            options.set_check_pow(false);

            let check_block_response = match check_block_request.send().promise.await {
                Ok(response) => response,
                Err(e) => {
                    error!("Failed to send check block request: {e}");
                    // send error response to the client
                    // deliberately ignore potential send errors
                    let _ = response_tx.send(JdResponse::Error {
                        error_code: ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
                        validation_context: initial_validation_context,
                    });
                    // The block is built from what a client declared, so an exception Bitcoin
                    // Core throws while checking it, which arrives as `Failed`, only fails this
                    // declaration. Any other kind says the request could not be served at all.
                    if e.kind == capnp::ErrorKind::Failed {
                        warn!(
                            "Treating the checkBlock failure as a Bitcoin Core exception; not terminating the IPC connection"
                        );
                    } else {
                        warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                        self.cancellation_token.cancel();
                    }
                    return;
                }
            };
            let check_block_result = match check_block_response.get() {
                Ok(result) => result,
                Err(e) => {
                    error!("Failed to get check block result: {e}");
                    // send error response to the client
                    // deliberately ignore potential send errors
                    let _ = response_tx.send(JdResponse::Error {
                        error_code: ERROR_CODE_DECLARE_MINING_JOB_INTERNAL_ERROR,
                        validation_context: initial_validation_context,
                    });
                    warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                    self.cancellation_token.cancel();
                    return;
                }
            };

            let result = check_block_result.get_result();

            debug!("checkBlock returned: {}", result);
            if result {
                Ok(())
            } else {
                let reason = check_block_result
                    .get_reason()
                    .ok()
                    .and_then(|reason| reason.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                error!(
                    reason = %reason,
                    debug = ?check_block_result.get_debug(),
                    "Bitcoin Core rejected the block via checkBlock"
                );
                debug!(
                    "Block details - version: {:?}, prev_blockhash: {:?}, bits: {:?}, num_txs: {}",
                    version,
                    initial_validation_context.prev_hash,
                    initial_validation_context.nbits,
                    num_transactions
                );
                debug!(
                    "Coinbase tx inputs: {}, outputs: {}",
                    coinbase_tx.input.len(),
                    coinbase_tx.output.len()
                );
                debug!(
                    "Block header time: {}, merkle_root: {:?}",
                    header.time, header.merkle_root
                );
                Err(reason)
            }
        };

        let latest_validation_context = {
            let next_block_header = self
                .next_block_header
                .borrow()
                .expect("next block header must be set");
            ValidationContext {
                prev_hash: next_block_header.prev_blockhash,
                nbits: next_block_header.bits,
            }
        };

        let response = match check_block_outcome {
            Ok(()) => {
                if latest_validation_context.prev_hash == initial_validation_context.prev_hash {
                    JdResponse::Success {
                        prev_hash: initial_validation_context.prev_hash,
                        nbits: initial_validation_context.nbits,
                        min_ntime,
                        txdata,
                    }
                } else {
                    // The chain tip moved while checkBlock was in flight, so the block was
                    // validated against a tip that no longer exists and the pool would reject its
                    // prev_hash. Answer stale-chain-tip; the client re-declares against the new
                    // tip.
                    debug!(
                        initial_prev_hash = ?initial_validation_context.prev_hash,
                        latest_prev_hash = ?latest_validation_context.prev_hash,
                        "Chain tip moved during checkBlock; answering stale-chain-tip instead of Success"
                    );
                    JdResponse::Error {
                        error_code: ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP,
                        validation_context: latest_validation_context,
                    }
                }
            }
            Err(reason) => {
                // Core's TestBlockValidity compares the block's prev_hash against the chain tip
                // before it looks at anything else and answers inconclusive-not-best-prevblk when
                // they differ, which is what a declaration validated while the tip moved looks
                // like. A coinbase built for another height fails one of two later checks,
                // depending on which side of the tip that height lies. Templates give the
                // coinbase a locktime of height minus one and a sequence that enforces it, and
                // Core checks finality before it checks the coinbase height, so a coinbase from
                // ahead of the tip is a non-final transaction: bad-txns-nonfinal. One from behind
                // the tip is final and fails the height check instead: bad-cb-height. All three
                // are stale-chain-tip; every other reason is the declaration's own fault. The
                // strings are the same across the 30.x through 32.x lines this crate supports.
                //
                // bad-txns-nonfinal is not specific to the coinbase: Core checks finality for
                // every transaction in the block. A mempool holds no non-final transaction, and a
                // reorg that lowers the tip can make a once-final one non-final, where
                // stale-chain-tip is the right answer regardless. Only a client that supplies one
                // against an unchanged tip is answered more leniently than its declaration
                // deserves, and that client is already ignoring mempool policy.
                let error_code = match reason.as_str() {
                    "inconclusive-not-best-prevblk" | "bad-txns-nonfinal" | "bad-cb-height" => {
                        ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP
                    }
                    _ => ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
                };
                debug!(
                    reason = %reason,
                    error_code,
                    initial_prev_hash = ?initial_validation_context.prev_hash,
                    latest_prev_hash = ?latest_validation_context.prev_hash,
                    "Classified the checkBlock rejection"
                );
                JdResponse::Error {
                    error_code,
                    validation_context: latest_validation_context,
                }
            }
        };

        // deliberately ignore potential send errors
        // we don't care if the receiver dropped the channel
        let _ = response_tx.send(response);
    }

    /// Resolves the transactions a job declared, in declaration order: from Bitcoin Core's
    /// mempool, which answers for every declared transaction that reached it, and otherwise from
    /// `staged`, the ones the client supplied for this declaration.
    ///
    /// Bitcoin Core is asked [`TRANSACTION_LOOKUP_CHUNK`] wtxids at a time, and resolution stops
    /// as soon as what it has resolved weighs more than `weight_budget`, which is what keeps a
    /// declaration from pulling an unbounded slice of the mempool over IPC: the caller only ever
    /// pays for a budget's worth of transactions, plus one chunk, before it can reject the
    /// declaration.
    ///
    /// Returns [`ResolveError::Missing`] with every wtxid that resolved to nothing, preserving
    /// `wtxids` order.
    async fn resolve_txdata(
        &self,
        wtxids: &[Wtxid],
        staged: &HashMap<Wtxid, Transaction>,
        weight_budget: u64,
    ) -> Result<Vec<Transaction>, ResolveError> {
        let mut txdata: Vec<Transaction> = Vec::with_capacity(wtxids.len());
        let mut missing: Vec<Wtxid> = Vec::new();
        let mut gathered_weight = 0u64;

        for declared_chunk in wtxids.chunks(TRANSACTION_LOOKUP_CHUNK) {
            let core_txs = match self.get_transactions_by_witness_id(declared_chunk).await {
                Ok(core_txs) => core_txs,
                Err(e) => return Err(ResolveError::Lookup(e)),
            };

            for (declared_wtxid, core_tx) in declared_chunk.iter().zip(core_txs) {
                let Some(tx) = core_tx.or_else(|| staged.get(declared_wtxid).cloned()) else {
                    missing.push(*declared_wtxid);
                    continue;
                };

                gathered_weight += tx.weight().to_wu();
                if gathered_weight > weight_budget {
                    return Err(ResolveError::TooHeavy);
                }

                txdata.push(tx);
            }
        }

        if missing.is_empty() {
            Ok(txdata)
        } else {
            Err(ResolveError::Missing(missing))
        }
    }

    /// Asks Bitcoin Core for the transactions `wtxids` names, answered in the order asked.
    ///
    /// `None` is an element Bitcoin Core answered empty: it does not hold that transaction, so the
    /// client has to supply it. Bitcoin Core answers from its own mempool, so nothing on this side
    /// keeps a copy of what it holds.
    async fn get_transactions_by_witness_id(
        &self,
        wtxids: &[Wtxid],
    ) -> Result<Vec<Option<Transaction>>, BitcoinCoreSv2JDPError> {
        debug!(
            requested_txs = wtxids.len(),
            "Looking up declared transactions via getTransactionsByWitnessID"
        );

        let mut request = self
            .mining_ipc_client
            .get_transactions_by_witness_i_d_request();
        request
            .get()
            .get_context()?
            .set_thread(self.thread_ipc_client.clone());
        {
            let mut requested_wtxids = request.get().init_wtxids(wtxids.len() as u32);
            for (position, wtxid) in wtxids.iter().enumerate() {
                requested_wtxids.set(position as u32, &wtxid.to_byte_array());
            }
        }

        let response = request.send().promise.await?;
        let serialized_txs = response.get()?.get_result()?;

        // The answer is positional, so one of a different length cannot be matched back to the
        // request at all.
        if serialized_txs.len() as usize != wtxids.len() {
            return Err(BitcoinCoreSv2JDPError::UnexpectedTransactionLookupLength {
                requested: wtxids.len(),
                answered: serialized_txs.len() as usize,
            });
        }

        let mut txs = Vec::with_capacity(wtxids.len());
        for position in 0..serialized_txs.len() {
            let serialized_tx = serialized_txs.get(position)?;
            if serialized_tx.is_empty() {
                txs.push(None);
                continue;
            }
            txs.push(Some(deserialize(serialized_tx).map_err(
                BitcoinCoreSv2JDPError::FailedToDeserializeTransaction,
            )?));
        }

        Ok(txs)
    }

    /// Submits a solved block to Bitcoin Core via `submitBlock`.
    ///
    /// The request runs on a dedicated IPC execution thread. Requests sharing a thread are served
    /// one at a time, and the shared one also carries the chain-tip monitor's header refresh,
    /// which can be in flight when a solution is submitted; `waitNext` parks on a thread of its
    /// own. What a solved block does wait for is [`Self::run`], which reads it only once every
    /// request ahead of it, a declaration in `checkBlock` included, has been answered.
    pub(crate) async fn handle_push_solution(&self, block: Block) {
        let block_bytes: Vec<u8> = serialize(&block);
        debug!(
            block_bytes_len = block_bytes.len(),
            tx_count = block.txdata.len(),
            "Submitting solved block via submitBlock"
        );

        let mut submit_block_request = self.mining_ipc_client.submit_block_request();

        match submit_block_request.get().get_context() {
            Ok(mut context) => context.set_thread(self.submit_block_thread_ipc_client.clone()),
            Err(e) => {
                error!("Failed to set submitBlock request thread context: {e}");
                warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                self.cancellation_token.cancel();
                return;
            }
        }

        submit_block_request.get().set_block(&block_bytes);

        let submit_block_response = match submit_block_request.send().promise.await {
            Ok(response) => response,
            Err(e) => {
                let err: BitcoinCoreSv2JDPError = e.into();
                error!("Failed to send submitBlock request: {err:?}");
                warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                self.cancellation_token.cancel();
                return;
            }
        };

        let submit_block_result = match submit_block_response.get() {
            Ok(result) => result,
            Err(e) => {
                let err: BitcoinCoreSv2JDPError = e.into();
                error!("Failed to get submitBlock result: {err:?}");
                warn!("Terminating Sv2 Bitcoin Core IPC Connection");
                self.cancellation_token.cancel();
                return;
            }
        };

        if submit_block_result.get_result() {
            info!("Bitcoin Core accepted block via submitBlock");
            return;
        }

        let reason = submit_block_result
            .get_reason()
            .ok()
            .and_then(|reason| reason.to_str().ok())
            .unwrap_or_default();
        let debug_msg = submit_block_result
            .get_debug()
            .ok()
            .and_then(|debug_msg| debug_msg.to_str().ok())
            .unwrap_or_default();

        // The client propagates the same block through its own node, so Bitcoin Core already
        // holding it is the usual outcome whenever the client got there first.
        if reason == "duplicate" {
            info!("Bitcoin Core already had the block submitted via submitBlock");
        } else {
            warn!(
                reason = %reason,
                debug = %debug_msg,
                "Bitcoin Core rejected block via submitBlock"
            );
        }
    }
}

/// Checks a declared wtxid list and keys the transactions a client supplied to complete it.
///
/// The list must be short enough to fit in a block and must not name the same transaction twice,
/// which is what keeps a 32-byte identifier from expanding into repeated copies of one cached
/// transaction. Every supplied transaction must in turn be an ordinary transaction the list names,
/// one that spends at least one input and is not a coinbase, and must be supplied at most once.
/// Wtxids are recomputed here, so a transaction can only ever be staged under the identifier it
/// actually hashes to.
///
/// Returns `None` if the declaration breaks any of those rules, logging what broke and why. Both
/// checks run before the caller looks anything up, so a rejected declaration never clones a cached
/// transaction.
fn stage_missing_txs(
    wtxid_list: &[Wtxid],
    missing_txs: Vec<Transaction>,
) -> Option<HashMap<Wtxid, Transaction>> {
    if wtxid_list.len() > MAX_DECLARED_TXS {
        warn!(
            declared_txs = wtxid_list.len(),
            "Rejecting DeclareMiningJob: more transactions declared than a block can hold"
        );
        return None;
    }

    let mut declared = HashSet::with_capacity(wtxid_list.len());
    for wtxid in wtxid_list {
        if !declared.insert(wtxid) {
            warn!(%wtxid, "Rejecting DeclareMiningJob: wtxid declared more than once");
            return None;
        }
    }

    // A supplied transaction is only staged once, and only if it was declared, so the declaration
    // itself bounds how many of them there can be.
    let mut staged = HashMap::with_capacity(missing_txs.len().min(wtxid_list.len()));

    for tx in missing_txs {
        let wtxid = tx.compute_wtxid();

        // No block can contain a transaction without inputs, and one serializes with the SegWit
        // marker but no witness data, which Bitcoin Core refuses to deserialize: `checkBlock`
        // would throw on the assembled block instead of answering.
        if tx.input.is_empty() {
            warn!(%wtxid, "Rejecting DeclareMiningJob: supplied transaction has no inputs");
            return None;
        }
        if tx.is_coinbase() {
            warn!(%wtxid, "Rejecting DeclareMiningJob: supplied transaction is a coinbase");
            return None;
        }
        if !declared.contains(&wtxid) {
            warn!(%wtxid, "Rejecting DeclareMiningJob: supplied transaction was not declared");
            return None;
        }
        if staged.insert(wtxid, tx).is_some() {
            warn!(%wtxid, "Rejecting DeclareMiningJob: supplied transaction was repeated");
            return None;
        }
    }

    Some(staged)
}
