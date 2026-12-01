// SPDX-License-Identifier: AGPL-3.0-or-later
//! Interactive review and approval dialog for importing a sanitized
//! configuration bundle (connections + paused scheduled sync jobs).

use crate::app_state::AppBackend;
use crate::jobs_view::format_interval;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::collections::HashSet;
use supas3_core::commands::config_bundle::{
    ApprovedJobSnapshot, ConfigImportPreview, ConfigImportReport, ImportPlan, JobImportDecision,
    JobImportPreview, KeepSecretUnavailableReason, LocalPathStatus, ProfileImportAction,
    ProfileImportDecision, ProfileImportPreview,
};
use supas3_core::fsutil::FolderIdentity;
use supas3_core::transfer::controls::SyncOptions;

pub enum ConfigImportEvent {
    Imported(ConfigImportReport),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictChoice {
    Skip,
    KeepBoth,
    Overwrite,
}

struct ProfileRowState {
    preview: ProfileImportPreview,
    /// Used when `preview.conflict.is_none()`.
    include: bool,
    /// Used when `preview.conflict.is_some()`.
    conflict_choice: ConflictChoice,
    rename_input: Entity<InputState>,
    keep_existing_secret: bool,
    blocked_by_unsaved_editor: bool,
}

impl ProfileRowState {
    fn is_included(&self) -> bool {
        if self.preview.conflict.is_some() {
            self.conflict_choice != ConflictChoice::Skip
        } else {
            self.include
        }
    }

    fn overwrite_block_reason(&self) -> Option<String> {
        let conflict = self.preview.conflict.as_ref()?;
        if self.conflict_choice != ConflictChoice::Overwrite {
            return None;
        }
        if self.blocked_by_unsaved_editor {
            return Some(t!("config.import_overwrite_blocked_editor").into_owned());
        }
        if conflict.active_transfers_count > 0 {
            return Some(
                t!(
                    "config.import_overwrite_blocked_transfers",
                    count = conflict.active_transfers_count
                )
                .into_owned(),
            );
        }
        if conflict.active_jobs_count > 0 {
            return Some(t!("config.import_overwrite_blocked_jobs").into_owned());
        }
        None
    }
}

struct JobRowState {
    preview: JobImportPreview,
    include: bool,
    local_path: String,
    verified_folder: Option<(String, FolderIdentity)>,
    path_error: Option<String>,
    reselected: bool,
    allow_replacement: bool,
    skip_existing: bool,
    approved: bool,
    verifying_folder: bool,
}

pub struct ConfigImportDialog {
    preview: ConfigImportPreview,
    profiles: Vec<ProfileRowState>,
    jobs: Vec<JobRowState>,
    applying: bool,
    committed: bool,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ConfigImportEvent> for ConfigImportDialog {}

impl ConfigImportDialog {
    pub fn new(
        preview: ConfigImportPreview,
        unsaved_editor_profile_ids: HashSet<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let profiles: Vec<ProfileRowState> = preview
            .profiles
            .iter()
            .cloned()
            .map(|item| {
                let rename_default = item.suggested_rename.clone();
                let rename_input =
                    cx.new(|cx| InputState::new(window, cx).default_value(rename_default));
                subscriptions.push(cx.subscribe(
                    &rename_input,
                    |dialog: &mut Self, _, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            dialog.error = None;
                            cx.notify();
                        }
                    },
                ));
                let blocked_by_unsaved_editor = item
                    .conflict
                    .as_ref()
                    .is_some_and(|c| unsaved_editor_profile_ids.contains(&c.existing_profile_id));
                let keep_existing_secret = item
                    .conflict
                    .as_ref()
                    .is_some_and(|c| c.can_keep_existing_secret);
                ProfileRowState {
                    preview: item,
                    include: true,
                    // Safe default for name conflicts: skip until user picks Skip/KeepBoth/Overwrite.
                    conflict_choice: ConflictChoice::Skip,
                    rename_input,
                    keep_existing_secret,
                    blocked_by_unsaved_editor,
                }
            })
            .collect();

