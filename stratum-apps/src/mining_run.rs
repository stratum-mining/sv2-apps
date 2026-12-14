use crate::task_manager::{ChildTaskManager, TaskManager};
use std::{ops::Deref, time::Duration};
use tokio::time::Instant;

/// One run of mining, from when an application starts building the components that serve its
/// clients until it has torn them down.
///
/// The application outlives its mining runs, and so does what it serves besides mining, like the
/// monitoring API: when a run is over the application starts the next one.
///
/// The components of a run spawn their tasks on it, so that none of them outlives the run, and
/// stop when it is stopped: it dereferences to the [`ChildTaskManager`] it runs them with, and is
/// cheap to clone. It is stopped when the application shuts down, and by a component that hits an
/// error it cannot go on from, which ends the run and not the application.
///
/// Finishing the run and following it with the next one take the task manager of the
/// application, so they are left to the application, which made the run.
///
/// Leaving an upstream does not end a run: the application connects to another one within it, see
/// [`FallbackCoordinator`](crate::fallback_coordinator::FallbackCoordinator).
#[derive(Debug, Clone)]
pub struct MiningRun {
    // A child of the task manager of the application.
    tasks: ChildTaskManager,
    began: Instant,
}

impl Deref for MiningRun {
    type Target = ChildTaskManager;

    fn deref(&self) -> &ChildTaskManager {
        &self.tasks
    }
}

impl MiningRun {
    /// A run that begins now, of the application that `task_manager` is the task manager of.
    pub fn new(task_manager: &TaskManager) -> Self {
        Self {
            tasks: task_manager.child(),
            began: Instant::now(),
        }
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
        self.finish(task_manager).await;
        let _ = tokio::time::timeout_at(self.began + floor, task_manager.token().cancelled()).await;
        Self::new(task_manager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;
    use std::{pin::pin, sync::Arc};
    use tokio_util::sync::CancellationToken;

    const FLOOR: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn a_failed_component_ends_the_run_and_not_the_application() {
        let application = CancellationToken::new();
        let task_manager = TaskManager::new(application.clone());
        let run = MiningRun::new(&task_manager);
        let component = run.clone();

        component.cancel();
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
