use crate::{
    error,
    error::JDSError,
    job_declarator::{
        JobDeclarationMessage, JobDeclarator, MAX_PENDING_DECLARATIONS_PER_DOWNSTREAM,
        downstream::{PendingDeclareMiningJob, take_pending_at_other_tips},
        job_validation::DeclareMiningJobResult,
    },
};
use async_channel::Sender;
use std::time::Instant;
use stratum_apps::{
    stratum_core::{
        bitcoin::{Amount, BlockHash, TxOut, consensus},
        handlers_sv2::HandleJobDeclarationMessagesFromClientOwnedAsync,
        job_declaration_sv2::{
            AllocateMiningJobTokenOwned, AllocateMiningJobTokenSuccessOwned,
            DeclareMiningJobErrorOwned, DeclareMiningJobOwned, DeclareMiningJobSuccessOwned,
            ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
            ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            ERROR_CODE_DECLARE_MINING_JOB_MISSING_TXS,
            ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP, ProvideMissingTransactionsOwned,
            ProvideMissingTransactionsSuccessOwned, PushSolutionOwned,
        },
        parsers_sv2::{JobDeclarationOwned, Tlv},
    },
    utils::types::JdToken,
};
use tracing::{info, warn};

#[cfg_attr(not(test), hotpath::measure_all)]
impl HandleJobDeclarationMessagesFromClientOwnedAsync for JobDeclarator {
    type Error = JDSError<error::JobDeclarator>;

    fn get_negotiated_extensions_with_client(
        &self,
        client_id: Option<usize>,
    ) -> Result<Vec<u16>, Self::Error> {
        // Shutdown: client_id is always Some (set by handle_message_from_downstream); None
        // indicates a bug.
        let client_id =
            client_id.ok_or_else(|| JDSError::shutdown(error::JDSErrorKind::ClientNotFound(0)))?;
        // Disconnect: the client is gone, which only shutdown does while its message is
        // handled.
        let Some(negotiated_extensions) = self.downstream_clients.with(&client_id, |downstream| {
            downstream
                .negotiated_extensions
                .get()
                .map_err(JDSError::shutdown)
        }) else {
            return Err(JDSError::disconnect(
                error::JDSErrorKind::ClientNotFound(client_id),
                client_id,
            ));
        };
        negotiated_extensions
    }

    async fn handle_allocate_mining_job_token(
        &mut self,
        client_id: Option<usize>,
        msg: AllocateMiningJobTokenOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);
        // Shutdown: client_id is always Some; None indicates a bug.
        let client_id =
            client_id.ok_or_else(|| JDSError::shutdown(error::JDSErrorKind::ClientNotFound(0)))?;

        let user_identity = msg.user_identifier.as_str().to_string();

        let allocated_token = self.token_manager.allocate(client_id, user_identity);

        let coinbase_tx_output = TxOut {
            value: Amount::from_sat(0), // spec says we must set the value to 0
            script_pubkey: self.coinbase_reward_script.script_pubkey(),
        };

        // spec says we must use a CompactSize encoded array, even if there's only one output
        let coinbase_tx_outputs: Vec<TxOut> = vec![coinbase_tx_output];
        let serialized_coinbase_tx_outputs = consensus::serialize(&coinbase_tx_outputs);

        // response message
        let allocate_mining_job_token_success = AllocateMiningJobTokenSuccessOwned {
            request_id: msg.request_id,
            mining_job_token: allocated_token
                .to_le_bytes()
                .to_vec()
                .try_into()
                .expect("must always be valid B0_255"),
            coinbase_outputs: serialized_coinbase_tx_outputs
                .try_into()
                .expect("must always be valid B0_64K"),
        };

        let client_sender = self
            .job_declarator_io
            .downstream_client_senders
            .with(&client_id, |sender| sender.clone())
            .ok_or_else(|| {
                error::JDSError::disconnect(
                    error::JDSErrorKind::ClientSenderNotFound(client_id),
                    client_id,
                )
            })?;
        client_sender
            .send((
                JobDeclarationOwned::AllocateMiningJobTokenSuccess(
                    allocate_mining_job_token_success,
                ),
                None,
            ))
            .await
            .map_err(|e| error::JDSError::disconnect(e, client_id))?;

