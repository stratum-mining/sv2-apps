#[cfg(feature = "monitoring")]
use std::net::IpAddr;
use std::{
    collections::{BinaryHeap, HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Instant,
};
use stratum_apps::stratum_core::{
    job_declaration_sv2::{AllocateMiningJobTokenOwned, AllocateMiningJobTokenSuccessOwned},
    mining_sv2::{
        OpenExtendedMiningChannelOwned, SetTargetOwned, SubmitSharesSuccessOwned,
        UpdateChannelOwned,
    },
    template_distribution_sv2::{
        CoinbaseOutputConstraintsOwned, RequestTransactionDataOwned,
        RequestTransactionDataSuccessOwned,
    },
};

use async_channel::{Receiver, RecvError, Sender, unbounded};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    channel_utils::ReceiverCleanup,
    coinbase_output_constraints::coinbase_output_constraints_message,
    fallback_coordinator::FallbackCoordinator,
    network_helpers::{ResponderCredentials, accept_noise_connection},
    stratum_core::{
        bitcoin::{Amount, Target, TxOut, consensus},
        channels_sv2::{
            Vardiff, VardiffState,
            client::{error::ExtendedChannelError, extended::ExtendedChannel},
            extranonce_manager::{ExtranonceAllocator, bytes_needed},
            server::{
                group::GroupChannel, jobs::factory::JobFactory, share_accounting::ShareAccounting,
                standard::StandardChannel,
            },
        },
        handlers_sv2::{
            HandleExtensionsFromServerOwnedAsync, HandleJobDeclarationMessagesFromServerOwnedAsync,
            HandleMiningMessagesFromClientOwnedAsync, HandleMiningMessagesFromServerOwnedAsync,
            HandleTemplateDistributionMessagesFromServerOwnedAsync,
        },
        job_declaration_sv2::DeclareMiningJobOwned,
        mining_sv2::SetCustomMiningJobOwned,
        parsers_sv2::{
            AnyMessageOwned, JobDeclarationOwned, MiningOwned, TemplateDistributionOwned, Tlv,
        },
        template_distribution_sv2::{NewTemplateOwned, SetNewPrevHashOwned as SetNewPrevHashTdp},
    },
    sync::{SharedLock, SharedMap},
    task_manager::TaskManager,
    upstream_channel::{MAX_TARGET_GRACE_PERIOD, UpstreamMaxTarget, upstream_channel_update},
    utils::{
        protocol_message_type::{MessageType, protocol_message_type},
        types::{
            ChannelId, DownstreamId, Hashrate, InboundFrame, OutboundFrame, RequestId,
            SHARE_ACKNOWLEDGMENT_PERIOD, SharesBatchSize, SharesPerMinute, TemplateId,
            UpstreamJobId, VardiffKey,
        },
    },
};
use tokio::{net::TcpListener, select};
use tracing::{debug, error, info, warn};

use crate::{
    channel_manager::downstream_message_handler::RouteMessageTo,
    config::JobDeclaratorClientConfig,
    downstream::Downstream,
    error::{self, Action, JDCError, JDCErrorKind, JDCResult, LoopControl},
    jd_mode::JDMode,
    utils::{
        AtomicUpstreamState, DownstreamChannelJobId, DownstreamMessage, PendingChannelRequest,
        SharesOrderedByDiff, UpstreamState,
    },
};
#[cfg(feature = "monitoring")]
use stratum_apps::monitoring::{MinerTelemetry, MinerTelemetryStatus};
pub mod downstream_message_handler;
mod extensions_message_handler;
mod jd_message_handler;
mod template_message_handler;
mod upstream_message_handler;

// ============================================================================
// JDC extranonce layout
// ============================================================================
//
// JDC multiplexes many downstream channels (standard + extended) over a
// **single** upstream extended channel whose `extranonce_size` is fixed at
// opening time — JDC cannot grow it later. Every SV2 extranonce JDC
// produces is therefore laid out as:
//
//     | upstream_prefix | local_index | downstream rollable |
//
// * `upstream_prefix`: pool-assigned (empty in solo mining).
// * `local_index`: JDC's per-channel slot; width = [`JDC_LOCAL_PREFIX_BYTES`].
// * `downstream rollable`: what an extended downstream rolls (absent for standard downstreams).
//
// The size JDC asks the pool for at open time must cover **every** future
// downstream, not just the one that triggered the open. The floor on the
// rollable region is configured by
// [`JobDeclaratorClientConfig::reserved_downstream_rollable_extranonce_size`];
// see `handle_message_from_downstream` for the exact formula.

/// Maximum number of downstream channels JDC can have, counting the closed ones whose extranonce
/// prefix the allocator still keeps reserved.
/// Determines [`JDC_LOCAL_PREFIX_BYTES`] via [`bytes_needed`].
const JDC_MAX_CHANNELS: u32 = 65_536;

/// Bytes consumed by JDC's per-channel `local_index`. Derived from
/// [`JDC_MAX_CHANNELS`] so the two stay in sync.
const JDC_LOCAL_PREFIX_BYTES: u8 = bytes_needed(JDC_MAX_CHANNELS);

/// Random bytes the allocator adds to every extranonce prefix. None: JDC computes no payout
/// from the shares it accepts from its clients. A value other than 0 also has to be
/// added to the extranonce size JDC requests from its upstream.
const JDC_RANDOM_BYTES: u8 = 0;

/// Total extranonce length used by JDC in **solo mining** mode (no upstream
/// pool).
///
/// ```text
/// | local_index (2) | downstream rollable (18) |
/// |<----- SOLO_FULL_EXTRANONCE_SIZE = 20 ---------->|
/// ```
pub const SOLO_FULL_EXTRANONCE_SIZE: u8 = 20;

// The request ID of the `OpenExtendedMiningChannel` JDC sends upstream. JDC opens one upstream
// channel, and waits for its answer in `UpstreamState::Pending`.
const UPSTREAM_CHANNEL_REQUEST_ID: u32 = 1;

// How many templates can wait for their transaction data at once. A Template Provider answers a
// request within moments, so normally one or two wait; the cap only matters against one that
// keeps sending templates without answering. Past it, the oldest request is released.
const MAX_REQUESTED_TEMPLATES: usize = 16;

// How many templates for the current chain tip can wait for a token at once. The JDS answers a
// token request within a round trip and fee-driven templates come seconds apart, so normally
// nothing waits; the cap only matters against a JDS that stops answering while templates keep
// coming. Past it, the oldest is dropped: its downstreams have already moved on to the newer ones.
const MAX_WAITING_FOR_TOKEN: usize = 4;

// How many declarations in a row the JDS can refuse with `stale-chain-tip` or `missing-txs`,
// accepting none in between, before JDC falls back. Neither refusal says anything against the JDS
// on its own: a chain tip or a mempool that moved refuses the declarations JDC has waiting on the
// JDS together. A JDS that accepts none of ten declarations in a row is one JDC gets no work
// through, whatever the reason.
const MAX_CONSECUTIVE_DECLARATION_REFUSALS: u32 = 10;

// The custom job of one template, from its declaration in full-template mode to the Pool's
// acknowledgement. Its `DeclareMiningJob` and its `SetCustomMiningJob` carry the same request ID.
#[derive(Clone, Debug)]
struct CustomJob {
    request_id: RequestId,
    template: NewTemplateOwned,
    // The outputs the job's coinbase pays.
    coinbase_outputs: Vec<TxOut>,
    stage: CustomJobStage,
}

// How far a custom job has got. Each message about a job moves it on from the stage that message
// answers, once.
#[derive(Clone, Debug)]
enum CustomJobStage {
    // A declaration built for a template no prevhash has activated yet. The prevhash that does
    // sends it.
    Undeclared {
        declaration: DeclareMiningJobOwned,
        transactions: Vec<Vec<u8>>,
    },
    // A declaration sent and not answered yet, on the chain tip `prev_hash`. Each of its
    // template's transactions is kept, at its position in the declaration, until it is
    // disclosed to the JDS.
    Declared {
        prev_hash: SetNewPrevHashTdp,
        transactions: Vec<Option<Vec<u8>>>,
    },
    // A custom job sent and not answered yet.
    Proposed {
        custom_job: SetCustomMiningJobOwned,
    },
    // A custom job acknowledged under `upstream_job_id`, the job ID its shares go upstream with.
    Acknowledged {
        upstream_job_id: UpstreamJobId,
    },
}

// The custom jobs of the templates JDC sends upstream, one per template, until the chain tip
// moves past their template.
#[derive(Debug, Default)]
struct CustomJobs(HashMap<TemplateId, CustomJob>);

// What the Pool's answer to a custom job finds among the custom jobs.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum ProposalAnswer {
    // The `Proposed` job it answers, taken out, with the custom job it was proposed as.
    Answers(CustomJob, SetCustomMiningJobOwned),
    // A `Proposed` job with its request ID, proposed on another channel than the answer names.
    OtherChannel,
    // No `Proposed` job has its request ID.
    Unknown,
}

impl ProposalAnswer {
    // The proposed job the Pool's `answer` is for, with the custom job it was proposed as. An
    // answer naming another channel than its custom job went on is one JDC can't use, and makes it
    // fall back; one for no proposed job answers nothing JDC is waiting for, and is ignored.
    #[allow(clippy::result_large_err)]
    fn into_proposed(
        self,
        answer: &str,
        request_id: RequestId,
        channel_id: u32,
    ) -> JDCResult<Option<(CustomJob, SetCustomMiningJobOwned)>, error::ChannelManager> {
        match self {
            ProposalAnswer::Answers(job, custom_job) => Ok(Some((job, custom_job))),
            ProposalAnswer::OtherChannel => {
                warn!(
                    request_id,
                    channel_id, "{answer} names another channel than its custom job went on"
                );
                Err(JDCError::fallback(ExtendedChannelError::ChannelIdMismatch))
            }
            ProposalAnswer::Unknown => {
                warn!(
                    request_id,
                    channel_id, "Ignoring {answer} for a custom job JDC is not waiting on"
                );
                Ok(None)
            }
        }
    }
}

impl CustomJobs {
    // Keeps `job` as its template's custom job. A template has one at a time: every caller has
    // checked that it has none, or puts back the job it took out.
    fn insert(&mut self, job: CustomJob) {
        let replaced = self.0.insert(job.template.template_id, job);
        debug_assert!(replaced.is_none(), "template already has a custom job");
    }

    fn contains(&self, template_id: TemplateId) -> bool {
        self.0.contains_key(&template_id)
    }