        let jobs: Vec<JobRowState> = preview
            .jobs
            .iter()
            .cloned()
            .map(|item| {
                let (verified_folder, path_error) = match &item.local_path_status {
                    LocalPathStatus::ExistingFolderNeedsReview {
                        canonical_path,
                        folder_identity,
                    } => (Some((canonical_path.clone(), *folder_identity)), None),
                    LocalPathStatus::NeedsReselect { reason } => (None, Some(reason.clone())),
                };
                let can_default_include = verified_folder.is_some();
                JobRowState {
                    local_path: item.local_path.clone(),
                    allow_replacement: item.allow_replacement,
                    skip_existing: item.options.skip_existing,
                    include: can_default_include,
                    verified_folder,
                    path_error,
                    reselected: false,
                    approved: false,
                    verifying_folder: false,
                    preview: item,
                }
            })
            .collect();

        Self {
            preview,
            profiles,
            jobs,
            applying: false,
            committed: false,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.applying || self.jobs.iter().any(|j| j.verifying_folder)
    }

    pub fn preview_token(&self) -> &str {
        &self.preview.preview_token
    }

    pub fn was_committed(&self) -> bool {
        self.committed
    }

    fn is_profile_included(&self, export_key: &str) -> bool {
        self.profiles
            .iter()
            .find(|p| p.preview.export_key == export_key)
            .is_some_and(ProfileRowState::is_included)
    }

    fn effective_profile_name(&self, export_key: &str, fallback: &str, cx: &App) -> String {
        let Some(row) = self
            .profiles
            .iter()
            .find(|p| p.preview.export_key == export_key)
        else {
            return fallback.to_string();
        };
        if row.preview.conflict.is_some() && row.conflict_choice == ConflictChoice::KeepBoth {
            let renamed = row.rename_input.read(cx).value();
            let trimmed = renamed.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        row.preview.name.clone()
    }

    fn choose_folder_for_job(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(job) = self.jobs.get_mut(idx) else {
            return;
        };
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        job.verifying_folder = true;
        self.error = None;
        cx.notify();

        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("jobs.choose_folder").into_owned().into()),
        });

