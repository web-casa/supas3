// SPDX-License-Identifier: AGPL-3.0-or-later
//! Giving every object under a folder the same canned ACL with bounded
//! concurrency, as an application job the user can cancel.

use crate::app_jobs::{JobContext, JobError};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// The most objects a folder may hold for this; more is refused up front.
pub const FOLDER_ACCESS_LIMIT: usize = 1_000;

/// Maximum concurrent per-object ACL updates after the initial probe succeeds.
const ACCESS_CONCURRENCY: usize = 6;

/// What the job needs from storage.
pub trait AccessBackend: Sync {
    /// Gives one object the ACL chosen for the job.
    fn set(&self, key: &str) -> Result<(), String>;
    /// The connection's identity now, to notice it being edited meanwhile.
    fn identity(&self) -> Option<String>;
}

/// What the job did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub changed: usize,
    pub failed: usize,
    /// Not reached, after a cancel or a stop.
    pub left: usize,
    pub first_error: Option<String>,
    /// The connection changed while the job ran, which stopped it.
    pub connection_changed: bool,
}

/// What a job checks between objects.
pub trait Control: Sync {
    fn cancelled(&self) -> bool;
    fn progress(&self, done: u64, total: u64);
}

impl Control for JobContext {
    fn cancelled(&self) -> bool {
        JobContext::cancelled(self)
    }

    fn progress(&self, done: u64, total: u64) {
        JobContext::progress(self, done, total)
    }
}

/// Sets the ACL of each key, probing the first object sequentially so a
/// blanket refusal stops immediately, then processing remaining objects with
/// bounded concurrency while the connection is unchanged and not cancelled.
pub fn run(
    keys: &[String],
    identity: &str,
    backend: &dyn AccessBackend,
    control: &dyn Control,
) -> Report {
    let mut report = Report::default();
    if keys.is_empty() {
        return report;
    }
    let total = keys.len() as u64;

    // Probe object #0 sequentially first: if the bucket or provider refuses
    // ACL writes outright, fail fast without touching the rest.
    if control.cancelled() {
        report.left = keys.len();
        return report;
    }
    if backend.identity().as_deref() != Some(identity) {
        report.connection_changed = true;
        report.left = keys.len();
        return report;
    }
    match backend.set(&keys[0]) {
        Ok(()) => report.changed = 1,
        Err(error) => {
            report.failed = 1;
            report.first_error = Some(error);
            report.left = keys.len() - 1;
            return report;
        }
    }
    control.progress(1, total);

    let rest = &keys[1..];
    if rest.is_empty() {
        return report;
    }

    let next_index = AtomicUsize::new(0);
    let completed = AtomicUsize::new(1);
    let changed = AtomicUsize::new(1);
    let failed = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let connection_changed = AtomicBool::new(false);
    let first_error: Mutex<Option<String>> = Mutex::new(None);
    let workers = ACCESS_CONCURRENCY.min(rest.len());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if control.cancelled() {
                    stop.store(true, Ordering::Release);
                    break;
                }
                if backend.identity().as_deref() != Some(identity) {
                    connection_changed.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                    break;
                }
                let idx = next_index.fetch_add(1, Ordering::AcqRel);
                let Some(key) = rest.get(idx) else {
                    break;
                };
                match backend.set(key) {
                    Ok(()) => {
                        changed.fetch_add(1, Ordering::AcqRel);
                    }
                    Err(error) => {
                        failed.fetch_add(1, Ordering::AcqRel);
                        let mut slot = first_error
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        slot.get_or_insert(error);
                    }
                }
                let done = completed.fetch_add(1, Ordering::AcqRel) + 1;
                control.progress(done as u64, total);
            });
        }
    });

    report.changed = changed.load(Ordering::Acquire);
    report.failed = failed.load(Ordering::Acquire);
    report.left = keys.len().saturating_sub(report.changed + report.failed);
    report.first_error = first_error
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    report.connection_changed = connection_changed.load(Ordering::Acquire);
    report
}

/// How the job ends in the task center: completed only when every object
/// was changed; cancelled when the user stopped it with nothing failed;
/// otherwise failed, saying what was done.
pub fn outcome(
    report: &Report,
    cancelled: bool,
    summary: impl Fn(&Report) -> String,
) -> Result<(), JobError> {
    if report.failed == 0 && report.left == 0 && !report.connection_changed {
        Ok(())
    } else if cancelled && report.failed == 0 && !report.connection_changed {
        Err(JobError::Cancelled)
    } else {
        Err(JobError::Failed(summary(report)))
    }
}

