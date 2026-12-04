//! Module for interacting with Bitcoin Core v32.x via Sv2 Job Declaration Protocol via capnp over
//! UNIX socket.

use crate::{
    runtime_api::job_declaration_protocol::io::JdRequest,
    unix_capnp::{
        INTERRUPT_REPLY_TIMEOUT_MS, v32x::job_declaration_protocol::error::BitcoinCoreSv2JDPError,
    },
};
use async_channel::Receiver;
use bitcoin_capnp_types::{
    capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty},
    init_capnp::init::Client as InitIpcClient,
    mining_capnp::{
        block_template::Client as BlockTemplateIpcClient, mining::Client as MiningIpcClient,
    },
    proxy_capnp::{thread::Client as ThreadIpcClient, thread_map::Client as ThreadMapIpcClient},
    rpc_capnp::rpc::Client as RpcIpcClient,
};
use bitcoin_capnp_types_v32 as bitcoin_capnp_types;
use std::{cell::RefCell, path::Path, rc::Rc, time::Duration};
use stratum_core::bitcoin::{BlockHash, block::Header, consensus::deserialize};
use tokio::net::UnixStream;
use tokio_util::compat::*;
pub use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

pub mod error;
mod handlers;
mod monitors;

/// The main abstraction for interacting with Bitcoin Core via Sv2 Job Declaration Protocol.
///
/// It is instantiated with:
/// - A `&`[`std::path::Path`] to the Bitcoin Core UNIX socket
/// - A [`async_channel::Receiver`] for incoming [`JdRequest`] messages (handles
///   [`JdRequest::DeclareMiningJob`] and [`JdRequest::PushSolution`] requests)
/// - A [`tokio_util::sync::CancellationToken`] to stop the internally spawned tasks
///
/// The instance bootstraps its chain-tip state from the header of Bitcoin Core's current block
/// template before accepting requests. It then spawns a background monitor task that refreshes
/// that state whenever `waitNext` reports a new template. Whenever the chain tip changes, it also
/// asks Bitcoin Core's `getblockheader` RPC for the tip's median-time-past, which is where the
/// `min_ntime` of a `JdResponse::Success` comes from.
///
/// Incoming [`JdRequest::DeclareMiningJob`] requests are validated by:
/// - Asking Bitcoin Core for the declared transactions via `getTransactionsByWitnessID`
/// - Assembling a test block with the declared coinbase and transactions
/// - Using Bitcoin Core's `checkBlock` to validate block structure
///
/// If transactions are missing, a
/// [`crate::runtime_api::job_declaration_protocol::io::JdResponse::MissingTransactions`] response
/// is sent. If validation succeeds, a
/// [`crate::runtime_api::job_declaration_protocol::io::JdResponse::Success`] response with current
/// template parameters is sent.
///
/// Incoming [`JdRequest::PushSolution`] requests are used to submit mining solutions to Bitcoin
/// Core.
#[derive(Clone)]
pub struct BitcoinCoreSv2JDP {
    thread_map: ThreadMapIpcClient,
    thread_ipc_client: ThreadIpcClient,
    submit_block_thread_ipc_client: ThreadIpcClient,
    mining_ipc_client: MiningIpcClient,
    rpc_ipc_client: RpcIpcClient,
    current_template_ipc_client: Rc<RefCell<BlockTemplateIpcClient>>,
    cancellation_token: CancellationToken,
    next_block_header: Rc<RefCell<Option<Header>>>,
    // The lowest time the block `next_block_header` describes may carry.
    next_block_min_time: Rc<RefCell<Option<u32>>>,
    incoming_requests: Receiver<JdRequest>,
}

