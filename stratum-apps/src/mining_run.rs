use crate::{
    app_state::{AppState, ReasonCode, StateResponse},
    task_manager::{ChildTaskManager, TaskManager},
};
use std::{fmt::Display, ops::Deref, sync::Arc, time::Duration};
use tokio::time::Instant;

/// One run of mining, from when an application starts building the components that serve its
/// clients until it has torn them down.
///
/// The application outlives its mining runs, and so does what it serves besides mining, like the
/// monitoring API: when a run is over the application starts the next one.
///
/// The components of a run each hold a clone of it, which is cheap. They spawn their tasks on it,
/// so that none of them outlives the run, and stop when it is stopped: it dereferences to the
/// [`ChildTaskManager`] it runs them with. It is stopped when the application shuts down, and by
/// a component that hits an error it cannot go on from, with [`MiningRun::fail`]: that ends the
/// run and not the application, and the error is the reason the application reports.
///
/// Finishing the run and following it with the next one take the task manager of the
/// application, so they are left to the application, which made the run.
///
/// The runs of an application share its [`MiningRun::state`], which tells whether it is mining and,
/// when it is not, what ended the last run.
///
/// Leaving an upstream does not end a run: the application connects to another one within it, see
/// [`FallbackCoordinator`](crate::fallback_coordinator::FallbackCoordinator).
#[derive(Debug, Clone)]
pub struct MiningRun {
    // A child of the task manager of the application.
    tasks: ChildTaskManager,
    state: Arc<AppState>,
    began: Instant,
}

impl Deref for MiningRun {
    type Target = ChildTaskManager;

    fn deref(&self) -> &ChildTaskManager {
        &self.tasks
    }
}

impl MiningRun {
    /// The first run of the application that `task_manager` is the task manager of. It begins
    /// now.
    pub fn new(task_manager: &TaskManager) -> Self {
        Self::reporting_to(Arc::default(), task_manager)
    }

    fn reporting_to(state: Arc<AppState>, task_manager: &TaskManager) -> Self {
        Self {
            tasks: task_manager.child(),
            state,
            began: Instant::now(),
        }
    }

    /// The state of the application, the same for all its runs.
    pub fn state(&self) -> &Arc<AppState> {
        &self.state
    }

    // Makes `report` on the state of the application, unless the run is stopped. Looking at that
    // and reporting are one step, so nothing is reported after the report that stops the run.
    fn report(&self, report: impl FnOnce(&mut StateResponse)) {
        let mut state = self.state.lock();
        if !self.tasks.is_cancelled() {
            report(&mut state);
        }
    }

    /// Stops the run because of `error`, and reports it as `reason`: for a component that hits an
    /// error it cannot go on from, and for a runtime that could not build or start one.
    ///
    /// Does nothing once the run is stopped. What fails from then on fails because of it.
    pub fn fail(&self, reason: ReasonCode, error: impl Display) {
        self.report(|state| {
            state.replace(Some(reason), Some(error.to_string()));
            self.tasks.cancel();
        });
    }

    /// Reports that the application accepts clients, unless the run is stopped.
    pub fn report_ready(&self) {
        self.report(|state| state.replace(None, None));
    }

    /// Reports that the application is on its way to be ready and that nothing is wrong, unless
    /// the run is stopped.
    pub fn report_starting(&self) {
        self.report(|state| state.replace(Some(ReasonCode::Starting), None));
    }

    /// Reports that the application is not ready because of `reason`, which `message` puts into
    /// words, while the run goes on. Does nothing once the run is stopped.
    pub fn report_not_ready(&self, reason: ReasonCode, message: impl Display) {
        self.report(|state| state.replace(Some(reason), Some(message.to_string())));
    }

    /// Reports that `reason` is no longer there, unless the run is stopped. If it was what kept
    /// the application from being ready, the application is on its way again.
    pub fn report_recovered_from(&self, reason: ReasonCode) {
        self.report(|state| {
            if state.reason == Some(reason) {
                state.replace(Some(ReasonCode::Starting), None);
            }
        });
    }

    /// Reports that the application waits for its first block template, unless the run is
    /// stopped. It says so if nothing is wrong: an error that ended mining stays the reason until
    /// the application is ready.
    pub fn report_waiting_for_template(&self) {
        self.report(|state| {
            if state.reason == Some(ReasonCode::Starting) {
                state.message = Some(
                    "Waiting for the first block template: the Bitcoin node may still be syncing"
                        .to_string(),
                );
            }
        });
    }

    /// Stops the run and waits until none of its tasks is left, aborting those that outlive the
    /// graceful timeout. Tells whether they all finished on their own.
    ///
    /// `task_manager` is the task manager of the application, which the run is a child of: only
    /// what holds it can wait for the tasks of the run.
    pub async fn finish(&self, task_manager: &TaskManager) -> bool {
        task_manager.finish_child(&self.tasks).await
    }