#[cfg(test)]
mod tests {
    use super::{outcome, run, AccessBackend, Control, Report};
    use crate::app_jobs::JobError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, Mutex};

    struct Fake {
        refuse: &'static str,
        identity: Mutex<Vec<&'static str>>,
        set: Mutex<Vec<String>>,
    }

    impl AccessBackend for Fake {
        fn set(&self, key: &str) -> Result<(), String> {
            self.set.lock().unwrap().push(key.to_string());
            if key == self.refuse {
                Err(format!("refused {key}"))
            } else {
                Ok(())
            }
        }

        fn identity(&self) -> Option<String> {
            let mut identities = self.identity.lock().unwrap();
            let now = if identities.len() > 1 {
                identities.remove(0)
            } else {
                identities[0]
            };
            Some(now.to_string())
        }
    }

    struct Stop(AtomicUsize);

    impl Control for Stop {
        fn cancelled(&self) -> bool {
            let left = self.0.load(Ordering::Acquire);
            if left == 0 {
                true
            } else {
                self.0.fetch_sub(1, Ordering::AcqRel);
                false
            }
        }

        fn progress(&self, _: u64, _: u64) {}
    }

    fn keys(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn every_object_is_tried_and_failures_are_counted() {
        let fake = Fake {
            refuse: "b",
            identity: Mutex::new(vec!["id"]),
            set: Mutex::default(),
        };
        let report = run(
            &keys(&["a", "b", "c"]),
            "id",
            &fake,
            &Stop(AtomicUsize::new(9)),
        );
        assert_eq!(fake.set.lock().unwrap().len(), 3);
        assert_eq!((report.changed, report.failed, report.left), (2, 1, 0));
        assert!(
            matches!(outcome(&report, false, |_| "summary".into()), Err(JobError::Failed(s)) if s == "summary")
        );

        // Refused at the very first object: the rest is not tried.
        let fake = Fake {
            refuse: "a",
            identity: Mutex::new(vec!["id"]),
            set: Mutex::default(),
        };
        let report = run(
            &keys(&["a", "b", "c"]),
            "id",
            &fake,
            &Stop(AtomicUsize::new(9)),
        );
        assert_eq!(*fake.set.lock().unwrap(), ["a"]);
        assert_eq!((report.changed, report.failed, report.left), (0, 1, 2));
        assert_eq!(report.first_error.as_deref(), Some("refused a"));
    }

    #[test]
    fn a_cancel_or_an_edited_connection_stops_before_the_next_object() {
        let fake = Fake {
            refuse: "",
            identity: Mutex::new(vec!["id"]),
            set: Mutex::default(),
        };
        let report = run(
            &keys(&["a", "b", "c"]),
            "id",
            &fake,
            &Stop(AtomicUsize::new(1)),
        );
        assert_eq!((report.changed, report.left), (1, 2));
        assert_eq!(
            outcome(&report, true, |_| String::new()),
            Err(JobError::Cancelled)
        );

        let fake = Fake {
            refuse: "",
            identity: Mutex::new(vec!["id", "other"]),
            set: Mutex::default(),
        };
        let report = run(&keys(&["a", "b"]), "id", &fake, &Stop(AtomicUsize::new(9)));
        assert_eq!(*fake.set.lock().unwrap(), ["a"]);
        assert!(report.connection_changed);
        assert_eq!(report.left, 1);
        assert!(outcome(&report, false, |_| String::new()).is_err());

        let all = Report {
            changed: 2,
            ..Report::default()
        };
        assert_eq!(outcome(&all, false, |_| String::new()), Ok(()));
    }

    #[test]
    fn remaining_objects_run_concurrently_after_probe() {
        struct Parallel {
            barrier: Barrier,
        }
        impl AccessBackend for Parallel {
            fn set(&self, key: &str) -> Result<(), String> {
                if key != "a" {
                    self.barrier.wait();
                }
                Ok(())
            }
            fn identity(&self) -> Option<String> {
                Some("id".into())
            }
        }
        let backend = Parallel {
            barrier: Barrier::new(2),
        };
        let report = run(
            &keys(&["a", "b", "c"]),
            "id",
            &backend,
            &Stop(AtomicUsize::new(99)),
        );
        assert_eq!((report.changed, report.failed, report.left), (3, 0, 0));
    }
}
