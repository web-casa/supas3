// SPDX-License-Identifier: AGPL-3.0-or-later
//! Scheduled local-folder-to-storage sync jobs: manager view and create/edit form.

use crate::app_state::{AppBackend, Connections};
use crate::error_details::ErrorDetails;
use crate::object_actions::{brief_error, split_patterns, SyncFilters, SyncPair};
use crate::settings::{TransferSettings, BANDWIDTH_KIB};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _,
    StyledExt as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::path::PathBuf;
use supas3_core::commands::jobs::{opposite_direction_conflicts, JobConfig, SavedJob};
use supas3_core::credentials::{CredentialType, Profile};
use supas3_core::transfer::controls::{Filters, SyncDirection, SyncOptions};

/// Schedule presets offered in [`JobForm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleChoice {
    Manual,
    Every15Min,
    Every30Min,
    Every1Hour,
    Every6Hours,
    Every12Hours,
    Every24Hours,
    Custom,
}

impl ScheduleChoice {
    pub const ALL: [Self; 8] = [
        Self::Manual,
        Self::Every15Min,
        Self::Every30Min,
        Self::Every1Hour,
        Self::Every6Hours,
        Self::Every12Hours,
        Self::Every24Hours,
        Self::Custom,
    ];

    pub fn from_interval(interval: Option<u32>) -> (Self, String) {
        match interval {
            None => (Self::Manual, String::new()),
            Some(15) => (Self::Every15Min, String::new()),
            Some(30) => (Self::Every30Min, String::new()),
            Some(60) => (Self::Every1Hour, String::new()),
            Some(360) => (Self::Every6Hours, String::new()),
            Some(720) => (Self::Every12Hours, String::new()),
            Some(1440) => (Self::Every24Hours, String::new()),
            Some(minutes) => (Self::Custom, minutes.to_string()),
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Manual => "jobs.schedule_manual",
            Self::Every15Min => "jobs.schedule_15m",
            Self::Every30Min => "jobs.schedule_30m",
            Self::Every1Hour => "jobs.schedule_1h",
            Self::Every6Hours => "jobs.schedule_6h",
            Self::Every12Hours => "jobs.schedule_12h",
            Self::Every24Hours => "jobs.schedule_24h",
            Self::Custom => "jobs.schedule_custom",
        }
    }
}

/// Destination & replacement baseline of an existing saved job, used to detect
/// when an edit must be explicitly re-approved before saving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginalDestination {
    pub profile_id: String,
    pub profile_identity: String,
    pub bucket: String,
    pub region: Option<String>,
    pub prefix: String,
    pub local_path: String,
    pub direction: SyncDirection,
    pub allow_replacement: bool,
}

/// Pre-filled values used to open [`JobForm`] (new, from sync preview, or edit).
#[derive(Debug, Clone)]
pub struct JobFormSeed {
    pub editing_id: Option<String>,
    pub original: Option<OriginalDestination>,
    pub was_enabled: bool,
    pub direction: SyncDirection,
    pub name: String,
    pub local_path: String,
    pub profile_id: String,
    pub bucket: String,
    pub prefix: String,
    pub skip_existing: bool,
    pub allow_replacement: bool,
    pub include: String,
    pub exclude: String,
    pub bandwidth_text: String,
    pub schedule: ScheduleChoice,
    pub custom_minutes: String,
}

impl JobFormSeed {
    pub fn blank(default_profile_id: Option<String>, default_bucket: Option<String>) -> Self {
        Self {
            editing_id: None,
            original: None,
            was_enabled: false,
            direction: SyncDirection::Upload,
            name: String::new(),
            local_path: String::new(),
            profile_id: default_profile_id.unwrap_or_default(),
            bucket: default_bucket.unwrap_or_default(),
            prefix: String::new(),
            skip_existing: true,
            allow_replacement: false,
            include: String::new(),
            exclude: String::new(),
            bandwidth_text: String::new(),
            schedule: ScheduleChoice::Every1Hour,
            custom_minutes: String::new(),
        }
    }

    /// Creates a new-job seed from a one-off `SyncView` pair and filters.
    /// Never inherits one-off replacement consent: `allow_replacement` always
    /// starts `false` so future recurring replacements require fresh consent.
    pub fn from_sync(pair: SyncPair, filters: SyncFilters) -> Self {
        let folder_name = pair
            .local
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(&pair.bucket);
        let suggested = if pair.direction.is_download() {
            format!("{folder_name} ← {}", pair.bucket)
        } else {
            format!("{folder_name} → {}", pair.bucket)
        };
        Self {
            editing_id: None,
            original: None,
            was_enabled: false,
            direction: pair.direction,
            name: suggested.chars().take(100).collect(),
            local_path: pair.local.display().to_string(),
            profile_id: pair.profile_id,
            bucket: pair.bucket,
            prefix: pair.prefix,
            skip_existing: filters.skip_existing,
            allow_replacement: false,
            include: filters.include.join(", "),
            exclude: filters.exclude.join(", "),
            bandwidth_text: String::new(),
            schedule: ScheduleChoice::Every1Hour,
            custom_minutes: String::new(),
        }
    }

    pub fn from_saved(job: &SavedJob) -> Self {
        let (schedule, custom_minutes) = ScheduleChoice::from_interval(job.config.interval_minutes);
        let bandwidth_kib = job.config.bandwidth / 1024;
        let bandwidth_text = TransferSettings {
            concurrency: 1,
            bandwidth_kib,
            staging_dir: None,
        }
        .bandwidth_text();
        Self {
            editing_id: Some(job.id.clone()),
            original: Some(OriginalDestination {
                profile_id: job.config.profile_id.clone(),
                profile_identity: job.profile_identity.clone(),
                bucket: job.config.bucket.clone(),
                region: job.config.region.clone(),
                prefix: job.config.prefix.clone(),
                local_path: job.config.local_path.clone(),
                direction: job.config.direction,
                allow_replacement: job.config.allow_replacement,
            }),
            was_enabled: job.enabled,
            direction: job.config.direction,
            name: job.config.name.clone(),
            local_path: job.config.local_path.clone(),
            profile_id: job.config.profile_id.clone(),
            bucket: job.config.bucket.clone(),
            prefix: job.config.prefix.clone(),
            skip_existing: job.config.options.skip_existing,
            allow_replacement: job.config.allow_replacement,
            include: job.config.options.include.join(", "),
            exclude: job.config.options.exclude.join(", "),
            bandwidth_text,
            schedule,
            custom_minutes,
        }
    }
}

/// Normalizes a bucket folder prefix for `JobConfig`: empty stays empty,
/// otherwise strips leading slashes and guarantees a trailing `/`.
pub fn normalize_prefix(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    }
}

/// Validation problem on a field of [`JobForm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobFormProblem {
    Name,
    LocalPath,
    Profile,
    Bucket,
    Prefix,
    Interval,
    Filters(String),
    Bandwidth,
    ReplacementRequired,
    ApprovalRequired,
}

impl JobFormProblem {
    pub fn message(&self) -> String {
        match self {
            Self::Name => t!("jobs.problem_name").into_owned(),
            Self::LocalPath => t!("jobs.problem_local_path").into_owned(),
            Self::Profile => t!("jobs.problem_profile").into_owned(),
            Self::Bucket => t!("jobs.problem_bucket").into_owned(),
            Self::Prefix => t!("jobs.problem_prefix").into_owned(),
            Self::Interval => t!("jobs.problem_interval").into_owned(),
            Self::Filters(detail) => t!("jobs.problem_filters", detail = detail).into_owned(),
            Self::Bandwidth => t!("transfers.bandwidth_invalid").into_owned(),
            Self::ReplacementRequired => t!("jobs.problem_replacement").into_owned(),
            Self::ApprovalRequired => t!("jobs.problem_approval").into_owned(),
        }
    }
}