impl BitcoinCoreSv2JDP {
    /// Creates a new [`BitcoinCoreSv2JDP`] instance.
    ///
    /// Bootstraps the chain-tip state and signals readiness before returning. Every bootstrap
    /// request gives way to `cancellation_token`, so a peer that stops answering cannot hold
    /// it.
    pub async fn new<P>(
        bitcoin_core_unix_socket_path: P,
        incoming_requests: Receiver<JdRequest>,
        cancellation_token: CancellationToken,
        ready_tx: tokio::sync::oneshot::Sender<()>,
    ) -> Result<Self, BitcoinCoreSv2JDPError>
    where
        P: AsRef<Path>,
    {
        let bitcoin_core_unix_socket_path = bitcoin_core_unix_socket_path.as_ref();

        info!(
            "Creating new BitcoinCoreSv2JDP via IPC over UNIX socket: {}",
            bitcoin_core_unix_socket_path.display()
        );

        let stream = UnixStream::connect(bitcoin_core_unix_socket_path)
            .await
            .map_err(|e| {
                BitcoinCoreSv2JDPError::CannotConnectToUnixSocket(
                    bitcoin_core_unix_socket_path.into(),
                    e.to_string(),
                )
            })?;
        crate::unix_capnp::log_peer_uid(&stream);
        let (reader, writer) = stream.into_split();
        let reader_compat = reader.compat();
        let writer_compat = writer.compat_write();

        let rpc_network = Box::new(twoparty::VatNetwork::new(
            reader_compat,
            writer_compat,
            rpc_twoparty_capnp::Side::Client,
            Default::default(),
        ));

        let mut rpc_system = RpcSystem::new(rpc_network, None);
        let bootstrap_client: InitIpcClient =
            rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

        // The executor owns the connection: this task holds the socket, so dropping the capability
        // clients never closes it. A cancelled bootstrap and an ordinary shutdown both release it
        // the same way, by dropping the caller's `LocalSet`, which drops this task with it.
        tokio::task::spawn_local(rpc_system);

        // Stop waiting once cancelled, so a silent peer can't block shutdown: `None` means
        // cancelled, the second `?` is the request's own error.
        let construct_response = cancellation_token
            .run_until_cancelled(bootstrap_client.construct_request().send().promise)
            .await
            .ok_or(BitcoinCoreSv2JDPError::BootstrapCancelled)??;

        let thread_map: ThreadMapIpcClient = construct_response.get()?.get_thread_map()?;
        let thread_request = thread_map.make_thread_request();
        // Stop waiting once cancelled (`None`); the second `?` is the request's own error.
        let thread_response = cancellation_token
            .run_until_cancelled(thread_request.send().promise)
            .await
            .ok_or(BitcoinCoreSv2JDPError::BootstrapCancelled)??;

        let thread_ipc_client: ThreadIpcClient = thread_response.get()?.get_result()?;

        info!("IPC execution thread client successfully created.");

        // A dedicated IPC execution thread for `submitBlock`, so a solved block never queues
        // behind the chain-tip monitor's refresh (the template header and, on a new chain tip,
        // the `getblockheader` RPC), the requests on the shared thread that can be in flight
        // alongside it.
        let submit_block_thread_request = thread_map.make_thread_request();
        // Stop waiting once cancelled (`None`); the second `?` is the request's own error.
        let submit_block_thread_response = cancellation_token
            .run_until_cancelled(submit_block_thread_request.send().promise)
            .await
            .ok_or(BitcoinCoreSv2JDPError::BootstrapCancelled)??;
        let submit_block_thread_ipc_client: ThreadIpcClient =
            submit_block_thread_response.get()?.get_result()?;

        info!("IPC submitBlock thread client successfully created.");

        let mut mining_client_request = bootstrap_client.make_mining_request();
        mining_client_request
            .get()
            .get_context()?
            .set_thread(thread_ipc_client.clone());
        // Stop waiting once cancelled (`None`); the second `?` is the request's own error.
        let mining_client_response = cancellation_token
            .run_until_cancelled(mining_client_request.send().promise)
            .await
            .ok_or(BitcoinCoreSv2JDPError::BootstrapCancelled)??;
        let mining_ipc_client: MiningIpcClient = mining_client_response.get()?.get_result()?;

        let mut rpc_client_request = bootstrap_client.make_rpc_request();
        rpc_client_request
            .get()
            .get_context()?
            .set_thread(thread_ipc_client.clone());
        // Stop waiting once cancelled (`None`); the second `?` is the request's own error.
        let rpc_client_response = cancellation_token
            .run_until_cancelled(rpc_client_request.send().promise)
            .await
            .ok_or(BitcoinCoreSv2JDPError::BootstrapCancelled)??;
        let rpc_ipc_client: RpcIpcClient = rpc_client_response.get()?.get_result()?;

        let mut template_ipc_client_request = mining_ipc_client.create_new_block_request();
        template_ipc_client_request
            .get()
            .get_context()?
            .set_thread(thread_ipc_client.clone());
        let mut template_ipc_client_request_options = template_ipc_client_request
            .get()
            .get_options()
            .map_err(|e| {
                error!("Failed to get template IPC client request options: {e}");
                e
            })?;
        template_ipc_client_request_options.set_use_mempool(true);

        debug!("Sending createNewBlock request to Bitcoin Core");
        let create_new_block_promise = template_ipc_client_request.send().promise;
        // During IBD this startup call can block for a long time, so shutdown must interrupt the
        // in-flight request instead of only abandoning the outer wait loop.
        let template_ipc_client_response = tokio::select! {
            template_ipc_client_response = create_new_block_promise => {
                template_ipc_client_response.map_err(|e| {
                    error!("Failed to send template IPC client request: {}", e);
                    e
                })?
            }
            _ = cancellation_token.cancelled() => {
                debug!("Interrupting initial createNewBlock request");
                Self::interrupt_create_new_block_request(&mining_ipc_client).await;
                return Err(BitcoinCoreSv2JDPError::BootstrapCancelled);
            }
        };

        let template_ipc_client_result = template_ipc_client_response.get().map_err(|e| {
            error!("Failed to get template IPC client result: {}", e);
            e
        })?;

        let template_ipc_client = template_ipc_client_result.get_result().map_err(|e| {
            error!("Failed to get template IPC client result: {}", e);
            e
        })?;

        info!("IPC JDP client successfully created.");

        let self_ = Self {
            thread_map,
            thread_ipc_client,
            submit_block_thread_ipc_client,
            mining_ipc_client,
            rpc_ipc_client,
            current_template_ipc_client: Rc::new(RefCell::new(template_ipc_client)),
            cancellation_token,
            next_block_header: Rc::new(RefCell::new(None)),
            next_block_min_time: Rc::new(RefCell::new(None)),
            incoming_requests,
        };

        // Bootstrap the chain-tip state before signaling readiness
        debug!("Bootstrapping chain tip state");
        // Stop waiting once cancelled (`None`); the bootstrap's own result is checked below.
        let bootstrapped = self_
            .cancellation_token
            .run_until_cancelled(self_.update_chain_tip_state())
            .await
            .ok_or(BitcoinCoreSv2JDPError::BootstrapCancelled)?;
        if let Err(e) = bootstrapped {
            error!("Failed to bootstrap chain tip state: {:?}", e);
            // Don't send readiness signal on failure (ready_tx dropped)
            return Err(e);
        }
        debug!("Chain tip state bootstrapped successfully");

        // Signal that we're ready to accept requests
        ready_tx.send(()).map_err(|_| {
            error!("Ready signal receiver dropped - caller gave up waiting");
            BitcoinCoreSv2JDPError::ReadinessSignalFailed
        })?;

        Ok(self_)
    }

