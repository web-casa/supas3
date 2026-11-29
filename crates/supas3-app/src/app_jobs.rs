// SPDX-License-Identifier: AGPL-3.0-or-later
//! Work the application runs itself, outside the storage backend: copying on
//! this computer, moving, renaming folders. Each job runs on its own thread
//! and reports through a shared table the task center reads, the same way it
//! reads transfer events. Jobs do not survive a restart.

use crate::location::Location;
use crate::tasks::{Task, TaskFailure, TaskKind, TaskOrigin, TaskState};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct AppJobs {
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    /// The latest state of each job that changed since the last collection.
    changed: HashMap<String, Task>,
    /// How to ask a running job to stop.
    cancels: HashMap<String, Arc<AtomicBool>>,
}

/// What a job is, for the task center's row.
#[derive(Debug, Clone)]
pub struct JobLabel {
    pub kind: TaskKind,
    pub name: String,
    pub source: String,
    pub target: String,
}

/// Structured terminal outcome for rich application jobs (such as batch updates).
#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub state: TaskState,
    pub summary: Option<String>,
    pub failures: Vec<TaskFailure>,
    pub modified_count: usize,
}

/// What a running job sees: where to report progress, and whether it was
/// asked to stop. Cloning shares the same cancellation and progress counters,
/// allowing async callbacks to report progress safely.
#[derive(Clone)]
pub struct JobContext {
    id: String,
    label: JobLabel,
    affected: Vec<Location>,
    created_at: i64,
    cancel: Arc<AtomicBool>,
    last_processed: Arc<AtomicU64>,
    last_total: Arc<AtomicU64>,
    shared: Arc<Mutex<Shared>>,
}

impl JobContext {
    /// Whether the user cancelled. A job checks this between steps and
    /// returns `Err(JobError::Cancelled)` when it is set.
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Returns the shared cancellation token so async backend work can observe
    /// cancellation directly and stop claiming unstarted items.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// Reports how much is done, in whatever unit `total` uses. Uses monotonic
    /// updates so concurrent worker callbacks never cause progress flicker.
    pub fn progress(&self, processed: u64, total: u64) {
        let monotonic = self
            .last_processed
            .fetch_max(processed, Ordering::AcqRel)
            .max(processed);
        self.last_total.fetch_max(total, Ordering::AcqRel);
        let monotonic_total = self.last_total.load(Ordering::Acquire);
        self.report(
            TaskState::Running,
            monotonic,
            monotonic_total,
            None,
            Vec::new(),
            0,
        );
    }

    fn report(
        &self,
        state: TaskState,
        processed: u64,
        total: u64,
        outcome_summary: Option<String>,
        failures: Vec<TaskFailure>,
        modified_count: usize,
    ) {
        let task = Task {
            id: self.id.clone(),
            kind: self.label.kind,
            name: self.label.name.clone(),
            source: self.label.source.clone(),
            target: self.label.target.clone(),
            state,
            processed,
            total,
            bytes_per_second: 0.0,
            group: None,
            group_name: None,
            retryable: false,
            pausable: false,
            kept: false,
            origin: TaskOrigin::App,
            affected: self.affected.clone(),
            created_at: self.created_at,
            outcome_summary,
            failures,
            modified_count,
        };
        let mut shared = lock(&self.shared);
        // An end is never replaced by a later progress report, and a slower
        // concurrent Running report never rewinds an already-recorded count.
        if let Some(held) = shared.changed.get(&self.id) {
            if !held.state.is_active() {
                return;
            }
            if task.state == TaskState::Running
                && held.state == TaskState::Running
                && task.processed < held.processed
                && task.total <= held.total
            {
                return;
            }
        }
        shared.changed.insert(self.id.clone(), task);
    }
}