        Ok(())
    }

    async fn handle_declare_mining_job(
        &mut self,
        client_id: Option<usize>,
        msg: DeclareMiningJobOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);
        // Shutdown: client_id is always Some; None indicates a bug.
        let client_id =
            client_id.ok_or_else(|| JDSError::shutdown(error::JDSErrorKind::ClientNotFound(0)))?;

        let client_sender = self
            .job_declarator_io
            .downstream_client_senders
            .with(&client_id, |sender| sender.clone())
            .ok_or_else(|| {
                error::JDSError::disconnect(
                    error::JDSErrorKind::ClientSenderNotFound(client_id),
                    client_id,
                )
            })?;

        // can we parse `DeclareMiningJob.mining_job_token` into a `JdToken`?
        let token: JdToken = match msg.mining_job_token.try_as_array::<8>() {
            Ok(token_bytes) => u64::from_le_bytes(token_bytes),
            Err(_) => {
                // Send DeclareMiningJobError back to client
                let error_message = DeclareMiningJobErrorOwned {
                    request_id: msg.request_id,
                    error_code: ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN
                        .as_bytes()
                        .to_vec()
                        .try_into()
                        .expect("error code must be valid B0_255"),
                    error_details: Vec::new().try_into().map_err(error::JDSError::shutdown)?,
                };

                return self
                    .respond_to_declaration(
                        client_id,
                        &client_sender,
                        JobDeclarationOwned::DeclareMiningJobError(error_message),
                        0,
                        self.message_received_at,
                    )
                    .await;
            }
        };

        // Was `DeclareMiningJob.mining_job_token` allocated for this client, and is this the
        // one declaration made with it? A declaration waits for transactions under its request
        // id, so one that is waiting is not declared again either, with any token. The
        // declaration already waiting, and its token, stay as they are.
        let request_id_waiting = self
            .downstream_clients
            .with(&client_id, |downstream| {
                downstream
                    .pending_declare_mining_jobs
                    .contains_key(&msg.request_id)
            })
            .unwrap_or(false);
        if request_id_waiting
            || !self
                .token_manager
                .claim_for_declaration(token, client_id, msg.request_id)
        {
            // Send DeclareMiningJobError back to client
            let error_message = DeclareMiningJobErrorOwned {
                request_id: msg.request_id,
                error_code: ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN
                    .as_bytes()
                    .to_vec()
                    .try_into()
                    .expect("error code must be valid B0_255"),
                error_details: Vec::new().try_into().map_err(error::JDSError::shutdown)?,
            };
            return self
                .respond_to_declaration(
                    client_id,
                    &client_sender,
                    JobDeclarationOwned::DeclareMiningJobError(error_message),
                    0,
                    self.message_received_at,
                )
                .await;
        }

        // validate job
        let result = self
            .job_validator
            .handle_declare_mining_job(
                client_id,
                msg.clone(),
                None,
                &self.coinbase_reward_script.script_pubkey(),
            )
            .await;
        // Read once, so what this answer is tagged with and what the waiting declarations are
        // compared against below are the same tip.
        let latest_prev_hash = self.job_validator.latest_prev_hash();
        let response = match result {
            // if job is valid, activate token and return DeclareMiningJobSuccess
            DeclareMiningJobResult::Success => match self.activate_accepted(client_id, token) {
                Some(activated_token) => {
                    let declare_mining_job_success = DeclareMiningJobSuccessOwned {
                        request_id: msg.request_id,
                        new_mining_job_token: activated_token
                            .to_le_bytes()
                            .to_vec()
                            .try_into()
                            .expect("must always be valid B0_255"),
                    };
                    JobDeclarationOwned::DeclareMiningJobSuccess(declare_mining_job_success)
                }
                None => {
                    let declare_mining_job_error = DeclareMiningJobErrorOwned {
                        request_id: msg.request_id,
                        error_code: ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN
                            .as_bytes()
                            .to_vec()
                            .try_into()
                            .expect("error code string must be valid B0_255"),
                        error_details: Vec::new()
                            .try_into()
                            .expect("empty array must be valid B0_64K"),
                    };
                    JobDeclarationOwned::DeclareMiningJobError(declare_mining_job_error)
                }
            },
            // if job is invalid, return DeclareMiningJobError
            DeclareMiningJobResult::Error(error) => {
                // make sure we clean up the allocated token
                self.token_manager.deallocate(token);

                let declare_mining_job_error = DeclareMiningJobErrorOwned {
                    request_id: msg.request_id,
                    error_code: error
                        .as_bytes()
                        .to_vec()
                        .try_into()
                        .expect("error code string must be valid B0_255"),
                    error_details: Vec::new()
                        .try_into()
                        .expect("empty array must be valid B0_64K"),
                };
                JobDeclarationOwned::DeclareMiningJobError(declare_mining_job_error)
            }
            // if missing transactions, add to pending declare mining jobs and return
            // ProvideMissingTransactions
            DeclareMiningJobResult::MissingTransactions(missing_wtxids) => {
                let (pending, unknown_tx_position_list) = PendingDeclareMiningJob::new(
                    msg.clone(),
                    &missing_wtxids,
                    latest_prev_hash,
                    self.message_received_at,
                );

                // Disconnect: the client is gone, which only shutdown does while its
                // message is handled.
                self.downstream_clients
                    .with(&client_id, |downstream| {
                        downstream
                            .pending_declare_mining_jobs
                            .insert(msg.request_id, pending);
                    })
                    .ok_or_else(|| {
                        JDSError::disconnect(
                            error::JDSErrorKind::ClientNotFound(client_id),
                            client_id,
                        )
                    })?;

                let provide_missing_transactions = ProvideMissingTransactionsOwned {
                    request_id: msg.request_id,
                    unknown_tx_position_list: unknown_tx_position_list
                        .try_into()
                        .map_err(error::JDSError::shutdown)?,
                };
                JobDeclarationOwned::ProvideMissingTransactions(provide_missing_transactions)
            }
        };

        self.refuse_pending_declarations_at_other_tips(client_id, latest_prev_hash, &client_sender)
            .await?;
        // Counted here, where this declaration has joined the ones waiting and those left from
        // another tip are gone. Disconnecting the client drops what it has waiting, and its
        // tokens.
        let waiting = self
            .downstream_clients
            .with(&client_id, |downstream| {
                downstream.pending_declare_mining_jobs.len()
            })
            .unwrap_or(0);
        if waiting > MAX_PENDING_DECLARATIONS_PER_DOWNSTREAM {
            return Err(JDSError::disconnect(
                error::JDSErrorKind::TooManyPendingDeclarations(client_id),
                client_id,
            ));
        }
        self.respond_to_declaration(
            client_id,
            &client_sender,
            response,
            0,
            self.message_received_at,
        )
        .await
    }

    async fn handle_provide_missing_transactions_success(
        &mut self,
        client_id: Option<usize>,
        msg: ProvideMissingTransactionsSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);
        // Shutdown: client_id is always Some; None indicates a bug.
        let client_id =
            client_id.ok_or_else(|| JDSError::shutdown(error::JDSErrorKind::ClientNotFound(0)))?;

        let client_sender = self
            .job_declarator_io
            .downstream_client_senders
            .with(&client_id, |sender| sender.clone())
            .ok_or_else(|| {
                error::JDSError::disconnect(
                    error::JDSErrorKind::ClientSenderNotFound(client_id),
                    client_id,
                )
            })?;

        // Disconnect: the client is gone, which only shutdown does while its message is
        // handled.
        let maybe_pending_declare_mining_job = self
            .downstream_clients
            .with(&client_id, |downstream| {
                downstream
                    .pending_declare_mining_jobs
                    .remove(&msg.request_id)
            })
            .ok_or_else(|| {
                JDSError::disconnect(error::JDSErrorKind::ClientNotFound(client_id), client_id)
            })?;

        let mut pending = match maybe_pending_declare_mining_job {
            Some((_, pending)) => pending,
            None => {
                return Err(error::JDSError::log(
                    error::JDSErrorKind::PendingDeclareMiningJobNotFound(msg.request_id),
                ));
            }
        };

        let pending_declare_mining_job_token: JdToken = pending.token();
        let (rounds, received_at) = (pending.rounds(), pending.inserted_at);

        // The token may have expired while the declaration waited, or given its place to a
        // newer one of the client's. Without the token there is nothing to activate, so the
        // declaration is not validated again.
        if !self.token_manager.claim_for_declaration(
            pending_declare_mining_job_token,
            client_id,
            msg.request_id,
        ) {
            let refusal = self.refuse_declaration(
                msg.request_id,
                pending_declare_mining_job_token,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN,
            );
            return self
                .respond_to_declaration(client_id, &client_sender, refusal, rounds, received_at)
                .await;
        }

        // The validator gets everything the client has supplied for this declaration, this
        // answer included, since a round only asks for what the node did not hold on the round
        // before. An answer with more transactions than the declaration lists, or more bytes
        // than a block holds, is rejected here, before it is kept.
        let transaction_count = msg.transaction_list.len();
        if !pending.supply(msg.transaction_list.into_inner()) {
            warn!(
                client_id,
                request_id = msg.request_id,
                transaction_count,
                declared = pending.declare_mining_job.wtxid_list.len(),
                "Rejecting DeclareMiningJob: more transactions supplied than declared, or more bytes than a block holds"
            );
            let refusal = self.refuse_declaration(
                msg.request_id,
                pending_declare_mining_job_token,
                ERROR_CODE_DECLARE_MINING_JOB_INVALID_JOB,
            );
            return self
                .respond_to_declaration(client_id, &client_sender, refusal, rounds, received_at)
                .await;
        }
        let supplied = pending.supplied();

        let result = self
            .job_validator
            .handle_declare_mining_job(
                client_id,
                pending.declare_mining_job.clone(),
                Some(supplied),
                &self.coinbase_reward_script.script_pubkey(),
            )
            .await;
        let latest_prev_hash = self.job_validator.latest_prev_hash();
        // Whether the chain tip moved since the declaration was first validated. A round that
        // does not accept it then ends it with `stale-chain-tip`, whatever else it found.
        let tip_moved = pending
            .prev_hash
            .is_some_and(|prev_hash| latest_prev_hash != Some(prev_hash));
        let result = if tip_moved && !matches!(result, DeclareMiningJobResult::Success) {
            DeclareMiningJobResult::Error(ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP)
        } else {
            result
        };
        let response = match result {
            // if job is valid, activate token and return DeclareMiningJobSuccess
            DeclareMiningJobResult::Success => {
                match self.activate_accepted(client_id, pending_declare_mining_job_token) {
                    Some(activated_token) => {
                        let declare_mining_job_success = DeclareMiningJobSuccessOwned {
                            request_id: msg.request_id,
                            new_mining_job_token: activated_token
                                .to_le_bytes()
                                .to_vec()
                                .try_into()
                                .expect("must always be valid B0_255"),
                        };
                        JobDeclarationOwned::DeclareMiningJobSuccess(declare_mining_job_success)
                    }
                    None => {
                        let declare_mining_job_error = DeclareMiningJobErrorOwned {
                            request_id: msg.request_id,
                            error_code: ERROR_CODE_DECLARE_MINING_JOB_INVALID_MINING_JOB_TOKEN
                                .as_bytes()
                                .to_vec()
                                .try_into()
                                .expect("error code string must be valid B0_255"),
                            error_details: Vec::new()
                                .try_into()
                                .expect("empty array must be valid B0_64K"),
                        };
                        JobDeclarationOwned::DeclareMiningJobError(declare_mining_job_error)
                    }
                }
            }
            // if job is invalid, return DeclareMiningJobError
            DeclareMiningJobResult::Error(error_code) => {
                // make sure we clean up the allocated token
                self.token_manager
                    .deallocate(pending_declare_mining_job_token);

                let declare_mining_job_error = DeclareMiningJobErrorOwned {
                    request_id: msg.request_id,
                    error_code: error_code
                        .as_bytes()
                        .to_vec()
                        .try_into()
                        .expect("error code string must be valid B0_255"),
                    error_details: Vec::new()
                        .try_into()
                        .expect("empty array must be valid B0_64K"),
                };
                JobDeclarationOwned::DeclareMiningJobError(declare_mining_job_error)
            }
            // Transactions the node held on the round before can be gone from its mempool by
            // now. Those are asked for in one more round; a transaction the client was already
            // asked for and still did not supply rejects this DeclareMiningJob instead.
            DeclareMiningJobResult::MissingTransactions(missing_wtxids) => {
                match pending.next_round(client_id, &missing_wtxids) {
                    Some(unknown_tx_position_list) => {
                        info!(
                            client_id,
                            request_id = msg.request_id,
                            transactions = unknown_tx_position_list.len(),
                            "Asking again for declared transactions the node no longer holds"
                        );
                        // Disconnect: the client is gone, which only shutdown does while
                        // its message is handled.
                        self.downstream_clients
                            .with(&client_id, |downstream| {
                                downstream
                                    .pending_declare_mining_jobs
                                    .insert(msg.request_id, pending);
                            })
                            .ok_or_else(|| {
                                JDSError::disconnect(
                                    error::JDSErrorKind::ClientNotFound(client_id),
                                    client_id,
                                )
                            })?;

                        let provide_missing_transactions = ProvideMissingTransactionsOwned {
                            request_id: msg.request_id,
                            unknown_tx_position_list: unknown_tx_position_list
                                .try_into()
                                .map_err(error::JDSError::shutdown)?,
                        };
                        JobDeclarationOwned::ProvideMissingTransactions(
                            provide_missing_transactions,
                        )
                    }
                    None => self.refuse_declaration(
                        msg.request_id,
                        pending_declare_mining_job_token,
                        ERROR_CODE_DECLARE_MINING_JOB_MISSING_TXS,
                    ),
                }
            }
        };

        self.refuse_pending_declarations_at_other_tips(client_id, latest_prev_hash, &client_sender)
            .await?;
        self.respond_to_declaration(client_id, &client_sender, response, rounds, received_at)
            .await
    }

    async fn handle_push_solution(
        &mut self,
        client_id: Option<usize>,
        msg: PushSolutionOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received: {}", msg);

        // Shutdown: client_id is always Some; None indicates a bug.
        let client_id =
            client_id.ok_or_else(|| JDSError::shutdown(error::JDSErrorKind::ClientNotFound(0)))?;

        self.job_validator
            .handle_push_solution(client_id, msg)
            .await;

        Ok(())
    }
}

