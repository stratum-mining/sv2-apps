//! Whether an application is doing its job and, when it is not, why.

use serde::{Deserialize, Serialize};
use std::{
    fmt::Display,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

/// Why an application is not ready, see [`StateResponse`].
///
/// This is one list for all the applications: the same cause has the same code in each of them.
/// Codes are added over time, so a client has to expect one it does not know: this type reads it
/// as [`ReasonCode::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "monitoring", derive(utoipa::ToSchema))]
pub enum ReasonCode {
    /// The application is connecting, or waiting for its first block template.
    Starting,
    /// A setting the application cannot mine without is missing, or cannot be used.
    NotConfigured,
    /// The Template Provider cannot be reached, or the connection to it was lost.
    TemplateProviderUnreachable,
    /// None of the configured servers can be used for now.
    NoServerAvailable,
    /// An address the application accepts clients on cannot be opened.
    ListenerFailed,
    /// A component stopped on an error it could not go on from.
    InternalError,
    /// A code this version of the crate does not know. No application reports it: it is what a
    /// code added later is read as.
    #[serde(other)]
    Unknown,
}

/// Whether an application is doing its job and, when it is not, why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "monitoring", derive(utoipa::ToSchema))]
pub struct StateResponse {
    /// Whether the application accepts clients, so that they can mine.
    pub ready: bool,
    /// Why the application is not ready, `null` when it is.
    pub reason: Option<ReasonCode>,
    /// The reason in words, if there is more to say about it. The text can change at any time:
    /// tell one cause from another by `reason`.
    pub message: Option<String>,
    /// When the application became ready, or stopped being ready for this reason, in seconds since
    /// the Unix epoch.
    pub since: u64,
}

impl StateResponse {
    fn new(reason: Option<ReasonCode>, message: Option<String>) -> Self {
        Self {
            ready: reason.is_none(),
            reason,
            message,
            since: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        }
    }

    // A reason that was there already goes on: it began when it did, whatever is said about it now.
    pub(crate) fn replace(&mut self, reason: Option<ReasonCode>, message: Option<String>) {
        if self.reason == reason {
            self.message = message;
        } else {
            *self = Self::new(reason, message);
        }
    }
}

/// The state an application is in, which the monitoring API reports. It begins as
/// [`ReasonCode::Starting`].
#[derive(Debug)]
pub struct AppState(Mutex<StateResponse>);

impl Default for AppState {
    fn default() -> Self {
        Self(Mutex::new(StateResponse::new(
            Some(ReasonCode::Starting),
            None,
        )))
    }
}

impl AppState {
    // The state, to look at and change in one step. A mining run reports under this lock, which
    // is where it looks at whether it is stopped.
    pub(crate) fn lock(&self) -> MutexGuard<'_, StateResponse> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state as it is now.
    pub fn current(&self) -> StateResponse {
        self.lock().clone()
    }

    // The application is not ready because of `reason`, which `message` puts into words, whether
    // a mining run is stopped or not. A run reports through its own methods, which look at that.
    pub(crate) fn not_ready(&self, reason: ReasonCode, message: impl Display) {
        self.lock().replace(Some(reason), Some(message.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_that_goes_on_keeps_the_time_it_began() {
        let state = AppState::default();
        state.not_ready(ReasonCode::ListenerFailed, "address in use");
        state.lock().since = 1;

        state.not_ready(ReasonCode::ListenerFailed, "permission denied");
        assert_eq!(state.current().since, 1);
        assert_eq!(
            state.current().message.as_deref(),
            Some("permission denied")
        );

        state.not_ready(ReasonCode::InternalError, "poisoned lock");
        assert_ne!(state.current().since, 1);
    }
}