    /// Creates a new dedicated thread IPC client.
    async fn new_thread_ipc_client(&self) -> Result<ThreadIpcClient, BitcoinCoreSv2JDPError> {
        let thread_request = self.thread_map.make_thread_request();
        let thread_response = thread_request.send().promise.await.map_err(|e| {
            let details = format!("Failed to send make_thread request: {e}");
            error!("{}", details);
            BitcoinCoreSv2JDPError::FailedToCreateThreadIpcClient(details)
        })?;

        let thread_ipc_client = thread_response
            .get()
            .map_err(|e| {
                let details = format!("Failed to read make_thread response: {e}");
                error!("{}", details);
                BitcoinCoreSv2JDPError::FailedToCreateThreadIpcClient(details)
            })?
            .get_result()
            .map_err(|e| {
                let details = format!("Failed to get thread IPC client: {e}");
                error!("{}", details);
                BitcoinCoreSv2JDPError::FailedToCreateThreadIpcClient(details)
            })?;

        Ok(thread_ipc_client)
    }

    /// Interrupts an in-flight `createNewBlock` request during startup shutdown.
    ///
    /// Awaiting the reply is what delivers the interrupt: `send()` only queues it, and the bytes
    /// reach Bitcoin Core when the `RpcSystem` task next runs, which cannot happen once this
    /// constructor has returned and its `LocalSet` is gone. The wait is bounded by
    /// `INTERRUPT_REPLY_TIMEOUT_MS` so a node that has stopped answering cannot hold shutdown.
    async fn interrupt_create_new_block_request(mining_ipc_client: &MiningIpcClient) {
        let interrupt_promise = mining_ipc_client.interrupt_request().send().promise;
        match tokio::time::timeout(
            Duration::from_millis(INTERRUPT_REPLY_TIMEOUT_MS),
            interrupt_promise,
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => error!("Failed to send interrupt createNewBlock request: {}", e),
            Err(_) => error!("Bitcoin Core did not answer the createNewBlock interrupt in time"),
        }
    }