    // Declares the `Undeclared` job of the template `prev_hash` activates: the job becomes
    // `Declared` on that chain tip, and its declaration is returned to send. A template whose job
    // is past `Undeclared`, or has none, returns `None`.
    fn declare(&mut self, prev_hash: &SetNewPrevHashTdp) -> Option<DeclareMiningJobOwned> {
        let job = self.0.get_mut(&prev_hash.template_id)?;
        let CustomJobStage::Undeclared {
            declaration,
            transactions,
        } = &mut job.stage
        else {
            return None;
        };
        let declaration = declaration.clone();
        let transactions = std::mem::take(transactions);
        job.stage = CustomJobStage::Declared {
            prev_hash: prev_hash.clone(),
            transactions: transactions.into_iter().map(Some).collect(),
        };
        job.template.future_template = false;
        Some(declaration)
    }

    // Hands out the transactions at `positions` of the `Declared` job of `request_id`, in that
    // order: a declaration's transactions are disclosed only between sending it and the JDS's
    // answer, each one once, however many requests that takes. An answer has to list every
    // transaction its request names, so a request naming a position with no transaction left, or
    // naming one twice, hands out nothing.
    fn missing_transactions(
        &mut self,
        request_id: RequestId,
        positions: &[u16],
    ) -> Option<Vec<Vec<u8>>> {
        self.0.values_mut().find_map(|job| match &mut job.stage {
            CustomJobStage::Declared { transactions, .. } if job.request_id == request_id => {
                let mut named = HashSet::with_capacity(positions.len());
                let answerable = positions.iter().all(|&position| {
                    named.insert(position)
                        && matches!(transactions.get(position as usize), Some(Some(_)))
                });
                answerable.then(|| {
                    positions
                        .iter()
                        .filter_map(|&position| transactions.get_mut(position as usize)?.take())
                        .collect()
                })
            }
            _ => None,
        })
    }

    // Takes the `Declared` job of `request_id` out, for the answer to its declaration, with the
    // chain tip it was declared on.
    fn declaration_answered(
        &mut self,
        request_id: RequestId,
    ) -> Option<(CustomJob, SetNewPrevHashTdp)> {
        let (template_id, prev_hash) = self.0.values().find_map(|job| match &job.stage {
            CustomJobStage::Declared { prev_hash, .. } if job.request_id == request_id => {
                Some((job.template.template_id, prev_hash.clone()))
            }
            _ => None,
        })?;
        self.0.remove(&template_id).map(|job| (job, prev_hash))
    }

    // Takes the `Proposed` job of `request_id` out, for the Pool's answer to its custom job, if
    // that custom job went on `channel_id`. A `Proposed` job of `request_id` on another channel
    // stays.
    fn proposal_answered(&mut self, request_id: RequestId, channel_id: u32) -> ProposalAnswer {
        let proposed = self.0.values().find_map(|job| match &job.stage {
            CustomJobStage::Proposed { custom_job } if job.request_id == request_id => {
                Some((job.template.template_id, custom_job.clone()))
            }
            _ => None,
        });
        match proposed {
            None => ProposalAnswer::Unknown,
            Some((_, custom_job)) if custom_job.channel_id != channel_id => {
                ProposalAnswer::OtherChannel
            }
            Some((template_id, custom_job)) => self
                .0
                .remove(&template_id)
                .map_or(ProposalAnswer::Unknown, |job| {
                    ProposalAnswer::Answers(job, custom_job)
                }),
        }
    }

    // A new chain tip activating `template_id`. Every other template's job, whatever its stage, was
    // for the previous chain tip or for a future template this tip doesn't activate, so its shares
    // can no longer count: it is released. Returns how many were.
    fn on_chain_tip(&mut self, template_id: TemplateId) -> usize {
        let before = self.0.len();
        self.0.retain(|kept, _| *kept == template_id);
        before - self.0.len()
    }

    // The job ID shares on `template_id` go upstream with, once its custom job is acknowledged.
    fn upstream_job_id(&self, template_id: TemplateId) -> Option<UpstreamJobId> {
        match self.0.get(&template_id)?.stage {
            CustomJobStage::Acknowledged { upstream_job_id } => Some(upstream_job_id),
            _ => None,
        }
    }
}

// The mining job tokens JDC asks the JDS for, from the request to the job that spends the token.
// An answer is accepted only if it takes its request out, so the JDS can't add tokens or change
// outputs JDC never asked for. A fallback builds a channel manager with no requests, so answers
// to requests sent before it are never accepted either.
#[derive(Debug, Default)]
struct MiningJobTokens {
    // Token requests sent to the JDS and not answered yet.
    requests: HashSet<RequestId>,
    // The tokens the answers brought, oldest first, each with the outputs the JDS sent along. A
    // job takes the oldest token that came with the outputs it pays, or the oldest of all (see
    // `peek_for`), to minimize the risk of JDS-side expiration. JDC keeps no token's age (#335):
    // once the JDS changes its outputs, a token that came with the old ones is skipped while
    // matching tokens are queued, and can outlive the time the JDS keeps it valid.
    queue: VecDeque<AllocateMiningJobTokenSuccessOwned>,
}

impl MiningJobTokens {
    // Records a token request JDC sends the JDS.
    fn request(&mut self, request_id: RequestId) {
        self.requests.insert(request_id);
    }

    // Takes out the request an answer with `request_id` answers, and returns whether there was
    // one: an answer to a request JDC never sent, or a second answer to one, finds none.
    fn answered(&mut self, request_id: RequestId) -> bool {
        self.requests.remove(&request_id)
    }

    // Keeps the token `answer` brings until a job spends it.
    fn queue(&mut self, answer: AllocateMiningJobTokenSuccessOwned) {
        self.queue.push_back(answer);
    }

    // The token a job paying the serialized `outputs` spends, left in the queue until the job is
    // built: the oldest token whose answer carried `outputs`, or the oldest token if none did. A
    // JDS that ties its tokens to the outputs it sent along gets the two together whenever JDC
    // still holds such a token, and otherwise the job still goes out, so that the work it carries
    // counts with a JDS that doesn't.
    fn peek_for(&self, outputs: &[u8]) -> Option<&AllocateMiningJobTokenSuccessOwned> {
        self.queue
            .iter()
            .find(|token| token.coinbase_outputs.as_bytes() == outputs)
            .or(self.queue.front())
    }

    // Takes out the token the answer to `request_id` brought, once a job built with it is sent.
    // Each queued token came with the answer to a request of its own, so the ID names one token.
    fn spend(&mut self, request_id: RequestId) {
        self.queue.retain(|token| token.request_id != request_id);
    }
}

// Work on a template that was ready to go upstream while JDC held no token to pay for it.
#[derive(Clone, Debug)]
enum WaitingWork {
    // A full-template declaration, from the transaction data the Template Provider sent.
    Declaration {
        template: NewTemplateOwned,
        transaction_data: RequestTransactionDataSuccessOwned,
    },
    // A coinbase-only custom job.
    CustomJob {
        template: NewTemplateOwned,
    },
}

impl WaitingWork {
    fn template(&self) -> &NewTemplateOwned {
        match self {
            WaitingWork::Declaration { template, .. } | WaitingWork::CustomJob { template } => {
                template
            }
        }
    }
}

// The work waiting for a token: the current chain tip's, oldest first and up to
// `MAX_WAITING_FOR_TOKEN`, and a future template waiting for the prevhash that activates it.
// Downstreams mine every template of the current tip, and the shares they find on one are cached
// until its job goes upstream, so each of those templates waits. A future template is mined only
// once activated, so a newer one simply replaces it. A new chain tip leaves only the template it
// activates, so the state stays bounded however long tokens take to arrive.
#[derive(Debug, Default)]
struct WaitingForToken {
    current_tip: VecDeque<WaitingWork>,
    future: Option<WaitingWork>,
}

impl WaitingForToken {
    // Keeps `waiting` until a token arrives, and returns the work it pushes out: the oldest of the
    // current tip's past the cap, or the future template it replaces. `chain_tip` tells a future
    // template's declaration still waiting for its activation from one already activated, which
    // is the current tip's work. A custom job is only ever built on the chain tip it is wanted
    // for, so it is always the current tip's work.
    fn wait(
        &mut self,
        waiting: WaitingWork,
        chain_tip: Option<&SetNewPrevHashTdp>,
    ) -> Option<WaitingWork> {
        let template = waiting.template();
        let awaits_activation = matches!(waiting, WaitingWork::Declaration { .. })
            && template.future_template
            && chain_tip.is_none_or(|tip| tip.template_id != template.template_id);
        if awaits_activation {
            return self.future.replace(waiting);
        }
        self.current_tip.push_back(waiting);
        if self.current_tip.len() > MAX_WAITING_FOR_TOKEN {
            self.current_tip.pop_front()
        } else {
            None
        }
    }

    // Takes the work the next token goes to: the current chain tip's newest, whose downstreams are
    // still adding shares to its bounded cache, then the older ones, then a future template's.
    fn next(&mut self) -> Option<WaitingWork> {
        self.current_tip.pop_back().or_else(|| self.future.take())
    }

    // A new chain tip activating `template_id`. Work waiting for that template becomes the new
    // tip's, and all other waiting work, built on the previous tip or for another future
    // template, can no longer be mined and is returned to be dropped.
    fn on_chain_tip(&mut self, template_id: TemplateId) -> Vec<WaitingWork> {
        let mut dropped: Vec<WaitingWork> = self.current_tip.drain(..).collect();
        match self.future.take() {
            Some(waiting) if waiting.template().template_id == template_id => {
                self.current_tip.push_back(waiting)
            }
            Some(waiting) => dropped.push(waiting),
            None => {}
        }
        dropped
    }
}

// A set of coinbase outputs JDC puts in the downstream jobs of the templates it hands out.
#[derive(Debug)]
struct OutputSet {
    // The first template handed out with these outputs, once there is one.
    first_template: Option<TemplateId>,
    outputs: Vec<TxOut>,
    // `outputs` serialized, as a token answer carries them.
    serialized: Vec<u8>,
    // Whether these are the miner's own outputs, which JDC uses until the JDS's first answer:
    // work handed out with them is solo mining, and never goes upstream.
    miners_own: bool,
}

impl OutputSet {
    fn new(outputs: Vec<TxOut>, miners_own: bool) -> Self {
        Self {
            first_template: None,
            serialized: consensus::serialize(&outputs),
            outputs,
            miners_own,
        }
    }
}

// The coinbase outputs of the templates JDC has handed out, oldest first. A template from the
// Template Provider carries none of them: JDC adds the outputs it holds when it builds the
// template's downstream jobs, which is what handing the template out means here. The template
// keeps those outputs whatever the JDS hands out later, so that the job JDC sends upstream for it
// pays what its downstream jobs pay. Template IDs strictly increase (sv2-spec 07, `NewTemplate`),
// so each set covers the templates from its first one up to the next set's, and a new chain tip
// drops the sets no template from the one it activates on can be paying.
//
// The sets also keep the room the Template Provider reserves in its templates for the outputs, so
// the two change together. The room starts sized for the miner's own outputs, as JDC asks for it at
// startup. No template pays those once the JDS answers, so the JDS's first outputs get constraints
// of their own, whatever their size. From then on it only grows: new constraints can make the
// Template Provider start over, as the in-tree one does with a new template and prevhash, which
// ends the work JDC has waiting, so JDC keeps the larger reservation rather than give room back.
#[derive(Debug)]
struct OutputSets {
    sets: VecDeque<OutputSet>,
    // The room reserved for the JDS's outputs, once JDC asked for it: `None` while the miner's own
    // outputs are the current ones.
    room: Option<CoinbaseOutputConstraintsOwned>,
}