impl JobDeclarator {
    /// Refuses, with `stale-chain-tip`, the declarations `client_id` left waiting on it since a
    /// chain tip other than `latest_prev_hash`, the one the validator saw last, and releases
    /// their tokens. A client that moved on to the new tip has dropped them and never answers
    /// for them, so nothing else would end them before they expire. This runs when the
    /// client's next declaration or answer is validated, so a client that sends nothing more
    /// keeps them until they expire.
    ///
    /// A declaration is tagged with the tip the JDS validated it at, since `DeclareMiningJob`
    /// carries none of its own. One first validated while the JDS's node lagged behind the
    /// client's is therefore refused here as well, though its answer could still have been
    /// accepted; `stale-chain-tip` is not fatal to SRI's JDC.
    async fn refuse_pending_declarations_at_other_tips(
        &self,
        client_id: usize,
        latest_prev_hash: Option<BlockHash>,
        client_sender: &Sender<JobDeclarationMessage>,
    ) -> Result<(), JDSError<error::JobDeclarator>> {
        let Some(latest_prev_hash) = latest_prev_hash else {
            return Ok(());
        };
        let stale = self
            .downstream_clients
            .with(&client_id, |downstream| {
                take_pending_at_other_tips(
                    &downstream.pending_declare_mining_jobs,
                    &downstream.pending_checked_at,
                    latest_prev_hash,
                )
            })
            .unwrap_or_default();
        for (request_id, token, rounds, received_at) in stale {
            warn!(
                client_id,
                request_id,
                "Refusing DeclareMiningJob: the chain tip moved while it waited on the client"
            );
            let refusal = self.refuse_declaration(
                request_id,
                token,
                ERROR_CODE_DECLARE_MINING_JOB_STALE_CHAIN_TIP,
            );
            self.respond_to_declaration(client_id, client_sender, refusal, rounds, received_at)
                .await?;
        }
        Ok(())
    }