/// How a job ended without completing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobError {
    Cancelled,
    Failed(String),
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AppJobs {
    /// Starts `work` on its own thread and returns the job's id. `total` is
    /// the size of the work as first known; the job may report a better one.
    pub fn start(
        &self,
        label: JobLabel,
        total: u64,
        work: impl FnOnce(&JobContext) -> Result<(), JobError> + Send + 'static,
    ) -> String {
        self.start_with_outcome(label, Vec::new(), total, move |ctx| match work(ctx) {
            Ok(()) => JobOutcome {
                state: TaskState::Completed,
                summary: None,
                failures: Vec::new(),
                modified_count: 0,
            },
            Err(JobError::Cancelled) => JobOutcome {
                state: TaskState::Cancelled,
                summary: None,
                failures: Vec::new(),
                modified_count: 0,
            },
            Err(JobError::Failed(message)) => JobOutcome {
                state: TaskState::Failed(message),
                summary: None,
                failures: Vec::new(),
                modified_count: 0,
            },
        })
    }

    /// Starts a job that reports rich terminal details (partial failures,
    /// settled counts after cancellation, and affected locations).
    pub fn start_with_outcome(
        &self,
        label: JobLabel,
        affected: Vec<Location>,
        total: u64,
        work: impl FnOnce(&JobContext) -> JobOutcome + Send + 'static,
    ) -> String {
        let id = format!("app-{}", uuid_like());
        let cancel = Arc::new(AtomicBool::new(false));
        lock(&self.shared)
            .cancels
            .insert(id.clone(), cancel.clone());
        let context = JobContext {
            id: id.clone(),
            label,
            affected,
            created_at: now_millis(),
            cancel,
            last_processed: Arc::new(AtomicU64::new(0)),
            last_total: Arc::new(AtomicU64::new(total)),
            shared: self.shared.clone(),
        };
        context.report(TaskState::Queued, 0, total, None, Vec::new(), 0);
        let shared = self.shared.clone();
        let spawn_result = std::thread::Builder::new()
            .name("supas3-job".into())
            .spawn(move || {
                context.progress(0, total);
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&context)));
                let final_outcome = match outcome {
                    Ok(out) => out,
                    Err(_) => JobOutcome {
                        state: TaskState::Failed("The job stopped unexpectedly.".into()),
                        summary: None,
                        failures: Vec::new(),
                        modified_count: 0,
                    },
                };
                let processed = context.last_processed.load(Ordering::Relaxed);
                let final_total = context.last_total.load(Ordering::Relaxed);
                context.report(
                    final_outcome.state,
                    processed,
                    final_total,
                    final_outcome.summary,
                    final_outcome.failures,
                    final_outcome.modified_count,
                );
                lock(&shared).cancels.remove(&context.id);
            });
        if let Err(error) = spawn_result {
            log::error!("could not start background job {id}: {error}");
            let mut shared = lock(&self.shared);
            shared.cancels.remove(&id);
            if let Some(task) = shared.changed.get_mut(&id) {
                task.state = TaskState::Failed(format!("Could not start job: {error}"));
            }
        }
        id
    }

    /// Asks a job to stop. It ends at its next check, as cancelled.
    pub fn cancel(&self, id: &str) {
        if let Some(cancel) = lock(&self.shared).cancels.get(id) {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The jobs that changed since the last call.
    pub fn collect(&self) -> Vec<Task> {
        lock(&self.shared)
            .changed
            .drain()
            .map(|(_, task)| task)
            .collect()
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// A unique id without another dependency: time plus a counter.
fn uuid_like() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{:x}-{:x}",
        now_millis(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label() -> JobLabel {
        JobLabel {
            kind: TaskKind::LocalCopy,
            name: "a".into(),
            source: "/from".into(),
            target: "/to".into(),
        }
    }

    /// Collects until the job has ended, and returns its last state.
    fn wait(jobs: &AppJobs, id: &str) -> Task {
        for _ in 0..1000 {
            if let Some(task) = jobs
                .collect()
                .into_iter()
                .find(|task| task.id == id && !task.state.is_active())
            {
                return task;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the job did not end");
    }

    #[test]
    fn a_job_reports_progress_and_how_it_ended() {
        let jobs = AppJobs::default();
        let id = jobs.start(label(), 10, |job| {
            job.progress(10, 10);
            Ok(())
        });
        let task = wait(&jobs, &id);
        assert_eq!(task.state, TaskState::Completed);
        assert_eq!((task.processed, task.total), (10, 10));
        assert_eq!(task.origin, TaskOrigin::App);

        let failed = jobs.start(label(), 1, |_| Err(JobError::Failed("disk full".into())));
        assert_eq!(
            wait(&jobs, &failed).state,
            TaskState::Failed("disk full".into())
        );

        let panicked = jobs.start(label(), 1, |_| panic!("bug"));
        assert!(matches!(wait(&jobs, &panicked).state, TaskState::Failed(_)));
    }

    #[test]
    fn a_cancelled_job_ends_as_cancelled() {
        let jobs = AppJobs::default();
        let id = jobs.start(label(), 1, |job| {
            for _ in 0..500 {
                if job.cancelled() {
                    return Err(JobError::Cancelled);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(())
        });
        jobs.cancel(&id);
        assert_eq!(wait(&jobs, &id).state, TaskState::Cancelled);
    }

    #[test]
    fn final_progress_survives_a_collect_drain_before_the_job_ends() {
        use std::sync::{Arc, Barrier};
        let jobs = AppJobs::default();
        let reported = Arc::new(Barrier::new(2));
        let proceed = Arc::new(Barrier::new(2));
        let r = reported.clone();
        let p = proceed.clone();
        let id = jobs.start(label(), 0, move |job| {
            job.progress(42, 100);
            r.wait();
            p.wait();
            Err(JobError::Failed("stopped mid-way".into()))
        });
        reported.wait();
        // Draining `changed` while the job is running must not zero out its
        // final reported progress.
        let drained = jobs.collect();
        assert!(drained
            .iter()
            .any(|task| task.id == id && (task.processed, task.total) == (42, 100)));
        proceed.wait();
        let ended = wait(&jobs, &id);
        assert_eq!(ended.state, TaskState::Failed("stopped mid-way".into()));
        assert_eq!((ended.processed, ended.total), (42, 100));
    }
}