impl OutputSets {
    // The miner's own `outputs`, paid until the JDS hands out its own.
    fn new(outputs: Vec<TxOut>) -> Self {
        Self {
            sets: VecDeque::from([OutputSet::new(outputs, true)]),
            room: None,
        }
    }

    // The outputs the next template is handed out with.
    fn current(&self) -> &OutputSet {
        self.sets.back().expect("there is always a set of outputs")
    }

    // Takes `outputs` from a JDS answer, which need `needed` in the Template Provider's templates,
    // as the ones the next template is handed out with. Returns the constraints to send the
    // Template Provider when the room it reserves doesn't fit `needed` yet: the larger of the room
    // and `needed` in each field, which the room becomes. A set no template was handed out with is
    // replaced rather than kept.
    fn update(
        &mut self,
        outputs: Vec<TxOut>,
        needed: CoinbaseOutputConstraintsOwned,
    ) -> Option<CoinbaseOutputConstraintsOwned> {
        let current = self.current();
        if current.miners_own {
            info!("Templates are handed out with the JDS's coinbase outputs from now on");
        } else if current.outputs == outputs {
            return None;
        } else {
            info!("The JDS's coinbase outputs changed");
        }
        if current.first_template.is_none() {
            self.sets.pop_back();
        }
        self.sets.push_back(OutputSet::new(outputs, false));

        let room = match self.room {
            Some(room)
                if needed.coinbase_output_max_additional_size
                    <= room.coinbase_output_max_additional_size
                    && needed.coinbase_output_max_additional_sigops
                        <= room.coinbase_output_max_additional_sigops =>
            {
                return None;
            }
            Some(room) => CoinbaseOutputConstraintsOwned {
                coinbase_output_max_additional_size: room
                    .coinbase_output_max_additional_size
                    .max(needed.coinbase_output_max_additional_size),
                coinbase_output_max_additional_sigops: room
                    .coinbase_output_max_additional_sigops
                    .max(needed.coinbase_output_max_additional_sigops),
            },
            None => needed,
        };
        self.room = Some(room);
        Some(room)
    }

    // Records that `template_id` is handed out with the current outputs.
    fn hand_out(&mut self, template_id: TemplateId) {
        let current = self
            .sets
            .back_mut()
            .expect("there is always a set of outputs");
        current.first_template.get_or_insert(template_id);
    }

    // The set `template_id` was handed out with.
    fn of(&self, template_id: TemplateId) -> &OutputSet {
        self.sets
            .iter()
            .rev()
            .find(|set| set.first_template.is_some_and(|first| first <= template_id))
            .unwrap_or_else(|| self.sets.front().expect("there is always a set of outputs"))
    }

    // A new chain tip activating `template_id`: only the set it was handed out with, and newer
    // ones, can still be paid.
    fn on_chain_tip(&mut self, template_id: TemplateId) {
        while self.sets.len() > 1
            && self.sets[1]
                .first_template
                .is_some_and(|first| first <= template_id)
        {
            self.sets.pop_front();
        }
    }
}

/// Represents all communication channels managed by the Channel Manager.
///
/// The `ChannelManagerIo` holds all the asynchronous communication primitives
/// required for message exchange between the **Channel Manager** and other subsystems.
/// It ensures decoupled, structured communication between upstreams, downstreams,
/// the Job Dispatcher Service (JDS), and the Template Provider (TP).
///
/// # Channels
/// 1. **Upstream**:
///    - `(upstream_sender, upstream_receiver)` Used to send and receive messages from the upstream
///      subsystem.
///
/// 2. **JDS**:
///    - `(jd_sender, jd_receiver)` Handles communication with JDS.
///
/// 3. **Template Provider**:
///    - `(tp_sender, tp_receiver)` Manages communication with the Template Provider.
///
/// 4. **Downstream**:
///    - `(downstream_sender, downstream_receiver)` Broadcasts messages to all downstream clients
///      and receives messages from them.
///
/// 5. **Status**:
///    - `status_sender` Allows the Channel Manager to notify the main status loop of critical state
///      changes.

#[derive(Clone)]
pub struct ChannelManagerIo {
    upstream_sender: Sender<OutboundFrame>,
    upstream_receiver: Receiver<InboundFrame>,
    jd_sender: Sender<JobDeclarationOwned>,
    jd_receiver: Receiver<JobDeclarationOwned>,
    tp_sender: Sender<TemplateDistributionOwned>,
    tp_receiver: Receiver<TemplateDistributionOwned>,
    downstream_sender: SharedMap<DownstreamId, Sender<DownstreamMessage>>,
    downstream_receiver: Receiver<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
}

impl ChannelManagerIo {
    fn close(&self, close_template_provider: bool) {
        self.upstream_sender.close();
        self.jd_sender.close();
        self.upstream_receiver.close_and_drain();
        self.jd_receiver.close_and_drain();
        if close_template_provider {
            self.tp_sender.close();
            self.tp_receiver.close_and_drain();
        }
        self.downstream_receiver.close_and_drain();
        self.downstream_sender.for_each(|_, sender| sender.close());
        self.downstream_sender.clear();
    }
}

#[cfg(feature = "monitoring")]
#[derive(Clone)]
pub(crate) struct MinerTelemetryState {
    /// Latest telemetry fetched for each matched downstream connection.
    pub(crate) telemetry: SharedMap<DownstreamId, MinerTelemetry>,
    /// Miner management IP selected for each matched downstream connection.
    pub(crate) management_ips: SharedMap<DownstreamId, IpAddr>,
    /// Latest telemetry matching status for each active downstream connection.
    pub(crate) statuses: SharedMap<DownstreamId, MinerTelemetryStatus>,
    /// LAN CIDR ranges scanned for miner management interfaces.
    pub(crate) cidrs: Vec<String>,
    /// JDC listening port used to match discovered pool entries to this instance.
    pub(crate) pool_port: u16,
}

#[cfg(feature = "monitoring")]
impl MinerTelemetryState {
    fn new(cidrs: Vec<String>, pool_port: u16) -> Self {
        Self {
            telemetry: SharedMap::new(),
            management_ips: SharedMap::new(),
            statuses: SharedMap::new(),
            cidrs,
            pool_port,
        }
    }

    fn remove_downstream(&self, downstream_id: DownstreamId) {
        self.telemetry.remove(&downstream_id);
        self.management_ips.remove(&downstream_id);
        self.statuses.remove(&downstream_id);
    }

    pub(crate) fn telemetry_for(&self, downstream_id: DownstreamId) -> Option<MinerTelemetry> {
        self.telemetry.get_cloned(&downstream_id)
    }

    pub(crate) fn management_ip_for(&self, downstream_id: DownstreamId) -> Option<IpAddr> {
        self.management_ips.get_cloned(&downstream_id)
    }

    pub(crate) fn status_for(&self, downstream_id: DownstreamId) -> Option<MinerTelemetryStatus> {
        self.statuses.get_cloned(&downstream_id)
    }
}

