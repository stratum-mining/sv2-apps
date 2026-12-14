//! Core Job Declaration engine.
//!
//! [`JobDeclarator`] is the central type: it owns the [`TokenManager`], a
//! [`JobValidationEngine`] backend, and the I/O channels that connect it to downstream
//! clients. Its lifecycle follows a `new` -> `start` / `start_downstream_server` -> `shutdown`
//! pattern.

use crate::{
    error,
    error::{JDSError, JDSErrorKind, JDSResult, LoopControl},
    job_declarator::{
        downstream::Downstream,
        job_validation::{JobValidationEngine, SetCustomMiningJobResult},
        token_management::TokenManager,
    },
};
use async_channel::{Receiver, RecvError, Sender, unbounded};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    config_helpers::CoinbaseRewardScript,
    network_helpers::{ResponderCredentials, accept_noise_connection},
    stratum_core::{
        handlers_sv2::HandleJobDeclarationMessagesFromClientOwnedAsync,
        mining_sv2::{
            ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            SetCustomMiningJobErrorOwned, SetCustomMiningJobOwned, SetCustomMiningJobSuccess,
        },
        parsers_sv2::{JobDeclarationOwned, Tlv},
    },
    sync::SharedMap,
    task_manager::TaskManager,
    utils::types::{DownstreamId, JdToken},
};
use tokio::net::TcpListener;
use tracing::{debug, error, info, warn};

// see https://github.com/stratum-mining/sv2-apps/issues/335
const TEMPORARY_TIMEOUT_MULTIPLIER: u64 = 144;

/// Timeout for allocated tokens that haven't yet been activated.
/// Ideally 10 minutes, temporarily 24h. see https://github.com/stratum-mining/sv2-apps/issues/335
const ALLOCATED_TOKEN_TIMEOUT_SECS: u64 = TEMPORARY_TIMEOUT_MULTIPLIER * 60 * 10;

/// Timeout for active tokens (10 seconds).
///
/// It also bounds how old the `prev_hash` of a custom job can be, which the Pool relies on when
/// it reports that `prev_hash` to its extranonce allocator: with a longer one, a client could
/// have the allocator forget a `prev_hash` that channels still work on.
const ACTIVE_TOKEN_TIMEOUT_SECS: u64 = 10;

/// How many allocated tokens one downstream holds at most, and how many active ones. A token
/// past that number takes the place of the downstream's oldest of its kind, an allocated token
/// that backs a declaration going last.
const MAX_TOKENS_PER_DOWNSTREAM: usize = 16;

/// How many declarations one downstream has waiting for transactions at most. A client that
/// leaves one more waiting is disconnected.
const MAX_PENDING_DECLARATIONS_PER_DOWNSTREAM: usize = 4;

// Each of a client's waiting declarations holds one allocated token at most, and a token is
// allocated between declarations, never while one is being validated. With fewer waiting
// declarations than a client holds tokens, there is always a token that backs no declaration
// to give its place to a new one, so a new token never takes the place of a waiting
// declaration's.
const _: () = assert!(MAX_PENDING_DECLARATIONS_PER_DOWNSTREAM < MAX_TOKENS_PER_DOWNSTREAM);

/// How often the janitor tasks run to clean up expired tokens and pending jobs (seconds).
const JANITOR_INTERVAL_SECS: u64 = 10;

mod downstream;
mod job_declaration_message_handler;
pub mod job_validation;
pub mod token_management;

/// Shared JDP payload exchanged between Job Declarator and downstreams.
type JobDeclarationMessage = (JobDeclarationOwned, Option<Vec<Tlv>>);

/// Shared JDP payload sent from downstreams to Job Declarator, tagged with downstream id and
/// with when the downstream received it.
type DownstreamJobDeclarationMessage =
    (DownstreamId, JobDeclarationOwned, Option<Vec<Tlv>>, Instant);