    /// Main event loop - runs in a LocalSet on dedicated thread.
    ///
    /// Spawns the monitor task and processes incoming job declaration requests until shutdown.
    /// Every request to Bitcoin Core gives way to `cancellation_token`, so a node that stops
    /// answering cannot hold shutdown.
    pub async fn run(&self) {
        // spawn chain tip state monitor task
        let monitor_handle = self.monitor_and_update_chain_tip_state();

        // Main request processing loop
        loop {
            tokio::select! {
                // Handle shutdown
                _ = self.cancellation_token.cancelled() => {
                    info!("BitcoinCoreSv2JDP shutting down");
                    break;
                }

                // Process incoming requests.
                // Requests are handled sequentially because this loop awaits each request before
                // reading the next one, so a PushSolution waits for every request ahead of it.
                // Pending requests are unboundedly buffered in the async_channel.
                request = self.incoming_requests.recv() => {
                    match request {
                        Ok(request) => {
                            // Stop waiting once cancelled (`None`), so a request Bitcoin Core
                            // never answers cannot hold shutdown.
                            if self
                                .cancellation_token
                                .run_until_cancelled(self.process_request(request))
                                .await
                                .is_none()
                            {
                                info!("BitcoinCoreSv2JDP shutting down");
                                break;
                            }
                        }
                        Err(_) => {
                            info!("Incoming requests channel closed");
                            self.cancellation_token.cancel();
                            break;
                        }
                    }
                }
            }
        }

        // Wait for the monitor_chain_tip_state task to finish gracefully
        debug!("Waiting for monitor_chain_tip_state() task to finish");
        match monitor_handle.await {
            Ok(()) => {
                debug!("monitor_chain_tip_state() task finished successfully");
            }
            Err(e) => {
                error!(
                    "error waiting for monitor_chain_tip_state task to finish: {:?}",
                    e
                );
            }
        }
    }

