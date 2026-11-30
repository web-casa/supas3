// SPDX-License-Identifier: AGPL-3.0-or-later
//! Configuration export and two-phase approved import flows on [`Workspace`].

use super::connections::editor_profile;
use super::{Workspace, FORM_WIDTH, WIDE_WIDTH};
use crate::app_state::AppBackend;
use crate::config_export_view::{ConfigExportDialog, ConfigExportEvent};
use crate::config_import_view::{ConfigImportDialog, ConfigImportEvent};
use crate::object_actions::FileRef;
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::WindowExt as _;
use gpui_kit::*;
use rust_i18n::t;
use std::collections::HashSet;
use supas3_core::commands::config_bundle::{ConfigImportReport, ExportBundleResult};

impl Workspace {
    /// Opens the sanitized configuration export dialog.
    pub fn show_export_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.config_io_busy || window.has_active_dialog(cx) {
            return;
        }
        let profile_count = self.connections.read(cx).profiles().len();
        let dialog_entity = cx.new(|cx| ConfigExportDialog::new(profile_count, cx));
        cx.subscribe_in(
            &dialog_entity,
            window,
            |_workspace, _, event, window, cx| {
                window.close_dialog(cx);
                if let ConfigExportEvent::Exported(result) = event {
                    Self::notify(
                        NotificationType::Success,
                        format_export_summary(result),
                        window,
                        cx,
                    );
                }
            },
        )
        .detach();

        let title: SharedString = t!("config.export_title").into_owned().into();
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        let cancel_check = dialog_entity.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let busy = dialog_entity.read(cx).is_busy();
            let on_cancel_dialog = cancel_check.clone();
            dialog
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .on_cancel(move |_, _, cx| !on_cancel_dialog.read(cx).is_busy())
                .child(dialog_entity.clone())
        });
    }

    /// Prompts for a `.json` configuration bundle, reads & previews it off the
    /// UI thread under a full-lifecycle re-entrancy guard, then opens the
    /// interactive approval dialog.
    pub fn start_import_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.config_io_busy || window.has_active_dialog(cx) {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            Self::notify(
                NotificationType::Error,
                t!("error.backend_stopped").into_owned(),
                window,
                cx,
            );
            return;
        };

        self.config_io_busy = true;
        self.config_io_gen += 1;
        let gen = self.config_io_gen;

        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("config.import_choose_file").into_owned().into()),
        });

        cx.spawn_in(window, async move |workspace, cx| {
            let path = match picked.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    let _ = workspace.update_in(cx, |workspace, window, cx| {
                        if workspace.config_io_gen == gen {
                            workspace.config_io_busy = false;
                        }
                        Self::notify(
                            NotificationType::Error,
                            t!("config.import_picker_failed", detail = error.to_string())
                                .into_owned(),
                            window,
                            cx,
                        );
                    });
                    return;
                }
                Err(error) => {
                    let _ = workspace.update_in(cx, |workspace, window, cx| {
                        if workspace.config_io_gen == gen {
                            workspace.config_io_busy = false;
                        }
                        Self::notify(
                            NotificationType::Error,
                            t!("config.import_picker_failed", detail = error.to_string())
                                .into_owned(),
                            window,
                            cx,
                        );
                    });
                    return;
                }
            };

            let Some(path) = path else {
                let _ = workspace.update(cx, |workspace, _| {
                    if workspace.config_io_gen == gen {
                        workspace.config_io_busy = false;
                    }
                });
                return;
            };

            let preview = requests.preview_config_import_file(path).await;
            let preview_token = preview.as_ref().ok().map(|p| p.preview_token.clone());
            let mut opened = false;

            let _ = workspace.update_in(cx, |workspace, window, cx| {
                if workspace.config_io_gen != gen {
                    return;
                }
                workspace.config_io_busy = false;
                match preview {
                    Ok(preview) => {
                        if window.has_active_dialog(cx) {
                            Self::notify(
                                NotificationType::Info,
                                t!("menu.close_dialog_first").into_owned(),
                                window,
                                cx,
                            );
                            return;
                        }
                        workspace.open_import_dialog(preview, window, cx);
                        opened = true;
                    }
                    Err(error) => {
                        Self::notify(
                            NotificationType::Error,
                            t!("config.import_preview_failed", detail = error).into_owned(),
                            window,
                            cx,
                        );
                    }
                }
            });

            if !opened {
                if let Some(token) = preview_token {
                    requests.cancel_import_preview(token).await;
                }
            }
        })
        .detach();
    }

    fn open_import_dialog(
        &mut self,
        preview: supas3_core::commands::config_bundle::ConfigImportPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let unsaved_editor_profile_ids: HashSet<String> = self
            .unsaved_editors(cx)
            .into_iter()
            .filter_map(|(_, view)| editor_profile(&view, cx))
            .collect();
        let dialog_entity =
            cx.new(|cx| ConfigImportDialog::new(preview, unsaved_editor_profile_ids, window, cx));

        cx.subscribe_in(
            &dialog_entity,
            window,
            |workspace, dialog, event, window, cx| {
                let token = dialog.read(cx).preview_token().to_string();
                let committed = dialog.read(cx).was_committed();
                window.close_dialog(cx);
                match event {
                    ConfigImportEvent::Imported(report) => {
                        workspace.after_config_imported(report, window, cx);
                    }
                    ConfigImportEvent::Cancelled => {
                        if !committed {
                            if let Some(requests) = AppBackend::requests(cx) {
                                cx.spawn(async move |_, _| {
                                    requests.cancel_import_preview(token).await;
                                })
                                .detach();
                            }
                        }
                    }
                }
            },
        )
        .detach();

        let title: SharedString = t!("config.import_title").into_owned().into();
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        let closing_dialog = dialog_entity.clone();
        let cancel_check = dialog_entity.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let busy = dialog_entity.read(cx).is_busy();
            let on_close_dialog = closing_dialog.clone();
            let on_cancel_dialog = cancel_check.clone();
            dialog
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .on_cancel(move |_, _, cx| !on_cancel_dialog.read(cx).is_busy())
                .child(dialog_entity.clone())
                .on_close(move |_, _, cx| {
                    if !on_close_dialog.read(cx).was_committed() {
                        let token = on_close_dialog.read(cx).preview_token().to_string();
                        if let Some(requests) = AppBackend::requests(cx) {
                            cx.spawn(async move |_| {
                                requests.cancel_import_preview(token).await;
                            })
                            .detach();
                        }
                    }
                })
        });
    }

    fn after_config_imported(
        &mut self,
        report: &ConfigImportReport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Drop clean remote editors tied to overwritten profiles (unsaved
        // editors were already blocked before overwrite could be chosen).
        if !report.overwritten_profile_ids.is_empty() {
            let overwritten: HashSet<String> =
                report.overwritten_profile_ids.iter().cloned().collect();
            for pane in [self.left.clone(), self.right.clone()] {
                pane.update(cx, |pane, cx| {
                    pane.drop_editors(
                        |view, cx| {
                            matches!(view.file(), FileRef::Remote(object)
                                if overwritten.contains(&object.profile_id))
                                && !view.holds_work(cx)
                        },
                        cx,
                    );
                });
            }
        }

        // Reload connections + secret states first, then refresh overwritten
        // panes once Connections reflects the new credentials_missing states.
        self.reload_connections_and_panes(false, report.overwritten_profile_ids.clone(), cx);

        if let Some(view) = self.jobs_view.as_ref().and_then(WeakEntity::upgrade) {
            view.update(cx, |view, cx| view.reload(cx));
        }

        let (kind, message) = format_import_summary(report);
        Self::notify(kind, message, window, cx);
    }
}