    /// Sends the client `message`, the response to a declaration received at `received_at`.
    ///
    /// A `DeclareMiningJob.Success` or `DeclareMiningJob.Error` answers the declaration, and is
    /// logged in one line once sent: the client, the request, the outcome (`accepted`, or the
    /// error code it is refused with), how many `ProvideMissingTransactions` rounds it took, and
    /// how long it waited from the downstream receiving it to this answer. For a declaration that
    /// took rounds, that includes the time the client took to supply transactions. A
    /// `ProvideMissingTransactions` leaves the declaration waiting and logs nothing.
    async fn respond_to_declaration(
        &self,
        client_id: usize,
        client_sender: &Sender<JobDeclarationMessage>,
        message: JobDeclarationOwned,
        rounds: usize,
        received_at: Instant,
    ) -> Result<(), JDSError<error::JobDeclarator>> {
        let answer = match &message {
            JobDeclarationOwned::DeclareMiningJobSuccess(success) => {
                Some((success.request_id, "accepted".to_string()))
            }
            JobDeclarationOwned::DeclareMiningJobError(error) => {
                Some((error.request_id, error.error_code.as_str().to_string()))
            }
            _ => None,
        };
        client_sender
            .send((message, None))
            .await
            .map_err(|e| error::JDSError::disconnect(e, client_id))?;
        if let Some((request_id, outcome)) = answer {
            info!(
                client_id,
                request_id,
                outcome = %outcome,
                rounds,
                waited_ms = received_at.elapsed().as_millis(),
                "Answered DeclareMiningJob"
            );
        }
        Ok(())
    }