/// Contains all the state of mutable and immutable data required
/// by channel manager to process its task along with channels
/// to perform message traversal.
#[derive(Clone)]
pub struct ChannelManager {
    channel_manager_io: ChannelManagerIo,
    // Mapping of `downstream_id` -> `Downstream` object,
    // used by the channel manager to locate and interact with downstream clients.
    pub downstream: SharedMap<DownstreamId, Downstream>,
    // Unified extranonce prefix allocator shared by standard and extended
    // downstream channels. Rebuilt with the upstream-assigned prefix whenever
    // the upstream connection is (re)negotiated or `SetExtranoncePrefix` is
    // received. The allocated prefix is stored on the channel itself, so
    // dropping the channel marks its slot as dropped, for the allocator to release.
    pub extranonce_allocator: SharedLock<ExtranonceAllocator>,
    // Factory that generates monotonically increasing request IDs
    // for messages sent from the JDC.
    pub request_id_factory: Arc<AtomicU32>,
    // Factory that assigns a unique ID to each new downstream connection.
    pub downstream_id_factory: Arc<AtomicUsize>,
    // Factory that assigns a unique sequence number to each share
    // submitted from the JDC to the upstream.
    pub sequence_number_factory: Arc<AtomicU32>,
    // The last future template received from the template provider.
    pub last_future_template: SharedLock<Option<NewTemplateOwned>>,
    // The last new-prevhash received from the template provider.
    pub last_new_prev_hash: SharedLock<Option<SetNewPrevHashTdp>>,
    // The token requests JDC sent the JDS, and the tokens it holds.
    mining_job_tokens: SharedLock<MiningJobTokens>,
    // Templates whose transaction data has been requested from the Template Provider and not
    // received yet, oldest first. Nothing else reads a stored template, so one is kept only for
    // its request: solo and coinbase-only modes keep none. The answer to the request, a new chain
    // tip or the cap releases it.
    requested_templates: SharedLock<VecDeque<NewTemplateOwned>>,
    // Work that was ready to go upstream while JDC held no token, until a token arrives to pay
    // for it.
    waiting_for_token: SharedLock<WaitingForToken>,
    // The custom job of each template JDC sends upstream (see `CustomJob`).
    custom_jobs: SharedLock<CustomJobs>,
    // How many declarations the JDS has refused with `stale-chain-tip` or `missing-txs` since it
    // last accepted one (see `MAX_CONSECUTIVE_DECLARATION_REFUSALS`).
    declaration_refusals: Arc<AtomicU32>,
    // Maps a downstream ID + channel ID + job ID to the corresponding template ID.
    pub downstream_channel_id_and_job_id_to_template_id:
        SharedMap<DownstreamChannelJobId, TemplateId>,
    // The coinbase outputs templates are handed out with, and the room the Template Provider
    // reserves for them.
    output_sets: SharedLock<OutputSets>,
    // The active upstream extended channel (client-side instance), if any.
    pub upstream_channel: SharedLock<Option<ExtendedChannel>>,
    // Optional "pool tag" string identifying the upstream pool.
    pub pool_tag_string: SharedLock<Option<String>>,
    // Pending downstream open-channel requests buffered while JDC is
    // bringing up or re-establishing the upstream channel.
    pub pending_downstream_requests: SharedLock<VecDeque<PendingChannelRequest>>,
    // The `OpenExtendedMiningChannel` JDC last sent upstream: while the upstream state is
    // `Pending`, the open JDC waits for an answer to.
    upstream_open: SharedLock<Option<OpenExtendedMiningChannelOwned>>,
    // The `max_target` bound on the upstream channel's `SetTarget`, `None` until that channel
    // opens. Its lock also keeps the `UpdateChannel`s sent upstream in order (see
    // `send_upstream_channel_update`).
    upstream_max_target: SharedLock<Option<UpstreamMaxTarget>>,
    // Factory used to create custom mining jobs, when available.
    pub job_factory: SharedLock<Option<JobFactory>>,
    // Mapping of `(downstream_id, channel_id)` -> vardiff controller.
    // Each entry manages variable difficulty for a specific downstream channel.
    pub vardiff: SharedMap<VardiffKey, VardiffState>,
    /// Extensions that have been successfully negotiated with the upstream server.
    pub negotiated_extensions: SharedLock<Vec<u16>>,
    /// Extensions JDC agrees to use with its upstream when the upstream requires them.
    pub supported_extensions: Vec<u16>,
    /// Extensions JDC requires its upstream to support.
    pub required_extensions: Vec<u16>,
    /// Cached shares waiting for `SetCustomMiningJob.Success` before they can be
    /// validated again and propagated upstream.
    pub cached_shares: SharedMap<TemplateId, BinaryHeap<SharesOrderedByDiff>>,
    miner_tag_string: String,
    share_batch_size: SharesBatchSize,
    shares_per_minute: SharesPerMinute,
    /// Past jobs retained per channel; `None` uses the `channels_sv2` default.
    max_past_jobs: Option<usize>,
    user_identity: Arc<OnceLock<String>>,
    reserved_downstream_rollable_extranonce_size: u8,
    /// This represent the current state of Upstream channel
    /// 1. NoChannel: No active upstream connection.
    /// 2. Pending: A channel request has been sent, awaiting response.
    /// 3. Connected: An upstream channel is successfully established.
    /// 4. SoloMining: No upstream is available; the JDC operates in solo mining mode. case.
    pub upstream_state: AtomicUpstreamState,
    pub mode: JDMode,
    #[cfg(feature = "monitoring")]
    pub(crate) miner_telemetry: MinerTelemetryState,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl ChannelManager {
    fn handle_error_action(
        &self,
        context: &str,
        e: &JDCError<error::ChannelManager>,
        cancellation_token: &CancellationToken,
        fallback_token: &CancellationToken,
    ) -> LoopControl {
        if cancellation_token.is_cancelled() {
            debug!(
                error_kind = ?e.kind,
                "{context} returned an error after shutdown was requested"
            );
            return LoopControl::Continue;
        }

        if fallback_token.is_cancelled() {
            debug!(
                error_kind = ?e.kind,
                "{context} returned an error during fallback"
            );
            return LoopControl::Continue;
        }

        match e.action {
            Action::Log => {
                warn!(
                    error_kind = ?e.kind,
                    "{context} returned a log-only error"
                );
                LoopControl::Continue
            }
            Action::Fallback => {
                warn!(
                    error_kind = ?e.kind,
                    "{context} requested fallback"
                );
                fallback_token.cancel();
                LoopControl::Break
            }
            Action::Shutdown => {
                warn!(
                    error_kind = ?e.kind,
                    "{context} requested shutdown"
                );
                cancellation_token.cancel();
                LoopControl::Break
            }
            Action::Disconnect(downstream_id) => {
                warn!(
                    downstream_id,
                    error_kind = ?e.kind,
                    "{context} requested downstream disconnect"
                );
                self.remove_downstream(downstream_id);
                LoopControl::Continue
            }
        }
    }

    /// Constructor method used to instantiate the Channel Manager
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        config: JobDeclaratorClientConfig,
        upstream_sender: Sender<OutboundFrame>,
        upstream_receiver: Receiver<InboundFrame>,
        jd_sender: Sender<JobDeclarationOwned>,
        jd_receiver: Receiver<JobDeclarationOwned>,
        tp_sender: Sender<TemplateDistributionOwned>,
        tp_receiver: Receiver<TemplateDistributionOwned>,
        downstream_receiver: Receiver<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
        coinbase_outputs: Vec<TxOut>,
        supported_extensions: Vec<u16>,
        required_extensions: Vec<u16>,
        mode: JDMode,
    ) -> JDCResult<Self, error::ChannelManager> {
        // Start with a solo-mining allocator (no upstream prefix). Once the
        // upstream channel is opened in `handle_open_extended_mining_channel_success`
        // this allocator is replaced with one built from the upstream prefix.
        let extranonce_allocator = ExtranonceAllocator::new(
            Vec::new(),
            SOLO_FULL_EXTRANONCE_SIZE,
            JDC_MAX_CHANNELS,
            JDC_RANDOM_BYTES,
            stratum_apps::utils::extranonce_allocator_seed(),
        )
        .map_err(JDCError::<error::ChannelManager>::shutdown)?;

        // Record the cap actually in force. When unset it comes from the `channels_sv2`
        // default, so it appears nowhere in this application's own config and is
        // otherwise not recoverable from a running instance.
        match config.max_past_jobs() {
            Some(n) if n > 0 => info!(max_past_jobs = n, "past-jobs retention cap configured"),
            _ => info!("past-jobs retention cap: using channels_sv2 default"),
        }

        let channel_manager_io = ChannelManagerIo {
            upstream_sender,
            upstream_receiver,
            jd_sender,
            jd_receiver,
            tp_sender,
            tp_receiver,
            downstream_sender: SharedMap::new(),
            downstream_receiver,
        };

        let channel_manager = ChannelManager {
            channel_manager_io,
            downstream: SharedMap::new(),
            extranonce_allocator: SharedLock::new(extranonce_allocator),
            request_id_factory: Arc::new(AtomicU32::new(0)),
            downstream_id_factory: Arc::new(AtomicUsize::new(0)),
            sequence_number_factory: Arc::new(AtomicU32::new(1)),
            last_future_template: SharedLock::new(None),
            last_new_prev_hash: SharedLock::new(None),
            mining_job_tokens: SharedLock::new(MiningJobTokens::default()),
            requested_templates: SharedLock::new(VecDeque::new()),
            waiting_for_token: SharedLock::new(WaitingForToken::default()),
            custom_jobs: SharedLock::new(CustomJobs::default()),
            declaration_refusals: Arc::new(AtomicU32::new(0)),
            downstream_channel_id_and_job_id_to_template_id: SharedMap::new(),
            output_sets: SharedLock::new(OutputSets::new(coinbase_outputs)),
            upstream_channel: SharedLock::new(None),
            pool_tag_string: SharedLock::new(None),
            pending_downstream_requests: SharedLock::new(VecDeque::new()),
            upstream_open: SharedLock::new(None),
            upstream_max_target: SharedLock::new(None),
            job_factory: SharedLock::new(None),
            vardiff: SharedMap::new(),
            negotiated_extensions: SharedLock::new(vec![]),
            supported_extensions,
            required_extensions,
            cached_shares: SharedMap::new(),
            share_batch_size: config.share_batch_size(),
            shares_per_minute: config.shares_per_minute(),
            max_past_jobs: config.max_past_jobs(),
            miner_tag_string: config.jdc_signature().to_string(),
            user_identity: Arc::new(OnceLock::new()),
            reserved_downstream_rollable_extranonce_size: config
                .reserved_downstream_rollable_extranonce_size(),
            upstream_state: AtomicUpstreamState::new(UpstreamState::SoloMining),
            mode,
            #[cfg(feature = "monitoring")]
            miner_telemetry: MinerTelemetryState::new(
                config.miner_telemetry_cidrs().to_vec(),
                config.listening_address().port(),
            ),
        };

        Ok(channel_manager)
    }

    pub fn set_user_identity(&self, identity: String) {
        self.user_identity
            .set(identity)
            .expect("upstream identity already set");
    }

    fn user_identity(&self) -> &str {
        self.user_identity.get().expect("identity should be set")
    }

    // Sends `open`, the `OpenExtendedMiningChannel` of JDC's single upstream channel, and keeps
    // it for the answer (see `pending_upstream_open`).
    async fn open_upstream_channel(
        &self,
        open: OpenExtendedMiningChannelOwned,
    ) -> JDCResult<(), error::ChannelManager> {
        self.upstream_open
            .set(Some(open.clone()))
            .map_err(JDCError::shutdown)?;
        let message = MiningOwned::OpenExtendedMiningChannel(open);
        // The encoder serializes this frame in the writer task, which has no way to answer the
        // downstream, so a value `binary_sv2` refuses to serialize costs JDC the upstream
        // connection. Downstream opens are screened in `handle_message_from_downstream`, so a field
        // added to this open later needs the same screening there.
        let sv2_frame = OutboundFrame::from_message(AnyMessageOwned::Mining(message))
            .map_err(JDCError::shutdown)?;
        self.channel_manager_io
            .upstream_sender
            .send(sv2_frame)
            .await
            .map_err(|_| JDCError::fallback(JDCErrorKind::ChannelErrorSender))
    }

    // The open JDC sent upstream, if an answer with `request_id` is the one JDC waits for. JDC
    // opens one upstream channel and waits for its answer in `UpstreamState::Pending`, so an
    // answer for another request, or one arriving outside `Pending`, answers nothing JDC asked
    // for.
    #[allow(clippy::result_large_err)]
    fn pending_upstream_open(
        &self,
        request_id: u32,
    ) -> JDCResult<Option<OpenExtendedMiningChannelOwned>, error::ChannelManager> {
        if self.upstream_state.get() != UpstreamState::Pending {
            return Ok(None);
        }
        let open = self.upstream_open.get().map_err(JDCError::shutdown)?;
        Ok(open.filter(|open| open.request_id == request_id))
    }