fn format_export_summary(result: &ExportBundleResult) -> String {
    if result.job_count > 0 {
        t!(
            "config.export_done_with_jobs",
            connections = result.profile_count,
            jobs = result.job_count
        )
        .into_owned()
    } else {
        t!("config.export_done", connections = result.profile_count).into_owned()
    }
}

fn format_import_summary(report: &ConfigImportReport) -> (NotificationType, String) {
    let mut parts = Vec::new();
    let total_profiles = report.profiles_created + report.profiles_overwritten;
    parts.push(
        t!(
            "config.import_done_profiles",
            created = report.profiles_created,
            overwritten = report.profiles_overwritten,
            skipped = report.profiles_skipped
        )
        .into_owned(),
    );
    if !report.missing_credential_profiles.is_empty() {
        parts.push(
            t!(
                "config.import_done_missing_creds",
                count = report.missing_credential_profiles.len()
            )
            .into_owned(),
        );
    }
    if report.jobs_imported > 0 {
        parts.push(t!("config.import_done_jobs", count = report.jobs_imported).into_owned());
    }
    if report.affected_existing_jobs_count > 0 {
        parts.push(
            t!(
                "jobs.drifted_after_edit",
                count = report.affected_existing_jobs_count
            )
            .into_owned(),
        );
    }
    if let Some(err) = &report.phase2_error {
        parts.push(t!("config.import_phase2_failed", detail = err).into_owned());
        return (NotificationType::Warning, parts.join(" "));
    }
    let kind = if total_profiles == 0 && report.jobs_imported == 0 {
        NotificationType::Info
    } else if !report.missing_credential_profiles.is_empty() {
        NotificationType::Warning
    } else {
        NotificationType::Success
    };
    (kind, parts.join(" "))
}
