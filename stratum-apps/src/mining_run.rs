use crate::{
    app_state::{AppState, ReasonCode, StopHandle},
    task_manager::TaskManager,
    utils::types::GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS,
};
use std::{fmt::Display, sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Why a mining run was stopped, see [`MiningRun::ended`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiningRunEnd {
    /// The application is shutting down.
    Shutdown,
    /// A component stopped on an error it could not go on from, or the runtime could not start
    /// one.
    Failed,
}

/// One run of mining, from when an application starts building the components that serve its
/// clients until it has torn them down.
///
/// The application outlives its mining runs, and so does what it serves besides mining, like the
/// monitoring API: when a run is over the application starts the next one. The components of a run
/// stop on [`MiningRun::stop_handle`]. It is cancelled when the application shuts down, and by a
/// component that hits an error it cannot go on from, which ends the run and not the application.
/// They spawn their tasks on [`MiningRun::task_manager`], so that none of them outlives the run.
///
/// The runs of an application share its [`MiningRun::state`], which tells whether it is mining and,
/// when it is not, what ended the last run.
///
/// Leaving an upstream does not end a run: the application connects to another one within it, see
/// [`FallbackCoordinator`](crate::fallback_coordinator::FallbackCoordinator).
pub struct MiningRun {
    application: CancellationToken,
    // Cancels a child of `application`.
    stop: StopHandle,
    task_manager: Arc<TaskManager>,
    began: Instant,
}

impl MiningRun {
    /// The first run of the application whose shutdown signal is `application`. It begins now.
    pub fn new(application: &CancellationToken) -> Self {
        Self::reporting_to(Arc::default(), application)
    }

    fn reporting_to(state: Arc<AppState>, application: &CancellationToken) -> Self {
        Self {
            application: application.clone(),
            stop: StopHandle::new(application.child_token(), state),
            task_manager: Arc::new(TaskManager::new()),
            began: Instant::now(),
        }
    }

    /// What the components of this run stop on, and end it with on an error they cannot go on
    /// from.
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    /// [`MiningRun::stop_handle`] for what only stops on it.
    pub fn stop_token(&self) -> CancellationToken {
        (*self.stop).clone()
    }

    /// The state of the application, the same for all its runs.
    pub fn state(&self) -> Arc<AppState> {
        self.stop.state().clone()
    }

    /// What the components of this run spawn their tasks on.
    pub fn task_manager(&self) -> Arc<TaskManager> {
        self.task_manager.clone()
    }

    /// Stops the run as a component that fails on `error` does, for a runtime that could not build
    /// or start one.
    pub fn fail(&self, reason: ReasonCode, error: impl Display) {
        self.stop.fail(reason, error);
    }

    /// Stops the run. Why is for the caller to report.
    pub fn stop(&self) {
        self.stop.cancel();
    }

    /// Resolves once the run is stopped, and tells why.
    pub async fn ended(&self) -> MiningRunEnd {
        // The application's signal cancels the run's too, so it is looked at first.
        tokio::select! {
            biased;
            _ = self.application.cancelled() => MiningRunEnd::Shutdown,
            _ = self.stop.cancelled() => MiningRunEnd::Failed,
        }
    }

    /// Stops the run and waits until none of its tasks is left, aborting those that outlive the
    /// graceful timeout. Tells whether they all finished on their own.
    pub async fn finish(&self) -> bool {
        self.stop.cancel();
        let timeout = Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS);
        self.task_manager.join_or_abort(timeout).await
    }

    /// Finishes the run and returns the one that follows.
    ///
    /// What made a run fail may make the next one fail too, so that one begins no sooner than
    /// `floor` after this one did, unless the application shuts down first.
    pub async fn next(self, floor: Duration) -> Self {
        // No component reports anything from here on.
        self.stop.cancel();
        let state = self.state();
        if state.current().ready && !self.application.is_cancelled() {
            // Whatever stopped the run did not say why.
            state.not_ready(
                ReasonCode::InternalError,
                "A component stopped, see the log",
            );
        }
        self.finish().await;
        let _ = tokio::time::timeout_at(self.began + floor, self.application.cancelled()).await;
        Self::reporting_to(state, &self.application)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;
    use std::pin::pin;

    const FLOOR: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn a_failed_component_ends_the_run_and_not_the_application() {
        let application = CancellationToken::new();
        let run = MiningRun::new(&application);
        assert!(run.ended().now_or_never().is_none());

        run.stop_handle()
            .fail(ReasonCode::InternalError, "poisoned lock");
        assert_eq!(run.ended().await, MiningRunEnd::Failed);
        assert!(!application.is_cancelled());
    }

    #[tokio::test]
    async fn a_shutdown_stops_the_run_and_is_told_from_a_failure() {
        let application = CancellationToken::new();
        let run = MiningRun::new(&application);

        application.cancel();
        assert!(run.stop_token().is_cancelled());
        assert_eq!(run.ended().await, MiningRunEnd::Shutdown);
    }

    #[tokio::test(start_paused = true)]
    async fn the_run_after_a_failed_one_is_held_back() {
        let run = MiningRun::new(&CancellationToken::new());
        let began = Instant::now();
        tokio::time::advance(Duration::from_secs(3)).await;
        run.stop();

        let next = run.next(FLOOR).await;
        assert_eq!(began.elapsed(), FLOOR);
        assert!(!next.stop_token().is_cancelled());

        // One that lasted longer than the floor is followed at once.
        tokio::time::advance(FLOOR * 2).await;
        next.stop();
        let before = Instant::now();
        next.next(FLOOR).await;
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    // What ended a run is the state of the application until the next one changes it.
    #[tokio::test(start_paused = true)]
    async fn the_state_outlives_the_run_that_failed() {
        let run = MiningRun::new(&CancellationToken::new());
        let state = run.state();
        run.stop_handle().report_ready();
        run.fail(ReasonCode::ListenerFailed, "address in use");

        let run = run.next(FLOOR).await;
        assert_eq!(state.current().reason, Some(ReasonCode::ListenerFailed));
        run.stop_handle().report_ready();
        assert!(state.current().ready);

        // Stopped without a reason, the application is not ready all the same.
        run.stop();
        run.next(FLOOR).await;
        assert_eq!(state.current().reason, Some(ReasonCode::InternalError));
    }

    // Neither a task that stops on the token nor one that never does is left in the next run.
    #[tokio::test(start_paused = true)]
    async fn no_task_outlives_its_run() {
        let run = MiningRun::new(&CancellationToken::new());
        let alive = Arc::new(());
        let (stops, stuck) = (alive.clone(), alive.clone());
        let stop = run.stop_token();
        run.task_manager().spawn(async move {
            let _alive = stops;
            stop.cancelled().await;
        });
        run.task_manager().spawn(async move {
            let _alive = stuck;
            std::future::pending().await
        });

        run.next(FLOOR).await;
        assert_eq!(Arc::strong_count(&alive), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_is_not_held_back() {
        let application = CancellationToken::new();
        let run = MiningRun::new(&application);
        run.stop();
        let mut next = pin!(run.next(FLOOR));
        assert!(next.as_mut().now_or_never().is_none());

        application.cancel();
        let before = Instant::now();
        let next = next.await;
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(next.ended().await, MiningRunEnd::Shutdown);
    }
}
