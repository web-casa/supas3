// SPDX-License-Identifier: AGPL-3.0-or-later
//! The strip at the bottom of the window that shows transfers.

use crate::app_jobs::AppJobs;
use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::format_size;
use crate::location::Location;
use crate::tasks::{
    format_speed, EventQueue, Task, TaskFilter, TaskKind, TaskOrigin, TaskState, Tasks,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::sync::Arc;
use std::time::Duration;

/// How often waiting events are collected and shown.
const REFRESH: Duration = Duration::from_millis(200);

/// How many rows are drawn to begin with, and how many more each time the
/// user asks; every task stays reachable.
const ROWS_PER_STEP: usize = 200;

/// Default total logical pixel height of the expanded bottom transfer panel
/// (6 px drag handle + header bar + task list).
pub const DEFAULT_TASK_PANEL_HEIGHT: f32 = 236.0;

/// Clamps the expanded transfer panel's total height safely for any window
/// height (including small windows where `window_height * 0.55 < 140`).
pub fn clamp_task_panel_height(desired: f32, window_height: f32) -> f32 {
    let window_h = if window_height.is_finite() && window_height > 0.0 {
        window_height
    } else {
        760.0
    };
    let max_h = (window_h * 0.55).max(80.0).min(window_h);
    let min_h = 140.0_f32.min(max_h);
    let desired = if desired.is_finite() {
        desired
    } else {
        DEFAULT_TASK_PANEL_HEIGHT
    };
    desired.clamp(min_h, max_h)
}

pub enum TaskCenterEvent {
    /// Some work completed, so panes showing affected locations can refresh.
    /// `locations` of `None` means any location may have changed. `settled` is
    /// true when no active work remains, so refreshes need not wait for coalescing.
    TransfersFinished {
        locations: Option<Vec<Location>>,
        settled: bool,
    },
    /// Tasks that ended, with how; for work that waits on them.
    Ended(Vec<(String, TaskState)>),
    /// The backend could not write something to disk.
    StorageFailed(Vec<crate::tasks::StorageError>),
    /// Saved sync jobs changed state, with any runs that just finished.
    JobsUpdated {
        finished: Vec<supas3_core::commands::jobs::SavedJob>,
    },
    /// The user finished dragging the top resize handle; emitted once on
    /// release so settings persist without writing on every mouse move.
    HeightCommitted(u32),
}

struct TaskCache {
    revision: u64,
    filter: TaskFilter,
    counts: crate::tasks::TaskCounts,
    active_progress: (u64, u64, f64),
    ids: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct ResizeDrag {
    start_y: f32,
    start_height: f32,
    changed: bool,
}

pub struct TaskCenter {
    /// Taken when Tab moves through the window's regions.
    focus: FocusHandle,
    tasks: Tasks,
    filter: TaskFilter,
    expanded: bool,
    /// Preferred total logical height when expanded (clamped against the live
    /// window height on every render).
    panel_height: f32,
    /// Active drag state while the user drags the top resize handle.
    resizing: Option<ResizeDrag>,
    /// How many rows of the current filter are drawn.
    row_limit: usize,
    /// The last request that failed, shown until the next action.
    error: Option<String>,
    /// Batch task IDs whose per-item failure list is currently expanded.
    expanded_failures: std::collections::HashSet<String>,
    /// Derived counts, progress and sorted row IDs cached per `(revision, filter)`
    /// so repaints avoid repeated full-map scans and sorts while preserving
    /// variable-height multi-line error rows.
    cache: Option<TaskCache>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TaskCenterEvent> for TaskCenter {}

impl TaskCenter {
    pub fn new(
        queue: Arc<EventQueue>,
        initial_height: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Transfers journaled by an earlier run are listed from the start.
        if let Some(requests) = AppBackend::requests(cx) {
            cx.spawn(async move |center, cx| {
                if let Ok(jobs) = requests.transfers().await {
                    let _ = center.update(cx, |center, cx| {
                        center.tasks.merge_snapshot(&jobs);
                        // Transfers that ended in an earlier run are listed,
                        // not announced: nothing in this run waits for them.
                        let _ = center.tasks.take_ended();
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        cx.spawn(async move |center, cx| loop {
            cx.background_executor().timer(REFRESH).await;
            let collected = queue.collect();
            let jobs = cx.update(|cx| cx.try_global::<AppJobs>().map(|jobs| jobs.collect()));
            let jobs = jobs.unwrap_or_default();
            if collected.is_empty() && jobs.is_empty() {
                continue;
            }
            let overflowed = collected.overflowed;
            let alive = center.update(cx, |center, cx| {
                if !collected.storage_errors.is_empty() {
                    cx.emit(TaskCenterEvent::StorageFailed(
                        collected.storage_errors.clone(),
                    ));
                }
                if collected.jobs_changed || !collected.finished_jobs.is_empty() {
                    cx.emit(TaskCenterEvent::JobsUpdated {
                        finished: collected.finished_jobs.clone(),
                    });
                }
                for job in &collected.added {
                    center.tasks.add(job);
                }
                for update in &collected.updates {
                    center.tasks.update(update);
                }
                let started = !collected.added.is_empty()
                    || jobs.iter().any(|job| center.tasks.get(&job.id).is_none());
                for job in jobs {
                    center.tasks.upsert_app(job);
                }
                // New work is worth seeing; open the strip when it arrives.
                if started {
                    center.expanded = true;
                    center.filter = TaskFilter::Current;
                }
                center.announce_ended(cx);
                cx.notify();
            });
            // Too many announcements arrived to keep; read the full list.
            if overflowed {
                let requests = cx.update(|cx| AppBackend::requests(cx));
                if let Some(requests) = requests {
                    if let Ok(jobs) = requests.transfers().await {
                        let _ = center.update(cx, |center, cx| {
                            center.tasks.merge_snapshot(&jobs);
                            center.announce_ended(cx);
                            cx.notify();
                        });
                    }
                }
            }
            if alive.is_err() {
                break;
            }
        })
        .detach();
        let subscriptions = vec![
            cx.observe_window_activation(window, |center, window, cx| {
                if !window.is_window_active() {
                    center.finish_resize(window, cx);
                }
            }),
            cx.observe_window_bounds(window, |center, _, cx| {
                if center.expanded {
                    cx.notify();
                }
            }),
        ];
        Self {
            focus: cx.focus_handle(),
            tasks: Tasks::default(),
            filter: TaskFilter::default(),
            expanded: false,
            panel_height: initial_height
                .map(|height| height as f32)
                .unwrap_or(DEFAULT_TASK_PANEL_HEIGHT),
            resizing: None,
            row_limit: ROWS_PER_STEP,
            error: None,
            expanded_failures: std::collections::HashSet::new(),
            cache: None,
            _subscriptions: subscriptions,
        }
    }

    fn begin_resize(&mut self, y: Pixels, window: &Window, cx: &mut Context<Self>) {
        if !self.expanded {
            return;
        }
        let current =
            clamp_task_panel_height(self.panel_height, f32::from(window.viewport_size().height));
        self.panel_height = current;
        self.resizing = Some(ResizeDrag {
            start_y: f32::from(y),
            start_height: current,
            changed: false,
        });
        cx.notify();
    }

    fn update_resize(&mut self, y: Pixels, window: &Window, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.resizing else {
            return;
        };
        let delta = drag.start_y - f32::from(y);
        let next = clamp_task_panel_height(
            drag.start_height + delta,
            f32::from(window.viewport_size().height),
        );
        if (next - self.panel_height).abs() >= 0.5 {
            self.panel_height = next;
            drag.changed = true;
            cx.notify();
        }
    }

    fn finish_resize(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(drag) = self.resizing.take() else {
            return;
        };
        let final_height =
            clamp_task_panel_height(self.panel_height, f32::from(window.viewport_size().height));
        self.panel_height = final_height;
        if drag.changed {
            cx.emit(TaskCenterEvent::HeightCommitted(final_height.round() as u32));
        }
        cx.notify();
    }

    fn ensure_cache(&mut self) -> &TaskCache {
        let revision = self.tasks.revision();
        let filter = self.filter;
        let stale = self
            .cache
            .as_ref()
            .is_none_or(|c| c.revision != revision || c.filter != filter);
        if stale {
            let (counts, active_progress, ids) = self.tasks.view_snapshot(filter);
            self.cache = Some(TaskCache {
                revision,
                filter,
                counts,
                active_progress,
                ids,
            });
        }
        self.cache.as_ref().unwrap()
    }

    /// Passes on which tasks ended, and whether any completed.
    fn announce_ended(&mut self, cx: &mut Context<Self>) {
        let ended = self.tasks.take_ended();
        if ended.is_empty() {
            return;
        }
        if ended.iter().any(|(id, state)| {
            *state == TaskState::Completed
                || self
                    .tasks
                    .get(id)
                    .is_some_and(|task| task.modified_count > 0)
        }) {
            let locations = self.tasks.affected_by(&ended);
            let settled = self.tasks.counts().active == 0;
            cx.emit(TaskCenterEvent::TransfersFinished { locations, settled });
        }
        cx.emit(TaskCenterEvent::Ended(ended));
    }

    /// Runs the full per-row retry lifecycle for one failed/cancelled backend
    /// transfer (`claim`, `kept` requeue, same-ID vs new-ID cleanup, `restore`
    /// on failure, and selective `release`). Shared by single-row Retry and
    /// Retry All Failed.
    fn retry_one(&mut self, id: String, report_claimed: bool, cx: &mut Context<Self>) -> bool {
        let Some(task) = self.tasks.get(&id) else {
            return false;
        };
        if task.origin != TaskOrigin::Transfer || !task.state.has_stopped_short() || !task.retryable
        {
            return false;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            return false;
        };
        if !crate::auto_retry::claim(&id) {
            if report_claimed {
                self.error = Some(t!("retry.in_progress").into_owned());
                cx.notify();
            }
            return false;
        }
        let ended_as = if task.kept {
            self.tasks.requeue(&id)
        } else {
            None
        };
        cx.notify();
        cx.spawn(async move |center, cx| {
            let mut same = false;
            let result = match requests.retry_transfer(id.clone()).await {
                Ok(Some(new_id)) if new_id == id => {
                    same = true;
                    Ok(true)
                }
                Ok(Some(_)) => {
                    let gone = matches!(requests.transfer_job(id.clone()).await, Ok(None));
                    Ok(!gone)
                }
                Ok(None) => Err(t!("tasks.cannot_retry").into_owned()),
                Err(error) => Err(error),
            };
            if result.is_err() || same {
                crate::auto_retry::release(&id);
            }
            let _ = center.update(cx, |center, cx| {
                if let Some(state) = ended_as.clone().filter(|_| !same) {
                    center.tasks.restore(&id, state);
                }
                match result {
                    Ok(true) => {}
                    Ok(false) => center.tasks.remove(&id),
                    Err(error) => center.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// Retries every failed retryable backend transfer using the shared
    /// per-row retry lifecycle.
    fn retry_all_failed(&mut self, cx: &mut Context<Self>) {
        let ids = self.tasks.retryable_failed_ids();
        if ids.is_empty() {
            return;
        }
        self.error = None;
        for id in ids {
            self.retry_one(id, false, cx);
        }
    }

    /// Runs a request for one task and removes it from the list when asked.
    fn act(&mut self, id: String, action: TaskAction, cx: &mut Context<Self>) {
        // Work the application runs itself is handled here.
        if self
            .tasks
            .get(&id)
            .is_some_and(|task| task.origin == TaskOrigin::App)
        {
            match action {
                TaskAction::Cancel => {
                    if let Some(jobs) = cx.try_global::<AppJobs>() {
                        jobs.cancel(&id);
                    }
                }
                TaskAction::Remove => {
                    self.tasks.remove(&id);
                    self.expanded_failures.remove(&id);
                }
                TaskAction::Retry | TaskAction::Pause | TaskAction::Continue => {}
            }
            cx.notify();
            return;
        }
        if action == TaskAction::Retry {
            self.error = None;
            self.retry_one(id, true, cx);
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        self.error = None;
        cx.notify();
        cx.spawn(async move |center, cx| {
            let result = match action {
                TaskAction::Cancel => requests.cancel_transfer(id.clone()).await.map(|_| true),
                TaskAction::Remove => requests.remove_transfer(id.clone()).await.map(|_| true),
                TaskAction::Pause => requests.pause_transfer(id.clone()).await,
                TaskAction::Continue => requests.continue_transfer(id.clone()).await,
                TaskAction::Retry => unreachable!("handled above"),
            };
            let _ = center.update(cx, |center, cx| {
                match result {
                    Ok(_) if action == TaskAction::Remove => {
                        center.tasks.remove(&id);
                        center.expanded_failures.remove(&id);
                    }
                    Ok(true) => {}
                    Ok(false) if action == TaskAction::Pause => {
                        center.error = Some(t!("tasks.cannot_pause").into_owned())
                    }
                    Ok(false) if action == TaskAction::Continue => {
                        center.error = Some(t!("tasks.cannot_continue").into_owned())
                    }
                    Ok(false) => center.error = Some(t!("tasks.cannot_retry").into_owned()),
                    Err(error) => center.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Follows again a transfer about to go on under its own id; see
    /// [`crate::tasks::Tasks::requeue`].
    pub fn requeue(&mut self, id: &str, cx: &mut Context<Self>) -> Option<crate::tasks::TaskState> {
        let ended_as = self.tasks.requeue(id);
        cx.notify();
        ended_as
    }

    /// Puts back how a task had ended; see [`crate::tasks::Tasks::restore`].
    pub fn restore(&mut self, id: &str, state: crate::tasks::TaskState, cx: &mut Context<Self>) {
        self.tasks.restore(id, state);
        cx.notify();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// The task with this id, as the list shows it.
    pub fn task(&self, id: &str) -> Option<crate::tasks::Task> {
        self.tasks.get(id).cloned()
    }

    /// Drops a task from the list, as when it was queued again under a
    /// new id.
    pub fn forget(&mut self, id: &str, cx: &mut Context<Self>) {
        self.tasks.remove(id);
        self.expanded_failures.remove(id);
        cx.notify();
    }

    /// Whether a transfer or job still waiting or running reads from or
    /// writes to a bucket of this name. Transfer rows name buckets without
    /// their connection, so a bucket of the same name elsewhere counts too.
    pub fn active_in_bucket(&self, bucket: &str) -> bool {
        let place = format!("s3://{bucket}/");
        // How the app's own jobs, such as moves, name a place in storage.
        let job_place = format!(" / {bucket}/");
        self.tasks
            .list(crate::tasks::TaskFilter::Current)
            .iter()
            .any(|task| {
                task.state.is_active()
                    && [&task.source, &task.target].iter().any(|place_of| {
                        place_of.starts_with(&place)
                            || (task.origin == TaskOrigin::App && place_of.contains(&job_place))
                    })
            })
    }

    /// Cancels everything that is waiting or running.
    fn cancel_all(&mut self, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let (ids, app): (Vec<_>, Vec<_>) = self
            .tasks
            .cancellable_ids()
            .into_iter()
            .partition(|(_, origin)| *origin == TaskOrigin::Transfer);
        if let Some(jobs) = cx.try_global::<AppJobs>() {
            for (id, _) in app {
                jobs.cancel(&id);
            }
        }
        let ids: Vec<String> = ids.into_iter().map(|(id, _)| id).collect();
        self.error = None;
        cx.spawn(async move |center, cx| {
            if let Err(error) = requests.cancel_transfers(ids).await {
                let _ = center.update(cx, |center, cx| {
                    center.error = Some(error);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Removes completed and cancelled transfers. Failed ones stay until the
    /// user removes them: their error is the only record of what went wrong.
    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let (ids, app): (Vec<_>, Vec<_>) = self
            .tasks
            .settled_ids()
            .into_iter()
            .partition(|(_, origin)| *origin == TaskOrigin::Transfer);
        for (id, _) in app {
            self.tasks.remove(&id);
            self.expanded_failures.remove(&id);
        }
        let ids: Vec<String> = ids.into_iter().map(|(id, _)| id).collect();
        self.error = None;
        cx.spawn(async move |center, cx| {
            let result = requests.remove_transfers(ids).await;
            let _ = center.update(cx, |center, cx| {
                match result {
                    // Those that could not let go of what they kept stay.
                    Ok((removed, kept)) => {
                        for id in &removed {
                            center.tasks.remove(id);
                            center.expanded_failures.remove(id);
                        }
                        center.error = kept;
                    }
                    Err(error) => center.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn summary(counts: crate::tasks::TaskCounts, active_progress: (u64, u64, f64)) -> String {
        if counts.active == 0 && counts.failed == 0 {
            return t!("tasks.idle").into_owned();
        }
        let mut parts = Vec::new();
        if counts.active > 0 {
            let (done, total, speed) = active_progress;
            parts.push(t!("tasks.active", count = counts.active).into_owned());
            if total > 0 {
                parts.push(format!("{} / {}", format_size(done), format_size(total)));
            }
            if speed > 0.0 {
                parts.push(format_speed(speed));
            }
        }
        if counts.failed > 0 {
            parts.push(t!("tasks.failed", count = counts.failed).into_owned());
        }
        parts.join(" · ")
    }

    fn render_header(
        &self,
        counts: crate::tasks::TaskCounts,
        active_progress: (u64, u64, f64),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let filters = [
            TaskFilter::Current,
            TaskFilter::Failed,
            TaskFilter::Finished,
        ];
        let selected = filters
            .iter()
            .position(|filter| *filter == self.filter)
            .unwrap_or(0);
        h_flex()
            .w_full()
            .h_8()
            .flex_shrink_0()
            .px_2()
            .gap_2()
            .bg(cx.theme().status_bar)
            .when(!self.expanded, |this| {
                this.border_t_1().border_color(cx.theme().status_bar_border)
            })
            .child(
                Button::new("toggle-tasks")
                    .ghost()
                    .small()
                    .icon(if self.expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronUp
                    })
                    .label(t!("tasks.title").into_owned())
                    .on_click(cx.listener(|center, _, _, cx| {
                        center.expanded = !center.expanded;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(if counts.failed > 0 {
                        cx.theme().danger
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(Self::summary(counts, active_progress)),
            )
            .when(self.expanded, |this| {
                this.child(
                    TabBar::new("task-filter")
                        .segmented()
                        .small()
                        .selected_index(selected)
                        .on_click(cx.listener(move |center, index: &usize, _, cx| {
                            center.filter = filters[(*index).min(filters.len() - 1)];
                            center.row_limit = ROWS_PER_STEP;
                            cx.notify();
                        }))
                        .child(Tab::new().label(t!("tasks.filter_current").into_owned()))
                        .child(
                            Tab::new().label(
                                t!("tasks.filter_failed", count = counts.failed).into_owned(),
                            ),
                        )
                        .child(Tab::new().label(t!("tasks.filter_finished").into_owned())),
                )
                .child(
                    Button::new("retry-all-failed")
                        .ghost()
                        .small()
                        .label(t!("tasks.retry_all_failed").into_owned())
                        .disabled(counts.retryable_failed == 0)
                        .on_click(cx.listener(|center, _, _, cx| center.retry_all_failed(cx))),
                )
                .child(
                    Button::new("cancel-all")
                        .ghost()
                        .small()
                        .label(t!("tasks.cancel_all").into_owned())
                        .disabled(counts.active == 0)
                        .on_click(cx.listener(|center, _, _, cx| center.cancel_all(cx))),
                )
                .child(
                    Button::new("clear-finished")
                        .ghost()
                        .small()
                        .label(t!("tasks.clear_finished").into_owned())
                        .disabled(counts.finished == 0)
                        .on_click(cx.listener(|center, _, _, cx| center.clear_finished(cx))),
                )
            })
    }

    fn render_task(&self, task: &Task, cx: &mut Context<Self>) -> impl IntoElement {
        let id = task.id.clone();
        let button_id = |name: &str| SharedString::from(format!("task-{name}-{}", task.id));
        let (kind_icon, kind_label) = match task.kind {
            TaskKind::Upload => (IconName::ArrowUp, t!("tasks.upload")),
            TaskKind::Download => (IconName::ArrowDown, t!("tasks.download")),
            TaskKind::Copy => (IconName::Copy, t!("tasks.copy")),
            TaskKind::LocalCopy => (IconName::Copy, t!("tasks.local_copy")),
            TaskKind::Move => (IconName::ArrowRight, t!("tasks.move")),
            TaskKind::Rename => (IconName::Replace, t!("tasks.rename")),
            TaskKind::Access => (IconName::Settings, t!("tasks.access")),
            TaskKind::BatchProperties => (IconName::Settings, t!("tasks.batch_properties")),
        };
        let failed_message = match &task.state {
            TaskState::Failed(message) => Some(message.clone()),
            _ => None,
        };
        let danger = failed_message.is_some();
        let state_text = match &task.state {
            TaskState::Queued => t!("tasks.state_queued").into_owned(),
            TaskState::Running => match (task.fraction(), task.origin) {
                // Work the application runs itself reports no speed.
                (Some(fraction), TaskOrigin::App) => format!("{:.0}%", fraction * 100.0),
                (None, TaskOrigin::App) => t!("tasks.state_running").into_owned(),
                (Some(fraction), _) => format!(
                    "{:.0}% · {}",
                    fraction * 100.0,
                    format_speed(task.bytes_per_second)
                ),
                (None, _) => format_speed(task.bytes_per_second),
            },
            TaskState::Paused => match task.fraction() {
                Some(fraction) => t!(
                    "tasks.state_paused_at",
                    percent = format!("{:.0}", fraction * 100.0)
                )
                .into_owned(),
                None => t!("tasks.state_paused").into_owned(),
            },
            TaskState::Completed => task
                .outcome_summary
                .clone()
                .unwrap_or_else(|| t!("tasks.state_completed").into_owned()),
            TaskState::Cancelled => task
                .outcome_summary
                .clone()
                .unwrap_or_else(|| t!("tasks.state_cancelled").into_owned()),
            TaskState::Failed(_) => String::new(),
        };
        let has_failures = !task.failures.is_empty();
        let failures_open = self.expanded_failures.contains(&task.id);
        let failure_items = task.failures.clone();
        let toggle_id = task.id.clone();
        let action = |name: &str, label: String, action: TaskAction, cx: &mut Context<Self>| {
            let id = id.clone();
            Button::new(button_id(name))
                .ghost()
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |center, _, _, cx| {
                    center.act(id.clone(), action, cx);
                }))
        };

        h_flex()
            .id(SharedString::from(format!("task-{}", task.id)))
            .w_full()
            .px_3()
            .py_1()
            .gap_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Icon::new(kind_icon)
                    .small()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().truncate().child(task.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(kind_label.into_owned()),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{} → {}", task.source, task.target)),
                    )
                    .when_some(failed_message, |this, message| {
                        this.child(
                            ErrorDetails::new(
                                SharedString::from(format!("task-error-{}", task.id)),
                                message,
                            )
                            .danger(),
                        )
                    })
                    .when(has_failures, |this| {
                        let label = if failures_open {
                            t!("tasks.hide_failures").into_owned()
                        } else {
                            t!("tasks.show_failures", count = failure_items.len()).into_owned()
                        };
                        let id_for_click = toggle_id.clone();
                        this.child(
                            v_flex()
                                .gap_1()
                                .pt_1()
                                .child(
                                    h_flex().child(
                                        Button::new(SharedString::from(format!(
                                            "task-failures-toggle-{}",
                                            task.id
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .label(label)
                                        .on_click(
                                            cx.listener(move |center, _, _, cx| {
                                                if !center.expanded_failures.remove(&id_for_click) {
                                                    center
                                                        .expanded_failures
                                                        .insert(id_for_click.clone());
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                                )
                                .when(failures_open, |this| {
                                    let muted = cx.theme().muted_foreground;
                                    let danger_color = cx.theme().danger;
                                    this.child(
                                        v_flex()
                                            .gap_1()
                                            .px_2()
                                            .py_1()
                                            .rounded(cx.theme().radius)
                                            .border_1()
                                            .border_color(cx.theme().border)
                                            .children(failure_items.iter().take(50).map(|item| {
                                                h_flex()
                                                    .gap_2()
                                                    .text_xs()
                                                    .child(
                                                        div()
                                                            .font_family(
                                                                cx.theme().mono_font_family.clone(),
                                                            )
                                                            .text_color(cx.theme().foreground)
                                                            .child(item.key.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_color(danger_color)
                                                            .whitespace_normal()
                                                            .child(item.reason.clone()),
                                                    )
                                            }))
                                            .when(failure_items.len() > 50, |this| {
                                                this.child(
                                                    div().text_xs().text_color(muted).child(
                                                        t!(
                                                            "tasks.more_failures",
                                                            count = failure_items.len() - 50
                                                        )
                                                        .into_owned(),
                                                    ),
                                                )
                                            }),
                                    )
                                }),
                        )
                    }),
            )
            .when(task.state == TaskState::Running, |this| {
                this.child(
                    div().w_32().child(
                        Progress::new(SharedString::from(format!("progress-{}", task.id)))
                            .value(task.fraction().unwrap_or(0.0) * 100.0),
                    ),
                )
            })
            .when(!danger, |this| {
                this.child(
                    div()
                        .w_40()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(state_text.clone()),
                )
            })
            .child(
                h_flex()
                    .gap_1()
                    .when(
                        task.pausable
                            && matches!(task.state, TaskState::Queued | TaskState::Running),
                        |this| {
                            this.child(action(
                                "pause",
                                t!("tasks.pause").into_owned(),
                                TaskAction::Pause,
                                cx,
                            ))
                        },
                    )
                    .when(task.state == TaskState::Paused, |this| {
                        this.child(action(
                            "continue",
                            t!("tasks.continue").into_owned(),
                            TaskAction::Continue,
                            cx,
                        ))
                    })
                    .when(task.state.can_cancel(), |this| {
                        this.child(action(
                            "cancel",
                            t!("action.cancel").into_owned(),
                            TaskAction::Cancel,
                            cx,
                        ))
                    })
                    .when(task.state.has_stopped_short() && task.retryable, |this| {
                        this.child(action(
                            "retry",
                            t!("action.retry").into_owned(),
                            TaskAction::Retry,
                            cx,
                        ))
                    })
                    .when(!task.state.is_active(), |this| {
                        this.child(action(
                            "remove",
                            t!("tasks.remove").into_owned(),
                            TaskAction::Remove,
                            cx,
                        ))
                    }),
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskAction {
    Cancel,
    Retry,
    Remove,
    Pause,
    Continue,
}

impl Render for TaskCenter {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (counts, active_progress) = {
            let cache = self.ensure_cache();
            (cache.counts, cache.active_progress)
        };
        // Nothing below the header is built while the strip is collapsed.
        let (rows, hidden): (Vec<AnyElement>, usize) = if self.expanded {
            let ids = self.cache.as_ref().unwrap().ids.clone();
            let hidden = ids.len().saturating_sub(self.row_limit);
            let rows = ids
                .iter()
                .take(self.row_limit)
                .filter_map(|id| self.tasks.get(id))
                .map(|task| self.render_task(task, cx).into_any_element())
                .collect();
            (rows, hidden)
        } else {
            (Vec::new(), 0)
        };
        let empty = rows.is_empty();
        let effective_height =
            clamp_task_panel_height(self.panel_height, f32::from(window.viewport_size().height));
        let dragging = self.resizing.is_some();
        let weak_center = cx.weak_entity();
        let drag_tracker = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let view_move = weak_center.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let active = view_move
                        .update(cx, |center, cx| {
                            if center.resizing.is_none() {
                                return false;
                            }
                            if event.pressed_button != Some(MouseButton::Left) {
                                center.finish_resize(window, cx);
                            } else {
                                center.update_resize(event.position.y, window, cx);
                            }
                            true
                        })
                        .unwrap_or(false);
                    if active {
                        cx.stop_propagation();
                    }
                });
                let view_up = weak_center.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                        return;
                    }
                    let active = view_up
                        .update(cx, |center, cx| {
                            if center.resizing.is_some() {
                                center.finish_resize(window, cx);
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);
                    if active {
                        cx.stop_propagation();
                    }
                });
            },
        )
        .size_0();

        v_flex()
            .track_focus(&self.focus)
            // Enter or Space shows or hides the list while the strip has focus.
            .on_key_down(cx.listener(|center, event: &KeyDownEvent, window, cx| {
                let keystroke = &event.keystroke;
                // Not when a button inside it took the key.
                if center.focus.is_focused(window)
                    && !keystroke.modifiers.modified()
                    && matches!(keystroke.key.as_str(), "enter" | "space")
                {
                    center.expanded = !center.expanded;
                    if !center.expanded {
                        center.finish_resize(window, cx);
                    }
                    cx.notify();
                }
            }))
            .w_full()
            .when(self.expanded, |this| this.h(px(effective_height)))
            .bg(cx.theme().background)
            .when(self.focus.is_focused(window), |this| {
                this.border_t_1().border_color(cx.theme().ring)
            })
            .when(self.expanded, |this| {
                this.child(drag_tracker).child(
                    h_flex()
                        .id("task-resize-handle")
                        .w_full()
                        .h(px(6.))
                        .flex_shrink_0()
                        .cursor_ns_resize()
                        .items_center()
                        .justify_center()
                        .border_t_1()
                        .border_color(if dragging {
                            cx.theme().drag_border
                        } else {
                            cx.theme().border
                        })
                        .when(dragging, |this| this.bg(cx.theme().secondary.opacity(0.45)))
                        .hover(|this| {
                            this.border_color(cx.theme().drag_border)
                                .bg(cx.theme().secondary.opacity(0.35))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|center, event: &MouseDownEvent, window, cx| {
                                center.begin_resize(event.position.y, window, cx);
                                cx.stop_propagation();
                            }),
                        )
                        .child(div().w_8().h(px(2.)).rounded_full().bg(if dragging {
                            cx.theme().drag_border
                        } else {
                            cx.theme().border
                        })),
                )
            })
            .child(self.render_header(counts, active_progress, cx))
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
            .when(self.expanded, |this| {
                this.child(
                    div()
                        .id("task-list")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .when(empty, |this| {
                            this.child(
                                div()
                                    .p_4()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("tasks.none").into_owned()),
                            )
                        })
                        .children(rows)
                        .when(hidden > 0, |this| {
                            this.child(
                                h_flex().px_3().py_2().child(
                                    Button::new("show-more-tasks")
                                        .ghost()
                                        .small()
                                        .label(
                                            t!(
                                                "tasks.show_more",
                                                count = hidden.min(ROWS_PER_STEP),
                                                hidden = hidden
                                            )
                                            .into_owned(),
                                        )
                                        .on_click(cx.listener(|center, _, _, cx| {
                                            center.row_limit += ROWS_PER_STEP;
                                            cx.notify();
                                        })),
                                ),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{clamp_task_panel_height, TaskCenter, TaskCenterEvent, DEFAULT_TASK_PANEL_HEIGHT};
    use crate::tasks::EventQueue;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, point, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers,
        MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Point,
        Render, Styled as _, Subscription, TestAppContext, Window, WindowBounds, WindowOptions,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    #[test]
    fn clamp_handles_normal_tiny_and_non_finite_windows_safely() {
        // Normal 760px window: range is [140, 418].
        assert_eq!(clamp_task_panel_height(50.0, 760.0), 140.0);
        assert_eq!(clamp_task_panel_height(300.0, 760.0), 300.0);
        assert_eq!(clamp_task_panel_height(600.0, 760.0), 418.0);

        // Small 200px window: max_h = 110 < 140, so min_h collapses to 110 without panic.
        assert_eq!(clamp_task_panel_height(250.0, 200.0), 110.0);
        assert_eq!(clamp_task_panel_height(80.0, 200.0), 110.0);

        // Tiny 100px window: max_h floors at 80, min_h = 80.
        assert_eq!(clamp_task_panel_height(200.0, 100.0), 80.0);

        // Extremely small 60px window: panel height never exceeds the window itself.
        assert_eq!(clamp_task_panel_height(200.0, 60.0), 60.0);

        // Non-finite inputs fall back safely.
        assert_eq!(
            clamp_task_panel_height(f32::NAN, 760.0),
            DEFAULT_TASK_PANEL_HEIGHT
        );
        assert_eq!(clamp_task_panel_height(250.0, f32::NAN), 250.0);
    }

    struct Host {
        center: Entity<TaskCenter>,
        _sub: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().flex_1().min_h_0())
                .child(self.center.clone())
        }
    }

    #[gpui_kit::test]
    async fn dragging_resize_handle_updates_height_and_commits_once_on_release(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let committed: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
        let committed_sub = committed.clone();
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(800.), px(600.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    let center = cx.new(|cx| {
                        TaskCenter::new(Arc::new(EventQueue::default()), Some(220), window, cx)
                    });
                    let sub = cx.subscribe(&center, move |_, _, event: &TaskCenterEvent, _| {
                        if let TaskCenterEvent::HeightCommitted(h) = event {
                            committed_sub.borrow_mut().push(*h);
                        }
                    });
                    Host { center, _sub: sub }
                })
            })
            .expect("open resize test window")
        });

        // Expand the task panel.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("toggle-tasks", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Grab the 6px top handle at the top of the 220px bottom panel (y = 600 - 220 + 3 = 383)
        // and drag upward by 60px.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let handle_pt = point(px(120.), px(600. - 220. + 3.));
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: handle_pt,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            // Move halfway up (no commit yet during drag).
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseMove(MouseMoveEvent {
                    position: point(px(120.), handle_pt.y - px(30.)),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::none(),
                }),
                cx,
            );
            // Move further up (60px total: 220 + 60 = 280).
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseMove(MouseMoveEvent {
                    position: point(px(120.), handle_pt.y - px(60.)),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::none(),
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            committed.borrow().is_empty(),
            "height must not persist until mouse release"
        );

        // Release mouse -> commits height ONCE (280).
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: point(px(120.), px(600. - 220. + 3. - 60.)),
                    modifiers: Modifiers::none(),
                    click_count: 1,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(committed.borrow().as_slice(), [280]);

        // Start a second drag on the newly positioned 280px panel's top handle
        // (y = 600 - 280 + 3 = 323) and simulate releasing outside the window
        // (re-entering MouseMove with pressed_button: None) -> finishes cleanly and commits once.
        committed.borrow_mut().clear();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let handle_pt = point(px(120.), px(600. - 280. + 3.));
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: handle_pt,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            // Drag way up past 55% of 600px (= 330px).
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseMove(MouseMoveEvent {
                    position: point(px(120.), px(10.)),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::none(),
                }),
                cx,
            );
            // Re-enter with no button pressed (released outside window).
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseMove(MouseMoveEvent {
                    position: point(px(120.), px(20.)),
                    pressed_button: None,
                    modifiers: Modifiers::none(),
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(committed.borrow().as_slice(), [330]);
        let _ = host;
    }
}