    // Bootstraps a group channel with the given parameters.
    // Returns a `GroupChannel` if successful, otherwise returns `None`.
    //
    // To be called before calling Downstream::new.
    fn bootstrap_group_channel(&self, channel_id: ChannelId) -> Option<GroupChannel> {
        let full_extranonce_size = match self.upstream_channel.with(|channel| {
            channel
                .as_ref()
                .map(|channel| channel.get_full_extranonce_size())
                .unwrap_or(SOLO_FULL_EXTRANONCE_SIZE as usize)
        }) {
            Ok(size) => size,
            Err(e) => {
                error!(error = ?JDCErrorKind::from(e), "Failed to access upstream channel state");
                return None;
            }
        };
        let pool_tag_string = match self.pool_tag_string.get() {
            Ok(pool_tag_string) => pool_tag_string,
            Err(e) => {
                error!(error = ?JDCErrorKind::from(e), "Failed to access pool tag state");
                return None;
            }
        };
        let last_future_template = match self.last_future_template.get() {
            Ok(Some(template)) => template,
            Ok(None) => unreachable!("No future template found after readiness check"),
            Err(e) => {
                error!(error = ?JDCErrorKind::from(e), "Failed to access template state");
                return None;
            }
        };
        let last_new_prev_hash = match self.last_new_prev_hash.get() {
            Ok(Some(prev_hash)) => prev_hash,
            Ok(None) => unreachable!("No new prevhash found after readiness check"),
            Err(e) => {
                error!(error = ?JDCErrorKind::from(e), "Failed to access prevhash state");
                return None;
            }
        };
        let miner_tag_string = self.miner_tag_string.clone();
        let mut group_channel = match GroupChannel::new_for_job_declaration_client(
            channel_id,
            full_extranonce_size,
            // the extended channels importing the group's jobs are opened with rolling allowed
            true,
            pool_tag_string,
            miner_tag_string,
        ) {
            Ok(channel) => channel,
            Err(e) => {
                error!(error = ?e, "Failed to create group channel");
                return None;
            }
        };

        let coinbase_outputs = match self.coinbase_outputs_for(&last_future_template) {
            Ok(outputs) => outputs,
            Err(e) => {
                error!(error = ?e, "Failed to compute coinbase outputs");
                return None;
            }
        };

        if let Err(e) = group_channel.on_new_template(last_future_template, coinbase_outputs) {
            error!(error = ?e, "Failed to add template to group channel");
            return None;
        }

        if let Err(e) = group_channel.on_set_new_prev_hash(last_new_prev_hash) {
            error!(error = ?e, "Failed to set new prevhash for group channel");
            return None;
        }

        Some(group_channel)
    }

