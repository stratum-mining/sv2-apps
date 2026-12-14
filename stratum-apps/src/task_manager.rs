use crate::utils::types::GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS;
use std::{
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

// What a task manager runs its tasks with: the token they stop on, and their handles to wait for
// them with.
#[derive(Debug, Default)]
struct Tasks {
    token: CancellationToken,
    handles: StdMutex<Vec<JoinHandle<()>>>,
}

impl Tasks {
    #[track_caller]
    fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        use tracing::Instrument;
        let location = std::panic::Location::caller();
        let span = tracing::trace_span!(
            "task",
            file = location.file(),
            line = location.line(),
            column = location.column(),
        );

        let handle = tokio::spawn(fut.instrument(span));
        let mut handles = self.handles.lock().unwrap();
        handles.retain(|h| !h.is_finished());
        handles.push(handle);
    }

    // Waits for the tasks to finish, and aborts those still running at `deadline`. None of them
    // is left once this returns, not even one spawned in the meantime. Tells whether they all
    // finished on their own.
    async fn join_or_abort(&self, deadline: Instant) -> bool {
        let mut finished = true;
        loop {
            let handles = std::mem::take(&mut *self.handles.lock().unwrap());
            if handles.is_empty() {
                return finished;
            }
            for mut handle in handles {
                if tokio::time::timeout_at(deadline, &mut handle)
                    .await
                    .is_err()
                {
                    if finished {
                        tracing::warn!("Tasks did not finish in time, aborting");
                        finished = false;
                    }
                    // An aborted task is gone only once it has been waited for.
                    handle.abort();
                    let _ = handle.await;
                }
            }
        }
    }
}

fn graceful_deadline() -> Instant {
    Instant::now() + Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECONDS)
}

/// Runs the tasks of an application: it spawns them, tells them to stop, and waits for them.
///
/// An application makes one when it starts, from its shutdown signal, which is the
/// [`CancellationToken`] its tasks stop on. It runs what lasts as long as the application does.
/// What the application tears down and builds anew in the meantime, like a mining run, gets a
/// [`TaskManager::child`].
///
/// Waiting for tasks, its own and those of its children, is only done through this task manager,
/// which the tasks themselves do not hold.
#[derive(Debug, Default)]
pub struct TaskManager {
    tasks: Tasks,
    // The children that were not finished yet.
    children: StdMutex<Vec<Arc<Tasks>>>,
}

impl TaskManager {
    /// The task manager of an application, whose tasks stop on `token`: the shutdown signal of the
    /// application.
    pub fn new(token: CancellationToken) -> Self {
        Self {
            tasks: Tasks {
                token,
                ..Tasks::default()
            },
            ..Self::default()
        }
    }

    /// A task manager for a part of what this one runs, with no task yet.
    ///
    /// Its tasks stop when it is stopped and when this one is. They are waited for with
    /// [`TaskManager::finish_child`], or with [`TaskManager::finish`] at the latest.
    pub fn child(&self) -> ChildTaskManager {
        let child = Arc::new(Tasks {
            token: self.tasks.token.child_token(),
            ..Tasks::default()
        });
        self.children.lock().unwrap().push(child.clone());
        ChildTaskManager(child)
    }

    /// What the tasks stop on.
    pub fn token(&self) -> &CancellationToken {
        &self.tasks.token
    }

    /// Spawns a new async task and adds it to the managed collection.
    ///
    /// The task will be tracked by this manager and can be waited for or aborted
    /// using the other methods.
    ///
    /// # Arguments
    /// * `fut` - The future to spawn as a task
    #[track_caller]
    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn(fut);
    }

    /// Waits for all the tasks of this task manager to finish, those of its children left out,
    /// and aborts those still running after `timeout`.
    ///
    /// None of them is left once this returns, not even one spawned in the meantime. Tells
    /// whether they all finished on their own.
    pub async fn join_or_abort(&self, timeout: Duration) -> bool {
        self.tasks.join_or_abort(Instant::now() + timeout).await
    }

    /// Tells the tasks of `child` to stop and waits until none of them is left, aborting those
    /// that outlive the graceful timeout. This task manager and its other children go on. Tells
    /// whether the tasks all finished on their own.
    pub async fn finish_child(&self, child: &ChildTaskManager) -> bool {
        child.cancel();
        self.children
            .lock()
            .unwrap()
            .retain(|tasks| !Arc::ptr_eq(tasks, &child.0));
        child.0.join_or_abort(graceful_deadline()).await
    }

    /// Tells all the tasks to stop, those of the children included, and waits until none of them
    /// is left, aborting those that outlive the graceful timeout. Tells whether they all
    /// finished on their own.
    pub async fn finish(&self) -> bool {
        self.tasks.token.cancel();
        let deadline = graceful_deadline();
        let mut finished = true;
        loop {
            let children = std::mem::take(&mut *self.children.lock().unwrap());
            if children.is_empty() {
                break;
            }
            for child in children {
                finished &= child.join_or_abort(deadline).await;
            }
        }
        self.tasks.join_or_abort(deadline).await && finished
    }
}