/// Parses the speed limit text in MiB/s (empty = unlimited) into bytes/s.
pub fn parse_job_bandwidth(text: &str) -> Result<u64, JobFormProblem> {
    let trimmed = text.trim().replace(',', ".");
    if trimmed.is_empty() {
        return Ok(0);
    }
    let kib = trimmed
        .parse::<f64>()
        .ok()
        .filter(|mib| mib.is_finite() && *mib > 0.0)
        .map(|mib| (mib * 1024.0).round() as u64)
        .filter(|kib| BANDWIDTH_KIB.contains(kib))
        .ok_or(JobFormProblem::Bandwidth)?;
    Ok(kib * 1024)
}

/// Resolves the chosen schedule preset and optional custom minutes field.
pub fn parse_interval(
    choice: ScheduleChoice,
    custom_text: &str,
) -> Result<Option<u32>, JobFormProblem> {
    match choice {
        ScheduleChoice::Manual => Ok(None),
        ScheduleChoice::Every15Min => Ok(Some(15)),
        ScheduleChoice::Every30Min => Ok(Some(30)),
        ScheduleChoice::Every1Hour => Ok(Some(60)),
        ScheduleChoice::Every6Hours => Ok(Some(360)),
        ScheduleChoice::Every12Hours => Ok(Some(720)),
        ScheduleChoice::Every24Hours => Ok(Some(1440)),
        ScheduleChoice::Custom => custom_text
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|m| (15..=10080).contains(m))
            .map(Some)
            .ok_or(JobFormProblem::Interval),
    }
}

/// Whether saving this job requires explicit destination/policy confirmation.
/// New jobs always require confirmation; edited jobs require confirmation if
/// any destination component, the sync direction, the connection's
/// `cache_identity()`, or the replacement policy changed.
#[allow(clippy::too_many_arguments)]
pub fn needs_destination_reapproval(
    original: Option<&OriginalDestination>,
    current_profile_identity: Option<&str>,
    profile_id: &str,
    bucket: &str,
    prefix: &str,
    local_path: &str,
    direction: SyncDirection,
    allow_replacement: bool,
) -> bool {
    let Some(orig) = original else {
        return true;
    };
    current_profile_identity != Some(orig.profile_identity.as_str())
        || orig.profile_id != profile_id
        || orig.bucket != bucket
        || orig.prefix != prefix
        || orig.local_path != local_path
        || orig.direction != direction
        || orig.allow_replacement != allow_replacement
}

/// Formats a Unix epoch timestamp (seconds) in local time as `YYYY-MM-DD HH:MM`.
pub fn format_timestamp(epoch_secs: i64) -> String {
    supas3_core::commands::jobs::format_local_timestamp(epoch_secs)
}

/// Human-readable description of a saved job's schedule interval.
pub fn format_interval(interval_minutes: Option<u32>) -> String {
    match interval_minutes {
        None => t!("jobs.schedule_manual").into_owned(),
        Some(15) => t!("jobs.schedule_15m").into_owned(),
        Some(30) => t!("jobs.schedule_30m").into_owned(),
        Some(60) => t!("jobs.schedule_1h").into_owned(),
        Some(360) => t!("jobs.schedule_6h").into_owned(),
        Some(720) => t!("jobs.schedule_12h").into_owned(),
        Some(1440) => t!("jobs.schedule_24h").into_owned(),
        Some(m) if m % 1440 == 0 => t!("jobs.interval_days", count = m / 1440).into_owned(),
        Some(m) if m % 60 == 0 => t!("jobs.interval_hours", count = m / 60).into_owned(),
        Some(m) => t!("jobs.interval_minutes", count = m).into_owned(),
    }
}

/// Status badge variant and translation key for a saved job.
pub fn job_status_badge(job: &SavedJob) -> (TagVariant, &'static str) {
    if job.active() {
        return match job.last_run.as_ref().map(|r| r.status.as_str()) {
            Some("Preparing") => (TagVariant::Primary, "jobs.status_preparing"),
            _ => (TagVariant::Primary, "jobs.status_running"),
        };
    }
    if let Some(run) = &job.last_run {
        match run.status.as_str() {
            "Failed" => return (TagVariant::Danger, "jobs.status_failed"),
            "Interrupted" => return (TagVariant::Warning, "jobs.status_interrupted"),
            "Missed" => return (TagVariant::Warning, "jobs.status_missed"),
            "Cancelled" if !job.enabled => return (TagVariant::Secondary, "jobs.status_cancelled"),
            _ => {}
        }
    }
    if job.enabled {
        (TagVariant::Success, "jobs.status_scheduled")
    } else if job.config.interval_minutes.is_some() {
        (TagVariant::Secondary, "jobs.status_paused")
    } else {
        (TagVariant::Secondary, "jobs.status_manual")
    }
}

/// Localized label for a `JobRun::status` string returned by `supas3-core`.
fn run_status_label(status: &str) -> String {
    match status {
        "Preparing" => t!("jobs.status_preparing").into_owned(),
        "Running" => t!("jobs.status_running").into_owned(),
        "Completed" => t!("jobs.status_completed").into_owned(),
        "Failed" => t!("jobs.status_failed").into_owned(),
        "Cancelled" => t!("jobs.status_cancelled").into_owned(),
        "Interrupted" => t!("jobs.status_interrupted").into_owned(),
        "Missed" => t!("jobs.status_missed").into_owned(),
        other => other.to_string(),
    }
}

fn endpoint_summary(profile: &Profile) -> String {
    match &profile.credential_type {
        CredentialType::CustomEndpoint { endpoint_url, .. } => endpoint_url.clone(),
        _ => t!("service.aws").into_owned(),
    }
}

// ---------------------------------------------------------------------------
// JobsView — Scheduled Sync Jobs Manager Dialog
// ---------------------------------------------------------------------------

pub enum JobsViewEvent {
    CreateNew,
    Edit(Box<SavedJob>),
    ConfirmDelete(Box<SavedJob>),
    EditConnection(String),
}

