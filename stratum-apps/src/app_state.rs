//! Whether an application is doing its job and, when it is not, why.

use serde::{Deserialize, Serialize};
use std::{
    fmt::Display,
    ops::Deref,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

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
    fn replace(&mut self, reason: Option<ReasonCode>, message: Option<String>) {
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
    fn lock(&self) -> MutexGuard<'_, StateResponse> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state as it is now.
    pub fn current(&self) -> StateResponse {
        self.lock().clone()
    }

    /// The application is not ready because of `reason`, which `message` puts into words.
    pub fn not_ready(&self, reason: ReasonCode, message: impl Display) {
        self.lock().replace(Some(reason), Some(message.to_string()));
    }

    /// The application is on its way to be ready, and nothing is wrong.
    pub fn starting(&self) {
        self.lock().replace(Some(ReasonCode::Starting), None);
    }

    /// The application waits for its first block template, and says so if nothing is wrong: an
    /// error that ended mining stays the reason until the application is ready.
    pub fn waiting_for_template(&self) {
        let mut state = self.lock();
        if state.reason == Some(ReasonCode::Starting) {
            state.message = Some(
                "Waiting for the first block template: the Bitcoin node may still be syncing"
                    .to_string(),
            );
        }
    }

    /// `reason` is no longer there. If it was what kept the application from being ready, the
    /// application is on its way again.
    pub fn recovered_from(&self, reason: ReasonCode) {
        let mut state = self.lock();
        if state.reason == Some(reason) {
            state.replace(Some(ReasonCode::Starting), None);
        }
    }
}

/// What a component stops on, for one that may itself stop the others it shares it with.
///
/// It is a [`CancellationToken`], which it dereferences to, tied to the [`AppState`] of the
/// application: the error a component cancels the token for is the reason the application reports.
/// Cancelling the token directly leaves the reason out.
#[derive(Debug, Clone, Default)]
pub struct StopHandle {
    token: CancellationToken,
    state: Arc<AppState>,
}

impl StopHandle {
    /// A handle that cancels `token` and reports to `state`.
    pub fn new(token: CancellationToken, state: Arc<AppState>) -> Self {
        Self { token, state }
    }

    /// The state this reports to.
    pub fn state(&self) -> &Arc<AppState> {
        &self.state
    }

    /// Cancels the token because of `error`, and reports it as `reason`.
    ///
    /// Does nothing once the token is cancelled. What fails from then on fails because of it.
    pub fn fail(&self, reason: ReasonCode, error: impl Display) {
        let mut state = self.state.lock();
        if !self.token.is_cancelled() {
            state.replace(Some(reason), Some(error.to_string()));
            self.token.cancel();
        }
    }

    /// Reports that the application accepts clients, unless the token is cancelled.
    pub fn report_ready(&self) {
        let mut state = self.state.lock();
        if !self.token.is_cancelled() {
            state.replace(None, None);
        }
    }
}

impl Deref for StopHandle {
    type Target = CancellationToken;

    fn deref(&self) -> &CancellationToken {
        &self.token
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_error_is_the_reason() {
        let handle = StopHandle::default();
        handle.report_ready();
        assert!(handle.state().current().ready);

        handle.fail(
            ReasonCode::TemplateProviderUnreachable,
            "connection refused",
        );
        assert!(handle.is_cancelled());
        // The error is followed by those of the components it takes down, and one of them may
        // have been about to report that it is ready.
        handle.fail(ReasonCode::InternalError, "channel closed");
        handle.report_ready();

        let state = handle.state().current();
        assert!(!state.ready);
        assert_eq!(state.reason, Some(ReasonCode::TemplateProviderUnreachable));
        assert_eq!(state.message.as_deref(), Some("connection refused"));
    }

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

    #[test]
    fn only_the_reason_that_is_gone_is_taken_back() {
        let state = AppState::default();
        state.not_ready(ReasonCode::InternalError, "poisoned lock");
        state.recovered_from(ReasonCode::TemplateProviderUnreachable);
        state.waiting_for_template();
        assert_eq!(state.current().reason, Some(ReasonCode::InternalError));
        assert_eq!(state.current().message.as_deref(), Some("poisoned lock"));

        state.recovered_from(ReasonCode::InternalError);
        assert_eq!(state.current().reason, Some(ReasonCode::Starting));
        assert_eq!(state.current().message, None);

        state.waiting_for_template();
        assert_eq!(state.current().reason, Some(ReasonCode::Starting));
        assert!(state.current().message.is_some());
    }
}
