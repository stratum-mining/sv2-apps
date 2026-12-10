//! Module for validating Custom Jobs.

use stratum_apps::{
    stratum_core::{
        bitcoin::{BlockHash, Script, Wtxid},
        job_declaration_sv2::{
            DeclareMiningJobOwned, ProvideMissingTransactionsSuccessOwned, PushSolutionOwned,
        },
        mining_sv2::SetCustomMiningJobOwned,
    },
    utils::types::{DownstreamId, JdToken},
};

pub mod bitcoin_core_ipc;

/// The trait that JDS will use to validate and propagate solutions for Custom Jobs.
/// This allows for modularity with regards to:
/// - different Bitcoin Node implementations.
/// - different ways to connect to the Bitcoin Node.
///
/// Please note that while this is a trait with some similarities with
/// `handlers_sv2::job_declaration::HandleJobDeclarationMessagesFromClientOwnedAsync`,
/// this has a different purpose.
///
/// More specifically, we diverge from
/// `handlers_sv2::job_declaration::HandleJobDeclarationMessagesFromClientOwnedAsync` in the
/// following ways:
/// - we do not handle the `AllocateMiningJobToken` message
/// - we handle `SetCustomMiningJob` message
///
/// The loops that call the async methods handle one message at a time and wait for each call
/// to return: `handle_declare_mining_job` and `handle_push_solution` hold the JDS job
/// declarator, and `handle_set_custom_mining_job` holds the Pool's channel manager, templates
/// and shares included. A call that waits on a backend holds its loop for as long as it
/// waits, and an implementation returns from its pending calls once
/// [`JobValidationEngine::shutdown`] is called.
#[async_trait::async_trait]
pub trait JobValidationEngine: Send + Sync {
    /// Handles a declare mining job request.
    ///
    /// A declaration that waits for transactions is validated again with what the client has
    /// supplied, as `provide_missing_transactions_success`. The JDS keeps it meanwhile, so an
    /// implementation only has to keep the declarations it accepts, each under the token it was
    /// made with: that token is what `handle_set_custom_mining_job` is later called with.
    ///
    /// `pool_payout_script` is the script of the pool payout output, the first one
    /// `AllocateMiningJobToken.Success` hands out. The declared coinbase has to allocate sats,
    /// and only to that script: what a job pays the pool is then all it pays, and the Pool has
    /// no shared reward to account for. Outputs without value, and the order of them all, are
    /// the client's. Bitcoin Core refuses a coinbase that allocates more than its block
    /// earns. One that allocates less is accepted: telling needs the fees of the declared
    /// transactions, and such a client only pays the pool less.
    async fn handle_declare_mining_job(
        &self,
        downstream_id: DownstreamId,
        declare_mining_job: DeclareMiningJobOwned,
        provide_missing_transactions_success: Option<ProvideMissingTransactionsSuccessOwned>,
        pool_payout_script: &Script,
    ) -> DeclareMiningJobResult;

    /// Submits a mining solution to the backend.
    ///
    /// Implementations should treat `prev_hash` and `nbits` as exact-match fields, and may allow
    /// version rolling by validating only non-rollable bits of `PushSolution.version`.
    async fn handle_push_solution(
        &self,
        downstream_id: DownstreamId,
        push_solution: PushSolutionOwned,
    );

    /// Validates a `SetCustomMiningJob` (Mining Protocol) against the previously declared job
    /// identified by `allocated_token`.
    ///
    /// `full_extranonce_size` is that of the channel the job is being set on. The coinbase the
    /// channel mines on has to be the declared one for every extranonce, so it must be the size
    /// of the extranonce the declared coinbase leaves room for.
    async fn handle_set_custom_mining_job(
        &self,
        downstream_id: DownstreamId,
        set_custom_mining_job: SetCustomMiningJobOwned,
        allocated_token: JdToken,
        full_extranonce_size: usize,
    ) -> SetCustomMiningJobResult;

    /// Removes validation state associated with a downstream connection.
    ///
    /// Called by [`crate::job_declarator::JobDeclarator`] when a client disconnects, from
    /// the loop that makes the `handle_declare_mining_job` and `handle_push_solution` calls: none
    /// of them is pending for that client, and none is made for it afterwards.
    fn cleanup_downstream(&self, downstream_id: DownstreamId);

    /// Drops the declaration accepted with `allocated_token`, which is left without an active
    /// token before a `SetCustomMiningJob` presented one: the token could not be activated, or
    /// its active token gave its place to a newer one of the downstream's. No
    /// `handle_set_custom_mining_job` call is made for it any more.
    ///
    /// Default implementation keeps nothing per declaration, so there is nothing to drop.
    fn forget_accepted_job(&self, _downstream_id: DownstreamId, _allocated_token: JdToken) {}

    /// The chain tip the backend validated its latest declaration against, from any downstream,
    /// once it has validated one. The JDS refuses the declarations a client left waiting since
    /// another tip, and answers `stale-chain-tip` when a declaration that waited for
    /// transactions is not accepted at another tip than it was first validated at.
    ///
    /// Default implementation knows no tip, so nothing waiting is ever refused for it.
    fn latest_prev_hash(&self) -> Option<BlockHash> {
        None
    }

    /// Performs backend-specific shutdown work, which includes making the async calls still
    /// pending return.
    ///
    /// Default implementation is a no-op, for engines whose calls never wait.
    fn shutdown(&self) {}
}

/// Result of a [`JobValidationEngine::handle_declare_mining_job`] call.
pub enum DeclareMiningJobResult {
    Success,
    Error(&'static str),
    MissingTransactions(Vec<Wtxid>),
}

/// Result of a [`JobValidationEngine::handle_set_custom_mining_job`] call.
pub enum SetCustomMiningJobResult {
    Success,
    Error(&'static str),
}
