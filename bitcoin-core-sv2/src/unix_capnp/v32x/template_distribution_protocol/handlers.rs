//! Handlers for Bitcoin Core v32.x Sv2 Template Distribution Protocol via capnp over UNIX socket.

use crate::unix_capnp::v32x::template_distribution_protocol::{
    BitcoinCoreSv2TDP, error::BitcoinCoreSv2TDPError,
};
use stratum_core::{
    parsers_sv2::TemplateDistributionOwned,
    template_distribution_sv2::{
        CoinbaseOutputConstraintsOwned, ERROR_CODE_REQUEST_TRANSACTION_DATA_STALE_TEMPLATE_ID,
        ERROR_CODE_REQUEST_TRANSACTION_DATA_TEMPLATE_ID_NOT_FOUND,
        RequestTransactionDataErrorOwned, RequestTransactionDataOwned, SubmitSolutionOwned,
    },
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

impl BitcoinCoreSv2TDP {
    pub(crate) async fn handle_coinbase_output_constraints(
        &mut self,
        coinbase_output_constraints: CoinbaseOutputConstraintsOwned,
    ) -> Result<(), BitcoinCoreSv2TDPError> {
        debug!("handle_coinbase_output_constraints() called");

        // Break the loop in monitor_ipc_templates() and spawn a new one after bootstrapping the
        // new template IPC client. We no longer care about templates created under previous
        // constraints for future template monitoring.
        debug!("Cancelling template_ipc_client_cancellation_token");
        self.template_ipc_client_cancellation_token.cancel();

        // Wait for the old monitor_ipc_templates task to finish before bootstrapping a new
        // template IPC client.
        //
        // This keeps template monitoring scoped to one coinbase-output constraint set at a time:
        // the old monitor interrupts its own in-flight waitNext request and exits before the
        // replacement client is published and monitored.
        debug!("Waiting for current monitor_ipc_templates() task to finish");
        let handle = self.monitor_ipc_templates_handle.borrow_mut().take();
        #[allow(clippy::collapsible_if)]
        if let Some(handle) = handle {
            if let Err(e) = handle.await {
                error!("monitor_ipc_templates task panicked: {:?}", e);
                return Err(BitcoinCoreSv2TDPError::FailedToWaitForMonitorIpcTemplatesTask);
            }
        }

        self.retire_all_templates();

        self.template_ipc_client_cancellation_token = CancellationToken::new();
        debug!("Created new template_ipc_client_cancellation_token");

        debug!("Bootstrapping new template IPC client with new constraints");
        self.bootstrap_template_ipc_client_from_coinbase_output_constraints(
            coinbase_output_constraints,
        )
        .await
        .map_err(|e| {
            error!("Failed to bootstrap new template IPC client: {:?}", e);
            e
        })?;

        debug!("Spawning new monitor_ipc_templates() task");
        self.monitor_ipc_templates();

        Ok(())
    }

    pub(crate) async fn handle_request_transaction_data(
        &self,
        request_transaction_data: RequestTransactionDataOwned,
    ) -> Result<(), BitcoinCoreSv2TDPError> {
        debug!(
            "handle_request_transaction_data() called for template_id: {}",
            request_transaction_data.template_id
        );

        // One lookup decides the answer. A template no longer held was destroyed or never
        // published; one carrying a retirement deadline is superseded and must not answer a new
        // request; anything else is current.
        let template_data = match self.template_data_for(request_transaction_data.template_id) {
            None => Err(ERROR_CODE_REQUEST_TRANSACTION_DATA_TEMPLATE_ID_NOT_FOUND),
            Some(template_data) if template_data.get_retire_at().is_some() => {
                Err(ERROR_CODE_REQUEST_TRANSACTION_DATA_STALE_TEMPLATE_ID)
            }
            Some(template_data) => Ok(template_data),
        };

        let response_message = match template_data {
            Ok(template_data) => {
                debug!(
                    "Template {} found, sending success response",
                    request_transaction_data.template_id
                );

                let request_transaction_data_success = match template_data
                    .get_request_transaction_data_success_message(self.thread_map.clone())
                    .await
                {
                    Ok(request_transaction_data_success) => request_transaction_data_success,
                    Err(e) => {
                        error!("Failed to fetch template tx data: {:?}", e);
                        return Err(BitcoinCoreSv2TDPError::FailedToFetchTemplateTxData);
                    }
                };
                TemplateDistributionOwned::RequestTransactionDataSuccess(
                    request_transaction_data_success,
                )
            }
            Err(error_code) => {
                debug!(
                    "Template {} answered with {}, sending error response",
                    request_transaction_data.template_id, error_code
                );
                TemplateDistributionOwned::RequestTransactionDataError(
                    RequestTransactionDataErrorOwned {
                        template_id: request_transaction_data.template_id,
                        error_code: error_code
                            .to_string()
                            .try_into()
                            .expect("error code must be valid string"),
                    },
                )
            }
        };

        if let Err(e) = self.outgoing_messages.send(response_message).await {
            error!("Failed to send message: {:?}", e);
            return Err(BitcoinCoreSv2TDPError::FailedToSendRequestTransactionDataResponseMessage);
        }

        Ok(())
    }

    pub(crate) async fn handle_submit_solution(
        &self,
        submit_solution: SubmitSolutionOwned,
    ) -> Result<(), BitcoinCoreSv2TDPError> {
        debug!(
            "handle_submit_solution() called for template_id: {}",
            submit_solution.template_id
        );
        // Deliberately not gated on retirement: a superseded template is still a valid block until
        // it is destroyed, and a downstream a few jobs behind may yet find a solution on one.
        // Whether the block is still worth anything is left to Bitcoin Core.
        let Some(template_data) = self.template_data_for(submit_solution.template_id) else {
            error!(
                "Template data not found for template id: {}",
                submit_solution.template_id
            );
            debug!(
                "Available template IDs: future={:?}, retained={:?}",
                self.future_template
                    .borrow()
                    .as_ref()
                    .map(|template_data| template_data.get_template_id()),
                self.retained_templates.borrow().keys().collect::<Vec<_>>()
            );
            return Err(BitcoinCoreSv2TDPError::TemplateNotFound);
        };
        debug!("Found template data for solution submission");

        let solution_block_dir = self
            .unix_socket_path
            .parent()
            .expect("unix_socket_path must have a parent");

        // Archiving creates this directory itself, after Bitcoin Core accepts the block, so a
        // directory that cannot be created never holds back a solution.
        let solutions_dir = solution_block_dir.join("solutions");

        debug!("Submitting solution to Bitcoin Core");
        match template_data
            .submit_solution(
                submit_solution,
                self.thread_ipc_client.clone(),
                self.thread_map.clone(),
                &solutions_dir,
                self.global_cancellation_token.clone(),
            )
            .await
        {
            Ok(_) => {
                debug!("Solution submitted successfully");
                Ok(())
            }
            Err(e) => {
                error!("Failed to submit solution: {:?}", e);
                Err(BitcoinCoreSv2TDPError::FailedToSubmitSolution)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unix_capnp::v32x::template_distribution_protocol::template_data::TemplateData;
    use bitcoin_capnp_types_v32::{
        capnp, capnp_rpc,
        mining_capnp::{block_template, mining},
        proxy_capnp::{thread, thread_map},
    };
    use std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        future::{Future, ready},
        path::{Path, PathBuf},
        rc::Rc,
        sync::atomic::AtomicU64,
        time::Duration,
    };
    use stratum_core::bitcoin::{
        Amount, Block, BlockHash, CompactTarget, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
        TxMerkleNode, TxOut, Witness,
        absolute::LockTime,
        block::{Header, Version},
        consensus::serialize,
        hashes::Hash,
        transaction::Version as TransactionVersion,
    };

    const TEMPLATE_ID: u64 = 1;

    // Stands in for the block template Bitcoin Core hands out: it accepts every solution, counts
    // them, and serves `block` when asked for the template's block.
    struct AcceptingTemplate {
        submitted: Rc<Cell<usize>>,
        block: Vec<u8>,
    }

    impl block_template::Server for AcceptingTemplate {
        fn submit_solution(
            self: capnp::capability::Rc<Self>,
            _: block_template::SubmitSolutionParams,
            mut results: block_template::SubmitSolutionResults,
        ) -> impl Future<Output = Result<(), capnp::Error>> + 'static {
            self.submitted.set(self.submitted.get() + 1);
            results.get().set_result(true);
            ready(Ok(()))
        }

        fn get_block(
            self: capnp::capability::Rc<Self>,
            _: block_template::GetBlockParams,
            mut results: block_template::GetBlockResults,
        ) -> impl Future<Output = Result<(), capnp::Error>> + 'static {
            results.get().set_result(&self.block);
            ready(Ok(()))
        }
    }

    struct Threads;

    impl thread_map::Server for Threads {
        fn make_thread(
            self: capnp::capability::Rc<Self>,
            _: thread_map::MakeThreadParams,
            mut results: thread_map::MakeThreadResults,
        ) -> impl Future<Output = Result<(), capnp::Error>> + 'static {
            results.get().set_result(capnp_rpc::new_client(Unused));
            ready(Ok(()))
        }
    }

    struct Unused;
    impl thread::Server for Unused {}
    impl mining::Server for Unused {}

    fn coinbase_tx() -> Transaction {
        Transaction {
            version: TransactionVersion::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::from_bytes(vec![0x51]),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::new(),
            }],
        }
    }

    fn header() -> Header {
        Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1_700_000_000,
            // regtest difficulty, so `SOLUTION_NONCE` below meets it
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        }
    }

    // A nonce whose header, with `coinbase_tx()` as the only transaction, meets `header().bits`.
    const SOLUTION_NONCE: u32 = 0;

    // A fresh directory holding the IPC socket path, removed again on drop.
    struct SocketDir(PathBuf);

    impl SocketDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "bitcoin-core-sv2-v32x-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn solutions(&self) -> PathBuf {
            self.0.join("solutions")
        }
    }

    impl Drop for SocketDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tdp(socket_dir: &Path, submitted: Rc<Cell<usize>>) -> BitcoinCoreSv2TDP {
        let block = Block {
            header: header(),
            txdata: vec![coinbase_tx()],
        };
        let template = TemplateData::new(
            TEMPLATE_ID,
            header(),
            coinbase_tx(),
            0,
            vec![],
            capnp_rpc::new_client(AcceptingTemplate {
                submitted,
                block: serialize(&block),
            }),
        );
        let (_incoming_sender, incoming_messages) = async_channel::unbounded();
        let (outgoing_messages, _outgoing_receiver) = async_channel::unbounded();
        BitcoinCoreSv2TDP {
            fee_threshold: 0,
            min_interval: 0,
            thread_map: capnp_rpc::new_client(Threads),
            thread_ipc_client: capnp_rpc::new_client(Unused),
            mining_ipc_client: capnp_rpc::new_client(Unused),
            monitor_ipc_templates_handle: Rc::new(RefCell::new(None)),
            current_template_ipc_client: Rc::new(RefCell::new(None)),
            current_prev_hash: Rc::new(RefCell::new(None)),
            retained_templates: Rc::new(RefCell::new(HashMap::from([(TEMPLATE_ID, template)]))),
            future_template: Rc::new(RefCell::new(None)),
            max_same_tip_templates: 1,
            template_id_factory: Rc::new(AtomicU64::new(TEMPLATE_ID + 1)),
            incoming_messages,
            outgoing_messages,
            global_cancellation_token: CancellationToken::new(),
            template_ipc_client_cancellation_token: CancellationToken::new(),
            last_sent_template_instant: None,
            unix_socket_path: socket_dir.join("node.sock"),
        }
    }

    fn solution() -> SubmitSolutionOwned {
        SubmitSolutionOwned {
            template_id: TEMPLATE_ID,
            version: header().version.to_consensus() as u32,
            ntime: header().time,
            nonce: SOLUTION_NONCE,
            coinbase_tx: serialize(&coinbase_tx()).try_into().unwrap(),
        }
    }

    // Submits `solution()` and returns how many solutions reached Bitcoin Core.
    async fn submit(socket_dir: &Path) -> usize {
        let submitted = Rc::new(Cell::new(0));
        let tdp = tdp(socket_dir, submitted.clone());
        tokio::task::LocalSet::new()
            .run_until(async {
                tdp.handle_submit_solution(solution())
                    .await
                    .expect("the solution must be submitted");
            })
            .await;
        submitted.get()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn solution_is_submitted_when_solutions_is_a_dangling_symlink() {
        let socket_dir = SocketDir::new("dangling");
        std::os::unix::fs::symlink(socket_dir.0.join("missing"), socket_dir.solutions()).unwrap();

        assert_eq!(submit(&socket_dir.0).await, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn solution_is_submitted_when_the_socket_dir_is_read_only() {
        use std::os::unix::fs::PermissionsExt;

        let socket_dir = SocketDir::new("read-only");
        let set_mode = |mode| {
            std::fs::set_permissions(&socket_dir.0, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set_mode(0o555);

        let submitted = submit(&socket_dir.0).await;
        set_mode(0o755);
        assert_eq!(submitted, 1);
    }

    #[tokio::test]
    async fn accepted_solution_is_archived_in_a_created_solutions_dir() {
        let socket_dir = SocketDir::new("archive");
        let submitted = Rc::new(Cell::new(0));
        let tdp = tdp(&socket_dir.0, submitted.clone());

        let mut solved = header();
        solved.merkle_root = coinbase_tx().compute_txid().into();
        solved.nonce = SOLUTION_NONCE;
        let archived = socket_dir
            .solutions()
            .join(format!("{}.dat", solved.block_hash()));

        tokio::task::LocalSet::new()
            .run_until(async {
                tdp.handle_submit_solution(solution()).await.unwrap();
                // archiving runs in a task of its own once Bitcoin Core accepts the solution
                for _ in 0..100 {
                    if archived.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;

        assert_eq!(submitted.get(), 1);
        assert!(archived.is_file(), "{} was not written", archived.display());
    }
}
