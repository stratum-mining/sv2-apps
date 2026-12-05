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
//! - Checking if a token is allocated.
//! - Checking if a token is active.
//!
//! A token is all a client presents to use it, so its value is drawn at random: no client can
//! work out a token that was handed to another.

use super::{ACTIVE_TOKEN_TIMEOUT_SECS, ALLOCATED_TOKEN_TIMEOUT_SECS, JANITOR_INTERVAL_SECS};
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
use tracing::debug;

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

    /// Allocates a new token and adds it to the allocated tokens set, bound to the given
    /// identity.
    pub fn allocate(&self, downstream_id: DownstreamId, user_identity: String) -> JdToken {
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
    /// Returns `Some` with the new active token if the allocated token was present
    /// and owned by `downstream_id`. Returns `None` if the allocated token has
    /// already been removed (e.g. by disconnect cleanup) or is owned by a
    /// different downstream.
    pub fn activate(
        &self,
        allocated_token: JdToken,
        downstream_id: DownstreamId,
    ) -> Option<JdToken> {
        let (_, allocated_data) = self
            .allocated_tokens
            .remove_if(&allocated_token, |_, data| data.owner == downstream_id)?;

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

        Some(activated_token)
    }

    /// Removes an active token from the internal set.
    pub fn deactivate(&self, active_token: JdToken) {
        let removed = self.active_tokens.remove(&active_token);
        debug!(
            active_token,
            removed = removed.is_some(),
            mapped_allocated_token = removed.as_ref().map(|(_, data)| data.allocated_token),
            mapped_downstream_id = removed.as_ref().map(|(_, data)| data.owner),
            active_tokens_len = self.active_tokens.len(),
            "TokenManager::deactivate"
        );
    }

    /// Returns the allocated token, owning downstream, and bound identity that correspond to
    /// an active token. Returns `None` if the active token is not found, or if it was activated
    /// longer ago than an active token lasts: the janitor only removes it some time after that.
    pub fn allocated_from_active(&self, active_token: JdToken) -> Option<ActiveTokenData> {
        let mapped = self
            .active_tokens
            .with(&active_token, |data| data.clone())
            .filter(|data| {
                data.activated_at.elapsed() <= Duration::from_secs(ACTIVE_TOKEN_TIMEOUT_SECS)
            });
        debug!(
            active_token,
            mapped_allocated_token = mapped.as_ref().map(|data| data.allocated_token),
            mapped_downstream_id = mapped.as_ref().map(|data| data.owner),
            found = mapped.is_some(),
            active_tokens_len = self.active_tokens.len(),
            allocated_tokens_len = self.allocated_tokens.len(),
            "TokenManager::allocated_from_active lookup"
        );
        mapped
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

    #[tokio::test]
    async fn an_active_token_is_not_found_once_it_has_lasted_its_time() {
        let token_manager =
            TokenManager::new(CancellationToken::new(), Arc::new(TaskManager::new()));
        let allocated = token_manager.allocate(0, "identity".to_string());
        let active = token_manager.activate(allocated, 0).unwrap();
        assert!(token_manager.allocated_from_active(active).is_some());

        // Still in the map, as it is until the janitor's next pass.
        let timeout = Duration::from_secs(ACTIVE_TOKEN_TIMEOUT_SECS);
        token_manager.active_tokens.with_mut(&active, |data| {
            data.activated_at = Instant::now() - timeout - Duration::from_secs(1);
        });
        assert!(token_manager.allocated_from_active(active).is_none());
    }

    #[tokio::test]
    async fn a_token_does_not_tell_the_next_one() {
        let token_manager =
            TokenManager::new(CancellationToken::new(), Arc::new(TaskManager::new()));
        let allocated = token_manager.allocate(0, "identity".to_string());
        let active = token_manager.activate(allocated, 0).unwrap();
        let next = token_manager.allocate(0, "identity".to_string());
        assert_ne!(active, allocated.wrapping_add(1));
        assert_ne!(next, active.wrapping_add(1));
    }
}