    /// Starts the downstream server, and accepts new connection request. Each downstream negotiates
    /// extensions against `supported_downstream_extensions` and `required_downstream_extensions`.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_downstream_server(
        self,
        credentials: ResponderCredentials,
        listening_address: SocketAddr,
        task_manager: Arc<TaskManager>,
        cancellation_token: CancellationToken,
        fallback_coordinator: FallbackCoordinator,
        channel_manager_sender: Sender<(DownstreamId, MiningOwned, Option<Vec<Tlv>>)>,
        supported_downstream_extensions: Vec<u16>,
        required_downstream_extensions: Vec<u16>,
    ) -> JDCResult<(), error::ChannelManager> {
        // todo: let start downstream accept channel manager as `Arc`, instead of clone
        let this = Arc::new(self);

        let fallback_token = fallback_coordinator.token();

        // Bind before spawning, so that a bind failure is a startup failure the caller can
        // propagate. Everything after this point (waiting for the first template, then accepting)
        // runs in a background task, so bootstrap is never held hostage by the Template Provider.
        info!("Starting downstream server at {listening_address}");
        let (static_public_key, certificate) =
            credentials.check().await.map_err(JDCError::shutdown)?;
        info!(
            static_public_key = %static_public_key,
            not_valid_after = certificate.not_valid_after(),
            "Noise server certificate loaded (not_valid_after is unix time)"
        );
        let server = TcpListener::bind(listening_address).await.map_err(|e| {
            error!(error = ?e, "Failed to bind downstream server at {listening_address}");
            JDCError::shutdown(e)
        })?;

        let task_manager_clone = task_manager.clone();
        // Track the listener task in fallback coordination, so fallback waits for this accept
        // loop to stop, and the socket it owns to close, before attempting to re-bind the same
        // port.
        task_manager.spawn(fallback_coordinator.clone().track(async move {
            // Wait for initial template and prevhash before accepting connections
            let ready = loop {
                let has_required_data = match (
                    this.last_future_template.with(|template| template.is_some()),
                    this.last_new_prev_hash.with(|prev_hash| prev_hash.is_some()),
                ) {
                    (Ok(has_template), Ok(has_prev_hash)) => has_template && has_prev_hash,
                    _ => {
                        error!("Channel Manager: shared state poisoned while waiting for templates");
                        cancellation_token.cancel();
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
                    _ = cancellation_token.cancelled() => {
                        info!("Channel Manager: received shutdown while waiting for templates");
                        break false;
                    }
                    _ = fallback_token.cancelled() => {
                        info!("Channel Manager: received fallback while waiting for templates");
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
                    _ = cancellation_token.cancelled() => {
                        info!("Downstream Server: received shutdown signal");
                        break;
                    }
                    _ = fallback_token.cancelled() => {
                        info!("Downstream Server: received fallback signal");
                        break;
                    }
                    res = server.accept() => {
                        match res {
                            Ok((stream, socket_address)) => {
                                info!(%socket_address, "New downstream connection");

                                let this = Arc::clone(&this);
                                let cancellation_token_inner = cancellation_token.clone();
                                let fallback_token_inner = fallback_token.clone();
                                let fallback_coordinator_inner = fallback_coordinator.clone();
                                let channel_manager_sender_inner = channel_manager_sender.clone();
                                let task_manager_inner = task_manager_clone.clone();
                                let supported_extensions_inner =
                                    supported_downstream_extensions.clone();
                                let required_extensions_inner =
                                    required_downstream_extensions.clone();
                                let credentials_inner = credentials.clone();

                                // Tracked from the handshake on, so a connection accepted by this
                                // generation is never set up after fallback has completed; the
                                // handshake stops on fallback so a stalled client cannot hold it up.
                                task_manager_clone.spawn(fallback_coordinator_inner.clone().track(async move {
                                    let noise_stream = tokio::select! {
                                        biased;
                                        _ = cancellation_token_inner.cancelled() => {
                                            info!("Shutdown received during handshake, dropping connection");
                                            return;
                                        }
                                        _ = fallback_token_inner.cancelled() => {
                                            info!("Fallback received during handshake, dropping connection");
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

                                    let downstream_id = this.downstream_id_factory.fetch_add(1, Ordering::Relaxed);

                                    let channel_id_factory = AtomicU32::new(1);
                                    let group_channel_id = channel_id_factory.fetch_add(1, Ordering::SeqCst);

                                    let group_channel = match this.bootstrap_group_channel(group_channel_id) {
                                        Some(group_channel) => group_channel,
                                        None => {
                                            error!("Failed to bootstrap group channel - disconnecting downstream {downstream_id}");
                                            cancellation_token_inner.cancel();
                                            return;
                                        }
                                    };

                                    let (channel_manager_sender_downstream, channel_manager_receiver_downstream) = unbounded();

                                    let downstream = Downstream::new(
                                        downstream_id,
                                        channel_id_factory,
                                        group_channel,
                                        channel_manager_sender_inner,
                                        channel_manager_receiver_downstream,
                                        noise_stream,
                                        cancellation_token_inner.clone(),
                                        fallback_coordinator_inner.clone(),
                                        task_manager_inner.clone(),
                                        supported_extensions_inner,
                                        required_extensions_inner,
                                    );

                                    this.channel_manager_io
                                        .downstream_sender
                                        .insert(downstream_id, channel_manager_sender_downstream);

                                    this.downstream.insert(downstream_id, downstream.clone());

                                    downstream
                                        .start(
                                            cancellation_token_inner,
                                            fallback_coordinator_inner,
                                            task_manager_inner,
                                            move |downstream_id| this.remove_downstream(downstream_id)
                                        )
                                        .await;
                                }));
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
        }));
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
        fallback_coordinator: FallbackCoordinator,
        task_manager: Arc<TaskManager>,
        coinbase_outputs: Vec<TxOut>,
    ) -> JDCResult<(), error::ChannelManager> {
        self.coinbase_output_constraints(coinbase_outputs).await?;

        let fallback_token = fallback_coordinator.token();
        task_manager.spawn(fallback_coordinator.track(async move {
            let cm = self.clone();
            let vd = self.clone();
            let vardiff_future = vd.run_vardiff_loop();
            tokio::pin!(vardiff_future);
            let mut share_acknowledgment_ticker =
                tokio::time::interval(SHARE_ACKNOWLEDGMENT_PERIOD);
            loop {
                let mut cm_jds = cm.clone();
                let mut cm_pool = cm.clone();
                let mut cm_template = cm.clone();
                let mut cm_downstreams = cm.clone();
                // Each message arm only receives. A handler runs in its arm's body, where a message
                // on another channel cannot stop it, and shutdown and fallback are looked at again
                // once it returns. A handler that waits holds both back for as long as it waits,
                // and nothing bounds fallback's wait for this loop, so whatever a handler awaits
                // has to be bounded.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        info!("Channel Manager: received shutdown signal");
                        break;
                    }
                    _ = fallback_token.cancelled() => {
                        info!("Channel Manager: fallback triggered");
                        break;
                    }
                    res = &mut vardiff_future => {
                        info!("Vardiff loop completed with: {res:?}");
                    }
                    _ = share_acknowledgment_ticker.tick() => {
                        cm.acknowledge_partial_share_batches().await;
                    }
                    received = cm.channel_manager_io.jd_receiver.recv(),
                        if !cm.mode.is_solo_mining()
                            && !cm.channel_manager_io.jd_receiver.is_closed() =>
                    {
                        if let Err(e) = cm_jds.handle_message_from_jds(received).await {
                            error!(error = ?e, "Error handling JDS message");
                            if let LoopControl::Break = cm.handle_error_action(
                                "ChannelManager::handle_message_from_jds",
                                &e,
                                &cancellation_token,
                                &fallback_token,
                            ) {
                                break;
                            }
                        }
                    }
                    received = cm.channel_manager_io.upstream_receiver.recv(),
                        if !cm.mode.is_solo_mining()
                            && !cm.channel_manager_io.upstream_receiver.is_closed() =>
                    {
                        if let Err(e) = cm_pool.handle_message_from_upstream(received).await {
                            error!(error = ?e, "Error handling Pool message");
                            if let LoopControl::Break = cm.handle_error_action(
                                "ChannelManager::handle_message_from_upstream",
                                &e,
                                &cancellation_token,
                                &fallback_token,
                            ) {
                                break;
                            }
                        }
                    }
                    received = cm.channel_manager_io.tp_receiver.recv() => {
                        if let Err(e) = cm_template.handle_message_from_template_provider(received).await {
                            error!(error = ?e, "Error handling Template Receiver message");
                            if let LoopControl::Break = cm.handle_error_action(
                                "ChannelManager::handle_message_from_template_provider",
                                &e,
                                &cancellation_token,
                                &fallback_token,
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
                                &fallback_token,
                            ) {
                                break;
                            }
                        }
                    }
                }
            }

            let close_template_provider =
                cancellation_token.is_cancelled() || !fallback_token.is_cancelled();
            self.channel_manager_io.close(close_template_provider);
        }));

        Ok(())
    }

    // Removes a downstream from the Channel Manager’s state: cancels it, drops its entry and what
    // JDC keeps for its channels, and tells the upstream (see `send_upstream_channel_update`).
    #[allow(clippy::result_large_err)]
    pub fn remove_downstream(&self, downstream_id: DownstreamId) {
        if let Some((_, downstream)) = self.downstream.remove(&downstream_id) {
            downstream.downstream_cancellation_token.cancel();
        }
        self.downstream_channel_id_and_job_id_to_template_id
            .retain(|key, _| key.downstream_id != downstream_id);
        self.vardiff
            .retain(|key, _| key.downstream_id != downstream_id);
        #[cfg(feature = "monitoring")]
        self.miner_telemetry.remove_downstream(downstream_id);
        self.channel_manager_io
            .downstream_sender
            .remove(&downstream_id);
        // A failed update needs no action here: the send only fails once JDC has lost the upstream,
        // is falling back or is shutting down, and a poisoned lock fails the next caller that takes
        // it.
        if let Err(e) = self.send_upstream_channel_update() {
            debug!(error_kind = ?e.kind, "UpdateChannel after a downstream left was not sent");
        }
    }

    // Releases what JDC keeps for `downstream`'s channel `channel_id` once the channel closes,
    // whichever side closed it: the channel, its place in the downstream's group, its vardiff
    // state and the routing entries of its jobs. The downstream's other channels keep theirs.
    #[allow(clippy::result_large_err)]
    fn release_downstream_channel(
        &self,
        downstream: &Downstream,
        channel_id: ChannelId,
    ) -> JDCResult<(), error::ChannelManager> {
        let downstream_id = downstream.downstream_id;
        downstream
            .group_channel
            .with(|group_channel| group_channel.remove_channel_id(channel_id))
            .map_err(JDCError::shutdown)?;
        downstream.extended_channels.remove(&channel_id);
        downstream.standard_channels.remove(&channel_id);
        self.vardiff.remove(&(downstream_id, channel_id).into());
        self.downstream_channel_id_and_job_id_to_template_id
            .retain(|key, _| key.downstream_id != downstream_id || key.channel_id != channel_id);
        Ok(())
    }

    /// Handles what the `jd_receiver` channel delivered from the JDS subsystem.
    ///
    /// A JobDeclaration message is forwarded to the job declaration message handler, and a
    /// closed channel is a fallback error.
    async fn handle_message_from_jds(
        &mut self,
        received: Result<JobDeclarationOwned, RecvError>,
    ) -> JDCResult<(), error::ChannelManager> {
        let message = received.map_err(JDCError::fallback)?;

        self.handle_job_declaration_message_from_server(None, message, None)
            .await?;
        Ok(())
    }

    /// Handles what the `upstream_receiver` channel delivered from the Upstream subsystem.
    ///
    /// - If the frame contains a **Mining** message, it forwards it to the   mining message
    ///   handler.
    /// - If the frame contains any unsupported message type, an error is returned.
    /// - A closed channel is a fallback error.
    async fn handle_message_from_upstream(
        &mut self,
        received: Result<InboundFrame, RecvError>,
    ) -> JDCResult<(), error::ChannelManager> {
        let mut sv2_frame = received.map_err(JDCError::fallback)?;
        let header = sv2_frame.header();
        let message_type = header.msg_type();
        let extension_type = header.ext_type();
        let payload = sv2_frame.payload();
        match protocol_message_type(extension_type, message_type) {
            MessageType::Mining => {
                self.handle_mining_message_frame_from_server(None, header, payload)
                    .await?;
            }
            MessageType::Extensions => {
                self.handle_extensions_message_frame_from_server(None, header, payload)
                    .await?;
            }
            _ => {
                warn!("Received unsupported message type from upstream: {message_type}");
                return Err(JDCError::log(JDCErrorKind::UnexpectedMessage(
                    extension_type,
                    message_type,
                )));
            }
        }
        Ok(())
    }

    // Handles what the `tp_receiver` channel delivered from the TP subsystem.
    //
    // A TemplateDistribution message is forwarded to the template distribution message handler,
    // and a closed channel is a shutdown error.
    async fn handle_message_from_template_provider(
        &mut self,
        received: Result<TemplateDistributionOwned, RecvError>,
    ) -> JDCResult<(), error::ChannelManager> {
        let message = received.map_err(JDCError::shutdown)?;

        self.handle_template_distribution_message_from_server(None, message, None)
            .await?;
        Ok(())
    }

    // Handles what the `downstream_receiver` channel delivered from downstream clients, and
    // routes the messages appropriately. A closed channel is a shutdown error.
    //
    // # Overview
    // This method is similar to the upstream JDS message handler, but introduces additional
    // logic for handling OpenChannel requests (both standard and extended).
    //
    // # Message Flow
    // - For most mining messages: The message is forwarded directly to
    //   `handle_mining_message_from_client`.
    // - For OpenChannel messages: At the time of request, the `channel_id` is not yet assigned, so
    //   we cannot map the message back to the downstream. To solve this:
    //   1. The `downstream_id` is appended to the `user_identity` (e.g.,
    //      `"identity#downstream_id"`).
    //   2. Later, the appended downstream ID is stripped and used by the message handler to
    //      correctly attribute the request.
    //
    // # Channel Establishment Logic
    // - NoChannel → Pending:
    //   - The first downstream OpenChannel request is stored in `pending_downstream_requests`.
    //   - The upstream state transitions from `NoChannel` to `Pending`.
    //   - A single channel request is then sent to the upstream (JDC → upstream).
    //
    // - Pending:
    //   - Additional downstream OpenChannel requests are stored in `pending_downstream_requests`
    //     until the upstream connection is established.
    //
    // - Connected / SoloMining:
    //   - Downstream OpenChannel requests are immediately forwarded to the mining handler.
    //
    // # Notes
    // - Only one upstream channel is created per JDC instance.
    // - After the upstream channel is established, all new downstream requests bypass the pending
    //   mechanism and are sent directly to the mining handler.
    async fn handle_message_from_downstream(
        &mut self,
        received: Result<(DownstreamId, MiningOwned, Option<Vec<Tlv>>), RecvError>,
    ) -> JDCResult<(), error::ChannelManager> {
        let (downstream_id, message, tlvs) = received.map_err(JDCError::shutdown)?;

        match message {
            MiningOwned::OpenExtendedMiningChannel(downstream_channel_request) => {
                // This request is refused on its hashrate or max target, and forwarding it
                // upstream would cost JDC the connection it is bootstrapping. Let the mining
                // handler answer the downstream with the error code instead.
                if stratum_apps::utils::open_channel_refusal(
                    &Target::from_le_bytes(downstream_channel_request.max_target.to_array()),
                    downstream_channel_request.nominal_hash_rate,
                    self.shares_per_minute,
                )
                .is_some()
                {
                    self.handle_mining_message_from_client(
                        Some(downstream_id),
                        MiningOwned::OpenExtendedMiningChannel(downstream_channel_request),
                        tlvs.as_deref(),
                    )
                    .await?;
                    return Ok(());
                }

                let downstream_msg = downstream_channel_request.clone();

                match self.upstream_state.get() {
                    UpstreamState::NoChannel => {
                        self.pending_downstream_requests
                            .with(|data| {
                                data.push_front((downstream_id, downstream_msg).into());
                            })
                            .map_err(JDCError::shutdown)?;

                        if self
                            .upstream_state
                            .compare_and_set(UpstreamState::NoChannel, UpstreamState::Pending)
                            .is_ok()
                        {
                            let mut upstream_message = downstream_channel_request;
                            let identity = self.user_identity().to_string();
                            upstream_message.user_identity =
                                identity.as_str().try_into().map_err(JDCError::shutdown)?;
                            upstream_message.request_id = UPSTREAM_CHANNEL_REQUEST_ID;
                            // The upstream extended channel is opened once and its
                            // `extranonce_size` is fixed. Size its rollable region to fit:
                            //   - JDC's own `local_index` (JDC_LOCAL_PREFIX_BYTES), plus
                            //   - the larger of the downstream's request `M` and JDC's retroactive
                            //     commitment to future downstreams
                            //     (`reserved_downstream_rollable_extranonce_size`).
                            // Equivalently:
                            //   JDC_LOCAL_PREFIX_BYTES +
                            //     max(reserved_downstream_rollable, M).
                            let reserved_downstream_rollable =
                                self.reserved_downstream_rollable_extranonce_size as usize;
                            let downstream_min = upstream_message.min_extranonce_size as usize;
                            let upstream_min = (JDC_LOCAL_PREFIX_BYTES as usize).saturating_add(
                                std::cmp::max(reserved_downstream_rollable, downstream_min),
                            );
                            upstream_message.min_extranonce_size = upstream_min as u16;
                            self.open_upstream_channel(upstream_message).await?;
                        }
                    }
                    UpstreamState::Pending => {
                        self.pending_downstream_requests
                            .with(|data| {
                                data.push_back((downstream_id, downstream_msg).into());
                            })
                            .map_err(JDCError::shutdown)?;
                    }
                    UpstreamState::Connected => {
                        self.handle_mining_message_from_client(
                            Some(downstream_id),
                            MiningOwned::OpenExtendedMiningChannel(downstream_msg),
                            tlvs.as_deref(),
                        )
                        .await?;
                    }
                    UpstreamState::SoloMining => {
                        self.handle_mining_message_from_client(
                            Some(downstream_id),
                            MiningOwned::OpenExtendedMiningChannel(downstream_msg),
                            tlvs.as_deref(),
                        )
                        .await?;
                    }
                }
            }
            MiningOwned::OpenStandardMiningChannel(downstream_channel_request) => {
                // This request is refused on its hashrate or max target, and forwarding it
                // upstream would cost JDC the connection it is bootstrapping. Let the mining
                // handler answer the downstream with the error code instead.
                if stratum_apps::utils::open_channel_refusal(
                    &Target::from_le_bytes(downstream_channel_request.max_target.to_array()),
                    downstream_channel_request.nominal_hash_rate,
                    self.shares_per_minute,
                )
                .is_some()
                {
                    self.handle_mining_message_from_client(
                        Some(downstream_id),
                        MiningOwned::OpenStandardMiningChannel(downstream_channel_request),
                        tlvs.as_deref(),
                    )
                    .await?;
                    return Ok(());
                }

                let downstream_msg = downstream_channel_request.clone();

                match self.upstream_state.get() {
                    UpstreamState::NoChannel => {
                        self.pending_downstream_requests
                            .with(|data| data.push_front((downstream_id, downstream_msg).into()))
                            .map_err(JDCError::shutdown)?;

                        if self
                            .upstream_state
                            .compare_and_set(UpstreamState::NoChannel, UpstreamState::Pending)
                            .is_ok()
                        {
                            // The first downstream is a standard channel, which doesn't
                            // roll the extranonce itself. Ask the pool for
                            // JDC_LOCAL_PREFIX_BYTES +
                            // `reserved_downstream_rollable_extranonce_size` so we
                            // still honor our retroactive commitment to any later
                            // extended downstream that attaches to this upstream.
                            let upstream_min_extranonce_size = (JDC_LOCAL_PREFIX_BYTES as u16)
                                + self.reserved_downstream_rollable_extranonce_size as u16;
                            let identity = self.user_identity().to_string();
                            let upstream_open = OpenExtendedMiningChannelOwned {
                                user_identity: identity
                                    .as_str()
                                    .try_into()
                                    .map_err(JDCError::shutdown)?,
                                request_id: UPSTREAM_CHANNEL_REQUEST_ID,
                                nominal_hash_rate: downstream_channel_request.nominal_hash_rate,
                                max_target: downstream_channel_request.max_target,
                                min_extranonce_size: upstream_min_extranonce_size,
                            };
                            self.open_upstream_channel(upstream_open).await?;
                        }
                    }
                    UpstreamState::Pending => {
                        self.pending_downstream_requests
                            .with(|data| data.push_back((downstream_id, downstream_msg).into()))
                            .map_err(JDCError::shutdown)?;
                    }
                    UpstreamState::Connected => {
                        self.handle_mining_message_from_client(
                            Some(downstream_id),
                            MiningOwned::OpenStandardMiningChannel(downstream_msg),
                            tlvs.as_deref(),
                        )
                        .await?;
                    }
                    UpstreamState::SoloMining => {
                        self.handle_mining_message_from_client(
                            Some(downstream_id),
                            MiningOwned::OpenStandardMiningChannel(downstream_msg),
                            tlvs.as_deref(),
                        )
                        .await?;
                    }
                }
            }
            _ => {
                self.handle_mining_message_from_client(
                    Some(downstream_id),
                    message,
                    tlvs.as_deref(),
                )
                .await?;
            }
        }

        Ok(())
    }

    /// Sends a transaction-data request for `template`, and keeps the template until the request
    /// is answered. Solo work, handed out with the miner's own outputs, is never declared, so a
    /// template carrying it gets no request.
    ///
    /// Only call this when the response can be consumed (i.e., `UpstreamState::Connected`
    /// in full-template mode). Of the templates received before the upstream channel opens,
    /// `handle_open_extended_mining_channel_success` requests the last future template.
    async fn request_transaction_data(
        &self,
        template: &NewTemplateOwned,
    ) -> JDCResult<(), error::ChannelManager> {
        if !self.goes_upstream(template)? {
            return Ok(());
        }
        let template_id = template.template_id;
        let released = self
            .requested_templates
            .with(|requested| {
                requested.retain(|requested| requested.template_id != template_id);
                requested.push_back(template.clone());
                if requested.len() > MAX_REQUESTED_TEMPLATES {
                    requested.pop_front()
                } else {
                    None
                }
            })
            .map_err(JDCError::shutdown)?;
        if let Some(released) = released {
            warn!(
                template_id = released.template_id,
                "Releasing the oldest template waiting for its transaction data: too many requests are unanswered"
            );
        }

        let message =
            TemplateDistributionOwned::RequestTransactionData(RequestTransactionDataOwned {
                template_id,
            });
        self.channel_manager_io
            .tp_sender
            .send(message)
            .await
            .map_err(|_e| JDCError::shutdown(JDCErrorKind::ChannelErrorSender))?;
        Ok(())
    }

    // Keeps `waiting` until a token arrives to pay for it, and asks the JDS for that token, unless
    // `waiting` pushes out older waiting work: that work's request is still on its way, and its
    // token now goes to `waiting`. JDC replaces every other token as it spends it, so it holds or
    // has asked for two tokens plus one for each piece of waiting work. Asking here, rather than
    // counting on the tokens already on their way, gets the work out even if the JDS never
    // answers one of the earlier requests.
    async fn wait_for_token(&self, waiting: WaitingWork) -> JDCResult<(), error::ChannelManager> {
        let template_id = waiting.template().template_id;
        let chain_tip = self.last_new_prev_hash.get().map_err(JDCError::shutdown)?;
        let dropped = self
            .waiting_for_token
            .with(|waiting_for_token| waiting_for_token.wait(waiting, chain_tip.as_ref()))
            .map_err(JDCError::shutdown)?;
        info!(
            template_id,
            "No token available, the template waits for one"
        );
        match dropped {
            Some(dropped) => warn!(
                template_id = dropped.template().template_id,
                "Dropping work waiting for a token: newer templates replaced it"
            ),
            None => _ = self.allocate_tokens(1).await,
        }
        Ok(())
    }

    // Takes `template_id` out of the templates waiting for their transaction data, if it is one.
    #[allow(clippy::result_large_err)]
    fn take_requested_template(
        &self,
        template_id: TemplateId,
    ) -> JDCResult<Option<NewTemplateOwned>, error::ChannelManager> {
        self.requested_templates
            .with(|requested| {
                let position = requested
                    .iter()
                    .position(|template| template.template_id == template_id)?;
                requested.remove(position)
            })
            .map_err(JDCError::shutdown)
    }

    /// Utility method to request for more token to JDS.
    pub async fn allocate_tokens(
        &self,
        token_to_allocate: u32,
    ) -> JDCResult<(), error::ChannelManager> {
        debug!("Allocating {} job tokens", token_to_allocate);

        for i in 0..token_to_allocate {
            let request_id = self.request_id_factory.fetch_add(1, Ordering::Relaxed);
            self.mining_job_tokens
                .with(|tokens| tokens.request(request_id))
                .map_err(JDCError::shutdown)?;

            debug!(
                request_id,
                "Allocating token {}/{}",
                i + 1,
                token_to_allocate
            );

            let identifier = self.user_identity().to_string();
            let message =
                JobDeclarationOwned::AllocateMiningJobToken(AllocateMiningJobTokenOwned {
                    user_identifier: identifier.as_str().try_into().map_err(JDCError::shutdown)?,
                    request_id,
                });

            self.channel_manager_io
                .jd_sender
                .send(message)
                .await
                .map_err(|e| {
                    info!(error = ?e, "Failed to send AllocateMiningJobToken frame");
                    JDCError::fallback(JDCErrorKind::ChannelErrorSender)
                })?;
        }

        info!("Requested allocation of {token_to_allocate} mining job tokens to JDS");
        Ok(())
    }

    // The coinbase outputs a job built from `template` pays: the outputs JDC put in the template's
    // downstream jobs, with everything the template leaves for the coinbase in the first one.
    #[allow(clippy::result_large_err)]
    fn coinbase_outputs_for(
        &self,
        template: &NewTemplateOwned,
    ) -> JDCResult<Vec<TxOut>, error::ChannelManager> {
        let mut outputs = self
            .output_sets
            .with(|output_sets| output_sets.of(template.template_id).outputs.clone())
            .map_err(JDCError::shutdown)?;
        outputs[0].value = Amount::from_sat(template.coinbase_tx_value_remaining);
        Ok(outputs)
    }

    // Whether work on `template` can go upstream: a template handed out with the miner's own
    // outputs, before the JDS's first answer, is solo work.
    #[allow(clippy::result_large_err)]
    fn goes_upstream(&self, template: &NewTemplateOwned) -> JDCResult<bool, error::ChannelManager> {
        self.output_sets
            .with(|output_sets| !output_sets.of(template.template_id).miners_own)
            .map_err(JDCError::shutdown)
    }

    // The token for `template`'s upstream job, left in the queue: the oldest token whose
    // `AllocateMiningJobToken.Success` carried the outputs JDC put in the template's downstream
    // jobs, or the oldest token if none did (see `MiningJobTokens::peek_for`). The tokens this
    // skips grow older.
    #[allow(clippy::result_large_err)]
    fn token_for(
        &self,
        template: &NewTemplateOwned,
    ) -> JDCResult<Option<AllocateMiningJobTokenSuccessOwned>, error::ChannelManager> {
        // Serialized as a token answer carries them.
        let outputs = self
            .output_sets
            .with(|output_sets| output_sets.of(template.template_id).serialized.clone())
            .map_err(JDCError::shutdown)?;
        self.mining_job_tokens
            .with(|tokens| tokens.peek_for(&outputs).cloned())
            .map_err(JDCError::shutdown)
    }

    // The job ID shares on `template_id` go upstream with, once its custom job is acknowledged.
    #[allow(clippy::result_large_err)]
    fn upstream_job_id_for(
        &self,
        template_id: Option<TemplateId>,
    ) -> JDCResult<Option<UpstreamJobId>, error::ChannelManager> {
        let Some(template_id) = template_id else {
            return Ok(None);
        };
        self.custom_jobs
            .with(|jobs| jobs.upstream_job_id(template_id))
            .map_err(JDCError::shutdown)
    }

    // Builds the coinbase-only custom job that puts `template` on the upstream channel, paying
    // the outputs from `coinbase_outputs_for`, records it, and spends a token on it.
    //
    // Returns `None` while there is no upstream channel, chain tip for the template, job factory
    // or token to build the job with, and an error when the job factory rejects the template. A
    // future template has a chain tip only once a prevhash activates it, and a template handed
    // out with the miner's own outputs is solo work, so it gets no job either, nor does a template
    // whose custom job was built already. The token is taken from the queue only once the job is
    // built. With everything but a token in place, the template waits for one (see
    // `wait_for_token`), and the token that arrives builds the job.
    async fn build_coinbase_only_custom_job(
        &self,
        template: &NewTemplateOwned,
    ) -> JDCResult<Option<SetCustomMiningJobOwned>, error::ChannelManager> {
        let upstream_channel = self
            .upstream_channel
            .with(|channel| {
                channel
                    .as_ref()
                    .map(|channel| (channel.get_channel_id(), channel.get_full_extranonce_size()))
            })
            .map_err(JDCError::shutdown)?;
        let Some((upstream_channel_id, full_extranonce_size)) = upstream_channel else {
            return Ok(None);
        };
        let Some(prev_hash) = self.last_new_prev_hash.get().map_err(JDCError::shutdown)? else {
            return Ok(None);
        };
        if template.future_template && prev_hash.template_id != template.template_id {
            return Ok(None);
        }
        let has_job_factory = self
            .job_factory
            .with(|job_factory| job_factory.is_some())
            .map_err(JDCError::shutdown)?;
        if !has_job_factory || !self.goes_upstream(template)? {
            return Ok(None);
        }
        // A template has a single custom job: the upstream channel opening, or a token arriving
        // for a template, finds its job built already.
        if self
            .custom_jobs
            .with(|jobs| jobs.contains(template.template_id))
            .map_err(JDCError::shutdown)?
        {
            return Ok(None);
        }
        let Some(token) = self.token_for(template)? else {
            self.wait_for_token(WaitingWork::CustomJob {
                template: template.clone(),
            })
            .await?;
            return Ok(None);
        };
        let coinbase_outputs = self.coinbase_outputs_for(template)?;

        let custom_job = self
            .job_factory
            .with(|job_factory| {
                job_factory.as_ref().map(|job_factory| {
                    job_factory.new_custom_job(
                        upstream_channel_id,
                        self.request_id_factory.fetch_add(1, Ordering::Relaxed),
                        token.mining_job_token.clone(),
                        prev_hash.clone().into(),
                        template.clone(),
                        coinbase_outputs.clone(),
                        full_extranonce_size,
                    )
                })
            })
            .map_err(JDCError::shutdown)?;
        let Some(custom_job) = custom_job else {
            return Ok(None);
        };
        // A rejected custom job would leave the downstreams mining work whose shares could never
        // reach the Pool. JDC shuts down instead, as it does when the downstream channels
        // themselves cannot build a job from a template.
        let custom_job = custom_job.map_err(|e| {
            error!(
                error = ?e,
                template_id = template.template_id,
                "Failed to build coinbase-only custom job"
            );
            JDCError::shutdown(JDCErrorKind::FailedToCreateCustomJob)
        })?;

        self.mining_job_tokens
            .with(|tokens| tokens.spend(token.request_id))
            .map_err(JDCError::shutdown)?;
        self.custom_jobs
            .with(|jobs| {
                jobs.insert(CustomJob {
                    request_id: custom_job.request_id,
                    template: template.clone(),
                    coinbase_outputs,
                    stage: CustomJobStage::Proposed {
                        custom_job: custom_job.clone(),
                    },
                })
            })
            .map_err(JDCError::shutdown)?;
        Ok(Some(custom_job))
    }

    // Runs the vardiff on extended channel. The channel takes the new hashrate together with the
    // upstream channel's target (see `set_upstream_target`).
    fn run_vardiff_on_extended_channel(
        downstream_id: DownstreamId,
        channel_id: ChannelId,
        channel_state: &mut stratum_apps::stratum_core::channels_sv2::server::extended::ExtendedChannel,
        vardiff_state: &mut VardiffState,
        updates: &mut Vec<RouteMessageTo>,
    ) {
        let (hashrate, target, shares_per_minute) = (
            channel_state.get_nominal_hashrate(),
            // The target the channel works at, not its hashrate target: the shares were found at
            // it.
            channel_state.get_target(),
            channel_state.get_shares_per_minute(),
        );

        // Vardiff would put a channel without hashrate, such as a proxy's with no miner left, at
        // its minimum of 1 H/s, whose target is nearly as easy as that of no hashrate. Such a
        // channel stays at 0 until it sends a share, and its window starts over so that it doesn't
        // count the idle time.
        if hashrate == 0.0 && vardiff_state.shares_since_last_update() == 0 {
            if let Err(e) = vardiff_state.reset_counter() {
                debug!("Failed to restart the vardiff window of channel {channel_id}: {e:?}");
            }
            return;
        }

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
                debug!(
                    "Vardiff set hashrate {new_hashrate} for extended channel_id={channel_id}; target {updated_target:?}"
                );
            }
            Err(e) => warn!(
                "Failed to update extended channel channel_id={channel_id} during vardiff {e:?}"
            ),
        }
    }

    // Runs the vardiff on the standard channel. The channel takes the new hashrate together with
    // the upstream channel's target (see `set_upstream_target`).
    fn run_vardiff_on_standard_channel(
        downstream_id: DownstreamId,
        channel_id: ChannelId,
        channel: &mut StandardChannel,
        vardiff_state: &mut VardiffState,
        updates: &mut Vec<RouteMessageTo>,
    ) {
        let hashrate = channel.get_nominal_hashrate();
        // The target the channel works at, not its hashrate target: the shares were found at it.
        let target = channel.get_target();
        let shares_per_minute = channel.get_shares_per_minute();

        // See `run_vardiff_on_extended_channel`.
        if hashrate == 0.0 && vardiff_state.shares_since_last_update() == 0 {
            if let Err(e) = vardiff_state.reset_counter() {
                debug!("Failed to restart the vardiff window of channel {channel_id}: {e:?}");
            }
            return;
        }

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
                    "Vardiff set hashrate {new_hashrate} for standard channel_id={channel_id}; target {updated_target:?}"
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
    async fn run_vardiff_loop(&self) -> JDCResult<(), error::ChannelManager> {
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
        self.downstream.for_each(|downstream_id, downstream| {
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
    async fn run_vardiff(&self) -> JDCResult<(), error::ChannelManager> {
        let mut messages: Vec<RouteMessageTo> = vec![];
        for vardiff_key in self.vardiff.keys() {
            let channel_id = vardiff_key.channel_id;
            let downstream_id = vardiff_key.downstream_id;

            if self
                .downstream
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
                tracing::error!("Failed to forward message {e:?}");
            }
        }
        self.send_upstream_channel_update()?;

        info!("Vardiff update cycle complete");
        Ok(())
    }

    // Sends the upstream an `UpdateChannel` with the total nominal hashrate and the hardest
    // hashrate target of the downstream channels as they are now, as the spec requires of a
    // proxy whenever they change. Sends nothing while those are the nominal hashrate and
    // `max_target` the upstream was last asked for, so a caller need not know whether anything
    // changed. After a rejection the `max_target` last asked for is the one in force (see
    // `UpstreamMaxTarget::latest`), so the next call asks again for a `max_target` that differs
    // from it. A rejected hashrate is not asked for again. Does nothing without an upstream
    // channel, as in solo mining.
    //
    // At a total hashrate of 0 the `max_target` gets no easier than the upstream channel's target,
    // nor than the last one sent, or the one in force after a rejection. That is the case with no
    // channel open, and with only a proxy's channel that has no miner left. The hashrate target for
    // no hashrate is the easiest there is, and a Pool may answer with it: the next channel would
    // open there, and its miner send every hash as a share until its next job. The last one sent
    // alone does not rule that out: until the first update it is the `max_target` of the downstream
    // that had the upstream channel opened, which may be the easiest too.
    //
    // A downstream can leave on its own task while the channel manager's task changes channels, so
    // `upstream_max_target` is held from reading the channels to sending: an older state cannot go
    // out after a newer one, and the upstream's answer is only checked once the `max_target` sent
    // is recorded. It is taken before the downstream and `upstream_channel` locks, so a caller must
    // hold none of the three.
    //
    // The upstream sender is unbounded, so sending never waits and works in synchronous code.
    #[allow(clippy::result_large_err)]
    fn send_upstream_channel_update(&self) -> JDCResult<(), error::ChannelManager> {
        self.upstream_max_target
            .with(|bound| {
                let Some(bound) = bound.as_mut() else {
                    return Ok(());
                };
                let (nominal_hash_rate, max_target) =
                    upstream_channel_update(self.downstream_channels());
                let last_max_target = bound.latest();
                let update = self
                    .upstream_channel
                    .with(|upstream_channel| {
                        let upstream_channel = upstream_channel.as_mut()?;
                        let max_target = if nominal_hash_rate == 0.0 {
                            max_target
                                .min(last_max_target)
                                .min(*upstream_channel.get_target())
                        } else {
                            max_target
                        };
                        if upstream_channel.get_nominal_hashrate() == nominal_hash_rate
                            && max_target == last_max_target
                        {
                            return None;
                        }
                        upstream_channel.set_nominal_hashrate(nominal_hash_rate);
                        let update = UpdateChannelOwned {
                            channel_id: upstream_channel.get_channel_id(),
                            nominal_hash_rate,
                            max_target: max_target.to_le_bytes().into(),
                        };
                        Some((update, max_target))
                    })
                    .map_err(JDCError::shutdown)?;
                let Some((update, max_target)) = update else {
                    return Ok(());
                };
                info!(
                    channel_id = update.channel_id,
                    nominal_hash_rate,
                    %max_target,
                    "Sending UpdateChannel upstream"
                );
                bound.on_update_channel(max_target, Instant::now(), MAX_TARGET_GRACE_PERIOD);
                let sv2_frame = OutboundFrame::from_message(AnyMessageOwned::Mining(
                    MiningOwned::UpdateChannel(update),
                ))
                .map_err(JDCError::shutdown)?;
                self.channel_manager_io
                    .upstream_sender
                    .try_send(sv2_frame)
                    .map_err(|_| JDCError::fallback(JDCErrorKind::ChannelErrorSender))
            })
            .map_err(JDCError::shutdown)?
    }

    // The nominal hashrate and hashrate target of every downstream channel, standard and extended.
    // The hashrate target, not the target the channel works at: that one follows the upstream
    // channel's target, so asking the upstream for it would hand the upstream its own target back.
    fn downstream_channels(&self) -> Vec<(Hashrate, Target)> {
        let mut channels = Vec::new();
        self.downstream.for_each(|_, downstream| {
            downstream.standard_channels.for_each(|_, channel| {
                channels.push((
                    channel.get_nominal_hashrate(),
                    *channel.get_hashrate_target(),
                ));
            });
            downstream.extended_channels.for_each(|_, channel| {
                channels.push((
                    channel.get_nominal_hashrate(),
                    *channel.get_hashrate_target(),
                ));
            });
        });
        channels
    }

    // The target of the upstream channel, if there is one.
    #[allow(clippy::result_large_err)]
    fn upstream_target(&self) -> JDCResult<Option<Target>, error::ChannelManager> {
        self.upstream_channel
            .with(|upstream_channel| {
                upstream_channel
                    .as_ref()
                    .map(|channel| *channel.get_target())
            })
            .map_err(JDCError::shutdown)
    }

    /// Runs `f` while holding the downstream map entry guard.
    ///
    /// Use this when mutations must only happen if the downstream is still
    /// registered in the ChannelManager. Keep `f` short: do not perform blocking
    /// work, send/forward messages, or re-enter `self.downstream` inside it.
    ///
    /// Returns the closure result if the downstream is registered. Returns
    /// `DownstreamNotFound` with a disconnect action if the downstream is no
    /// longer registered.
    #[allow(clippy::result_large_err)]
    pub(crate) fn with_registered_downstream<R, F>(
        &self,
        downstream_id: DownstreamId,
        f: F,
    ) -> JDCResult<R, error::ChannelManager>
    where
        F: FnOnce(&Downstream) -> JDCResult<R, error::ChannelManager>,
    {
        match self
            .downstream
            .with(&downstream_id, |downstream| f(downstream))
        {
            Some(result) => result,
            None => Err(JDCError::disconnect(
                JDCErrorKind::DownstreamNotFound(downstream_id),
                downstream_id,
            )),
        }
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
    ) -> JDCResult<(), error::ChannelManager> {
        let msg = coinbase_output_constraints_message(coinbase_outputs).map_err(|e| {
            error!(error = %e, "Configured coinbase outputs don't fit CoinbaseOutputConstraints");
            JDCError::shutdown(JDCErrorKind::CoinbaseOutputConstraints(e))
        })?;

        self.channel_manager_io
            .tp_sender
            .send(TemplateDistributionOwned::CoinbaseOutputConstraints(msg))
            .await
            .map_err(|e| {
                error!(error = ?e, "Failed to send CoinbaseOutputConstraints message to TP");
                JDCError::shutdown(JDCErrorKind::ChannelErrorSender)
            })?;

        Ok(())
    }
}
