//! Module for managing the tokens used in the Job Declaration process.
//!
//! There's two types of tokens:
//! - Allocated tokens: allocated into a `AllocateMiningJobToken.Success` message.
//! - Active tokens: tokens that were previously allocated and are then activated into a
//!   `DeclareMiningJob.Success` message.
//!
//! The process of "activating" an "allocated" token consists of:
//! - Removing the allocated token from the allocated tokens set.
//! - Creating a corresponding active token and adding it to the active tokens set.
//! - Returning the active token.
//!
//! Both kinds of token are managed via [`TokenManager`]. It is responsible for:
//! - Allocating new tokens.
//! - Deallocating allocated tokens after a configurable timeout.
//! - Activating tokens that are allocated.
//! - Deactivating active tokens after a configurable timeout.
//! - Claiming an allocated token for the one declaration it backs.
//! - Spending an active token, once.
//!
//! A token is all a client presents to use it, so its value is drawn at random: no client can
//! work out a token that was handed to another.
//!
//! # Tokens in logs
//!
//! The lifecycle events in this module and the `DeclareMiningJob` and `SetCustomMiningJob`
//! handling in the parent module record both kinds of token in full. The token is the one value
//! that follows a declaration through the JDC, JDS and Pool logs, so redacting it would leave the
//! three logs impossible to correlate.
//!
//! This relies on log readers being trusted operators, which is the deployment model assumed
//! here. A token recovered from a log grants little on its own: the job validator pins the chain
//! tip, version, nbits, coinbase transaction and merkle path of a `SetCustomMiningJob` to the
//! declaration the token was activated for, so a holder cannot mine a different job or change
//! its payout. What a holder can do, for the `ACTIVE_TOKEN_TIMEOUT_SECS` an active token lasts,
//! is present it from a Pool channel opened under the same `user_identity` and spend it ahead of
//! the issuing JDC, whose own `SetCustomMiningJob` for that declaration is then refused. The
//! identity bound at allocation is a string chosen by the JDC, and the one a Pool channel is
//! opened under is chosen by its client. The identity check in the parent module is therefore a
//! guard against channel mix-ups, not an authentication of the presenter, and keeping tokens
//! away from untrusted parties is a matter of keeping the logs away from them: a token's value
//! says nothing about any other.