        cx.spawn_in(window, async move |dialog, cx| {
            let folder = match picked.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    let _ = dialog.update(cx, |dialog, cx| {
                        if let Some(job) = dialog.jobs.get_mut(idx) {
                            job.verifying_folder = false;
                            job.path_error = Some(
                                t!("config.import_picker_failed", detail = error.to_string())
                                    .into_owned(),
                            );
                        }
                        cx.notify();
                    });
                    return;
                }
                Err(error) => {
                    let _ = dialog.update(cx, |dialog, cx| {
                        if let Some(job) = dialog.jobs.get_mut(idx) {
                            job.verifying_folder = false;
                            job.path_error = Some(
                                t!("config.import_picker_failed", detail = error.to_string())
                                    .into_owned(),
                            );
                        }
                        cx.notify();
                    });
                    return;
                }
            };
            let Some(folder) = folder else {
                let _ = dialog.update(cx, |dialog, cx| {
                    if let Some(job) = dialog.jobs.get_mut(idx) {
                        job.verifying_folder = false;
                    }
                    cx.notify();
                });
                return;
            };
            let path_str = folder.display().to_string();
            let verified = requests.verify_import_folder(path_str.clone()).await;
            let _ = dialog.update(cx, |dialog, cx| {
                if let Some(job) = dialog.jobs.get_mut(idx) {
                    job.verifying_folder = false;
                    match verified {
                        Ok(info) => {
                            job.local_path = info.canonical_path.clone();
                            job.verified_folder = Some((info.canonical_path, info.folder_identity));
                            job.path_error = None;
                            job.reselected = true;
                            job.include = true;
                            // Re-selecting a folder resets approval so the user
                            // explicitly approves the newly chosen folder.
                            job.approved = false;
                        }
                        Err(err) => {
                            job.local_path = path_str;
                            job.verified_folder = None;
                            job.path_error = Some(err);
                            job.include = false;
                            job.approved = false;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn validation_problem(&self, cx: &App) -> Option<String> {
        if self.profiles.is_empty() && self.jobs.is_empty() {
            return Some(t!("config.import_empty_bundle").into_owned());
        }
        let selected_profiles = self.profiles.iter().filter(|p| p.is_included()).count();
        if selected_profiles == 0 {
            return Some(t!("config.import_nothing_selected").into_owned());
        }
        for row in &self.profiles {
            if let Some(reason) = row.overwrite_block_reason() {
                return Some(reason);
            }
            if row.preview.conflict.is_some() && row.conflict_choice == ConflictChoice::KeepBoth {
                let name = row.rename_input.read(cx).value();
                let trimmed = name.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 120
                    || trimmed.chars().any(char::is_control)
                {
                    return Some(t!("config.import_invalid_rename").into_owned());
                }
            }
        }
        let mut included_jobs = 0usize;
        for job in &self.jobs {
            if !self.is_profile_included(&job.preview.profile_export_key) || !job.include {
                continue;
            }
            included_jobs += 1;
            if job.verified_folder.is_none() {
                return Some(
                    t!("config.import_job_needs_folder", name = job.preview.name).into_owned(),
                );
            }
            if !job.approved {
                return Some(
                    t!("config.import_job_needs_approval", name = job.preview.name).into_owned(),
                );
            }
        }
        if included_jobs > 0 {
            if let Some(reason) = &self.preview.jobs_store_unavailable {
                return Some(reason.clone());
            }
            if self.preview.existing_jobs_count + included_jobs > self.preview.max_jobs {
                return Some(
                    t!(
                        "config.import_jobs_limit_exceeded",
                        max = self.preview.max_jobs
                    )
                    .into_owned(),
                );
            }
        }
        None
    }

    fn build_plan(&self, cx: &App) -> ImportPlan {
        let profiles = self
            .profiles
            .iter()
            .map(|row| {
                let action = match &row.preview.conflict {
                    None => {
                        if row.include {
                            ProfileImportAction::Create {
                                name: row.preview.name.clone(),
                            }
                        } else {
                            ProfileImportAction::Skip
                        }
                    }
                    Some(conflict) => match row.conflict_choice {
                        ConflictChoice::Skip => ProfileImportAction::Skip,
                        ConflictChoice::KeepBoth => ProfileImportAction::Create {
                            name: row.rename_input.read(cx).value().trim().to_string(),
                        },
                        ConflictChoice::Overwrite => ProfileImportAction::Overwrite {
                            existing_id: conflict.existing_profile_id.clone(),
                            keep_existing_secret: conflict.can_keep_existing_secret
                                && row.keep_existing_secret,
                        },
                    },
                };
                ProfileImportDecision {
                    export_key: row.preview.export_key.clone(),
                    action,
                }
            })
            .collect();

        let jobs = self
            .jobs
            .iter()
            .map(|job| {
                let parent_ok = self.is_profile_included(&job.preview.profile_export_key);
                let include = parent_ok && job.include;
                let approved_snapshot = if include && job.approved {
                    job.verified_folder
                        .as_ref()
                        .map(|(canonical, folder_identity)| ApprovedJobSnapshot {
                            name: job.preview.name.clone(),
                            profile_export_key: job.preview.profile_export_key.clone(),
                            local_path: canonical.clone(),
                            folder_identity: *folder_identity,
                            bucket: job.preview.bucket.clone(),
                            region: job.preview.region.clone(),
                            prefix: job.preview.prefix.clone(),
                            options: SyncOptions {
                                include: job.preview.options.include.clone(),
                                exclude: job.preview.options.exclude.clone(),
                                skip_existing: job.skip_existing,
                            },
                            bandwidth: job.preview.bandwidth,
                            interval_minutes: job.preview.interval_minutes,
                            allow_replacement: job.allow_replacement,
                            direction: job.preview.direction,
                        })
                } else {
                    None
                };
                JobImportDecision {
                    job_index: job.preview.job_index,
                    include,
                    approved_snapshot,
                }
            })
            .collect();

        ImportPlan {
            preview_token: self.preview.preview_token.clone(),
            profiles,
            jobs,
        }
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        if let Some(problem) = self.validation_problem(cx) {
            self.error = Some(problem);
            cx.notify();
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        let plan = self.build_plan(cx);
        self.applying = true;
        self.error = None;
        cx.notify();

        cx.spawn(async move |dialog, cx| {
            let result = requests.apply_config_import(plan).await;
            let _ = dialog.update(cx, |dialog, cx| {
                dialog.applying = false;
                match result {
                    Ok(report) => {
                        dialog.committed = true;
                        cx.emit(ConfigImportEvent::Imported(report));
                    }
                    Err(error) => {
                        dialog.error = Some(error);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

fn keep_secret_reason_text(reason: Option<KeepSecretUnavailableReason>) -> String {
    match reason {
        Some(KeepSecretUnavailableReason::EndpointChanged) => {
            t!("config.import_keep_secret_endpoint_changed").into_owned()
        }
        Some(KeepSecretUnavailableReason::AccessKeyChangedOrOmitted) => {
            t!("config.import_keep_secret_akid_changed").into_owned()
        }
        Some(KeepSecretUnavailableReason::CredentialTypeChanged) => {
            t!("config.import_keep_secret_type_changed").into_owned()
        }
        Some(KeepSecretUnavailableReason::ExistingSecretMissing) => {
            t!("config.import_keep_secret_existing_missing").into_owned()
        }
        Some(KeepSecretUnavailableReason::NotSecretBased) | None => {
            t!("config.import_keep_secret_not_needed").into_owned()
        }
    }
}

fn credential_kind_label(kind: &str) -> String {
    match kind {
        "environment" => t!("config.kind_environment").into_owned(),
        "shared_config" => t!("config.kind_shared_config").into_owned(),
        "manual" => t!("config.kind_manual").into_owned(),
        "custom_endpoint" => t!("config.kind_custom_endpoint").into_owned(),
        other => other.to_string(),
    }
}

impl Render for ConfigImportDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.secondary;
        let muted = theme.muted_foreground;
        let warning = theme.warning;
        let danger = theme.danger;
        let radius = theme.radius;
        let mono = theme.mono_font_family.clone();
        let busy = self.is_busy();
        let problem = self.validation_problem(cx);

        let body_height = (window.viewport_size().height - rems(20.).to_pixels(window.rem_size()))
            .max(rems(12.).to_pixels(window.rem_size()))
            .min(rems(34.).to_pixels(window.rem_size()));

        let profile_rows: Vec<AnyElement> = self
            .profiles
            .iter()
            .enumerate()
            .map(|(idx, row)| {
                let meta_parts = {
                    let mut parts = vec![credential_kind_label(&row.preview.credential_kind)];
                    if let Some(ep) = &row.preview.endpoint_url {
                        parts.push(ep.clone());
                    }
                    if let Some(reg) = &row.preview.region {
                        parts.push(reg.clone());
                    }
                    parts.join(" · ")
                };
                let conflict = row.preview.conflict.clone();
                let block_reason = row.overwrite_block_reason();
                let show_rename =
                    conflict.is_some() && row.conflict_choice == ConflictChoice::KeepBoth;
                let show_overwrite_details =
                    conflict.is_some() && row.conflict_choice == ConflictChoice::Overwrite;
                let will_need_credentials = row.preview.needs_secret
                    && !(show_overwrite_details
                        && conflict.as_ref().is_some_and(|c| {
                            c.can_keep_existing_secret && row.keep_existing_secret
                        }));

                v_flex()
                    .id(("import-profile-row", idx))
                    .w_full()
                    .p_3()
                    .gap_2()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .when(conflict.is_none(), |this| {
                                this.child(
                                    Checkbox::new(("import-profile-inc", idx))
                                        .checked(row.include)
                                        .disabled(busy)
                                        .on_click(cx.listener(
                                            move |dialog, checked: &bool, _, cx| {
                                                if let Some(r) = dialog.profiles.get_mut(idx) {
                                                    r.include = *checked;
                                                    dialog.error = None;
                                                    cx.notify();
                                                }
                                            },
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_semibold()
                                    .child(row.preview.name.clone()),
                            )
                            .when(conflict.is_some(), |this| {
                                this.child(
                                    Tag::warning()
                                        .small()
                                        .child(t!("config.import_conflict_badge").into_owned()),
                                )
                            })
                            .when(will_need_credentials && row.is_included(), |this| {
                                this.child(
                                    Tag::secondary().small().child(
                                        if row.preview.access_key_id_present {
                                            t!("config.import_needs_secret_badge")
                                        } else {
                                            t!("config.import_needs_creds_badge")
                                        }
                                        .into_owned(),
                                    ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .truncate()
                            .child(meta_parts),
                    )
                    .when_some(conflict.clone(), |this, conflict_info| {
                        let choice = row.conflict_choice;
                        let keep_checked = row.keep_existing_secret;
                        this.child(
                            h_flex()
                                .gap_1p5()
                                .child(
                                    Button::new(("conflict-skip", idx))
                                        .xsmall()
                                        .when(choice == ConflictChoice::Skip, Button::primary)
                                        .when(choice != ConflictChoice::Skip, Button::outline)
                                        .label(t!("config.import_action_skip").into_owned())
                                        .disabled(busy)
                                        .on_click(cx.listener(move |dialog, _, _, cx| {
                                            if let Some(r) = dialog.profiles.get_mut(idx) {
                                                r.conflict_choice = ConflictChoice::Skip;
                                                dialog.error = None;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(("conflict-keep-both", idx))
                                        .xsmall()
                                        .when(choice == ConflictChoice::KeepBoth, Button::primary)
                                        .when(choice != ConflictChoice::KeepBoth, Button::outline)
                                        .label(t!("config.import_action_keep_both").into_owned())
                                        .disabled(busy)
                                        .on_click(cx.listener(move |dialog, _, _, cx| {
                                            if let Some(r) = dialog.profiles.get_mut(idx) {
                                                r.conflict_choice = ConflictChoice::KeepBoth;
                                                dialog.error = None;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(("conflict-overwrite", idx))
                                        .xsmall()
                                        .when(choice == ConflictChoice::Overwrite, Button::danger)
                                        .when(choice != ConflictChoice::Overwrite, Button::outline)
                                        .label(t!("config.import_action_overwrite").into_owned())
                                        .disabled(busy)
                                        .on_click(cx.listener(move |dialog, _, _, cx| {
                                            if let Some(r) = dialog.profiles.get_mut(idx) {
                                                r.conflict_choice = ConflictChoice::Overwrite;
                                                dialog.error = None;
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .when(show_rename, |this| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(t!("config.import_rename_label").into_owned()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(Input::new(&row.rename_input).disabled(busy)),
                                    ),
                            )
                        })
                        .when(show_overwrite_details, |this| {
                            this.when_some(block_reason.clone(), |this, reason| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(danger)
                                        .whitespace_normal()
                                        .child(reason),
                                )
                            })
                            .when(block_reason.is_none(), |this| {
                                this.when(conflict_info.can_keep_existing_secret, |this| {
                                    this.child(
                                        Checkbox::new(("keep-secret", idx))
                                            .checked(keep_checked)
                                            .disabled(busy)
                                            .label(
                                                t!("config.import_keep_existing_secret")
                                                    .into_owned(),
                                            )
                                            .on_click(cx.listener(
                                                move |dialog, checked: &bool, _, cx| {
                                                    if let Some(r) = dialog.profiles.get_mut(idx) {
                                                        r.keep_existing_secret = *checked;
                                                        cx.notify();
                                                    }
                                                },
                                            )),
                                    )
                                })
                                .when(
                                    !conflict_info.can_keep_existing_secret
                                        && row.preview.needs_secret,
                                    |this| {
                                        this.child(
                                            div()
                                                .text_xs()
                                                .text_color(warning)
                                                .whitespace_normal()
                                                .child(keep_secret_reason_text(
                                                    conflict_info.keep_secret_unavailable_reason,
                                                )),
                                        )
                                    },
                                )
                                .when(
                                    conflict_info.existing_saved_jobs_count > 0,
                                    |this| {
                                        this.child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .whitespace_normal()
                                                .child(
                                                    t!(
                                                        "config.import_overwrite_jobs_notice",
                                                        count =
                                                            conflict_info.existing_saved_jobs_count
                                                    )
                                                    .into_owned(),
                                                ),
                                        )
                                    },
                                )
                            })
                        })
                    })
                    .into_any_element()
            })
            .collect();

        let job_rows: Vec<AnyElement> = self
            .jobs
            .iter()
            .enumerate()
            .map(|(idx, job)| {
                let parent_included = self.is_profile_included(&job.preview.profile_export_key);
                let has_folder = job.verified_folder.is_some();
                let active_row = parent_included && job.include;
                let schedule = format_interval(job.preview.interval_minutes);
                let effective_profile = self.effective_profile_name(
                    &job.preview.profile_export_key,
                    &job.preview.profile_name,
                    cx,
                );
                let is_download = job.preview.direction.is_download();
                let target = if is_download {
                    format!(
                        "{} / s3://{}/{} → {}",
                        effective_profile,
                        job.preview.bucket,
                        job.preview.prefix,
                        job.verified_folder
                            .as_ref()
                            .map(|(p, _)| p.as_str())
                            .unwrap_or(&job.preview.local_path)
                    )
                } else {
                    format!(
                        "{} → {} / s3://{}/{}",
                        job.verified_folder
                            .as_ref()
                            .map(|(p, _)| p.as_str())
                            .unwrap_or(&job.preview.local_path),
                        effective_profile,
                        job.preview.bucket,
                        job.preview.prefix
                    )
                };
                let direction_badge = if is_download {
                    Tag::info()
                        .small()
                        .child(t!("sync.direction_download").into_owned())
                } else {
                    Tag::secondary()
                        .small()
                        .child(t!("sync.direction_upload").into_owned())
                };
                let replace_badge_key = if is_download {
                    "config.import_job_replaces_local_badge"
                } else {
                    "config.import_job_replaces_badge"
                };
                let filters_count =
                    job.preview.options.include.len() + job.preview.options.exclude.len();

                v_flex()
                    .id(("import-job-row", idx))
                    .w_full()
                    .p_3()
                    .gap_2()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .when(!parent_included, |this| this.opacity(0.65))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                Checkbox::new(("import-job-inc", idx))
                                    .checked(active_row)
                                    .disabled(
                                        busy || !parent_included || (!has_folder && !job.include),
                                    )
                                    .on_click(cx.listener(move |dialog, checked: &bool, _, cx| {
                                        if let Some(j) = dialog.jobs.get_mut(idx) {
                                            j.include = *checked;
                                            if !*checked {
                                                j.approved = false;
                                            }
                                            dialog.error = None;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_semibold()
                                    .child(job.preview.name.clone()),
                            )
                            .child(direction_badge)
                            .child(
                                Tag::secondary()
                                    .small()
                                    .child(t!("jobs.status_paused").into_owned()),
                            )
                            .when(job.allow_replacement, |this| {
                                this.child(
                                    Tag::danger()
                                        .small()
                                        .child(t!(replace_badge_key).into_owned()),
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
                            .min_w_0()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .truncate()
                            .child(target),
                    )
                    .when(filters_count > 0, |this| {
                        this.child(div().text_xs().text_color(muted).child(
                            t!("config.import_job_filters", count = filters_count).into_owned(),
                        ))
                    })
                    .when(!parent_included, |this| {
                        this.child(
                            div().text_xs().text_color(muted).whitespace_normal().child(
                                t!(
                                    "config.import_job_parent_skipped",
                                    name = job.preview.profile_name
                                )
                                .into_owned(),
                            ),
                        )
                    })
                    .when(parent_included, |this| {
                        this.child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_family(mono.clone())
                                        .text_color(if has_folder { muted } else { danger })
                                        .child(job.local_path.clone()),
                                )
                                .child(
                                    Button::new(("import-job-folder", idx))
                                        .outline()
                                        .xsmall()
                                        .label(t!("jobs.choose_folder").into_owned())
                                        .loading(job.verifying_folder)
                                        .disabled(busy)
                                        .on_click(cx.listener(move |dialog, _, window, cx| {
                                            dialog.choose_folder_for_job(idx, window, cx);
                                        })),
                                ),
                        )
                        .when_some(job.path_error.clone(), |this, err| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(danger)
                                    .whitespace_normal()
                                    .child(err),
                            )
                        })
                        .when(has_folder && !job.reselected, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(warning)
                                    .whitespace_normal()
                                    .child(t!("config.import_folder_needs_review").into_owned()),
                            )
                        })
                        .when(job.preview.allow_replacement && active_row, |this| {
                            let is_dl = job.preview.direction.is_download();
                            let replace_label = if is_dl {
                                t!("config.import_job_allow_replacement_download").into_owned()
                            } else {
                                t!("config.import_job_allow_replacement").into_owned()
                            };
                            let skip_note = if is_dl {
                                t!("config.import_job_switched_skip_existing_download").into_owned()
                            } else {
                                t!("config.import_job_switched_skip_existing").into_owned()
                            };
                            this.child(
                                Checkbox::new(("import-job-replace", idx))
                                    .checked(job.allow_replacement)
                                    .disabled(busy)
                                    .label(replace_label)
                                    .on_click(cx.listener(move |dialog, checked: &bool, _, cx| {
                                        if let Some(j) = dialog.jobs.get_mut(idx) {
                                            j.allow_replacement = *checked;
                                            if !*checked && !j.skip_existing {
                                                j.skip_existing = true;
                                            } else if *checked {
                                                j.skip_existing = j.preview.options.skip_existing;
                                            }
                                            j.approved = false;
                                            dialog.error = None;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .when(
                                !job.allow_replacement && job.skip_existing,
                                |this| {
                                    this.child(div().text_xs().text_color(muted).child(skip_note))
                                },
                            )
                        })
                        .when(active_row && has_folder, |this| {
                            this.child(
                                Checkbox::new(("import-job-approve", idx))
                                    .checked(job.approved)
                                    .disabled(busy)
                                    .label(t!("config.import_job_approve").into_owned())
                                    .on_click(cx.listener(move |dialog, checked: &bool, _, cx| {
                                        if let Some(j) = dialog.jobs.get_mut(idx) {
                                            j.approved = *checked;
                                            dialog.error = None;
                                            cx.notify();
                                        }
                                    })),
                            )
                        })
                    })
                    .into_any_element()
            })
            .collect();

        v_flex()
            .w_full()
            .gap_3()
            .child(
                div().text_xs().text_color(muted).child(
                    t!(
                        "config.import_meta",
                        version = self.preview.app_version,
                        connections = self.preview.profiles.len(),
                        jobs = self.preview.jobs.len()
                    )
                    .into_owned(),
                ),
            )
            .child(
                v_flex()
                    .w_full()
                    .max_h(body_height)
                    .overflow_y_scrollbar()
                    .pr_3()
                    .gap_4()
                    .when(self.profiles.is_empty() && self.jobs.is_empty(), |this| {
                        this.child(
                            div()
                                .p_4()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("config.import_empty_bundle").into_owned()),
                        )
                    })
                    .when(!profile_rows.is_empty(), |this| {
                        this.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(muted)
                                        .child(t!("sidebar.connections").into_owned()),
                                )
                                .children(profile_rows),
                        )
                    })
                    .when(!job_rows.is_empty(), |this| {
                        this.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(muted)
                                        .child(t!("sidebar.scheduled_jobs").into_owned()),
                                )
                                .child(
                                    h_flex()
                                        .items_start()
                                        .gap_2()
                                        .p_2()
                                        .rounded(radius)
                                        .border_1()
                                        .border_color(border)
                                        .bg(bg)
                                        .child(
                                            Icon::new(IconName::Info)
                                                .size_4()
                                                .mt_0p5()
                                                .flex_shrink_0()
                                                .text_color(muted),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(muted)
                                                .whitespace_normal()
                                                .child(
                                                    t!("config.import_jobs_paused_note")
                                                        .into_owned(),
                                                ),
                                        ),
                                )
                                .children(job_rows),
                        )
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(t!("config.import_two_phase_note").into_owned()),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(danger)
                        .whitespace_normal()
                        .child(error),
                )
            })
            .when(self.error.is_none(), |this| {
                this.when_some(problem.clone(), |this, reason| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(warning)
                            .whitespace_normal()
                            .child(reason),
                    )
                })
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-config-import")
                            .outline()
                            .label(t!("action.cancel").into_owned())
                            .disabled(busy)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(ConfigImportEvent::Cancelled);
                            })),
                    )
                    .child(
                        Button::new("confirm-config-import")
                            .primary()
                            .label(t!("config.import_button").into_owned())
                            .loading(self.applying)
                            .disabled(busy || problem.is_some())
                            .on_click(cx.listener(|dialog, _, _, cx| {
                                dialog.submit(cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigImportDialog, ConflictChoice};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, TestAppContext, Window, WindowBounds, WindowOptions,
    };
    use std::collections::HashSet;
    use supas3_core::commands::config_bundle::{
        ConfigImportPreview, JobImportPreview, KeepSecretUnavailableReason, LocalPathStatus,
        ProfileConflictInfo, ProfileImportPreview,
    };
    use supas3_core::credentials::SecretState;
    use supas3_core::fsutil::FolderIdentity;
    use supas3_core::transfer::controls::SyncOptions;

    struct Host {
        dialog: Entity<ConfigImportDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.dialog.clone())
        }
    }

    fn sample_preview() -> ConfigImportPreview {
        ConfigImportPreview {
            preview_token: "token-1".into(),
            exported_at: "2026-01-01T00:00:00Z".into(),
            app_version: "0.8.0".into(),
            existing_jobs_count: 0,
            max_jobs: 50,
            jobs_store_unavailable: None,
            profiles: vec![ProfileImportPreview {
                export_key: "profile-1".into(),
                name: "Prod".into(),
                credential_kind: "custom_endpoint".into(),
                endpoint_url: Some("https://new.example.com".into()),
                region: Some("us-east-1".into()),
                access_key_id_present: true,
                needs_secret: true,
                suggested_rename: "Prod (imported)".into(),
                conflict: Some(ProfileConflictInfo {
                    existing_profile_id: "existing-1".into(),
                    existing_cache_identity: "existing-1:t1".into(),
                    existing_secret_state: SecretState::Saved,
                    can_keep_existing_secret: false,
                    keep_secret_unavailable_reason: Some(
                        KeepSecretUnavailableReason::EndpointChanged,
                    ),
                    active_transfers_count: 0,
                    active_jobs_count: 0,
                    existing_saved_jobs_count: 1,
                }),
            }],
            jobs: vec![JobImportPreview {
                job_index: 0,
                name: "Backup".into(),
                profile_export_key: "profile-1".into(),
                profile_name: "Prod".into(),
                local_path: "/tmp/backup".into(),
                local_path_status: LocalPathStatus::ExistingFolderNeedsReview {
                    canonical_path: "/tmp/backup".into(),
                    folder_identity: FolderIdentity {
                        volume: 1,
                        index: 42,
                    },
                },
                bucket: "bucket".into(),
                region: Some("us-east-1".into()),
                prefix: "b/".into(),
                options: SyncOptions {
                    include: vec![],
                    exclude: vec![],
                    skip_existing: false,
                },
                bandwidth: 0,
                interval_minutes: Some(30),
                allow_replacement: true,
                direction: supas3_core::transfer::controls::SyncDirection::Upload,
                target_needs_secret: true,
            }],
        }
    }

    #[gpui_kit::test]
    async fn import_dialog_enforces_unsaved_editor_block_replacement_toggle_and_approval(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let mut unsaved = HashSet::new();
        unsaved.insert("existing-1".to_string());

        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(820.), px(960.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| Host {
                    dialog: cx.new(|cx| {
                        ConfigImportDialog::new(sample_preview(), unsaved.clone(), window, cx)
                    }),
                })
            })
            .expect("open import test window")
        });

        // Initially conflict defaults to Skip => nothing selected, job parent skipped.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let d = host.read(cx).dialog.read(cx);
            assert_eq!(d.profiles[0].conflict_choice, ConflictChoice::Skip);
            assert!(d.validation_problem(cx).is_some());
        });

        // Choosing Overwrite with an unsaved editor must remain blocked.
        cx.update_window(window, |_, window, cx| {
            window.click(("conflict-overwrite", 0usize), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let d = host.read(cx).dialog.read(cx);
            assert_eq!(d.profiles[0].conflict_choice, ConflictChoice::Overwrite);
            assert!(d.profiles[0].overwrite_block_reason().is_some());
            assert!(d.validation_problem(cx).is_some());
        });

        // Switching to KeepBoth unblocks profile, but job still requires explicit approval!
        cx.update_window(window, |_, window, cx| {
            window.click(("conflict-keep-both", 0usize), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let d = host.read(cx).dialog.read(cx);
            assert_eq!(d.profiles[0].conflict_choice, ConflictChoice::KeepBoth);
            assert!(
                d.validation_problem(cx).is_some(),
                "unapproved included job must block import"
            );
        });

        // Unchecking allow_replacement automatically turns on skip_existing, and approving unblocks.
        cx.update_window(window, |_, window, cx| {
            window.click(("import-job-replace", 0usize), cx);
            window.render_frame(cx);
            window.click(("import-job-approve", 0usize), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let d = host.read(cx).dialog.read(cx);
            assert!(!d.jobs[0].allow_replacement);
            assert!(d.jobs[0].skip_existing);
            assert!(d.jobs[0].approved);
            assert!(d.validation_problem(cx).is_none());
            let plan = d.build_plan(cx);
            let snap = plan.jobs[0].approved_snapshot.as_ref().unwrap();
            assert!(!snap.allow_replacement);
            assert!(snap.options.skip_existing);
        });
    }
}
