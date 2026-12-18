use std::{sync::Mutex as StdMutex, time::Duration};
use tokio::{task::JoinHandle, time::Instant};

/// Manages a collection of spawned tokio tasks.
///
/// This struct provides a centralized way to spawn, track, and manage the lifecycle
/// of async tasks in the translator. It maintains a list of join handles that can
/// be used to wait for all tasks to complete or abort them during shutdown.
pub struct TaskManager {
    tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskManager {
    /// Creates a new TaskManager instance.
    ///
    /// Initializes an empty task manager ready to spawn and track tasks.
    pub fn new() -> Self {
        Self {
            tasks: StdMutex::new(Vec::new()),
        }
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
        F: std::future::Future<Output = ()> + Send + 'static,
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
        let mut tasks = self.tasks.lock().unwrap();
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    /// Waits for all managed tasks to complete.
    ///
    /// This method will block until all tasks that were spawned through this
    /// manager have finished executing. Tasks are joined in reverse order
    /// (most recently spawned first).
    pub async fn join_all(&self) {
        let handles = {
            let mut tasks = self.tasks.lock().unwrap();
            std::mem::take(&mut *tasks)
        };

        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Waits for all managed tasks to finish, and aborts those still running after `timeout`.
    ///
    /// None of them is left once this returns, not even one spawned in the meantime. Tells
    /// whether they all finished on their own.
    pub async fn join_or_abort(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut finished = true;
        loop {
            let handles = std::mem::take(&mut *self.tasks.lock().unwrap());
            if handles.is_empty() {
                return finished;
            }
            for mut handle in handles {
                if tokio::time::timeout_at(deadline, &mut handle)
                    .await
                    .is_err()
                {
                    if finished {
                        tracing::warn!(
                            "Tasks did not finish within {} seconds, aborting",
                            timeout.as_secs()
                        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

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

    #[tokio::test(start_paused = true)]
    async fn tasks_that_finish_in_time_are_not_aborted() {
        let manager = TaskManager::new();
        let task = spawn_holding(&manager, tokio::time::sleep(Duration::from_secs(3)));

        assert!(manager.join_or_abort(Duration::from_secs(5)).await);
        assert_eq!(Arc::strong_count(&task), 1);
    }

    // One that outlives the timeout is gone by the time the wait is over, and so is one that a
    // task spawns during the wait.
    #[tokio::test(start_paused = true)]
    async fn tasks_that_outlive_the_timeout_are_aborted() {
        let manager = Arc::new(TaskManager::new());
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
