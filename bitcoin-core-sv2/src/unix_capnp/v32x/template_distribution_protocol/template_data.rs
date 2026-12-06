//! Template-data helpers for Bitcoin Core v32.x Sv2 Template Distribution Protocol via capnp over
//! UNIX socket.

use crate::unix_capnp::{
    STALE_TEMPLATE_GRACE_PERIOD_SECS,
    v32x::template_distribution_protocol::error::TemplateDataError,
};

use bitcoin_capnp_types::{
    mining_capnp::block_template::Client as BlockTemplateIpcClient,
    proxy_capnp::{thread::Client as ThreadIpcClient, thread_map::Client as ThreadMapIpcClient},
};
use bitcoin_capnp_types_v32 as bitcoin_capnp_types;
use std::{fs::File, io::Write, path::Path, time::Instant};
use stratum_core::bitcoin::{
    Target, Transaction, TxOut,
    block::{Block, Header, Version},
    consensus::{deserialize, serialize},
    hashes::{Hash, HashEngine, sha256d},
};

use stratum_core::{
    binary_sv2::{B016MOwned, B064KOwned, B0255Owned, Seq064KOwned, Seq0255Owned, U256Owned},
    template_distribution_sv2::{
        NewTemplateOwned, RequestTransactionDataSuccessOwned, SetNewPrevHashOwned,
        SubmitSolutionOwned,
    },
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

#[derive(Clone)]
pub struct TemplateData {
    template_id: u64,
    header: Header,
    coinbase_tx: Transaction,
    block_reward_remaining: u64,
    merkle_path: Vec<Vec<u8>>,
    template_ipc_client: BlockTemplateIpcClient,
    retire_at: Option<Instant>,
}

// impl block for public methods
impl TemplateData {
    pub fn new(
        template_id: u64,
        header: Header,
        coinbase_tx: Transaction,
        block_reward_remaining: u64,
        merkle_path: Vec<Vec<u8>>,
        template_ipc_client: BlockTemplateIpcClient,
    ) -> Self {
        Self {
            template_id,
            header,
            coinbase_tx,
            block_reward_remaining,
            merkle_path,
            template_ipc_client,
            retire_at: None,
        }
    }

    /// Marks the template unusable for new requests, and sets the instant it comes due.
    ///
    /// The marking takes effect at once, so a superseded template stops answering a new
    /// `RequestTransactionData` immediately, while the template and the Bitcoin Core capability it
    /// holds stay in place until the deadline, so a request already in flight still finds its data.
    ///
    /// A template already retired keeps the deadline it was given, so retirements that overlap in
    /// time cannot push each other's destruction back.
    pub fn retire(&mut self, retire_at: Instant) {
        if self.retire_at.is_some() {
            return;
        }

        self.retire_at = Some(retire_at);
        debug!(
            "Marked template {} stale, destroying it in {}s",
            self.template_id, STALE_TEMPLATE_GRACE_PERIOD_SECS
        );
    }

    /// Destroys the template IPC client, cleaning up the resources on the Bitcoin Core side
    pub async fn destroy_ipc_client(
        &self,
        thread_ipc_client: ThreadIpcClient,
    ) -> Result<(), TemplateDataError> {
        debug!("Destroying template IPC client: {}", self.template_id);
        let mut destroy_ipc_client_request = self.template_ipc_client.destroy_request();
        let destroy_ipc_client_request_params = destroy_ipc_client_request.get();

        destroy_ipc_client_request_params
            .get_context()?
            .set_thread(thread_ipc_client);

        destroy_ipc_client_request.send().promise.await?;

        Ok(())
    }

    pub fn get_template_id(&self) -> u64 {
        self.template_id
    }

    pub fn get_retire_at(&self) -> Option<Instant> {
        self.retire_at
    }

    pub fn get_new_template_message(
        &self,
        future_template: bool,
    ) -> Result<NewTemplateOwned, TemplateDataError> {
        let new_template = NewTemplateOwned {
            template_id: self.template_id,
            future_template,
            version: self.get_version()?,
            coinbase_tx_version: self.get_coinbase_tx_version()?,
            coinbase_prefix: self.get_coinbase_script_sig()?,
            coinbase_tx_input_sequence: self.get_coinbase_input_sequence(),
            coinbase_tx_value_remaining: self.block_reward_remaining,
            coinbase_tx_outputs_count: self.get_required_coinbase_outputs().len() as u32,
            coinbase_tx_outputs: self.get_serialized_required_coinbase_outputs()?,
            coinbase_tx_locktime: self.get_coinbase_tx_lock_time(),
            merkle_path: self.get_merkle_path()?,
        };
        Ok(new_template)
    }

    // please note that `SetNewPrevHash.target` is consensus and not weak-block
    // so it's essentially redundant with `SetNewPrevHash.n_bits`
    pub fn get_set_new_prev_hash_message(&self) -> SetNewPrevHashOwned {
        SetNewPrevHashOwned {
            template_id: self.template_id,
            prev_hash: self.get_prev_hash(),
            ntime_start: self.get_ntime(),
            n_bits: self.get_nbits(),
            target: self.get_target(),
        }
    }

    pub async fn get_request_transaction_data_success_message(
        &self,
        thread_map: ThreadMapIpcClient,
    ) -> Result<RequestTransactionDataSuccessOwned, TemplateDataError> {
        let request_transaction_data_success = RequestTransactionDataSuccessOwned {
            template_id: self.template_id,
            transaction_list: self.get_tx_data(thread_map).await?,
            excess_data: vec![]
                .try_into()
                .expect("empty vec should always be valid for B064K"),
        };
        Ok(request_transaction_data_success)
    }

    pub fn get_prev_hash(&self) -> U256Owned {
        self.header.prev_blockhash.to_byte_array().into()
    }

    #[allow(clippy::too_many_arguments)]
    async fn dump_solution_to_disk(
        &self,
        thread_map: ThreadMapIpcClient,
        solution_coinbase_tx: Transaction,
        solution_header_version: u32,
        solution_header_timestamp: u32,
        solution_header_nonce: u32,
        path_dir: &Path,
        cancellation_token: CancellationToken,
    ) {
        let self_clone = self.clone();
        let path_dir = path_dir.to_path_buf();
        tokio::task::spawn_local(async move {
            // Stop waiting once cancelled (`None`): this task runs detached, so nothing else
            // would notice a node that stops answering it.
            if let Some(Err(e)) = cancellation_token
                .run_until_cancelled(self_clone.archive_solution(
                    thread_map,
                    solution_coinbase_tx,
                    solution_header_version,
                    solution_header_timestamp,
                    solution_header_nonce,
                    &path_dir,
                ))
                .await
            {
                error!("Not archiving solution: {e}");
            }
        });
    }

    async fn archive_solution(
        &self,
        thread_map: ThreadMapIpcClient,
        solution_coinbase_tx: Transaction,
        solution_header_version: u32,
        solution_header_timestamp: u32,
        solution_header_nonce: u32,
        path_dir: &Path,
    ) -> Result<(), TemplateDataError> {
        // validate the solution
        if solution_coinbase_tx.version != self.coinbase_tx.version
            || solution_coinbase_tx.lock_time != self.coinbase_tx.lock_time
            || solution_coinbase_tx.input.len() != 1
            || solution_coinbase_tx.input[0].sequence != self.coinbase_tx.input[0].sequence
            || solution_coinbase_tx.input[0].witness != self.coinbase_tx.input[0].witness
            || solution_coinbase_tx.input[0].previous_output
                != self.coinbase_tx.input[0].previous_output
        {
            return Err(TemplateDataError::InvalidSolution);
        }

        // Compute merkle root from coinbase transaction and merkle path
        let coinbase_txid = solution_coinbase_tx.compute_txid();
        let mut current_hash = *coinbase_txid.as_byte_array();

        // Combine with each sibling hash in the merkle path
        for sibling_hash_bytes in &self.merkle_path {
            // Combine current hash with sibling hash and double SHA256
            let mut hasher = sha256d::Hash::engine();
            HashEngine::input(&mut hasher, &current_hash);
            HashEngine::input(&mut hasher, sibling_hash_bytes);
            current_hash = *sha256d::Hash::from_engine(hasher).as_byte_array();
        }

        let solution_header = Header {
            version: Version::from_consensus(solution_header_version as i32),
            prev_blockhash: self.header.prev_blockhash,
            merkle_root: sha256d::Hash::from_byte_array(current_hash).into(),
            time: solution_header_timestamp,
            nonce: solution_header_nonce,
            bits: self.header.bits,
        };

        solution_header
            .validate_pow(solution_header.target())
            .map_err(TemplateDataError::InvalidSolutionPoW)?;

        debug!("Creating a dedicated thread IPC client for getBlock request");
        let thread_ipc_client = thread_map
            .make_thread_request()
            .send()
            .promise
            .await?
            .get()?
            .get_result()?;

        let mut template_block_request = self.template_ipc_client.get_block_request();
        template_block_request
            .get()
            .get_context()?
            .set_thread(thread_ipc_client);
        let template_block_response = template_block_request.send().promise.await?;

        // Deserialize the complete block template from Bitcoin Core's serialization format
        let mut solution_block: Block = deserialize(template_block_response.get()?.get_result()?)
            .map_err(TemplateDataError::InvalidTemplateBlock)?;

        solution_block.txdata[0] = solution_coinbase_tx;
        solution_block.header = solution_header;

        let solution_block_bytes = serialize(&solution_block);
        let solution_block_hash = solution_block.block_hash().to_string();
        let solution_block_path = path_dir.join(format!("{solution_block_hash}.dat"));

        std::fs::create_dir_all(path_dir).map_err(TemplateDataError::FailedToWriteSolution)?;
        File::create(&solution_block_path)
            .and_then(|mut file| file.write_all(&solution_block_bytes))
            .map_err(TemplateDataError::FailedToWriteSolution)?;
        info!(
            "Solution block dumped to: {}",
            solution_block_path.display()
        );

        Ok(())
    }

    /// Submits a solution to Bitcoin Core, and archives it once Bitcoin Core holds its block.
    pub async fn submit_solution(
        &self,
        submit_solution: SubmitSolutionOwned,
        thread_ipc_client: ThreadIpcClient,
        thread_map: ThreadMapIpcClient,
        path_dir: &Path,
        cancellation_token: CancellationToken,
    ) -> Result<(), TemplateDataError> {
        let solution_coinbase_tx_bytes = submit_solution.coinbase_tx.to_owned_bytes();

        let solution_coinbase_tx: Transaction =
            deserialize(&solution_coinbase_tx_bytes).map_err(|e| {
                error!("SubmitSolution.coinbase_tx is invalid: {}", e);
                TemplateDataError::InvalidCoinbaseTx(e)
            })?;

        let mut submit_solution_request = self.template_ipc_client.submit_solution_request();
        let mut submit_solution_request_params = submit_solution_request.get();

        submit_solution_request_params.set_version(submit_solution.version);
        submit_solution_request_params.set_timestamp(submit_solution.ntime);
        submit_solution_request_params.set_nonce(submit_solution.nonce);
        submit_solution_request_params.set_coinbase(&solution_coinbase_tx_bytes);

        submit_solution_request_params
            .get_context()?
            .set_thread(thread_ipc_client.clone());

        let submit_solution_response = submit_solution_request.send().promise.await?;

        let submit_solution_result = submit_solution_response.get()?;
        if !submit_solution_result.get_result() {
            let reason = submit_solution_result
                .get_reason()
                .ok()
                .and_then(|reason| reason.to_str().ok())
                .unwrap_or_default();
            // The block may already have reached Bitcoin Core another way, over the network from
            // a node another party submitted it to, and `duplicate` says the node holds it, which
            // is not a rejection.
            if reason != "duplicate" {
                let debug_msg = submit_solution_result
                    .get_debug()
                    .ok()
                    .and_then(|debug_msg| debug_msg.to_str().ok())
                    .unwrap_or_default();
                warn!(
                    reason = %reason,
                    debug = %debug_msg,
                    "Bitcoin Core rejected the solution via submitSolution"
                );
                return Err(TemplateDataError::FailedIpcSubmitSolution);
            }
            info!("Bitcoin Core already had the block submitted via submitSolution");
        }

        // Bitcoin Core holding the block, taken in this call or before it, is what makes the
        // solution worth archiving. The checks `dump_solution_to_disk` runs establish that a
        // solution is well formed and carries the work it claims, not that the node took the block
        // it belongs to, so archiving any earlier would keep blocks Bitcoin Core rejected.
        self.dump_solution_to_disk(
            thread_map,
            solution_coinbase_tx,
            submit_solution.version,
            submit_solution.ntime,
            submit_solution.nonce,
            path_dir,
            cancellation_token,
        )
        .await;

        Ok(())
    }
}

// impl block for private methods
impl TemplateData {
    fn get_nbits(&self) -> u32 {
        self.header.bits.to_consensus()
    }

    fn get_target(&self) -> U256Owned {
        let target = Target::from(self.header.bits);
        let target_bytes: [u8; 32] = target.to_le_bytes();
        U256Owned::from(target_bytes)
    }

    fn get_ntime(&self) -> u32 {
        self.header.time
    }

    fn get_version(&self) -> Result<u32, TemplateDataError> {
        self.header
            .version
            .to_consensus()
            .try_into()
            .map_err(|_| TemplateDataError::InvalidBlockVersion)
    }

    fn get_coinbase_tx_version(&self) -> Result<u32, TemplateDataError> {
        self.coinbase_tx
            .version
            .0
            .try_into()
            .map_err(|_| TemplateDataError::InvalidCoinbaseTxVersion)
    }

    fn get_coinbase_script_sig(&self) -> Result<B0255Owned, TemplateDataError> {
        let coinbase_script_sig: B0255Owned = self.coinbase_tx.input[0]
            .script_sig
            .to_bytes()
            .try_into()
            .map_err(|_| TemplateDataError::InvalidCoinbaseScriptSig)?;
        Ok(coinbase_script_sig)
    }

    fn get_coinbase_input_sequence(&self) -> u32 {
        self.coinbase_tx.input[0].sequence.to_consensus_u32()
    }

    fn get_required_coinbase_outputs(&self) -> &[TxOut] {
        &self.coinbase_tx.output
    }

    fn get_serialized_required_coinbase_outputs(&self) -> Result<B064KOwned, TemplateDataError> {
        let mut serialized_required_coinbase_outputs = Vec::new();
        for output in self.get_required_coinbase_outputs() {
            serialized_required_coinbase_outputs.extend_from_slice(&serialize(output));
        }
        let serialized_required_coinbase_outputs: B064KOwned = serialized_required_coinbase_outputs
            .try_into()
            .map_err(|_| TemplateDataError::FailedToSerializeCoinbaseOutputs)?;
        Ok(serialized_required_coinbase_outputs)
    }

    fn get_coinbase_tx_lock_time(&self) -> u32 {
        self.coinbase_tx.lock_time.to_consensus_u32()
    }

    async fn get_tx_data(
        &self,
        thread_map: ThreadMapIpcClient,
    ) -> Result<Seq064KOwned<B016MOwned>, TemplateDataError> {
        debug!("Creating a dedicated thread IPC client for get_tx_data");
        let thread_ipc_client_request = thread_map.make_thread_request();
        let thread_ipc_client_response = thread_ipc_client_request.send().promise.await?;
        let thread_ipc_client = thread_ipc_client_response.get()?.get_result()?;

        let mut template_block_request = self.template_ipc_client.get_block_request();
        template_block_request
            .get()
            .get_context()?
            .set_thread(thread_ipc_client.clone());

        let template_block_response = template_block_request.send().promise.await?;
        let template_block_bytes = template_block_response.get()?.get_result()?;

        // Deserialize the complete block template from Bitcoin Core's serialization format
        debug!(
            "Deserializing block template ({} bytes)",
            template_block_bytes.len()
        );
        let block: Block = deserialize(template_block_bytes)?;
        debug!(
            "Block deserialized - prev_hash from header: {:?}",
            block.header.prev_blockhash
        );

        let tx_data: Vec<B016MOwned> = block
            .txdata
            .iter()
            .skip(1) // skip coinbase tx
            .map(|tx| {
                serialize(tx)
                    .try_into()
                    .expect("tx data should always be valid for B016M")
            })
            .collect();
        Ok(Seq064KOwned::new(tx_data).expect("tx data should always be valid for Seq064K"))
    }

    fn get_merkle_path(&self) -> Result<Seq0255Owned<U256Owned>, TemplateDataError> {
        // Convert each Vec<u8> in the merkle path to U256
        let merkle_path_u256: Vec<U256Owned> = self
            .merkle_path
            .iter()
            .map(|hash_bytes| {
                // Convert Vec<u8> to U256
                U256Owned::try_from(hash_bytes.clone())
                    .map_err(|_| TemplateDataError::FailedToConvertMerklePathHashToU256)
            })
            .collect::<Result<Vec<_>, _>>()?;

        Seq0255Owned::new(merkle_path_u256)
            .map_err(|_| TemplateDataError::FailedToCreateMerklePathSeq)
    }
}