use super::{
    ACTIVE_TOKEN_TIMEOUT_SECS, ALLOCATED_TOKEN_TIMEOUT_SECS, JANITOR_INTERVAL_SECS,
    MAX_TOKENS_PER_DOWNSTREAM,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use stratum_apps::{
    bitcoin_core_sv2::CancellationToken,
    sync::SharedMap,
    task_manager::TaskManager,
    utils::types::{DownstreamId, JdToken, RequestId},
};
use tracing::{debug, info};

/// Data associated with an allocated token.
#[derive(Clone)]
pub struct AllocatedTokenData {
    /// The allocation timestamp.
    pub allocated_at: Instant,
    /// The downstream ID that allocated the token.
    pub owner: DownstreamId,
    /// The identity the token was allocated under.
    pub user_identity: String,
    /// The `request_id` of the declaration made with the token, once there is one. A token
    /// backs one declaration: it ends with that declaration's answer, or stays with it while it
    /// waits for transactions.
    pub declared_as: Option<RequestId>,
}

/// Data associated with an active token.
#[derive(Clone)]
pub struct ActiveTokenData {
    /// The corresponding allocated token.
    pub allocated_token: JdToken,
    /// The activation timestamp.
    pub activated_at: Instant,
    /// The downstream ID that activated the token.
    pub owner: DownstreamId,
    /// The identity the token was allocated under.
    pub user_identity: String,
}

/// What activating an allocated token gives.
pub struct Activated {
    /// The new active token.
    pub active_token: JdToken,
    /// The allocated token behind the active token that gave its place to the new one, when
    /// the downstream already held [`MAX_TOKENS_PER_DOWNSTREAM`] active tokens. Nothing presents
    /// that active token any more, so what was kept for it can go.
    pub replaced: Option<JdToken>,
}

/// Manager for the tokens used in the Job Declaration process.
#[derive(Clone)]
pub struct TokenManager {
    allocated_tokens: SharedMap<JdToken, AllocatedTokenData>,
    active_tokens: SharedMap<JdToken, ActiveTokenData>,
    cancellation_token: CancellationToken,
    task_manager: Arc<TaskManager>,
}

#[cfg_attr(not(test), hotpath::measure_all)]
impl TokenManager {
    /// Constructor of [`TokenManager`]. Also spawns the janitor task.
    ///
    /// Please note that "token" in `CancellationToken` has a different meaning in this context.
    /// It is meant to kill the janitor tasks, and has nothing to do with the `JdToken`s.
    pub fn new(cancellation_token: CancellationToken, task_manager: Arc<TaskManager>) -> Self {
        let token_manager = Self {
            allocated_tokens: SharedMap::new(),
            active_tokens: SharedMap::new(),
            cancellation_token,
            task_manager,
        };
        token_manager.spawn_janitor_task();
        token_manager
    }

    /// A token value no client can predict. With 64 random bits, two tokens in use at the same
    /// time are not expected to ever share a value.
    fn new_token() -> JdToken {
        rand::random()
    }

    /// Makes room in `tokens` for one more token of `downstream_id`: if it holds
    /// [`MAX_TOKENS_PER_DOWNSTREAM`] there, the first of them to go is removed, and returned.
    /// `owner_and_rank` tells whose a token is and ranks it: the lowest rank goes first. `kind`
    /// names the tokens in `tokens` for the log, `"allocated"` or `"active"`.
    ///
    /// This goes through all of `tokens`, which is as many as every downstream may hold.
    ///
    /// Counting a downstream's tokens and removing one are separate steps, and the caller adds
    /// the new token after both. The bound therefore holds as long as one downstream's tokens are
    /// allocated and activated one call at a time, as the job declarator's message loop does.
    fn make_room<V, R: Ord + Copy>(
        kind: &'static str,
        tokens: &SharedMap<JdToken, V>,
        downstream_id: DownstreamId,
        owner_and_rank: impl Fn(&V) -> (DownstreamId, R),
    ) -> Option<V> {
        let mut held = 0;
        let mut first_to_go: Option<(R, JdToken)> = None;
        tokens.for_each(|token, data| {
            let (owner, rank) = owner_and_rank(data);
            if owner == downstream_id {
                held += 1;
                if first_to_go.is_none_or(|(lowest, _)| rank < lowest) {
                    first_to_go = Some((rank, token));
                }
            }
        });
        if held >= MAX_TOKENS_PER_DOWNSTREAM
            && let Some((_, token)) = first_to_go
            && let Some((_, replaced)) = tokens.remove(&token)
        {
            info!(
                event = "token_replaced",
                kind, token, downstream_id, "TokenManager: replaced a downstream's token"
            );
            return Some(replaced);
        }
        None
    }

    /// Allocates a new token and adds it to the allocated tokens set, bound to the given
    /// identity.
    ///
    /// A downstream that already holds [`MAX_TOKENS_PER_DOWNSTREAM`] allocated tokens loses the
    /// oldest of them, which is from then on refused like any token that is not allocated. A
    /// token that backs a declaration goes only when every one of them backs one, so a
    /// declaration waiting for transactions keeps its token while there is another to take.
    pub fn allocate(&self, downstream_id: DownstreamId, user_identity: String) -> JdToken {
        Self::make_room("allocated", &self.allocated_tokens, downstream_id, |data| {
            (data.owner, (data.declared_as.is_some(), data.allocated_at))
        });
        let token = Self::new_token();
        self.allocated_tokens.insert(
            token,
            AllocatedTokenData {
                allocated_at: Instant::now(),
                owner: downstream_id,
                user_identity,
                declared_as: None,
            },
        );
        token
    }

    /// Removes a token from the allocated tokens set.
    pub fn deallocate(&self, token: JdToken) {
        self.allocated_tokens.remove(&token);
    }

    /// Whether the declaration `request_id` of `downstream_id` is the one `token` backs.
    ///
    /// The first declaration made with a token allocated to `downstream_id` claims it, and from
    /// then on the token backs that declaration alone: `false` for any other `request_id`, as
    /// for a token that is not allocated to `downstream_id`.
    pub fn claim_for_declaration(
        &self,
        token: JdToken,
        downstream_id: DownstreamId,
        request_id: RequestId,
    ) -> bool {
        self.allocated_tokens
            .with_mut(&token, |data| {
                data.owner == downstream_id
                    && *data.declared_as.get_or_insert(request_id) == request_id
            })
            .unwrap_or(false)
    }

    /// Takes an allocated token and removes it from the internal set.
    /// Creates a corresponding active token and adds it to the internal set.
    ///
    /// Returns `Some` with the new active token, and what it replaced, if the allocated token was
    /// present and owned by `downstream_id`. Returns `None` if the allocated token has
    /// already been removed (e.g. by disconnect cleanup) or is owned by a
    /// different downstream.
    ///
    /// A downstream that already holds [`MAX_TOKENS_PER_DOWNSTREAM`] active tokens loses the
    /// oldest of them, which is from then on refused like any token that is not active.
    pub fn activate(
        &self,
        allocated_token: JdToken,
        downstream_id: DownstreamId,
    ) -> Option<Activated> {
        let (_, allocated_data) = self
            .allocated_tokens
            .remove_if(&allocated_token, |_, data| data.owner == downstream_id)?;

        let replaced = Self::make_room("active", &self.active_tokens, downstream_id, |data| {
            (data.owner, data.activated_at)
        })
        .map(|data| data.allocated_token);
        let activated_token = Self::new_token();
        self.active_tokens.insert(
            activated_token,
            ActiveTokenData {
                allocated_token,
                activated_at: Instant::now(),
                owner: downstream_id,
                user_identity: allocated_data.user_identity,
            },
        );

        debug!(
            event = "token_activation",
            allocated_token,
            activated_token,
            downstream_id,
            allocated_tokens_len = self.allocated_tokens.len(),
            active_tokens_len = self.active_tokens.len(),
            "TokenManager: activated token"
        );

        Some(Activated {
            active_token: activated_token,
            replaced,
        })
    }

    /// Spends an active token: removes it and returns what it stood for, if it is active, was
    /// allocated under `user_identity` and was activated no longer ago than an active token
    /// lasts. Otherwise the token is left as it is and `None` is returned.
    ///
    /// The check and the removal are one step, so of any number of callers presenting the same
    /// token, one gets it.
    pub fn spend(&self, active_token: JdToken, user_identity: &str) -> Option<ActiveTokenData> {
        // Why the token is not spent, for the log: the three cases are answered alike.
        let mut refused = "not active";
        let spent = self
            .active_tokens
            .remove_if(&active_token, |_, data| {
                if data.user_identity != user_identity {
                    refused = "another user_identity";
                } else if data.activated_at.elapsed()
                    > Duration::from_secs(ACTIVE_TOKEN_TIMEOUT_SECS)
                {
                    refused = "expired";
                } else {
                    return true;
                }
                false
            })
            .map(|(_, data)| data);
        debug!(
            active_token,
            mapped_allocated_token = spent.as_ref().map(|data| data.allocated_token),
            mapped_downstream_id = spent.as_ref().map(|data| data.owner),
            spent = spent.is_some(),
            refused = spent.is_none().then_some(refused),
            active_tokens_len = self.active_tokens.len(),
            "TokenManager::spend"
        );
        spent
    }

    /// How many tokens there are, allocated and active, over all clients.
    #[cfg(test)]
    pub fn token_count(&self) -> usize {
        self.allocated_tokens.len() + self.active_tokens.len()
    }

    /// Clears all allocated and active tokens.
    pub fn clear(&self) {
        self.allocated_tokens.clear();
        self.active_tokens.clear();
    }

    /// Removes allocated tokens belonging to a given downstream.
    /// Also removes active tokens that were activated by the same downstream.
    pub fn remove_downstream(&self, downstream_id: DownstreamId) {
        let allocated_tokens_before = self.allocated_tokens.len();
        let active_tokens_before = self.active_tokens.len();

        self.allocated_tokens
            .retain(|_, data| data.owner != downstream_id);
        self.active_tokens
            .retain(|_, data| data.owner != downstream_id);

        let allocated_tokens_after = self.allocated_tokens.len();
        let active_tokens_after = self.active_tokens.len();

        debug!(
            event = "token_cleanup_downstream",
            downstream_id,
            removed_allocated_tokens =
                allocated_tokens_before.saturating_sub(allocated_tokens_after),
            removed_active_tokens = active_tokens_before.saturating_sub(active_tokens_after),
            allocated_tokens_before,
            allocated_tokens_after,
            active_tokens_before,
            active_tokens_after,
            "TokenManager: removed downstream tokens"
        );
    }

    /// Spawns a janitor task that removes expired allocated and active tokens.
    fn spawn_janitor_task(&self) {
        let cancellation_token = self.cancellation_token.clone();
        let allocated_tokens = self.allocated_tokens.clone();
        let active_tokens = self.active_tokens.clone();
        let allocated_token_timeout = Duration::from_secs(ALLOCATED_TOKEN_TIMEOUT_SECS);
        let active_token_timeout = Duration::from_secs(ACTIVE_TOKEN_TIMEOUT_SECS);
        let janitor_interval = Duration::from_secs(JANITOR_INTERVAL_SECS);
        self.task_manager.spawn(async move {
            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        break;
                    }
                    _ = tokio::time::sleep(janitor_interval) => {
                        // Avoid removing while iterating the same map, which can block.
                        let now = Instant::now();

                        let allocated_before = allocated_tokens.len();
                        let active_before = active_tokens.len();

                        allocated_tokens.retain(|_, data| {
                            now.duration_since(data.allocated_at) <= allocated_token_timeout
                        });
                        active_tokens.retain(|_, data| {
                            now.duration_since(data.activated_at) <= active_token_timeout
                        });

                        let allocated_after = allocated_tokens.len();
                        let active_after = active_tokens.len();
                        let removed_allocated = allocated_before.saturating_sub(allocated_after);
                        let removed_active = active_before.saturating_sub(active_after);

                        if removed_allocated > 0 || removed_active > 0 {
                            debug!(
                                event = "token_janitor_eviction",
                                removed_allocated,
                                removed_active,
                                allocated_before,
                                allocated_after,
                                active_before,
                                active_after,
                                "TokenManager janitor: evicted expired tokens"
                            );
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_manager() -> TokenManager {
        TokenManager::new(CancellationToken::new(), Arc::new(TaskManager::new()))
    }

    #[tokio::test]
    async fn an_active_token_is_not_spent_once_it_has_lasted_its_time() {
        let token_manager = token_manager();
        let allocated = token_manager.allocate(0, "identity".to_string());
        let active = token_manager.activate(allocated, 0).unwrap().active_token;

        // Still in the map, as it is until the janitor's next pass.
        let timeout = Duration::from_secs(ACTIVE_TOKEN_TIMEOUT_SECS);
        token_manager.active_tokens.with_mut(&active, |data| {
            data.activated_at = Instant::now() - timeout - Duration::from_secs(1);
        });
        assert!(token_manager.spend(active, "identity").is_none());
    }

    #[tokio::test]
    async fn an_active_token_is_spent_by_one_caller_under_its_identity() {
        let token_manager = token_manager();
        let allocated = token_manager.allocate(0, "identity".to_string());
        let active = token_manager.activate(allocated, 0).unwrap().active_token;

        // Another identity does not get it, and does not take it from its owner.
        assert!(token_manager.spend(active, "another identity").is_none());

        let spent = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| token_manager.spend(active, "identity").is_some()))
                .collect();
            callers
                .into_iter()
                .map(|caller| caller.join().unwrap())
                .filter(|spent| *spent)
                .count()
        });
        assert_eq!(spent, 1);
    }

    /// Allocates a token to downstream 0 at a later time than any before it, whatever the
    /// clock's resolution.
    fn allocate_later(token_manager: &TokenManager) -> JdToken {
        std::thread::sleep(Duration::from_millis(1));
        token_manager.allocate(0, String::new())
    }

    #[tokio::test]
    async fn a_token_past_what_a_downstream_holds_replaces_its_oldest() {
        let token_manager = token_manager();
        let of_another = token_manager.allocate(1, String::new());
        // The oldest of all backs a declaration, so it is not the one to go.
        let declared = allocate_later(&token_manager);
        assert!(token_manager.claim_for_declaration(declared, 0, 0));
        let tokens: Vec<_> = (0..MAX_TOKENS_PER_DOWNSTREAM)
            .map(|_| allocate_later(&token_manager))
            .collect();

        // The oldest that backs no declaration is gone, the others are there, and so is another
        // downstream's.
        assert!(token_manager.claim_for_declaration(declared, 0, 0));
        assert!(!token_manager.claim_for_declaration(tokens[0], 0, 1));
        for token in &tokens[1..] {
            assert!(token_manager.claim_for_declaration(*token, 0, 1));
        }
        assert!(token_manager.claim_for_declaration(of_another, 1, 0));
        assert_eq!(
            token_manager.allocated_tokens.len(),
            1 + MAX_TOKENS_PER_DOWNSTREAM
        );

        // Now that every token of the downstream backs a declaration, the oldest of them goes.
        let past_all_declared = allocate_later(&token_manager);
        assert!(!token_manager.claim_for_declaration(declared, 0, 0));
        assert_eq!(
            token_manager.allocated_tokens.len(),
            1 + MAX_TOKENS_PER_DOWNSTREAM
        );

        // Active tokens are counted apart, the same way.
        let active_of_another = token_manager.activate(of_another, 1).unwrap().active_token;
        let mut active = Vec::new();
        for token in tokens[1..].iter().chain([&past_all_declared]) {
            active.push(token_manager.activate(*token, 0).unwrap().active_token);
            // So that the next one is activated later, whatever the clock's resolution.
            std::thread::sleep(Duration::from_millis(1));
        }
        let last = allocate_later(&token_manager);
        active.push(token_manager.activate(last, 0).unwrap().active_token);
        assert_eq!(
            token_manager.active_tokens.len(),
            1 + MAX_TOKENS_PER_DOWNSTREAM
        );
        assert!(token_manager.spend(active[0], "").is_none());
        assert!(token_manager.spend(active[1], "").is_some());
        assert!(token_manager.spend(active_of_another, "").is_some());
    }

    #[tokio::test]
    async fn a_token_does_not_tell_the_next_one() {
        let token_manager = token_manager();
        let allocated = token_manager.allocate(0, "identity".to_string());
        let active = token_manager.activate(allocated, 0).unwrap().active_token;
        let next = token_manager.allocate(0, "identity".to_string());
        assert_ne!(active, allocated.wrapping_add(1));
        assert_ne!(next, active.wrapping_add(1));
    }
}