    /// Fetches the header of Bitcoin Core's current block template into `next_block_header`, and
    /// the lowest time that block may carry into `next_block_min_time` when the chain tip changed.
    ///
    /// Only the header is fetched. The parameters a declaration is validated against all live in
    /// it, and the transactions the rest of the template carries are of no use here: a declaration
    /// names the ones it wants, and `getTransactionsByWitnessID` fetches exactly those. Fetching
    /// the whole template at the rate the monitor refreshes would mean deserializing every
    /// transaction in it, once a second, to read three fields.
    ///
    /// The template's header, not the tip's, because at a retarget boundary only the template
    /// carries the `nbits` the next block must meet, which `checkBlock` enforces.
    async fn update_chain_tip_state(&self) -> Result<(), BitcoinCoreSv2JDPError> {
        let mut get_block_header_request = self
            .current_template_ipc_client
            .borrow()
            .get_block_header_request();
        get_block_header_request
            .get()
            .get_context()?
            .set_thread(self.thread_ipc_client.clone());

        let header_bytes = get_block_header_request
            .send()
            .promise
            .await?
            .get()?
            .get_result()?
            .to_vec();
        debug!("Deserializing block header ({} bytes)", header_bytes.len());
        let header: Header = deserialize(&header_bytes)
            .map_err(BitcoinCoreSv2JDPError::FailedToDeserializeBlockHeader)?;

        let chain_tip_changed = self
            .next_block_header
            .borrow()
            .is_none_or(|current| current.prev_blockhash != header.prev_blockhash);
        if chain_tip_changed {
            let min_time = self.min_time_after(header.prev_blockhash).await?;
            // Nothing awaits between the two, so a declaration never sees one without the other.
            *self.next_block_min_time.borrow_mut() = Some(min_time);
        }
        *self.next_block_header.borrow_mut() = Some(header);

        Ok(())
    }

    /// Asks Bitcoin Core's `getblockheader` RPC for the lowest time the block following
    /// `prev_hash` may carry: one second past the median-time-past it reports for `prev_hash`.
    ///
    /// Bitcoin Core not telling is an error, like any other request it does not answer.
    async fn min_time_after(&self, prev_hash: BlockHash) -> Result<u32, BitcoinCoreSv2JDPError> {
        let mut execute_rpc_request = self.rpc_ipc_client.execute_rpc_request();
        let mut params = execute_rpc_request.get();
        params
            .reborrow()
            .get_context()?
            .set_thread(self.thread_ipc_client.clone());
        // JSON-RPC 2.0, so that an error comes back in the reply instead of as an exception.
        params.set_request(format!(
            r#"{{"jsonrpc":"2.0","id":0,"method":"getblockheader","params":["{prev_hash}"]}}"#
        ));
        params.set_uri("/");
        params.set_user("");
        let response = execute_rpc_request.send().promise.await?;
        let reply = response.get()?.get_result()?.as_bytes();

        serde_json::from_slice::<serde_json::Value>(reply)
            .ok()
            .and_then(|reply| reply["result"]["mediantime"].as_u64())
            .and_then(|median_time_past| u32::try_from(median_time_past).ok()?.checked_add(1))
            .ok_or_else(|| {
                BitcoinCoreSv2JDPError::MedianTimePastUnavailable(
                    String::from_utf8_lossy(reply).into_owned(),
                )
            })
    }

    /// Processes a single job declaration request and dispatches to the appropriate handler.
    async fn process_request(&self, request: JdRequest) {
        match request {
            // Handle DeclareMiningJob requests
            JdRequest::DeclareMiningJob {
                version,
                coinbase_tx,
                wtxid_list,
                missing_txs,
                response_tx,
            } => {
                self.handle_declare_mining_job(
                    version,
                    coinbase_tx,
                    wtxid_list,
                    missing_txs,
                    response_tx,
                )
                .await;
            }

            // Handle PushSolution requests (no response needed)
            JdRequest::PushSolution { block } => {
                self.handle_push_solution(block).await;
            }
        }
    }

    /// Interrupts the current `waitNext` request to Bitcoin Core for graceful shutdown.
    ///
    /// Awaiting the reply is what delivers the interrupt: `send()` only queues it, and the bytes
    /// reach Bitcoin Core when the `RpcSystem` task next runs. The wait is bounded by
    /// `INTERRUPT_REPLY_TIMEOUT_MS` so a node that has stopped answering cannot hold shutdown.
    async fn interrupt_wait_request(&self) {
        let template_ipc_client = self.current_template_ipc_client.borrow().clone();

        let interrupt_wait_promise = template_ipc_client.interrupt_wait_request().send().promise;
        match tokio::time::timeout(
            Duration::from_millis(INTERRUPT_REPLY_TIMEOUT_MS),
            interrupt_wait_promise,
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => error!("Failed to send interrupt wait request: {}", e),
            Err(_) => error!("Bitcoin Core did not answer the waitNext interrupt in time"),
        }
    }
}