/// The response produced by [`JobDeclarator::handle_set_custom_mining_job`].
///
/// This is a Mining Protocol (MP) message, not a JDP message — it is returned to the
/// caller (typically the Pool) rather than sent over the JDP TCP socket.
#[derive(Debug)]
pub enum SetCustomMiningJobResponse {
    Ok(SetCustomMiningJobSuccess),
    Error(SetCustomMiningJobErrorOwned),
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl SetCustomMiningJobResponse {
    fn error(request_id: u32, channel_id: u32, error_code: &str) -> Self {
        SetCustomMiningJobResponse::Error(SetCustomMiningJobErrorOwned {
            request_id,
            channel_id,
            error_code: error_code
                .to_string()
                .try_into()
                .expect("error code must be valid Str0255"),
        })
    }
}

/// Channel endpoints that connect `JobDeclarator` to its downstream clients.
///
/// - `downstream_client_senders`: per-downstream senders for JDP responses.
/// - `job_declarator_sender/receiver`: fan-in channel carrying JDP requests from all downstreams to
///   the central message loop.
/// - `disconnect_sender/receiver`: channel through which a client that exits asks the central
///   message loop to tear it down.
#[derive(Clone)]
pub struct JobDeclaratorIo {
    downstream_client_senders: SharedMap<DownstreamId, Sender<JobDeclarationMessage>>,
    job_declarator_sender: Sender<DownstreamJobDeclarationMessage>,
    job_declarator_receiver: Receiver<DownstreamJobDeclarationMessage>,
    disconnect_sender: Sender<DownstreamId>,
    disconnect_receiver: Receiver<DownstreamId>,
}

/// Central engine for the Job Declaration Protocol.
///
/// Owns the [`TokenManager`], shared data, I/O channels, and delegates block-level
/// validation to the backend.
#[derive(Clone)]
pub struct JobDeclarator {
    token_manager: TokenManager,
    job_validator: Arc<dyn JobValidationEngine>,
    job_declarator_io: Arc<JobDeclaratorIo>,
    coinbase_reward_script: CoinbaseRewardScript,
    downstream_clients: SharedMap<DownstreamId, Downstream>,
    downstream_id_factory: Arc<AtomicUsize>,
    // When the downstream received the JDP message being handled. Messages wait in the fan-in
    // channel until the ones ahead of them are handled, so this is earlier than when handling
    // starts.
    message_received_at: Instant,
}

/// Constructor of `JobDeclarator` with a pluggable [`JobValidationEngine`] backend.
#[cfg_attr(not(test), hotpath::measure_all)]
impl JobDeclarator {
    pub async fn new(
        engine: Arc<dyn JobValidationEngine>,
        cancellation_token: CancellationToken,
        coinbase_reward_script: CoinbaseRewardScript,
        task_manager: Arc<TaskManager>,
    ) -> Result<Self, JDSErrorKind> {
        let (job_declarator_sender, job_declarator_receiver) =
            unbounded::<DownstreamJobDeclarationMessage>();
        let (disconnect_sender, disconnect_receiver) = unbounded::<DownstreamId>();
        let job_declarator_io = Arc::new(JobDeclaratorIo {
            job_declarator_sender,
            job_declarator_receiver,
            disconnect_sender,
            disconnect_receiver,
            downstream_client_senders: SharedMap::new(),
        });

        let token_manager = TokenManager::new(cancellation_token, Arc::clone(&task_manager));

        Ok(Self {
            token_manager,
            job_validator: engine,
            job_declarator_io,
            coinbase_reward_script,
            downstream_clients: SharedMap::new(),
            downstream_id_factory: Arc::new(AtomicUsize::new(0)),
            message_received_at: Instant::now(),
        })
    }
}

/// Generic implementation for all [`JobValidationEngine`] types.
impl JobDeclarator {
    // Acts on an error of the message loop. An error that asks for shutdown cancels
    // `cancellation_token`, the one the loop was started with, so the whole server stops with
    // the loop.
    fn handle_error_action(
        &self,
        context: &str,
        e: &JDSError<error::JobDeclarator>,
        cancellation_token: &CancellationToken,
    ) -> LoopControl {
        match e.action {
            error::Action::Log => {
                warn!(error_kind = ?e.kind, "{context} returned a log-only error");
                LoopControl::Continue
            }
            error::Action::Disconnect(downstream_id) => {
                warn!(
                    downstream_id,
                    error_kind = ?e.kind,
                    "{context} requested downstream disconnect"
                );
                self.cleanup_downstream(downstream_id);
                LoopControl::Continue
            }
            error::Action::Shutdown => {
                warn!(error_kind = ?e.kind, "{context} requested shutdown");
                cancellation_token.cancel();
                LoopControl::Break
            }
        }
    }

