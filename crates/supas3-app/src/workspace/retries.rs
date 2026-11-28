// SPDX-License-Identifier: AGPL-3.0-or-later

use super::Workspace;
use crate::app_state::AppBackend;
use crate::tasks::{TaskKind, TaskState};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::*;
use rust_i18n::t;

impl Workspace {
    /// Schedules a retry of a transfer the network cut short, if it is one
    /// to retry and retries are left.
    /// Retries, after a wait, failed transfers the network cut short, and
    /// says so once for all of them.
    pub(super) fn consider_retries(
        &mut self,
        failed: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let mut candidates = Vec::new();
        for (id, message) in failed {
            let done = self.retries.remove(&id).unwrap_or(0);
            if !crate::auto_retry::transient(&message) || done >= crate::auto_retry::MAX_ATTEMPTS {
                continue;
            }
            let Some(task) = self.task_center.read(cx).task(&id) else {
                continue;
            };
            if task.origin == crate::tasks::TaskOrigin::Transfer
                && matches!(
                    task.kind,
                    TaskKind::Upload | TaskKind::Download | TaskKind::Copy
                )
            {
                candidates.push((id, done + 1, task.name));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        cx.spawn(async move |workspace, cx| {
            // Syncs, imports, restores and moves handle their own failures.
            let ids = candidates.iter().map(|(id, ..)| id.clone()).collect();
            let eligible = requests.auto_retry_eligible(ids).await.unwrap_or_default();
            let chosen: Vec<_> = candidates
                .into_iter()
                .filter(|(id, ..)| eligible.contains(id))
                .map(|(id, attempt, name)| {
                    // Spread at random, so transfers cut off together do
                    // not all come back at once.
                    let jitter = std::hash::BuildHasher::hash_one(
                        &std::collections::hash_map::RandomState::new(),
                        &id,
                    ) as f64
                        / u64::MAX as f64;
                    let wait = crate::auto_retry::delay(attempt, jitter);
                    (id, attempt, name, wait)
                })
                .collect();
            let _ = workspace.update(cx, |workspace, cx| {
                let message = match chosen.as_slice() {
                    [] => return,
                    [(_, attempt, name, wait)] => t!(
                        "retry.scheduled",
                        name = name.as_str(),
                        seconds = wait.as_secs(),
                        attempt = attempt,
                        of = crate::auto_retry::MAX_ATTEMPTS
                    ),
                    many => t!(
                        "retry.scheduled_many",
                        count = many.len(),
                        seconds = many
                            .iter()
                            .map(|(.., wait)| wait.as_secs())
                            .min()
                            .unwrap_or(0)
                    ),
                };
                workspace.notify_in_window(NotificationType::Info, message.into_owned(), cx);
                for (id, attempt, name, wait) in chosen {
                    workspace.retry_later(id, attempt, name, wait, cx);
                }
            });
        })
        .detach();
    }

    /// Retries one failed transfer after `wait`, unless it was removed from
    /// the list or retried by hand meanwhile.
    fn retry_later(
        &mut self,
        id: String,
        attempt: u32,
        name: String,
        wait: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |workspace, cx| {
            cx.background_executor().timer(wait).await;
            // Removed or retried by hand meanwhile: the user took it over.
            let still_failed = workspace
                .read_with(cx, |workspace, cx| {
                    workspace
                        .task_center
                        .read(cx)
                        .task(&id)
                        .is_some_and(|task| matches!(task.state, TaskState::Failed(_)))
                })
                .unwrap_or(false);
            let Some(requests) = cx.update(|cx| AppBackend::requests(cx)) else {
                return;
            };
            if !still_failed || !crate::auto_retry::claim(&id) {
                return;
            }
            // One that kept what it sent goes on under its own id: follow
            // it again from now.
            let ended_as = workspace
                .update(cx, |workspace, cx| {
                    let kept = workspace
                        .task_center
                        .read(cx)
                        .task(&id)
                        .is_some_and(|task| task.kept);
                    kept.then(|| {
                        workspace
                            .task_center
                            .update(cx, |center, cx| center.requeue(&id, cx))
                    })
                    .flatten()
                })
                .ok()
                .flatten();
            let result = requests.auto_retry(id.clone()).await;
            // Queued anew: the old transfer stays taken, as it is gone. One
            // that goes on under its own id may need retrying again.
            let same =
                matches!(&result, Ok(crate::backend::AutoRetry::Queued(new_id)) if *new_id == id);
            if !matches!(result, Ok(crate::backend::AutoRetry::Queued(_))) || same {
                crate::auto_retry::release(&id);
            }
            let _ = workspace.update(cx, |workspace, cx| {
                if let Some(state) = ended_as.filter(|_| !same) {
                    workspace
                        .task_center
                        .update(cx, |center, cx| center.restore(&id, state, cx));
                }
            });
            let _ = workspace.update(cx, |workspace, cx| match result {
                Ok(crate::backend::AutoRetry::Queued(new_id)) => {
                    workspace.retries.insert(new_id, attempt);
                    if !same {
                        workspace
                            .task_center
                            .update(cx, |center, cx| center.forget(&id, cx));
                    }
                }
                Ok(crate::backend::AutoRetry::MaybeWritten) => {
                    let message = t!("retry.maybe_written", name = name).into_owned();
                    workspace.notify_in_window(NotificationType::Warning, message, cx);
                }
                Ok(crate::backend::AutoRetry::NotEligible) => {}
                // The check itself failed. The network again counts as this
                // attempt; anything else ends the retries, and says why.
                Err(error) if crate::auto_retry::transient(&error) => {
                    workspace.retries.insert(id.clone(), attempt);
                    workspace.consider_retries(vec![(id, error)], cx);
                }
                Err(error) => {
                    let message = t!("retry.gave_up", name = name, error = error).into_owned();
                    workspace.notify_in_window(NotificationType::Warning, message, cx);
                }
            });
        })
        .detach();
    }

    /// Says, once for each kind, that the backend could not write to disk.
    pub(super) fn storage_failed(
        &mut self,
        errors: &[crate::tasks::StorageError],
        cx: &mut Context<Self>,
    ) {
        use crate::tasks::StorageError;
        for error in errors {
            let (kind, message) = match error {
                StorageError::Journal(detail) => (
                    0,
                    t!("storage.journal_failed", detail = detail.as_str()).into_owned(),
                ),
                StorageError::SavedJob(detail) => (
                    1,
                    t!("storage.saved_job_failed", detail = detail.as_str()).into_owned(),
                ),
            };
            if self.storage_warned[kind] {
                continue;
            }
            self.storage_warned[kind] = true;
            self.storage_notice = Some(match self.storage_notice.take() {
                Some(earlier) => format!("{earlier} {message}"),
                None => message,
            });
        }
        cx.notify();
    }
}