    /// Finishes the run and returns the one that follows, a child of `task_manager` like this
    /// one: the task manager of the application.
    ///
    /// What made a run fail may make the next one fail too, so that one begins no sooner than
    /// `floor` after this one did, unless the application shuts down first.
    pub async fn next(self, task_manager: &TaskManager, floor: Duration) -> Self {
        // No component reports anything from here on.
        self.cancel();
        if self.state.current().ready && !task_manager.token().is_cancelled() {
            // Whatever stopped the run did not say why.
            self.state.not_ready(
                ReasonCode::InternalError,
                "A component stopped, see the log",
            );
        }
        self.finish(task_manager).await;
        let _ = tokio::time::timeout_at(self.began + floor, task_manager.token().cancelled()).await;
        Self::reporting_to(self.state.clone(), task_manager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;
    use std::pin::pin;
    use tokio_util::sync::CancellationToken;

    const FLOOR: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn a_failed_component_ends_the_run_and_not_the_application() {
        let application = CancellationToken::new();
        let task_manager = TaskManager::new(application.clone());
        let run = MiningRun::new(&task_manager);
        let component = run.clone();

        component.fail(ReasonCode::InternalError, "poisoned lock");
        assert!(run.is_cancelled());
        assert!(!application.is_cancelled());
    }

    #[tokio::test]
    async fn a_shutdown_stops_the_run() {
        let application = CancellationToken::new();
        let task_manager = TaskManager::new(application.clone());
        let run = MiningRun::new(&task_manager);

        application.cancel();
        assert!(run.is_cancelled());
    }

    #[test]
    fn the_first_error_is_the_reason() {
        let run = MiningRun::new(&TaskManager::default());
        run.report_ready();
        assert!(run.state().current().ready);

        run.fail(
            ReasonCode::TemplateProviderUnreachable,
            "connection refused",
        );
        assert!(run.is_cancelled());
        // The error is followed by those of the components it takes down, and one of them may
        // have been about to report something else.
        run.fail(ReasonCode::InternalError, "channel closed");
        run.report_ready();
        run.report_starting();
        run.report_not_ready(ReasonCode::NoServerAvailable, "no upstream answers");
        run.report_recovered_from(ReasonCode::TemplateProviderUnreachable);

        let state = run.state().current();
        assert!(!state.ready);
        assert_eq!(state.reason, Some(ReasonCode::TemplateProviderUnreachable));
        assert_eq!(state.message.as_deref(), Some("connection refused"));
    }

    #[test]
    fn only_the_reason_that_is_gone_is_taken_back() {
        let run = MiningRun::new(&TaskManager::default());
        let state = run.state();
        state.not_ready(ReasonCode::InternalError, "poisoned lock");
        run.report_recovered_from(ReasonCode::TemplateProviderUnreachable);
        run.report_waiting_for_template();
        assert_eq!(state.current().reason, Some(ReasonCode::InternalError));
        assert_eq!(state.current().message.as_deref(), Some("poisoned lock"));

        run.report_recovered_from(ReasonCode::InternalError);
        assert_eq!(state.current().reason, Some(ReasonCode::Starting));
        assert_eq!(state.current().message, None);

        run.report_waiting_for_template();
        assert_eq!(state.current().reason, Some(ReasonCode::Starting));
        assert!(state.current().message.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn the_run_after_a_failed_one_is_held_back() {
        let task_manager = TaskManager::default();
        let run = MiningRun::new(&task_manager);
        let began = Instant::now();
        tokio::time::advance(Duration::from_secs(3)).await;
        run.cancel();

        let next = run.next(&task_manager, FLOOR).await;
        assert_eq!(began.elapsed(), FLOOR);
        assert!(!next.is_cancelled());

        // One that lasted longer than the floor is followed at once.
        tokio::time::advance(FLOOR * 2).await;
        next.cancel();
        let before = Instant::now();
        next.next(&task_manager, FLOOR).await;
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    // What ended a run is the state of the application until the next one changes it.
    #[tokio::test(start_paused = true)]
    async fn the_state_outlives_the_run_that_failed() {
        let task_manager = TaskManager::default();
        let run = MiningRun::new(&task_manager);
        let state = run.state().clone();
        run.report_ready();
        run.fail(ReasonCode::ListenerFailed, "address in use");

        let run = run.next(&task_manager, FLOOR).await;
        assert_eq!(state.current().reason, Some(ReasonCode::ListenerFailed));
        run.report_ready();
        assert!(state.current().ready);

        // Stopped without a reason, the application is not ready all the same.
        run.cancel();
        run.next(&task_manager, FLOOR).await;
        assert_eq!(state.current().reason, Some(ReasonCode::InternalError));
    }

    // Neither a task that stops on the token nor one that never does is left in the next run.
    #[tokio::test(start_paused = true)]
    async fn no_task_outlives_its_run() {
        let task_manager = TaskManager::default();
        let run = MiningRun::new(&task_manager);
        let alive = Arc::new(());
        let (stops, stuck) = (alive.clone(), alive.clone());
        let component = run.clone();
        run.spawn(async move {
            let _alive = stops;
            component.cancelled().await;
        });
        run.spawn(async move {
            let _alive = stuck;
            std::future::pending().await
        });

        run.next(&task_manager, FLOOR).await;
        assert_eq!(Arc::strong_count(&alive), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_is_not_held_back() {
        let application = CancellationToken::new();
        let task_manager = TaskManager::new(application.clone());
        let run = MiningRun::new(&task_manager);
        run.cancel();
        let mut next = pin!(run.next(&task_manager, FLOOR));
        assert!(next.as_mut().now_or_never().is_none());

        application.cancel();
        let before = Instant::now();
        let next = next.await;
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert!(next.is_cancelled());
    }
}