    /// Activates the allocated token of a declaration the validator accepted, and returns the
    /// active token. The validator keeps an accepted declaration for its active token to
    /// resolve to, so it is told of each one left without: this declaration when its token
    /// cannot be activated, and the one whose active token gave its place to the new one.
    fn activate_accepted(&self, client_id: usize, allocated_token: JdToken) -> Option<JdToken> {
        let Some(activated) = self.token_manager.activate(allocated_token, client_id) else {
            self.job_validator
                .forget_accepted_job(client_id, allocated_token);
            return None;
        };
        if let Some(replaced) = activated.replaced {
            self.job_validator.forget_accepted_job(client_id, replaced);
        }
        Some(activated.active_token)
    }

    /// Refuses a declaration the JDS does not validate again, with `error_code`, and releases
    /// its token. The caller has taken it out of the waiting declarations, and the validator
    /// keeps nothing for a declaration it has not accepted, so nothing the declaration brought
    /// outlives the answer. Returns the `DeclareMiningJob.Error` to send.
    pub(super) fn refuse_declaration(
        &self,
        request_id: u32,
        token: JdToken,
        error_code: &'static str,
    ) -> JobDeclarationOwned {
        self.token_manager.deallocate(token);
        JobDeclarationOwned::DeclareMiningJobError(DeclareMiningJobErrorOwned {
            request_id,
            error_code: error_code
                .as_bytes()
                .to_vec()
                .try_into()
                .expect("error code string must be valid B0_255"),
            error_details: Vec::new()
                .try_into()
                .expect("empty array must be valid B0_64K"),
        })
    }
}