pub struct JobsView {
    connections: Entity<Connections>,
    jobs: Vec<SavedJob>,
    loading: bool,
    busy_job: Option<String>,
    error: Option<String>,
    generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<JobsViewEvent> for JobsView {}

impl JobsView {
    pub fn new(connections: Entity<Connections>, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&connections, |_, _, cx| cx.notify());
        let mut view = Self {
            connections,
            jobs: Vec::new(),
            loading: false,
            busy_job: None,
            error: None,
            generation: 0,
            _subscriptions: vec![sub],
        };
        view.reload(cx);
        view
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = requests.list_saved_jobs().await;
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                view.loading = false;
                match result {
                    Ok(jobs) => view.jobs = jobs,
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_now(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy_job.is_some() {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.busy_job = Some(id.clone());
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.run_saved_job(id).await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.busy_job = None;
                match result {
                    Ok(()) => {
                        window.push_notification(
                            (
                                NotificationType::Info,
                                SharedString::from(t!("jobs.run_started").into_owned()),
                            ),
                            cx,
                        );
                        view.reload(cx);
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_job(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy_job.is_some() {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.busy_job = Some(id.clone());
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.cancel_saved_job(id).await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.busy_job = None;
                match result {
                    Ok(()) => {
                        window.push_notification(
                            (
                                NotificationType::Info,
                                SharedString::from(t!("jobs.cancel_requested").into_owned()),
                            ),
                            cx,
                        );
                        view.reload(cx);
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_enabled(&mut self, id: String, enabled: bool, cx: &mut Context<Self>) {
        if self.busy_job.is_some() {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.busy_job = Some(id.clone());
        self.error = None;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = requests.set_saved_job_enabled(id, enabled).await;
            let _ = view.update(cx, |view, cx| {
                view.busy_job = None;
                match result {
                    Ok(()) => view.reload(cx),
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_job(&self, index: usize, job: &SavedJob, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let active = job.active();
        let cancel_requested = job
            .last_run
            .as_ref()
            .is_some_and(|run| run.finished_at.is_none() && run.cancel_requested);
        let row_busy = self.busy_job.as_deref() == Some(job.id.as_str());
        let any_busy = self.busy_job.is_some();

        let (badge_variant, badge_key) = job_status_badge(job);
        let profile = self
            .connections
            .read(cx)
            .get(&job.config.profile_id)
            .cloned();
        let connection_name = profile
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| t!("jobs.connection_missing").into_owned());
        let profile_drifted = profile
            .as_ref()
            .is_none_or(|p| p.cache_identity() != job.profile_identity);
        let secret_missing = self
            .connections
            .read(cx)
            .is_secret_missing(&job.config.profile_id);
        let profile_id_for_edit = job.config.profile_id.clone();

        let is_download = job.config.direction.is_download();
        let direction_badge = if is_download {
            Tag::info()
                .small()
                .child(t!("sync.direction_download").into_owned())
        } else {
            Tag::secondary()
                .small()
                .child(t!("sync.direction_upload").into_owned())
        };
        let target = format!(
            "{} / s3://{}/{}",
            connection_name, job.config.bucket, job.config.prefix
        );
        let flow_line = if is_download {
            format!("{target} → {}", job.config.local_path)
        } else {
            format!("{} → {target}", job.config.local_path)
        };
        let schedule = format_interval(job.config.interval_minutes);
        let next_run_text = job
            .next_run
            .map(|ts| t!("jobs.next_run", time = format_timestamp(ts)).into_owned());
        let last_run_info = job.last_run.as_ref().map(|run| {
            let when = format_timestamp(run.finished_at.unwrap_or(run.started_at));
            let is_error = matches!(run.status.as_str(), "Failed" | "Interrupted" | "Missed");
            (
                when,
                run_status_label(&run.status),
                run.message.clone(),
                is_error,
            )
        });

        let id_run = job.id.clone();
        let id_cancel = job.id.clone();
        let id_toggle = job.id.clone();
        let job_edit = job.clone();
        let job_delete = job.clone();
        let enabled = job.enabled;
        let has_schedule = job.config.interval_minutes.is_some();

        v_flex()
            .id(("saved-job", index))
            .w_full()
            .p_3()
            .gap_2()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted.opacity(0.26))
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_semibold()
                            .text_sm()
                            .child(job.config.name.clone()),
                    )
                    .child(direction_badge)
                    .child(
                        Tag::new()
                            .with_variant(badge_variant)
                            .small()
                            .child(t!(badge_key).into_owned()),
                    )
                    .when(is_download && job.config.allow_replacement, |this| {
                        this.child(
                            Tag::danger()
                                .small()
                                .child(t!("config.import_job_replaces_local_badge").into_owned()),
                        )
                    })
                    .when(secret_missing, |this| {
                        this.child(
                            Tag::warning()
                                .small()
                                .child(t!("jobs.credentials_missing_badge").into_owned()),
                        )
                    })
                    .when(profile_drifted && !secret_missing, |this| {
                        this.child(
                            Tag::warning()
                                .small()
                                .child(t!("jobs.profile_changed_badge").into_owned()),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(muted)
                            .child(schedule),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_xs()
                    .font_family(mono.clone())
                    .text_color(muted)
                    .child(flow_line),
            )
            .when_some(next_run_text, |this, text| {
                this.child(
                    div()
                        .text_xs()
                        .font_family(mono.clone())
                        .text_color(muted)
                        .child(text),
                )
            })
            .when_some(last_run_info, |this, (when, status, message, is_error)| {
                let heading = t!("jobs.last_run", time = when, status = status).into_owned();
                if is_error {
                    this.child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted).child(heading))
                            .child(ErrorDetails::new(("job-error", index), message).danger()),
                    )
                } else {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .whitespace_normal()
                            .child(format!("{heading} · {message}")),
                    )
                }
            })
            .when(secret_missing && !active, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().warning)
                        .whitespace_normal()
                        .child(t!("jobs.credentials_missing_hint").into_owned()),
                )
            })
            .when(profile_drifted && !secret_missing && !active, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().warning)
                        .whitespace_normal()
                        .child(t!("jobs.profile_changed_hint").into_owned()),
                )
            })
            .when(active, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .whitespace_normal()
                        .child(t!("jobs.cancel_pauses_note").into_owned()),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .when(active, |this| {
                        this.child(
                            Button::new(("job-cancel", index))
                                .danger()
                                .xsmall()
                                .icon(IconName::Square)
                                .label(t!("jobs.cancel_and_pause").into_owned())
                                .loading(row_busy)
                                .disabled(any_busy || cancel_requested)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.cancel_job(id_cancel.clone(), window, cx);
                                })),
                        )
                    })
                    .when(!active && secret_missing, |this| {
                        let pid = profile_id_for_edit.clone();
                        this.child(
                            Button::new(("job-enter-creds", index))
                                .outline()
                                .xsmall()
                                .label(t!("connection.enter_credentials_ellipsis").into_owned())
                                .disabled(any_busy)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(JobsViewEvent::EditConnection(pid.clone()));
                                })),
                        )
                    })
                    .when(!active, |this| {
                        this.child(
                            Button::new(("job-run", index))
                                .outline()
                                .xsmall()
                                .icon(IconName::Play)
                                .label(t!("jobs.run_now").into_owned())
                                .loading(row_busy)
                                .disabled(any_busy || profile_drifted || secret_missing)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.run_now(id_run.clone(), window, cx);
                                })),
                        )
                    })
                    .when(!active && has_schedule, |this| {
                        this.child(
                            Button::new(("job-toggle", index))
                                .ghost()
                                .xsmall()
                                .icon(if enabled {
                                    IconName::Pause
                                } else {
                                    IconName::Play
                                })
                                .label(
                                    if enabled {
                                        t!("jobs.pause")
                                    } else {
                                        t!("jobs.resume")
                                    }
                                    .into_owned(),
                                )
                                .disabled(
                                    any_busy || (!enabled && (profile_drifted || secret_missing)),
                                )
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.toggle_enabled(id_toggle.clone(), !enabled, cx);
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new(("job-edit", index))
                            .ghost()
                            .xsmall()
                            .label(t!("jobs.edit_ellipsis").into_owned())
                            .disabled(active || any_busy)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(JobsViewEvent::Edit(Box::new(job_edit.clone())));
                            })),
                    )
                    .child(
                        Button::new(("job-delete", index))
                            .ghost()
                            .xsmall()
                            .label(t!("action.delete_ellipsis").into_owned())
                            .disabled(active || any_busy)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(JobsViewEvent::ConfirmDelete(Box::new(job_delete.clone())));
                            })),
                    ),
            )
    }
}