/// Runs the tasks of a part of an application, which is stopped and waited for while the
/// application goes on. It is made with [`TaskManager::child`], and has no children of its own.
///
/// What it runs holds a clone of it, which is cheap, to spawn its tasks on it and to stop when it
/// is stopped, which it is when the application is. Waiting for the tasks is not done through
/// it: that is for whoever holds the task manager it is a child of.
#[derive(Debug, Clone, Default)]
pub struct ChildTaskManager(Arc<Tasks>);

impl ChildTaskManager {
    /// What the tasks stop on, for what takes a token: a child of the token of the application.
    pub fn token(&self) -> CancellationToken {
        self.0.token.clone()
    }

    /// A token that is cancelled when the tasks are told to stop, and that can be cancelled apart
    /// from them: for a part of what this runs that stops on its own, like a connection.
    pub fn child_token(&self) -> CancellationToken {
        self.0.token.child_token()
    }

    /// Resolves once the tasks are told to stop.
    pub fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.0.token.cancelled()
    }

    /// Whether the tasks were told to stop.
    pub fn is_cancelled(&self) -> bool {
        self.0.token.is_cancelled()
    }

    /// Tells the tasks to stop.
    pub fn cancel(&self) {
        self.0.token.cancel();
    }

    /// Spawns a task, as [`TaskManager::spawn`] does.
    #[track_caller]
    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.0.spawn(fut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A task holds its clone of the returned handle for as long as it exists.
    fn spawn_holding(
        manager: &TaskManager,
        fut: impl Future<Output = ()> + Send + 'static,
    ) -> Arc<()> {
        let held = Arc::new(());
        let holder = held.clone();
        manager.spawn(async move {
            let _holder = holder;
            fut.await;
        });
        held
    }

    // Holds the returned handle until `child` is told to stop.
    fn spawn_stopping_with(child: &ChildTaskManager) -> Arc<()> {
        let held = Arc::new(());
        let (holder, stopped) = (held.clone(), child.clone());
        child.spawn(async move {
            let _holder = holder;
            stopped.cancelled().await;
        });
        held
    }

    // A child is stopped and waited for while its parent and the other children go on.
    #[tokio::test(start_paused = true)]
    async fn a_child_is_finished_apart_from_its_parent() {
        let parent = TaskManager::new(CancellationToken::new());
        let (child, other) = (parent.child(), parent.child());
        let (of_child, of_other) = (spawn_stopping_with(&child), spawn_stopping_with(&other));
        let stop = parent.token().clone();
        let of_parent = spawn_holding(&parent, async move { stop.cancelled().await });

        assert!(parent.finish_child(&child).await);
        assert_eq!(Arc::strong_count(&of_child), 1);
        assert!(!parent.token().is_cancelled() && !other.is_cancelled());
        assert_eq!(Arc::strong_count(&of_other), 2);
        assert_eq!(Arc::strong_count(&of_parent), 2);
    }

    // The children stop when their parent does, and it waits for their tasks as for its own.
    #[tokio::test(start_paused = true)]
    async fn a_parent_finishes_the_children_it_did_not_finish_yet() {
        let parent = TaskManager::new(CancellationToken::new());
        let child = parent.child();
        let of_child = spawn_stopping_with(&child);
        let stuck = Arc::new(());
        child.spawn({
            let stuck = stuck.clone();
            async move {
                let _stuck = stuck;
                std::future::pending().await
            }
        });

        // One task of the child never stops, and is aborted.
        assert!(!parent.finish().await);
        assert!(child.is_cancelled());
        assert_eq!(Arc::strong_count(&of_child), 1);
        assert_eq!(Arc::strong_count(&stuck), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_that_finish_in_time_are_not_aborted() {
        let manager = TaskManager::default();
        let task = spawn_holding(&manager, tokio::time::sleep(Duration::from_secs(3)));

        assert!(manager.join_or_abort(Duration::from_secs(5)).await);
        assert_eq!(Arc::strong_count(&task), 1);
    }

    // One that outlives the timeout is gone by the time the wait is over, and so is one that a
    // task spawns during the wait.
    #[tokio::test(start_paused = true)]
    async fn tasks_that_outlive_the_timeout_are_aborted() {
        let manager = Arc::<TaskManager>::default();
        let stuck = spawn_holding(&manager, std::future::pending());
        let late = Arc::new(());
        manager.spawn({
            let (spawner, late) = (manager.clone(), late.clone());
            async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                spawner.spawn(async move {
                    let _late = late;
                    std::future::pending().await
                });
            }
        });

        assert!(!manager.join_or_abort(Duration::from_secs(5)).await);
        assert_eq!(Arc::strong_count(&stuck), 1);
        assert_eq!(Arc::strong_count(&late), 1);
    }
}