    /// Binds a TCP listener and spawns the accept loop that creates a `Downstream`
    /// for every new Noise-encrypted connection.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_downstream_server(
        self,
        credentials: ResponderCredentials,
        listening_address: SocketAddr,
        task_manager: Arc<TaskManager>,
        cancellation_token: CancellationToken,
        supported_extensions: Vec<u16>,
        required_extensions: Vec<u16>,
    ) -> JDSResult<(), error::JobDeclarator> {
        info!("Starting downstream server at {listening_address}");
        let (static_public_key, certificate) = credentials.check().await.map_err(|e| {
            JDSError::shutdown(crate::error::JDSErrorKind::InvalidConfig(e.to_string()))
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
            .map_err(JDSError::shutdown)?;

        let task_manager_clone = task_manager.clone();
        let cancellation_token_clone = cancellation_token.clone();
        task_manager.spawn(async move {
            loop {
                tokio::select! {
                    _ = cancellation_token_clone.cancelled() => {
                        info!("Job Declarator: cancellation token triggered");
                        break;
                    }
                    res = server.accept() => {
                        match res {
                            Ok((stream, socket_address)) => {
                                info!(%socket_address, "New downstream connection");

                                let this = self.clone();
                                let cancellation_token_inner = cancellation_token_clone.clone();
                                let task_manager_inner = task_manager_clone.clone();
                                let supported_extensions_inner = supported_extensions.clone();
                                let required_extensions_inner = required_extensions.clone();
                                let credentials_inner = credentials.clone();

                                task_manager_clone.spawn(async move {
                                    let noise_stream = tokio::select! {
                                        result = accept_noise_connection(stream, &credentials_inner) => {
                                            match result {
                                                Ok(r) => r,
                                                Err(e) => {
                                                    error!(error = ?e, "Noise handshake failed");
                                                    return;
                                                }
                                            }
                                        }
                                        _ = cancellation_token_inner.cancelled() => {
                                            info!("Shutdown received during handshake, dropping connection");
                                            return;
                                        }
                                    };

                                    let downstream_id = this
                                        .downstream_id_factory
                                        .fetch_add(1, Ordering::SeqCst);

                                    let (to_downstream_sender, to_downstream_receiver) =
                                        unbounded::<JobDeclarationMessage>();
                                    let to_job_declarator_sender =
                                        this.job_declarator_io.job_declarator_sender.clone();

                                    let downstream = Downstream::new(
                                        downstream_id,
                                        noise_stream,
                                        to_job_declarator_sender,
                                        to_downstream_receiver,
                                        supported_extensions_inner,
                                        required_extensions_inner,
                                        task_manager_inner.clone(),
                                        cancellation_token_inner.clone(),
                                    );

                                    this.downstream_clients
                                        .insert(downstream_id, downstream.clone());

                                    this.job_declarator_io
                                        .downstream_client_senders
                                        .insert(downstream_id, to_downstream_sender);

                                    // Asks the message loop for the teardown. `cleanup_downstream` here would
                                    // run on this client's task, while the loop may be handling one of its
                                    // declarations.
                                    let jd = this.clone();
                                    downstream
                                        .start(task_manager_inner, move |downstream_id| jd.request_teardown(downstream_id))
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

    /// Spawns the central JDP message loop.
    ///
    /// The loop multiplexes over:
    /// - The global cancellation token.
    /// - Disconnect notifications from individual clients.
    /// - Incoming JDP messages from all clients.
    ///
    /// Until [`JobDeclarator::shutdown`], this loop is the only place a client is torn down,
    /// and the only place its JDP messages are handled. A client is therefore never torn down
    /// while one of its messages is being handled, validation included: a handler finds it
    /// registered from start to end, and nothing a handler does for it is left behind once it
    /// is gone. A disconnect is taken ahead of the messages waiting, and the ones the
    /// client still has among them are dropped when their turn comes.
    ///
    /// An error that asks for shutdown cancels `cancellation_token`, so the loop takes with it
    /// whatever else runs on that token.
    pub async fn start(
        mut self,
        cancellation_token: CancellationToken,
        task_manager: Arc<TaskManager>,
    ) -> JDSResult<(), error::JobDeclarator> {
        task_manager.spawn(async move {
            loop {
                // The message arm only receives. The handler runs in the arm's body, where shutdown
                // cannot stop it, and shutdown is looked at again once it returns.
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        info!("Job Declarator: cancellation token triggered");
                        break;
                    }
                    Ok(downstream_id) = self.job_declarator_io.disconnect_receiver.recv() => {
                        self.cleanup_downstream(downstream_id);
                    }
                    received = self.job_declarator_io.job_declarator_receiver.recv() => {
                        if let Err(e) = self.handle_message_from_downstream(received).await {
                            error!(?e, "Error handling Job Declaration message");
                            if let LoopControl::Break = self.handle_error_action(
                                "JobDeclarator::handle_message_from_downstream",
                                &e,
                                &cancellation_token,
                            ) {
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(())
    }

    /// Graceful shutdown helper.
    ///
    /// Closes internal fan-in/fan-out channels and clears downstream maps so spawned
    /// JDS tasks can drain quickly. A message loop that is still running takes its closed
    /// channel for an error that asks for shutdown, and cancels its token. The token manager is
    /// intentionally left untouched here, because clearing it can contend with concurrent
    /// downstream cleanup during shutdown.
    pub fn shutdown(&self) {
        info!("JobDeclarator: shutting down");

        self.job_declarator_io.job_declarator_sender.close();
        self.job_declarator_io.job_declarator_receiver.close();
        self.job_declarator_io.downstream_client_senders.clear();
        self.downstream_clients.clear();

        // Let the validation backend tear down any dedicated resources/threads.
        self.job_validator.shutdown();

        info!("JobDeclarator: shutdown complete");
    }

    /// Asks the message loop to tear `downstream_id` down, which is what a client does when
    /// it exits. The channel never makes the caller wait.
    fn request_teardown(&self, downstream_id: DownstreamId) {
        let _ = self
            .job_declarator_io
            .disconnect_sender
            .try_send(downstream_id);
    }

    /// Removes a client from all internal maps and cleans up its tokens. Only the message
    /// loop calls this. A client that is already gone costs one lookup: its tokens and its
    /// validator state went with it, and nothing is kept for a client that is not
    /// registered.
    fn cleanup_downstream(&self, downstream_id: DownstreamId) {
        let Some((_, mut downstream)) = self.downstream_clients.remove(&downstream_id) else {
            debug!(downstream_id, "Client already cleaned up");
            return;
        };
        info!(downstream_id, "Cleaning up disconnected downstream");
        downstream.shutdown();

        let removed_sender = self
            .job_declarator_io
            .downstream_client_senders
            .remove(&downstream_id)
            .is_some();

        self.job_validator.cleanup_downstream(downstream_id);
        self.token_manager.remove_downstream(downstream_id);

        debug!(downstream_id, removed_sender, "Downstream cleanup complete");
    }

    /// Dispatches what the fan-in channel delivered: a single JDP message, or a shutdown error
    /// once the channel is closed.
    async fn handle_message_from_downstream(
        &mut self,
        received: Result<DownstreamJobDeclarationMessage, RecvError>,
    ) -> JDSResult<(), error::JobDeclarator> {
        let (downstream_id, jd_message, tlv_fields, received_at) = match received {
            Ok(msg) => msg,
            Err(e) => {
                error!("Error receiving message: {:?}", e);
                return Err(error::JDSError::shutdown(e));
            }
        };
        // A message its client left behind when it was torn down. No handler runs for it,
        // so it brings nothing back for a client that is gone.
        if !self.downstream_clients.contains_key(&downstream_id) {
            debug!(
                downstream_id,
                "Dropping a message from a client that is gone"
            );
            return Ok(());
        }
        self.message_received_at = received_at;

        self.handle_job_declaration_message_from_client(
            Some(downstream_id),
            jd_message,
            tlv_fields.as_deref(),
        )
        .await?;

        Ok(())
    }

    /// Validates a `SetCustomMiningJob` message via the JDS token manager and job validator.
    ///
    /// This method sends a request to the job validator to validate a SetCustomMiningJob message.
    /// It returns a `SetCustomMiningJobResponse` indicating the result of the operation.
    ///
    /// Remember: `jd_server_sv2` TCP sockets only operate JDP messages, and SetCustomMiningJob is
    /// MP message.
    ///
    /// Therefore, this method is key when `jd_server_sv2` crate is used as a library, where Pool
    /// app uses it to validate incoming SetCustomMiningJob messages. It has no usage on a
    /// standalone JDS app, where JobValidationEngine should be persisted into some shared DB with
    /// Pool app.
    ///
    /// `user_identity` and `full_extranonce_size` are those of the channel the job is being set
    /// on. The job is refused unless the token was allocated under that identity and the
    /// declared coinbase leaves room for an extranonce of that size.
    ///
    /// Note: `SetCustomMiningJob.Success.job_id` is not handled here.
    /// It is the caller's responsibility to set it.
    pub async fn handle_set_custom_mining_job(
        &mut self,
        set_custom_mining_job: SetCustomMiningJobOwned,
        user_identity: &str,
        full_extranonce_size: usize,
        _tlv_fields: Option<&[Tlv]>,
    ) -> JDSResult<SetCustomMiningJobResponse, error::JobDeclarator> {
        let request_id = set_custom_mining_job.request_id;
        let channel_id = set_custom_mining_job.channel_id;

        let active_token: JdToken = match set_custom_mining_job.token.try_as_array::<8>() {
            Ok(token_bytes) => {
                let token = u64::from_le_bytes(token_bytes);
                debug!(
                    request_id,
                    channel_id,
                    active_token = token,
                    "SetCustomMiningJob: parsed active token"
                );
                token
            }
            Err(_) => {
                debug!(
                    request_id,
                    channel_id, "SetCustomMiningJob: failed to parse active token"
                );
                return Ok(SetCustomMiningJobResponse::error(
                    request_id,
                    channel_id,
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MINING_JOB_TOKEN,
                ));
            }
        };

        // The token is spent here, before the job is validated: whatever the validator answers,
        // it authorizes nothing more. It is only spent for the identity it was allocated under,
        // so a channel under another identity is refused and leaves it active.
        let Some(spent) = self.token_manager.spend(active_token, user_identity) else {
            debug!(
                request_id,
                channel_id,
                active_token,
                "SetCustomMiningJob: no active token to spend under this user_identity"
            );
            return Ok(SetCustomMiningJobResponse::error(
                request_id,
                channel_id,
                ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            ));
        };
        // this allows JobValidationEngine to lookup the corresponding DeclareMiningJob
        let (allocated_token, downstream_id) = (spent.allocated_token, spent.owner);

        match self
            .job_validator
            .handle_set_custom_mining_job(
                downstream_id,
                set_custom_mining_job,
                allocated_token,
                full_extranonce_size,
            )
            .await
        {
            SetCustomMiningJobResult::Success => {
                Ok(SetCustomMiningJobResponse::Ok(SetCustomMiningJobSuccess {
                    channel_id,
                    request_id,
                    job_id: 0, // caller responsibility to set it
                }))
            }
            SetCustomMiningJobResult::Error(error_code) => Ok(SetCustomMiningJobResponse::error(
                request_id, channel_id, error_code,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use job_validation::DeclareMiningJobResult;
    use std::{sync::atomic::AtomicUsize, time::Duration};
    use stratum_apps::{
        stratum_core::{
            bitcoin::{BlockHash, hashes::Hash},
            job_declaration_sv2::{
                AllocateMiningJobTokenOwned, DeclareMiningJobOwned,
                ERROR_CODE_DECLARE_MINING_JOB_MISSING_TXS, ProvideMissingTransactionsSuccessOwned,
                PushSolutionOwned,
            },
        },
        utils::types::RequestId,
    };

    /// Counts calls to `handle_set_custom_mining_job` so tests can tell "correctly rejected
    /// by the identity check" apart from "coincidentally failed for an unrelated reason" —
    /// e.g. a token that's never found returns the same error code via a different, earlier
    /// branch, without the identity comparison ever running. Counts `handle_declare_mining_job`
    /// calls too, so a test can tell whether a declaration reached the validator. With a
    /// `declaration_gate`, a declaration waits in the validator for a permit, as it waits for a
    /// node. With `missing_transactions`, every declaration is answered as missing some.
    /// `prev_hash` is the chain tip it tells the job declarator it validated at, and
    /// `forgotten_jobs` the allocated tokens of the accepted jobs it was told to drop.
    /// `cleanups` are the clients it was told to clean up, each with whether a declaration
    /// was with the validator at that moment.
    #[derive(Default)]
    struct CountingEngine {
        handle_set_custom_mining_job_calls: AtomicUsize,
        handle_declare_mining_job_calls: AtomicUsize,
        declarations_in_flight: AtomicUsize,
        cleanups: std::sync::Mutex<Vec<(DownstreamId, bool)>>,
        declaration_gate: Option<tokio::sync::Semaphore>,
        missing_transactions: bool,
        prev_hash: std::sync::Mutex<Option<BlockHash>>,
        forgotten_jobs: std::sync::Mutex<Vec<JdToken>>,
    }

    #[async_trait::async_trait]
    impl JobValidationEngine for CountingEngine {
        async fn handle_declare_mining_job(
            &self,
            _downstream_id: DownstreamId,
            _declare_mining_job: DeclareMiningJobOwned,
            _provide_missing_transactions_success: Option<ProvideMissingTransactionsSuccessOwned>,
            _pool_payout_script: &stratum_apps::stratum_core::bitcoin::Script,
        ) -> DeclareMiningJobResult {
            self.handle_declare_mining_job_calls
                .fetch_add(1, Ordering::SeqCst);
            self.declarations_in_flight.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.declaration_gate {
                gate.acquire().await.expect("gate stays open").forget();
            }
            self.declarations_in_flight.fetch_sub(1, Ordering::SeqCst);
            if self.missing_transactions {
                DeclareMiningJobResult::MissingTransactions(Vec::new())
            } else {
                DeclareMiningJobResult::Success
            }
        }

        async fn handle_push_solution(
            &self,
            _downstream_id: DownstreamId,
            _push_solution: PushSolutionOwned,
        ) {
        }

        async fn handle_set_custom_mining_job(
            &self,
            _downstream_id: DownstreamId,
            _set_custom_mining_job: SetCustomMiningJobOwned,
            _allocated_token: JdToken,
            _full_extranonce_size: usize,
        ) -> SetCustomMiningJobResult {
            self.handle_set_custom_mining_job_calls
                .fetch_add(1, Ordering::SeqCst);
            SetCustomMiningJobResult::Success
        }

        fn cleanup_downstream(&self, downstream_id: DownstreamId) {
            let in_flight = self.declarations_in_flight.load(Ordering::SeqCst) > 0;
            self.cleanups
                .lock()
                .unwrap()
                .push((downstream_id, in_flight));
        }

        fn latest_prev_hash(&self) -> Option<BlockHash> {
            *self.prev_hash.lock().unwrap()
        }

        fn forget_accepted_job(&self, _downstream_id: DownstreamId, allocated_token: JdToken) {
            self.forgotten_jobs.lock().unwrap().push(allocated_token);
        }
    }

    fn dummy_set_custom_mining_job(
        channel_id: u32,
        request_id: u32,
        token: JdToken,
    ) -> SetCustomMiningJobOwned {
        SetCustomMiningJobOwned {
            channel_id,
            request_id,
            token: token.to_le_bytes().to_vec().try_into().unwrap(),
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
        }
    }

    async fn new_test_job_declarator(engine: Arc<CountingEngine>) -> JobDeclarator {
        JobDeclarator::new(
            engine,
            CancellationToken::new(),
            CoinbaseRewardScript::from_descriptor(
                "addr(tb1qa0sm0hxzj0x25rh8gw5xlzwlsfvvyz8u96w3p8)",
            )
            .unwrap(),
            Arc::new(TaskManager::default()),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn set_custom_mining_job_rejects_mismatched_identity() {
        let engine = Arc::new(CountingEngine::default());
        let mut jd = new_test_job_declarator(engine.clone()).await;

        let allocated_token = jd.token_manager.allocate(0, "farm_01".to_string());
        let active_token = jd
            .token_manager
            .activate(allocated_token, 0)
            .expect("allocated token should activate for its own owner")
            .active_token;

        let msg = dummy_set_custom_mining_job(1, 1, active_token);

        let response = jd
            .handle_set_custom_mining_job(msg, "farm_02", 0, None)
            .await
            .expect("handle_set_custom_mining_job should not error at the transport layer");

        match response {
            SetCustomMiningJobResponse::Error(err) => {
                assert_eq!(
                    err.error_code.as_str(),
                    ERROR_CODE_SET_CUSTOM_MINING_JOB_INVALID_MINING_JOB_TOKEN,
                    "mismatched identity should be rejected as invalid-mining-job-token"
                );
            }
            SetCustomMiningJobResponse::Ok(_) => {
                panic!("expected identity mismatch to be rejected, got success")
            }
        }
        assert_eq!(
            engine
                .handle_set_custom_mining_job_calls
                .load(Ordering::SeqCst),
            0,
            "a mismatched identity must be rejected before the validator is ever called"
        );
    }

    #[tokio::test]
    async fn set_custom_mining_job_accepts_matching_identity() {
        let engine = Arc::new(CountingEngine::default());
        let mut jd = new_test_job_declarator(engine.clone()).await;

        let allocated_token = jd.token_manager.allocate(0, "farm_01".to_string());
        let active_token = jd
            .token_manager
            .activate(allocated_token, 0)
            .expect("allocated token should activate for its own owner")
            .active_token;

        let msg = dummy_set_custom_mining_job(1, 1, active_token);

        let response = jd
            .handle_set_custom_mining_job(msg, "farm_01", 0, None)
            .await
            .expect("handle_set_custom_mining_job should not error at the transport layer");

        assert!(
            matches!(response, SetCustomMiningJobResponse::Ok(_)),
            "a matching identity should be accepted, got {response:?}"
        );
        assert_eq!(
            engine
                .handle_set_custom_mining_job_calls
                .load(Ordering::SeqCst),
            1,
            "a matching identity must reach the validator exactly once"
        );
    }

    // A token sets one job: presented again, it is refused without reaching the validator.
    #[tokio::test]
    async fn set_custom_mining_job_spends_its_token() {
        let engine = Arc::new(CountingEngine::default());
        let mut jd = new_test_job_declarator(engine.clone()).await;
        let allocated_token = jd.token_manager.allocate(0, "farm_01".to_string());
        let active_token = jd
            .token_manager
            .activate(allocated_token, 0)
            .unwrap()
            .active_token;

        let first = jd
            .handle_set_custom_mining_job(
                dummy_set_custom_mining_job(1, 1, active_token),
                "farm_01",
                0,
                None,
            )
            .await
            .unwrap();
        let second = jd
            .handle_set_custom_mining_job(
                dummy_set_custom_mining_job(2, 1, active_token),
                "farm_01",
                0,
                None,
            )
            .await
            .unwrap();

        assert!(matches!(first, SetCustomMiningJobResponse::Ok(_)));
        assert!(matches!(second, SetCustomMiningJobResponse::Error(_)));
        assert_eq!(
            engine
                .handle_set_custom_mining_job_calls
                .load(Ordering::SeqCst),
            1
        );
    }

    // A refusal the JDS makes without validating again releases the token, and answers with the
    // given code.
    #[tokio::test]
    async fn refusing_a_declaration_releases_its_token() {
        let engine = Arc::new(CountingEngine::default());
        let jd = new_test_job_declarator(engine.clone()).await;
        let token = jd.token_manager.allocate(0, "farm_01".to_string());

        let refusal = jd.refuse_declaration(7, token, ERROR_CODE_DECLARE_MINING_JOB_MISSING_TXS);

        assert!(!jd.token_manager.claim_for_declaration(token, 0, 7));
        match refusal {
            JobDeclarationOwned::DeclareMiningJobError(err) => {
                assert_eq!(err.request_id, 7);
                assert_eq!(
                    err.error_code.as_str(),
                    ERROR_CODE_DECLARE_MINING_JOB_MISSING_TXS
                );
            }
            other => panic!("expected DeclareMiningJobError, got {other:?}"),
        }
    }

    // A client that keeps asking for tokens is answered every time, and the tokens it holds stay
    // as many as one downstream may hold: its oldest are no longer allocated.
    #[tokio::test]
    async fn a_client_asking_for_tokens_without_end_keeps_only_its_latest() {
        let (mut jd, _engine, client_inbox) = job_declarator_missing_transactions().await;
        let requests = 3 * MAX_TOKENS_PER_DOWNSTREAM;
        for request_id in 0..requests as u32 {
            let request = AllocateMiningJobTokenOwned {
                user_identifier: "farm_01".to_string().try_into().unwrap(),
                request_id,
            };
            jd.handle_allocate_mining_job_token(Some(0), request, None)
                .await
                .unwrap();
            // Each token is allocated at a later time, whatever the clock's resolution.
            std::thread::sleep(Duration::from_millis(1));
        }

        let mut allocated = 0;
        while let Ok((message, _)) = client_inbox.try_recv() {
            let JobDeclarationOwned::AllocateMiningJobTokenSuccess(success) = message else {
                panic!("expected AllocateMiningJobTokenSuccess, got {message:?}");
            };
            let token = JdToken::from_le_bytes(success.mining_job_token.try_as_array().unwrap());
            let is_allocated = jd.token_manager.claim_for_declaration(token, 0, 0);
            assert_eq!(
                is_allocated,
                success.request_id as usize >= requests - MAX_TOKENS_PER_DOWNSTREAM
            );
            allocated += usize::from(is_allocated);
        }
        assert_eq!(allocated, MAX_TOKENS_PER_DOWNSTREAM);
    }

    // A client with as many declarations waiting for transactions as one downstream may is
    // disconnected when it leaves another waiting, which drops them all with their tokens.
    //
    // Reported, with the test this one follows, by CypherBoxLLC, Bamskki and 0bytes.
    #[tokio::test]
    async fn a_client_leaving_too_many_declarations_waiting_is_disconnected() {
        let (mut jd, _engine, client_inbox) = job_declarator_missing_transactions().await;
        let mut tokens = Vec::new();
        let mut last = Ok(());
        for request_id in 0..=MAX_PENDING_DECLARATIONS_PER_DOWNSTREAM as u32 {
            last.unwrap();
            tokens.push(jd.token_manager.allocate(0, String::new()));
            last = jd
                .handle_declare_mining_job(
                    Some(0),
                    declaration(request_id, tokens[tokens.len() - 1]),
                    None,
                )
                .await;
        }
        assert_eq!(client_inbox.len(), MAX_PENDING_DECLARATIONS_PER_DOWNSTREAM);

        let error = last.unwrap_err();
        assert!(matches!(
            error.kind,
            error::JDSErrorKind::TooManyPendingDeclarations(0)
        ));
        jd.handle_error_action("test", &error, &CancellationToken::new());
        assert!(!jd.downstream_clients.contains_key(&0));
        for (request_id, token) in tokens.into_iter().enumerate() {
            assert!(
                !jd.token_manager
                    .claim_for_declaration(token, 0, request_id as u32)
            );
        }
    }

    /// A job declarator whose validator finds transactions missing in every declaration, with
    /// client 0 registered, and what that client is sent.
    async fn job_declarator_missing_transactions() -> (
        JobDeclarator,
        Arc<CountingEngine>,
        Receiver<JobDeclarationMessage>,
    ) {
        let engine = Arc::new(CountingEngine {
            missing_transactions: true,
            ..Default::default()
        });
        let jd = new_test_job_declarator(engine.clone()).await;
        let (client_sender, client_inbox) = unbounded();
        jd.job_declarator_io
            .downstream_client_senders
            .insert(0, client_sender);
        jd.downstream_clients.insert(0, Downstream::disconnected(0));
        (jd, engine, client_inbox)
    }

    fn declaration(request_id: RequestId, token: JdToken) -> DeclareMiningJobOwned {
        DeclareMiningJobOwned {
            request_id,
            mining_job_token: token.to_le_bytes().to_vec().try_into().unwrap(),
            version: 0,
            coinbase_tx_prefix: Vec::<u8>::new().try_into().unwrap(),
            coinbase_tx_suffix: Vec::<u8>::new().try_into().unwrap(),
            wtxid_list: Vec::new().try_into().unwrap(),
            excess_data: Vec::<u8>::new().try_into().unwrap(),
        }
    }

    /// The request ids of client 0's declarations that wait for transactions, sorted.
    fn waiting(jd: &JobDeclarator) -> Vec<RequestId> {
        let mut waiting = jd
            .downstream_clients
            .with(&0, |downstream| {
                downstream.pending_declare_mining_jobs.keys()
            })
            .unwrap();
        waiting.sort();
        waiting
    }

    /// The next message the client was sent, which has to refuse `request_id` with
    /// `invalid-mining-job-token`.
    fn assert_refused_for_its_token(
        client_inbox: &Receiver<JobDeclarationMessage>,
        request_id: RequestId,
    ) {
        match client_inbox.try_recv().unwrap().0 {
            JobDeclarationOwned::DeclareMiningJobError(error) => {
                assert_eq!(error.request_id, request_id);
                assert_eq!(error.error_code.as_str(), "invalid-mining-job-token");
            }
            other => panic!("expected DeclareMiningJobError, got {other:?}"),
        }
    }

    // A token backs one declaration. While that one waits for transactions, neither its token
    // nor its request id starts another, and it goes on waiting with its token.
    #[tokio::test]
    async fn a_declaration_that_waits_keeps_its_token_and_request_id_to_itself() {
        let (mut jd, engine, client_inbox) = job_declarator_missing_transactions().await;
        let token = jd.token_manager.allocate(0, "farm_01".to_string());
        let other_token = jd.token_manager.allocate(0, "farm_02".to_string());

        jd.handle_declare_mining_job(Some(0), declaration(1, token), None)
            .await
            .unwrap();
        assert!(matches!(
            client_inbox.try_recv().unwrap().0,
            JobDeclarationOwned::ProvideMissingTransactions(m) if m.request_id == 1
        ));

        // The same token under another request id, the same token and request id again, and
        // another token under the same request id.
        for (request_id, token) in [(2, token), (1, token), (1, other_token)] {
            jd.handle_declare_mining_job(Some(0), declaration(request_id, token), None)
                .await
                .unwrap();
            assert_refused_for_its_token(&client_inbox, request_id);
        }
        assert_eq!(waiting(&jd), [1]);
        assert_eq!(
            engine
                .handle_declare_mining_job_calls
                .load(Ordering::SeqCst),
            1,
            "a refused declaration must not reach the validator"
        );
        assert!(jd.token_manager.claim_for_declaration(token, 0, 1));

        // The token that was refused for its request id is not spent.
        jd.handle_declare_mining_job(Some(0), declaration(3, other_token), None)
            .await
            .unwrap();
        assert_eq!(waiting(&jd), [1, 3]);
    }

    // A declaration whose token is gone by the time its transactions arrive is refused without
    // being validated again.
    #[tokio::test]
    async fn a_waiting_declaration_is_not_validated_again_without_its_token() {
        let (mut jd, engine, client_inbox) = job_declarator_missing_transactions().await;
        let token = jd.token_manager.allocate(0, "farm_01".to_string());
        jd.handle_declare_mining_job(Some(0), declaration(1, token), None)
            .await
            .unwrap();
        client_inbox.try_recv().unwrap();

        jd.token_manager.deallocate(token);
        let answer = ProvideMissingTransactionsSuccessOwned {
            request_id: 1,
            transaction_list: Vec::new().try_into().unwrap(),
        };
        jd.handle_provide_missing_transactions_success(Some(0), answer, None)
            .await
            .unwrap();

        assert_refused_for_its_token(&client_inbox, 1);
        assert!(waiting(&jd).is_empty());
        assert_eq!(
            engine
                .handle_declare_mining_job_calls
                .load(Ordering::SeqCst),
            1
        );
    }

    // The validator keeps an accepted declaration for its active token to resolve to. When that
    // token gives its place to a newer one, the validator is told to drop the declaration.
    #[tokio::test]
    async fn the_validator_drops_the_job_of_a_replaced_active_token() {
        let engine = Arc::new(CountingEngine::default());
        let mut jd = new_test_job_declarator(engine.clone()).await;
        let (client_sender, _client_inbox) = unbounded();
        jd.job_declarator_io
            .downstream_client_senders
            .insert(0, client_sender);
        jd.downstream_clients.insert(0, Downstream::disconnected(0));

        let mut tokens = Vec::new();
        for request_id in 0..=MAX_TOKENS_PER_DOWNSTREAM as u32 {
            let token = jd.token_manager.allocate(0, String::new());
            jd.handle_declare_mining_job(Some(0), declaration(request_id, token), None)
                .await
                .unwrap();
            tokens.push(token);
            // So that the next one is activated later, whatever the clock's resolution.
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*engine.forgotten_jobs.lock().unwrap(), [tokens[0]]);
    }

    // The same goes for a declaration the validator accepted whose token cannot be activated,
    // here because it went while the validator was at work: it is refused, and dropped.
    #[tokio::test]
    async fn the_validator_drops_a_job_whose_token_cannot_be_activated() {
        let engine = Arc::new(CountingEngine {
            declaration_gate: Some(tokio::sync::Semaphore::new(0)),
            ..Default::default()
        });
        let jd = new_test_job_declarator(engine.clone()).await;
        let (client_sender, client_inbox) = unbounded();
        jd.job_declarator_io
            .downstream_client_senders
            .insert(0, client_sender);
        jd.downstream_clients.insert(0, Downstream::disconnected(0));
        let token = jd.token_manager.allocate(0, String::new());

        let mut declaring = jd.clone();
        let declared = tokio::spawn(async move {
            declaring
                .handle_declare_mining_job(Some(0), declaration(1, token), None)
                .await
        });
        // Once the declaration is with the validator, which waits at its gate.
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine
                .handle_declare_mining_job_calls
                .load(Ordering::SeqCst)
                == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the declaration never reached the validator");
        jd.token_manager.deallocate(token);
        engine.declaration_gate.as_ref().unwrap().add_permits(1);
        declared.await.unwrap().unwrap();

        assert_refused_for_its_token(&client_inbox, 1);
        assert_eq!(*engine.forgotten_jobs.lock().unwrap(), [token]);
    }

    // A declaration that waited for transactions and is not accepted at another chain tip than
    // it was first validated at ends there, with `stale-chain-tip`, whatever the validator found.
    #[tokio::test]
    async fn a_waiting_declaration_not_accepted_at_another_tip_is_refused_as_stale() {
        let (mut jd, engine, client_inbox) = job_declarator_missing_transactions().await;
        *engine.prev_hash.lock().unwrap() = Some(BlockHash::from_byte_array([1; 32]));
        let token = jd.token_manager.allocate(0, "farm_01".to_string());
        jd.handle_declare_mining_job(Some(0), declaration(1, token), None)
            .await
            .unwrap();
        client_inbox.try_recv().unwrap();

        *engine.prev_hash.lock().unwrap() = Some(BlockHash::from_byte_array([2; 32]));
        let answer = ProvideMissingTransactionsSuccessOwned {
            request_id: 1,
            transaction_list: Vec::new().try_into().unwrap(),
        };
        jd.handle_provide_missing_transactions_success(Some(0), answer, None)
            .await
            .unwrap();

        match client_inbox.try_recv().unwrap().0 {
            JobDeclarationOwned::DeclareMiningJobError(error) => {
                assert_eq!(error.request_id, 1);
                assert_eq!(error.error_code.as_str(), "stale-chain-tip");
            }
            other => panic!("expected DeclareMiningJobError, got {other:?}"),
        }
        assert!(waiting(&jd).is_empty());
        assert!(!jd.token_manager.claim_for_declaration(token, 0, 1));
    }

    // Shutdown lets a declaration that is waiting for the validator finish: its answer is handed
    // to the client's downstream, and the loop exits right after.
    #[tokio::test]
    async fn shutdown_lets_a_waiting_declaration_finish() {
        let engine = Arc::new(CountingEngine {
            declaration_gate: Some(tokio::sync::Semaphore::new(0)),
            ..Default::default()
        });
        let jd = new_test_job_declarator(engine.clone()).await;
        let token = jd.token_manager.allocate(0, "farm_01".to_string());
        let (client_sender, client_inbox) = unbounded();
        jd.job_declarator_io
            .downstream_client_senders
            .insert(0, client_sender);
        jd.downstream_clients.insert(0, Downstream::disconnected(0));

        let cancellation_token = CancellationToken::new();
        let task_manager = Arc::new(TaskManager::default());
        jd.clone()
            .start(cancellation_token.clone(), task_manager.clone())
            .await
            .unwrap();

        let declaration = DeclareMiningJobOwned {
            request_id: 7,
            mining_job_token: token.to_le_bytes().to_vec().try_into().unwrap(),
            version: 0,
            coinbase_tx_prefix: Vec::<u8>::new().try_into().unwrap(),
            coinbase_tx_suffix: Vec::<u8>::new().try_into().unwrap(),
            wtxid_list: Vec::new().try_into().unwrap(),
            excess_data: Vec::<u8>::new().try_into().unwrap(),
        };
        let to_job_declarator = &jd.job_declarator_io.job_declarator_sender;
        to_job_declarator
            .send((
                0,
                JobDeclarationOwned::DeclareMiningJob(declaration),
                None,
                Instant::now(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !to_job_declarator.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never took the message off its queue");
        cancellation_token.cancel();
        jd.shutdown();
        tokio::time::sleep(Duration::from_millis(100)).await;

        engine.declaration_gate.as_ref().unwrap().add_permits(1);
        let wait = Duration::from_secs(5);
        let (answer, _) = tokio::time::timeout(wait, client_inbox.recv())
            .await
            .expect("the declaration taken off the queue was never answered")
            .unwrap();
        assert!(matches!(
            answer,
            JobDeclarationOwned::DeclareMiningJobSuccess(m) if m.request_id == 7
        ));
        assert!(
            task_manager.join_or_abort(wait).await,
            "the loop did not exit after shutdown"
        );
        assert!(client_inbox.is_empty());
    }

    // An error that asks for shutdown stops the whole server, not just the message loop: here
    // the loop's own channel is closed under it.
    #[tokio::test]
    async fn an_error_that_asks_for_shutdown_cancels_the_server() {
        let jd = new_test_job_declarator(Arc::new(CountingEngine::default())).await;
        let cancellation_token = CancellationToken::new();
        jd.clone()
            .start(cancellation_token.clone(), Arc::new(TaskManager::default()))
            .await
            .unwrap();

        jd.job_declarator_io.job_declarator_sender.close();

        tokio::time::timeout(Duration::from_secs(5), cancellation_token.cancelled())
            .await
            .expect("the server was not told to shut down");
    }

    // A client that disconnects while the validator is at work on its declaration is torn
    // down once the declaration has been handled to the end, so the teardown takes everything
    // the declaration brought: no token, no waiting declaration and no validator state is left
    // for a client that is gone. What the client still had queued is dropped without
    // being handled, and asking for the teardown again does nothing.
    #[tokio::test]
    async fn a_client_is_torn_down_after_its_declaration_in_flight() {
        let engine = Arc::new(CountingEngine {
            declaration_gate: Some(tokio::sync::Semaphore::new(0)),
            ..Default::default()
        });
        let jd = new_test_job_declarator(engine.clone()).await;
        let (client_sender, client_inbox) = unbounded();
        jd.job_declarator_io
            .downstream_client_senders
            .insert(0, client_sender);
        jd.downstream_clients.insert(0, Downstream::disconnected(0));
        let token = jd.token_manager.allocate(0, "farm_01".to_string());
        jd.clone()
            .start(CancellationToken::new(), Arc::new(TaskManager::default()))
            .await
            .unwrap();

        let wait = Duration::from_secs(5);
        let to_job_declarator = &jd.job_declarator_io.job_declarator_sender;
        let send = |message| to_job_declarator.try_send((0, message, None, Instant::now()));
        send(JobDeclarationOwned::DeclareMiningJob(declaration(1, token))).unwrap();
        tokio::time::timeout(wait, async {
            while engine.declarations_in_flight.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the declaration never reached the validator");

        // The client exits, leaving a request queued behind its declaration.
        send(JobDeclarationOwned::AllocateMiningJobToken(
            AllocateMiningJobTokenOwned {
                user_identifier: "farm_01".to_string().try_into().unwrap(),
                request_id: 2,
            },
        ))
        .unwrap();
        let disconnect = &jd.job_declarator_io.disconnect_sender;
        jd.request_teardown(0);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(jd.downstream_clients.contains_key(&0));
        assert!(engine.cleanups.lock().unwrap().is_empty());

        engine.declaration_gate.as_ref().unwrap().add_permits(1);
        jd.request_teardown(0);
        tokio::time::timeout(wait, async {
            while !(to_job_declarator.is_empty() && disconnect.is_empty()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never got through its queues");
        // The loop took the last message off its queue, and is told once more: by the time that
        // request is gone too, the message has been handled.
        jd.request_teardown(0);
        tokio::time::timeout(wait, async {
            while !disconnect.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop never got through its queues");

        assert!(!jd.downstream_clients.contains_key(&0));
        assert_eq!(*engine.cleanups.lock().unwrap(), [(0, false)]);
        // The declaration was accepted and answered, and its active token went with the
        // client. The queued request was never answered, and no token was allocated for it.
        let (answer, _) = client_inbox.try_recv().unwrap();
        let JobDeclarationOwned::DeclareMiningJobSuccess(success) = answer else {
            panic!("expected DeclareMiningJobSuccess, got {answer:?}");
        };
        let active_token =
            JdToken::from_le_bytes(success.new_mining_job_token.try_as_array().unwrap());
        assert!(jd.token_manager.spend(active_token, "farm_01").is_none());
        assert!(client_inbox.is_empty());
        assert_eq!(jd.token_manager.token_count(), 0);
    }
}