impl Render for JobsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let rows: Vec<AnyElement> = self
            .jobs
            .iter()
            .enumerate()
            .map(|(index, job)| self.render_job(index, job, cx).into_any_element())
            .collect();
        let empty = rows.is_empty() && !self.loading && self.error.is_none();
        let has_connections = !self.connections.read(cx).profiles().is_empty();
        let list_height = (window.viewport_size().height - rems(16.).to_pixels(window.rem_size()))
            .max(rems(10.).to_pixels(window.rem_size()))
            .min(rems(26.).to_pixels(window.rem_size()));

        v_flex()
            .w_full()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(t!("jobs.in_process_note").into_owned()),
            )
            .child(
                v_flex()
                    .w_full()
                    .max_h(list_height)
                    .overflow_y_scrollbar()
                    .pr_2()
                    .gap_2()
                    .children(rows)
                    .when(self.loading && self.jobs.is_empty(), |this| {
                        this.child(
                            div()
                                .py_4()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("jobs.loading").into_owned()),
                        )
                    })
                    .when(empty, |this| {
                        this.child(
                            v_flex()
                                .w_full()
                                .p_6()
                                .gap_2p5()
                                .items_center()
                                .rounded(cx.theme().radius_lg)
                                .border_1()
                                .border_color(cx.theme().border)
                                .bg(cx.theme().muted.opacity(0.26))
                                .child(
                                    h_flex()
                                        .size_10()
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .bg(cx.theme().secondary)
                                        .child(
                                            Icon::new(IconName::Calendar)
                                                .small()
                                                .text_color(cx.theme().primary),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_medium()
                                        .child(t!("jobs.empty").into_owned()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_center()
                                        .text_color(muted)
                                        .whitespace_normal()
                                        .child(t!("jobs.empty_hint").into_owned()),
                                ),
                        )
                    }),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(ErrorDetails::new("jobs-error", error).danger())
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        Button::new("jobs-new")
                            .primary()
                            .icon(IconName::Plus)
                            .label(t!("jobs.new_ellipsis").into_owned())
                            .disabled(!has_connections || self.busy_job.is_some())
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(JobsViewEvent::CreateNew);
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("jobs-refresh")
                            .ghost()
                            .label(t!("action.refresh").into_owned())
                            .disabled(self.loading || self.busy_job.is_some())
                            .on_click(cx.listener(|view, _, _, cx| view.reload(cx))),
                    )
                    .child(
                        Button::new("jobs-close")
                            .outline()
                            .label(t!("action.close").into_owned())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------
// JobForm — Create or Edit a Scheduled Sync Job
// ---------------------------------------------------------------------------

pub enum JobFormEvent {
    Saved(Box<SavedJob>),
    Cancelled,
}

pub struct JobForm {
    editing_id: Option<String>,
    original: Option<OriginalDestination>,
    was_enabled: bool,
    direction: SyncDirection,
    profiles: Vec<Profile>,
    existing_jobs: Vec<SavedJob>,
    loading_existing_jobs: bool,
    /// True if editing a job whose original profile no longer exists; index 0
    /// of `profile_select` then holds a placeholder row.
    missing_profile_slot: bool,
    selected_profile_id: String,
    profile_select: Entity<SelectState<Vec<SharedString>>>,
    name: Entity<InputState>,
    local_path: Entity<InputState>,
    bucket: Entity<InputState>,
    prefix: Entity<InputState>,
    schedule: ScheduleChoice,
    schedule_select: Entity<SelectState<Vec<SharedString>>>,
    custom_minutes: Entity<InputState>,
    skip_existing: bool,
    allow_replacement: bool,
    include: Entity<InputState>,
    exclude: Entity<InputState>,
    bandwidth: Entity<InputState>,
    approved: bool,
    opposite_conflict_ack: bool,
    /// Monotonic counter invalidated whenever direction or destination edits
    /// occur so stale async folder-picker or verification responses are dropped.
    generation: u64,
    problem: Option<JobFormProblem>,
    saving: bool,
    save_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<JobFormEvent> for JobForm {}

impl JobForm {
    pub fn new(
        seed: JobFormSeed,
        profiles: Vec<Profile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |value: &str, placeholder: Option<String>| {
            let value = value.to_string();
            cx.new(|cx| {
                let state = InputState::new(window, cx).default_value(value);
                match placeholder {
                    Some(ph) => state.placeholder(ph),
                    None => state,
                }
            })
        };

        let name = input(&seed.name, Some(t!("jobs.name_placeholder").into_owned()));
        let local_path = input(
            &seed.local_path,
            Some(t!("jobs.local_path_placeholder").into_owned()),
        );
        let bucket = input(&seed.bucket, None);
        let prefix = input(
            &seed.prefix,
            Some(t!("jobs.prefix_placeholder").into_owned()),
        );
        let custom_minutes = input(
            &seed.custom_minutes,
            Some(t!("jobs.custom_minutes_placeholder").into_owned()),
        );
        let include = input(
            &seed.include,
            Some(t!("sync.include_placeholder").into_owned()),
        );
        let exclude = input(
            &seed.exclude,
            Some(t!("sync.exclude_placeholder").into_owned()),
        );
        let bandwidth = input(
            &seed.bandwidth_text,
            Some(t!("transfers.unlimited").into_owned()),
        );

        let matched_idx = profiles.iter().position(|p| p.id == seed.profile_id);
        let missing_profile_slot = !seed.profile_id.is_empty() && matched_idx.is_none();
        let mut profile_items: Vec<SharedString> = Vec::new();
        if missing_profile_slot {
            profile_items.push(t!("jobs.connection_missing").into_owned().into());
        }
        profile_items.extend(profiles.iter().map(|p| SharedString::from(p.name.clone())));
        let selected_profile_row = if missing_profile_slot {
            Some(IndexPath::default().row(0))
        } else {
            matched_idx
                .or_else(|| (!profiles.is_empty()).then_some(0))
                .map(|row| IndexPath::default().row(row))
        };
        let selected_profile_id = if missing_profile_slot {
            seed.profile_id.clone()
        } else {
            matched_idx
                .and_then(|idx| profiles.get(idx))
                .or_else(|| profiles.first())
                .map(|p| p.id.clone())
                .unwrap_or_default()
        };
        let profile_select =
            cx.new(|cx| SelectState::new(profile_items, selected_profile_row, window, cx));

        let schedule_items: Vec<SharedString> = ScheduleChoice::ALL
            .iter()
            .map(|choice| t!(choice.label_key()).into_owned().into())
            .collect();
        let schedule_row = ScheduleChoice::ALL
            .iter()
            .position(|choice| *choice == seed.schedule)
            .map(|row| IndexPath::default().row(row));
        let schedule_select =
            cx.new(|cx| SelectState::new(schedule_items, schedule_row, window, cx));

        let mut subscriptions = Vec::new();
        // Destination fields reset explicit approval on change.
        for dest_input in [&local_path, &bucket, &prefix] {
            subscriptions.push(cx.subscribe(
                dest_input,
                |form: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        form.generation += 1;
                        form.problem = None;
                        form.save_error = None;
                        form.approved = false;
                        form.opposite_conflict_ack = false;
                        cx.notify();
                    }
                },
            ));
        }
        for other_input in [&name, &custom_minutes, &include, &exclude, &bandwidth] {
            subscriptions.push(cx.subscribe(
                other_input,
                |form: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        form.problem = None;
                        form.save_error = None;
                        cx.notify();
                    }
                },
            ));
        }

        subscriptions.push(cx.subscribe_in(
            &profile_select,
            window,
            |form: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, window, cx| {
                let row = select.read(cx).selected_index(cx).map(|i| i.row);
                let offset = usize::from(form.missing_profile_slot);
                let chosen = row
                    .and_then(|r| r.checked_sub(offset))
                    .and_then(|idx| form.profiles.get(idx))
                    .cloned();
                if let Some(profile) = chosen {
                    form.generation += 1;
                    form.selected_profile_id = profile.id.clone();
                    form.approved = false;
                    form.opposite_conflict_ack = false;
                    form.problem = None;
                    form.save_error = None;
                    if let Some(default_bucket) = profile.compat.default_bucket {
                        form.bucket.update(cx, |input, cx| {
                            if input.value().trim().is_empty() {
                                input.set_value(default_bucket, window, cx);
                            }
                        });
                    }
                    cx.notify();
                } else if form.missing_profile_slot && row == Some(0) {
                    form.generation += 1;
                    form.selected_profile_id = form
                        .original
                        .as_ref()
                        .map(|o| o.profile_id.clone())
                        .unwrap_or_default();
                    form.approved = false;
                    form.opposite_conflict_ack = false;
                    form.problem = None;
                    form.save_error = None;
                    cx.notify();
                }
            },
        ));

        subscriptions.push(cx.subscribe(
            &schedule_select,
            |form: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                let row = select.read(cx).selected_index(cx).map(|i| i.row);
                if let Some(choice) = row.and_then(|r| ScheduleChoice::ALL.get(r)) {
                    form.schedule = *choice;
                    form.problem = None;
                    form.save_error = None;
                    cx.notify();
                }
            },
        ));

        let loading_existing_jobs = if let Some(requests) = AppBackend::requests(cx) {
            cx.spawn(async move |form, cx| {
                let jobs = requests.list_saved_jobs().await.unwrap_or_default();
                let _ = form.update(cx, |form, cx| {
                    form.existing_jobs = jobs;
                    form.loading_existing_jobs = false;
                    cx.notify();
                });
            })
            .detach();
            true
        } else {
            false
        };

        Self {
            editing_id: seed.editing_id,
            original: seed.original,
            was_enabled: seed.was_enabled,
            direction: seed.direction,
            profiles,
            existing_jobs: Vec::new(),
            loading_existing_jobs,
            missing_profile_slot,
            selected_profile_id,
            profile_select,
            name,
            local_path,
            bucket,
            prefix,
            schedule: seed.schedule,
            schedule_select,
            custom_minutes,
            skip_existing: seed.skip_existing,
            allow_replacement: seed.allow_replacement,
            include,
            exclude,
            bandwidth,
            approved: false,
            opposite_conflict_ack: false,
            generation: 0,
            problem: None,
            saving: false,
            save_error: None,
            _subscriptions: subscriptions,
        }
    }

    /// Switches sync direction, immediately revoking replacement & destination
    /// approval and incrementing `generation` so any in-flight async response
    /// from before the switch is discarded.
    pub fn set_direction(&mut self, direction: SyncDirection, cx: &mut Context<Self>) {
        if self.saving || self.direction == direction {
            return;
        }
        self.direction = direction;
        self.generation += 1;
        self.approved = false;
        self.allow_replacement = false;
        self.opposite_conflict_ack = false;
        self.problem = None;
        self.save_error = None;
        cx.notify();
    }

    fn opposite_conflicts(&self, cx: &App) -> Vec<String> {
        let local_path = self.local_path.read(cx).value().trim().to_string();
        let bucket = self.bucket.read(cx).value().trim().to_string();
        let prefix = normalize_prefix(&self.prefix.read(cx).value());
        if local_path.is_empty() || bucket.is_empty() || self.selected_profile_id.is_empty() {
            return Vec::new();
        }
        let candidate = JobConfig {
            name: String::new(),
            local_path,
            profile_id: self.selected_profile_id.clone(),
            bucket,
            region: None,
            prefix,
            options: SyncOptions::default(),
            bandwidth: 0,
            interval_minutes: None,
            allow_replacement: false,
            direction: self.direction,
        };
        opposite_direction_conflicts(
            &self.existing_jobs,
            self.editing_id.as_deref(),
            &candidate,
            None,
        )
    }

    pub fn is_busy(&self) -> bool {
        self.saving
    }

    fn selected_profile(&self) -> Option<&Profile> {
        self.profiles
            .iter()
            .find(|profile| profile.id == self.selected_profile_id)
    }

    fn requires_approval(&self, cx: &App) -> bool {
        let local_path = self.local_path.read(cx).value().trim().to_string();
        let bucket = self.bucket.read(cx).value().trim().to_string();
        let prefix = normalize_prefix(&self.prefix.read(cx).value());
        let identity = self.selected_profile().map(|p| p.cache_identity());
        let effective_replacement = !self.skip_existing && self.allow_replacement;
        needs_destination_reapproval(
            self.original.as_ref(),
            identity.as_deref(),
            &self.selected_profile_id,
            &bucket,
            &prefix,
            &local_path,
            self.direction,
            effective_replacement,
        )
    }

    fn build_config(&self, cx: &App) -> Result<(JobConfig, bool), JobFormProblem> {
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() || name.len() > 120 || name.chars().any(char::is_control) {
            return Err(JobFormProblem::Name);
        }
        let local_path = self.local_path.read(cx).value().trim().to_string();
        if !PathBuf::from(&local_path).is_absolute() || local_path.len() > 4096 {
            return Err(JobFormProblem::LocalPath);
        }
        let Some(profile) = self.selected_profile() else {
            return Err(JobFormProblem::Profile);
        };
        let bucket = self.bucket.read(cx).value().trim().to_string();
        if bucket.is_empty() || bucket.len() > 255 {
            return Err(JobFormProblem::Bucket);
        }
        let prefix = normalize_prefix(&self.prefix.read(cx).value());
        if prefix.len() > 1024 {
            return Err(JobFormProblem::Prefix);
        }
        let interval_minutes =
            parse_interval(self.schedule, &self.custom_minutes.read(cx).value())?;
        let options = SyncOptions {
            include: split_patterns(&self.include.read(cx).value()),
            exclude: split_patterns(&self.exclude.read(cx).value()),
            skip_existing: self.skip_existing,
        };
        Filters::new(&options).map_err(|err| JobFormProblem::Filters(err.to_string()))?;
        let bandwidth = parse_job_bandwidth(&self.bandwidth.read(cx).value())?;
        let allow_replacement = !self.skip_existing && self.allow_replacement;
        if !options.skip_existing && !allow_replacement {
            return Err(JobFormProblem::ReplacementRequired);
        }
        let identity = profile.cache_identity();
        let needs_approval = needs_destination_reapproval(
            self.original.as_ref(),
            Some(&identity),
            &profile.id,
            &bucket,
            &prefix,
            &local_path,
            self.direction,
            allow_replacement,
        );
        if needs_approval && !self.approved {
            return Err(JobFormProblem::ApprovalRequired);
        }
        if self.loading_existing_jobs
            || (!self.opposite_conflicts(cx).is_empty() && !self.opposite_conflict_ack)
        {
            return Err(JobFormProblem::ApprovalRequired);
        }
        let config = JobConfig {
            name,
            local_path,
            profile_id: profile.id.clone(),
            bucket,
            region: self.original.as_ref().and_then(|o| o.region.clone()),
            prefix,
            options,
            bandwidth,
            interval_minutes,
            allow_replacement,
            direction: self.direction,
        };
        Ok((config, needs_approval))
    }

    fn browse_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let captured_gen = self.generation;
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("jobs.choose_folder").into_owned().into()),
        });
        cx.spawn_in(window, async move |form, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let path_str = folder.display().to_string();
            let _ = form.update_in(cx, |form, window, cx| {
                if form.generation != captured_gen || form.saving {
                    return;
                }
                form.local_path.update(cx, |input, cx| {
                    input.set_value(path_str, window, cx);
                });
                form.generation += 1;
                form.approved = false;
                form.opposite_conflict_ack = false;
                form.problem = None;
                form.save_error = None;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let (config, needs_approval) = match self.build_config(cx) {
            Ok(built) => built,
            Err(problem) => {
                self.problem = Some(problem);
                cx.notify();
                return;
            }
        };
        let Some(requests) = AppBackend::requests(cx) else {
            self.save_error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.saving = true;
        self.problem = None;
        self.save_error = None;
        cx.notify();
        let editing = self.editing_id.clone();
        let expected_identity = self
            .original
            .as_ref()
            .map(|orig| orig.profile_identity.clone())
            .unwrap_or_default();
        let reviewed_identity = self
            .selected_profile()
            .map(|profile| profile.cache_identity());
        let approved = self.approved;
        cx.spawn(async move |form, cx| {
            let result = match editing {
                Some(id) => {
                    let approved_identity = if needs_approval && approved {
                        reviewed_identity
                    } else {
                        None
                    };
                    requests
                        .update_saved_job(id, config, expected_identity, approved_identity)
                        .await
                }
                None => {
                    requests
                        .save_sync_job(config, approved, reviewed_identity)
                        .await
                }
            };
            let _ = form.update(cx, |form, cx| {
                form.saving = false;
                match result {
                    Ok(saved) => cx.emit(JobFormEvent::Saved(Box::new(saved))),
                    Err(error) => form.save_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for JobForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let mono = cx.theme().mono_font_family.clone();
        let busy = self.saving;
        let needs_approval = self.requires_approval(cx);
        let selected_profile = self.selected_profile().cloned();
        let profile_drifted = self.original.as_ref().is_some_and(|orig| {
            selected_profile
                .as_ref()
                .is_none_or(|p| p.cache_identity() != orig.profile_identity)
        });
        let paused_preserved_note = self.editing_id.is_some()
            && !self.was_enabled
            && self.schedule != ScheduleChoice::Manual;

        let is_download = self.direction.is_download();
        let conflicts = self.opposite_conflicts(cx);
        let conflict_blocks_save =
            self.loading_existing_jobs || (!conflicts.is_empty() && !self.opposite_conflict_ack);
        let local_display = self.local_path.read(cx).value().trim().to_string();
        let bucket_display = self.bucket.read(cx).value().trim().to_string();
        let prefix_display = normalize_prefix(&self.prefix.read(cx).value());
        let target_display = format!("s3://{bucket_display}/{prefix_display}");
        let (approval_from, approval_to) = if is_download {
            (target_display.clone(), local_display.clone())
        } else {
            (local_display.clone(), target_display.clone())
        };
        let replacement_summary = if self.skip_existing {
            t!("jobs.policy_skip_existing").into_owned()
        } else if self.allow_replacement {
            if is_download {
                t!("jobs.policy_allow_replace_local").into_owned()
            } else {
                t!("jobs.policy_allow_replace").into_owned()
            }
        } else {
            t!("jobs.policy_replace_unapproved").into_owned()
        };
        let allow_replace_label = if is_download {
            t!("jobs.allow_replacement_local").into_owned()
        } else {
            t!("jobs.allow_replacement").into_owned()
        };
        let skip_existing_label = if is_download {
            t!("sync.dl_skip_existing").into_owned()
        } else {
            t!("sync.skip_existing").into_owned()
        };

        let fields_height = (window.viewport_size().height
            - rems(16.).to_pixels(window.rem_size()))
        .max(rems(12.).to_pixels(window.rem_size()))
        .min(rems(32.).to_pixels(window.rem_size()));

        let problem_text = |expected: &JobFormProblem| -> Option<String> {
            self.problem
                .as_ref()
                .filter(|p| *p == expected)
                .map(JobFormProblem::message)
        };
        let filters_problem = match &self.problem {
            Some(JobFormProblem::Filters(_)) => self.problem.as_ref().map(JobFormProblem::message),
            _ => None,
        };

        let mut form = Form::new()
            .child(
                Field::new().label(t!("jobs.direction").into_owned()).child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("job-dir-upload")
                                .small()
                                .label(t!("jobs.direction_upload").into_owned())
                                .map(|b| {
                                    if !is_download {
                                        b.primary()
                                    } else {
                                        b.outline()
                                    }
                                })
                                .disabled(busy)
                                .on_click(cx.listener(|form, _, _, cx| {
                                    form.set_direction(SyncDirection::Upload, cx);
                                })),
                        )
                        .child(
                            Button::new("job-dir-download")
                                .small()
                                .label(t!("jobs.direction_download").into_owned())
                                .map(|b| {
                                    if is_download {
                                        b.primary()
                                    } else {
                                        b.outline()
                                    }
                                })
                                .disabled(busy)
                                .on_click(cx.listener(|form, _, _, cx| {
                                    form.set_direction(SyncDirection::Download, cx);
                                })),
                        ),
                ),
            )
            .child({
                let f = Field::new()
                    .label(t!("jobs.name").into_owned())
                    .child(Input::new(&self.name).id("job-name").disabled(busy));
                match problem_text(&JobFormProblem::Name) {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None => f,
                }
            })
            .child({
                let f = Field::new()
                    .label(t!("jobs.local_folder").into_owned())
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.local_path)
                                        .id("job-local-path")
                                        .disabled(busy),
                                ),
                            )
                            .child(
                                Button::new("job-browse-folder")
                                    .outline()
                                    .label(t!("jobs.browse_ellipsis").into_owned())
                                    .disabled(busy)
                                    .on_click(cx.listener(|form, _, window, cx| {
                                        form.browse_folder(window, cx);
                                    })),
                            ),
                    );
                match problem_text(&JobFormProblem::LocalPath) {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None => f,
                }
            })
            .child({
                let f = Field::new()
                    .label(t!("details.connection").into_owned())
                    .child(Select::new(&self.profile_select).disabled(busy));
                match problem_text(&JobFormProblem::Profile) {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None => f,
                }
            })
            .child({
                let f = Field::new()
                    .label(t!("details.bucket").into_owned())
                    .child(Input::new(&self.bucket).id("job-bucket").disabled(busy));
                match problem_text(&JobFormProblem::Bucket) {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None => f,
                }
            })
            .child({
                let f = Field::new()
                    .label(t!("jobs.prefix").into_owned())
                    .child(Input::new(&self.prefix).id("job-prefix").disabled(busy));
                match problem_text(&JobFormProblem::Prefix) {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None => f.description(t!("jobs.prefix_help").into_owned()),
                }
            })
            .child({
                let f = Field::new().label(t!("jobs.schedule").into_owned()).child(
                    v_flex()
                        .gap_2()
                        .child(Select::new(&self.schedule_select).disabled(busy))
                        .when(self.schedule == ScheduleChoice::Custom, |this| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div().flex_1().child(
                                            Input::new(&self.custom_minutes)
                                                .id("job-custom-minutes")
                                                .disabled(busy),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(muted)
                                            .child(t!("jobs.minutes_unit").into_owned()),
                                    ),
                            )
                        }),
                );
                match problem_text(&JobFormProblem::Interval) {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None if paused_preserved_note => {
                        f.description(t!("jobs.edit_keeps_paused").into_owned())
                    }
                    None => f,
                }
            });

        form = form
            .child(
                Field::new().label(t!("jobs.options").into_owned()).child(
                    v_flex()
                        .gap_2()
                        .child(
                            Checkbox::new("job-skip-existing")
                                .label(skip_existing_label)
                                .checked(self.skip_existing)
                                .disabled(busy)
                                .on_change(cx.listener(|form, checked: &bool, _, cx| {
                                    form.skip_existing = *checked;
                                    if *checked {
                                        form.allow_replacement = false;
                                    }
                                    form.approved = false;
                                    form.problem = None;
                                    cx.notify();
                                })),
                        )
                        .when(!self.skip_existing, |this| {
                            this.child(
                                Checkbox::new("job-allow-replacement")
                                    .label(allow_replace_label)
                                    .checked(self.allow_replacement)
                                    .disabled(busy)
                                    .on_change(cx.listener(|form, checked: &bool, _, cx| {
                                        form.allow_replacement = *checked;
                                        form.approved = false;
                                        form.problem = None;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when_some(
                            problem_text(&JobFormProblem::ReplacementRequired),
                            |this, msg| this.child(div().text_xs().text_color(danger).child(msg)),
                        ),
                ),
            )
            .child(
                Field::new()
                    .label(t!("sync.include").into_owned())
                    .child(Input::new(&self.include).id("job-include").disabled(busy)),
            )
            .child({
                let f = Field::new()
                    .label(t!("sync.exclude").into_owned())
                    .child(Input::new(&self.exclude).id("job-exclude").disabled(busy));
                match filters_problem {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None => f.description(t!("sync.patterns_hint").into_owned()),
                }
            })
            .child({
                let f = Field::new()
                    .label(t!("transfers.bandwidth").into_owned())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div().flex_1().child(
                                    Input::new(&self.bandwidth)
                                        .id("job-bandwidth")
                                        .disabled(busy),
                                ),
                            )
                            .child(div().text_sm().text_color(muted).child("MiB/s")),
                    );
                match problem_text(&JobFormProblem::Bandwidth) {
                    Some(msg) => {
                        f.description_fn(move |_, _| div().text_color(danger).child(msg.clone()))
                    }
                    None => f,
                }
            });

        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .max_h(fields_height)
                    .overflow_y_scrollbar()
                    .pr_3()
                    .gap_3()
                    .child(form)
                    .when(!conflicts.is_empty(), |this| {
                        let names = conflicts.join(", ");
                        this.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    Alert::warning(
                                        "job-opposite-conflict",
                                        t!("jobs.opposite_conflict_warning", names = names)
                                            .into_owned(),
                                    )
                                    .small(),
                                )
                                .child(
                                    Checkbox::new("job-opposite-conflict-ack")
                                        .label(t!("jobs.opposite_conflict_confirm").into_owned())
                                        .checked(self.opposite_conflict_ack)
                                        .disabled(busy)
                                        .on_change(cx.listener(|form, checked: &bool, _, cx| {
                                            form.opposite_conflict_ack = *checked;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when(needs_approval, |this| {
                        let conn_line = selected_profile
                            .as_ref()
                            .map(|p| format!("{} ({})", p.name, endpoint_summary(p)))
                            .unwrap_or_else(|| t!("jobs.connection_missing").into_owned());
                        this.child(
                            v_flex()
                                .p_3()
                                .gap_2()
                                .rounded(cx.theme().radius_lg)
                                .border_1()
                                .border_color(if self.approved {
                                    cx.theme().border
                                } else {
                                    cx.theme().warning
                                })
                                .bg(cx.theme().muted.opacity(0.26))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .child(t!("jobs.approval_heading").into_owned()),
                                )
                                .when(profile_drifted, |box_el| {
                                    box_el.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().warning)
                                            .whitespace_normal()
                                            .child(
                                                t!("jobs.approval_profile_changed").into_owned(),
                                            ),
                                    )
                                })
                                .child(div().text_xs().text_color(muted).child(format!(
                                    "{}: {}",
                                    t!("details.connection"),
                                    conn_line
                                )))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(mono.clone())
                                        .text_color(muted)
                                        .truncate()
                                        .child(format!("{}: {}", t!("sync.from"), approval_from)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(mono.clone())
                                        .text_color(muted)
                                        .truncate()
                                        .child(format!("{}: {}", t!("sync.to"), approval_to)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .whitespace_normal()
                                        .child(replacement_summary),
                                )
                                .child(
                                    Checkbox::new("job-approve-destination")
                                        .label(t!("jobs.approve_destination").into_owned())
                                        .checked(self.approved)
                                        .disabled(busy)
                                        .on_change(cx.listener(|form, checked: &bool, _, cx| {
                                            form.approved = *checked;
                                            form.problem = None;
                                            cx.notify();
                                        })),
                                )
                                .when_some(
                                    problem_text(&JobFormProblem::ApprovalRequired),
                                    |box_el, msg| {
                                        box_el.child(div().text_xs().text_color(danger).child(msg))
                                    },
                                ),
                        )
                    }),
            )
            .when_some(self.save_error.clone(), |this, error| {
                this.child(ErrorDetails::new("job-save-error", brief_error(&error)).danger())
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("job-form-cancel")
                            .ghost()
                            .label(t!("action.cancel").into_owned())
                            .disabled(busy)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(JobFormEvent::Cancelled);
                            })),
                    )
                    .child(
                        Button::new("job-form-save")
                            .primary()
                            .label(
                                if self.editing_id.is_some() {
                                    t!("action.save")
                                } else {
                                    t!("jobs.save_job")
                                }
                                .into_owned(),
                            )
                            .loading(busy)
                            .disabled(
                                busy || conflict_blocks_save || (needs_approval && !self.approved),
                            )
                            .on_click(cx.listener(|form, _, _, cx| form.save(cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        needs_destination_reapproval, normalize_prefix, parse_interval, parse_job_bandwidth,
        JobFormProblem, JobFormSeed, OriginalDestination, ScheduleChoice,
    };
    use crate::object_actions::{SyncFilters, SyncPair};
    use std::path::PathBuf;
    use supas3_core::transfer::controls::SyncDirection;

    #[test]
    fn sync_seed_never_inherits_replacement_consent() {
        for direction in [SyncDirection::Upload, SyncDirection::Download] {
            let pair = SyncPair {
                direction,
                local: PathBuf::from("/tmp/photos"),
                profile_id: "p1".into(),
                bucket: "media".into(),
                prefix: "2026/".into(),
            };
            let filters = SyncFilters {
                include: vec!["*.jpg".into()],
                exclude: vec!["*.tmp".into()],
                skip_existing: false,
            };
            let seed = JobFormSeed::from_sync(pair, filters);
            assert_eq!(seed.direction, direction);
            assert!(!seed.skip_existing);
            assert!(
                !seed.allow_replacement,
                "one-off SyncView replacement consent must never carry over to scheduled jobs"
            );
            assert_eq!(seed.include, "*.jpg");
            assert_eq!(seed.exclude, "*.tmp");
        }
    }

    #[test]
    fn prefix_normalization_adds_trailing_slash_and_strips_leading() {
        assert_eq!(normalize_prefix(""), "");
        assert_eq!(normalize_prefix("   "), "");
        assert_eq!(normalize_prefix("/"), "");
        assert_eq!(normalize_prefix("backups"), "backups/");
        assert_eq!(normalize_prefix("/backups/daily"), "backups/daily/");
        assert_eq!(normalize_prefix("backups/daily/"), "backups/daily/");
    }

    #[test]
    fn reapproval_detects_destination_identity_direction_and_replacement_changes() {
        let orig = OriginalDestination {
            profile_id: "p1".into(),
            profile_identity: "id-1".into(),
            bucket: "b1".into(),
            region: Some("us-east-1".into()),
            prefix: "a/".into(),
            local_path: "/tmp/a".into(),
            direction: SyncDirection::Upload,
            allow_replacement: false,
        };
        assert!(!needs_destination_reapproval(
            Some(&orig),
            Some("id-1"),
            "p1",
            "b1",
            "a/",
            "/tmp/a",
            SyncDirection::Upload,
            false
        ));
        assert!(needs_destination_reapproval(
            None,
            Some("id-1"),
            "p1",
            "b1",
            "a/",
            "/tmp/a",
            SyncDirection::Upload,
            false
        ));
        assert!(needs_destination_reapproval(
            Some(&orig),
            Some("id-2"),
            "p1",
            "b1",
            "a/",
            "/tmp/a",
            SyncDirection::Upload,
            false
        ));
        assert!(needs_destination_reapproval(
            Some(&orig),
            Some("id-1"),
            "p1",
            "b2",
            "a/",
            "/tmp/a",
            SyncDirection::Upload,
            false
        ));
        assert!(needs_destination_reapproval(
            Some(&orig),
            Some("id-1"),
            "p1",
            "b1",
            "b/",
            "/tmp/a",
            SyncDirection::Upload,
            false
        ));
        assert!(needs_destination_reapproval(
            Some(&orig),
            Some("id-1"),
            "p1",
            "b1",
            "a/",
            "/tmp/b",
            SyncDirection::Upload,
            false
        ));
        assert!(needs_destination_reapproval(
            Some(&orig),
            Some("id-1"),
            "p1",
            "b1",
            "a/",
            "/tmp/a",
            SyncDirection::Download,
            false
        ));
        assert!(needs_destination_reapproval(
            Some(&orig),
            Some("id-1"),
            "p1",
            "b1",
            "a/",
            "/tmp/a",
            SyncDirection::Upload,
            true
        ));
        // Any change in replacement policy (including true -> false) requires reapproval
        // to stay aligned with core's destination_or_policy_changed().
        let orig_replacing = OriginalDestination {
            allow_replacement: true,
            ..orig
        };
        assert!(needs_destination_reapproval(
            Some(&orig_replacing),
            Some("id-1"),
            "p1",
            "b1",
            "a/",
            "/tmp/a",
            SyncDirection::Upload,
            false
        ));
    }

    #[test]
    fn interval_and_bandwidth_parsing_enforce_core_limits() {
        assert_eq!(parse_interval(ScheduleChoice::Manual, "").unwrap(), None);
        assert_eq!(
            parse_interval(ScheduleChoice::Every1Hour, "").unwrap(),
            Some(60)
        );
        assert_eq!(
            parse_interval(ScheduleChoice::Custom, "45").unwrap(),
            Some(45)
        );
        assert_eq!(
            parse_interval(ScheduleChoice::Custom, "14"),
            Err(JobFormProblem::Interval)
        );
        assert_eq!(
            parse_interval(ScheduleChoice::Custom, "10081"),
            Err(JobFormProblem::Interval)
        );
        assert_eq!(parse_job_bandwidth("").unwrap(), 0);
        assert_eq!(parse_job_bandwidth("2.5").unwrap(), 2560 * 1024);
        assert_eq!(parse_job_bandwidth("0.01"), Err(JobFormProblem::Bandwidth));
    }

    #[gpui_kit::test]
    async fn job_form_requires_explicit_approval_and_resets_on_destination_edit(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{JobForm, JobFormProblem, JobFormSeed};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{
            div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement,
            ParentElement as _, Point, Render, Styled as _, Window, WindowBounds, WindowOptions,
        };
        use supas3_core::credentials::{CredentialType, Profile};

        struct Host {
            form: Entity<JobForm>,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p_4().child(self.form.clone())
            }
        }

        cx.update(gpui_kit::init);
        let profile = Profile::new(
            "Storage".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "https://s3.example.test".into(),
                access_key_id: "AKIAEXAMPLE".into(),
                secret_access_key: String::new(),
            },
            Some("us-east-1".into()),
        );
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let form = cx.new(|cx| {
                        JobForm::new(
                            JobFormSeed::blank(None, None),
                            vec![profile.clone()],
                            window,
                            cx,
                        )
                    });
                    Host { form }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            let form = host.read(cx).form.clone();
            let (name, local_path, bucket) = {
                let f = form.read(cx);
                (f.name.clone(), f.local_path.clone(), f.bucket.clone())
            };
            let local_dir = std::env::temp_dir()
                .join("nightly")
                .to_string_lossy()
                .into_owned();
            name.update(cx, |i, cx| i.set_value("Nightly backup", window, cx));
            local_path.update(cx, |i, cx| i.set_value(local_dir, window, cx));
            bucket.update(cx, |i, cx| i.set_value("archive-bucket", window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let form = host.read(cx).form.read(cx);
            assert_eq!(
                form.build_config(cx).err(),
                Some(JobFormProblem::ApprovalRequired)
            );
        });

        cx.update_window(window, |_, window, cx| {
            let form = host.read(cx).form.clone();
            form.update(cx, |f, cx| {
                f.approved = true;
                cx.notify();
            });
            assert!(
                form.read(cx).build_config(cx).is_ok(),
                "approved form must build cleanly"
            );
            // Typing into the target bucket field must clear explicit approval.
            let bucket = form.read(cx).bucket.clone();
            bucket.update(cx, |i, cx| i.focus(window, cx));
            window.input("-v2", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let form = host.read(cx).form.read(cx);
            assert!(
                !form.approved,
                "changing the target bucket must reset destination approval"
            );
            assert_eq!(
                form.build_config(cx).err(),
                Some(JobFormProblem::ApprovalRequired)
            );
        });
    }

    #[gpui_kit::test]
    async fn job_form_direction_switch_revokes_consent_bumps_generation_and_detects_conflicts(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{JobForm, JobFormSeed};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{
            div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement,
            ParentElement as _, Point, Render, Styled as _, Window, WindowBounds, WindowOptions,
        };
        use supas3_core::commands::jobs::{JobConfig, SavedJob};
        use supas3_core::credentials::{CredentialType, Profile};
        use supas3_core::transfer::controls::SyncOptions;

        struct Host {
            form: Entity<JobForm>,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p_4().child(self.form.clone())
            }
        }

        cx.update(gpui_kit::init);
        let profile = Profile::new(
            "Storage".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "https://s3.example.test".into(),
                access_key_id: "AKIAEXAMPLE".into(),
                secret_access_key: String::new(),
            },
            Some("us-east-1".into()),
        );
        let local_dir = std::env::temp_dir()
            .join("bidir-conflict-test")
            .to_string_lossy()
            .into_owned();
        let existing_upload = SavedJob {
            id: "job-up".into(),
            config: JobConfig {
                name: "Existing Upload".into(),
                local_path: local_dir.clone(),
                profile_id: profile.id.clone(),
                bucket: "archive-bucket".into(),
                region: Some("us-east-1".into()),
                prefix: "logs/".into(),
                options: SyncOptions::default(),
                bandwidth: 0,
                interval_minutes: Some(60),
                allow_replacement: false,
                direction: SyncDirection::Upload,
            },
            profile_identity: profile.cache_identity(),
            folder_identity: None,
            enabled: true,
            last_run: None,
            next_run: None,
        };

        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let form = cx.new(|cx| {
                        JobForm::new(
                            JobFormSeed::blank(
                                Some(profile.id.clone()),
                                Some("archive-bucket".into()),
                            ),
                            vec![profile.clone()],
                            window,
                            cx,
                        )
                    });
                    Host { form }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            let form = host.read(cx).form.clone();
            let (name, local_path, prefix) = {
                let f = form.read(cx);
                (f.name.clone(), f.local_path.clone(), f.prefix.clone())
            };
            name.update(cx, |i, cx| i.set_value("Mirror Logs", window, cx));
            local_path.update(cx, |i, cx| i.set_value(local_dir.clone(), window, cx));
            prefix.update(cx, |i, cx| i.set_value("logs/", window, cx));
            form.update(cx, |f, cx| {
                f.existing_jobs = vec![existing_upload];
                f.skip_existing = false;
                f.allow_replacement = true;
                f.approved = true;
                f.opposite_conflict_ack = true;
                cx.notify();
            });
            window.render_frame(cx);
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| {
            let form = host.read(cx).form.clone();
            let gen_before = form.read(cx).generation;
            assert!(
                form.read(cx).opposite_conflicts(cx).is_empty(),
                "same-direction Upload job must not trigger opposite-direction conflict"
            );

            form.update(cx, |f, cx| f.set_direction(SyncDirection::Download, cx));
            let f = form.read(cx);
            assert_eq!(f.direction, SyncDirection::Download);
            assert_eq!(f.generation, gen_before + 1);
            assert!(!f.approved, "switching direction must revoke destination approval");
            assert!(
                !f.allow_replacement,
                "switching direction must revoke replacement authorization"
            );
            assert!(
                !f.opposite_conflict_ack,
                "switching direction must reset opposite-direction conflict acknowledgement"
            );
            assert_eq!(
                f.opposite_conflicts(cx),
                vec!["Existing Upload".to_string()],
                "switching to Download on the same folder+prefix must detect the existing Upload job"
            );

            // Switching direction while saving must be ignored.
            form.update(cx, |f, cx| {
                f.saving = true;
                f.set_direction(SyncDirection::Upload, cx);
            });
            assert_eq!(
                form.read(cx).direction,
                SyncDirection::Download,
                "direction switch must be blocked while saving"
            );
            window.render_frame(cx);
        })
        .unwrap();
    }
}
