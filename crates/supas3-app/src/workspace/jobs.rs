// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Workspace, FORM_WIDTH, WIDE_WIDTH};
use crate::app_state::AppBackend;
use crate::jobs_view::{JobForm, JobFormEvent, JobFormSeed, JobsView, JobsViewEvent};
use crate::object_actions::brief_error;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, WindowExt as _};
use gpui_kit::*;
use rust_i18n::t;

impl Workspace {
    /// Opens the scheduled sync jobs manager dialog.
    pub(super) fn show_jobs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| JobsView::new(self.connections.clone(), cx));
        self.jobs_view = Some(view.downgrade());
        cx.subscribe_in(
            &view,
            window,
            |workspace, _, event, window, cx| match event {
                JobsViewEvent::CreateNew => {
                    let first = workspace.connections.read(cx).profiles().first().cloned();
                    let seed = JobFormSeed::blank(
                        first.as_ref().map(|p| p.id.clone()),
                        first.and_then(|p| p.compat.default_bucket),
                    );
                    workspace.show_job_form(seed, window, cx);
                }
                JobsViewEvent::Edit(job) => {
                    workspace.show_job_form(JobFormSeed::from_saved(job), window, cx);
                }
                JobsViewEvent::ConfirmDelete(job) => {
                    workspace.confirm_delete_job((**job).clone(), window, cx);
                }
                JobsViewEvent::EditConnection(profile_id) => {
                    window.close_dialog(cx);
                    workspace.edit_connection_by_id(profile_id, window, cx);
                }
            },
        )
        .detach();
        let title: SharedString = t!("jobs.title").into_owned().into();
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        let workspace = cx.weak_entity();
        let closing_id = view.entity_id();
        window.open_dialog(cx, move |dialog, _, _| {
            let workspace = workspace.clone();
            dialog
                .title(title.clone())
                .width(width)
                .on_ok(|_, _, _| false)
                .on_close(move |_, _, cx| {
                    let _ = workspace.update(cx, |workspace, _| {
                        if workspace
                            .jobs_view
                            .as_ref()
                            .is_some_and(|weak| weak.entity_id() == closing_id)
                        {
                            workspace.jobs_view = None;
                        }
                    });
                })
                .child(view.clone())
        });
    }

    /// Opens the create/edit form for a scheduled sync job.
    pub(super) fn show_job_form(
        &mut self,
        seed: JobFormSeed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editing = seed.editing_id.is_some();
        let profiles = self.connections.read(cx).profiles().to_vec();
        if profiles.is_empty() && !editing {
            Self::notify(
                NotificationType::Info,
                t!("jobs.need_connection").into_owned(),
                window,
                cx,
            );
            return;
        }
        let title: SharedString = if editing {
            t!("jobs.edit_title", name = seed.name.as_str())
                .into_owned()
                .into()
        } else {
            t!("jobs.new_title").into_owned().into()
        };
        let form = cx.new(|cx| JobForm::new(seed, profiles, window, cx));
        cx.subscribe_in(&form, window, move |workspace, _, event, window, cx| {
            window.close_dialog(cx);
            if let JobFormEvent::Saved(saved) = event {
                let message = if editing {
                    t!("jobs.updated", name = saved.config.name.as_str()).into_owned()
                } else {
                    t!("jobs.created", name = saved.config.name.as_str()).into_owned()
                };
                Self::notify(NotificationType::Success, message, window, cx);
                if let Some(view) = workspace.jobs_view.as_ref().and_then(WeakEntity::upgrade) {
                    view.update(cx, |view, cx| view.reload(cx));
                }
            }
        })
        .detach();
        let width = rems(FORM_WIDTH + 4.).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, cx| {
            let busy = form.read(cx).is_busy();
            modal
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .child(form.clone())
        });
    }

    /// Confirms deletion of a saved sync job using an AlertDialog.
    fn confirm_delete_job(
        &mut self,
        job: supas3_core::commands::jobs::SavedJob,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = cx.weak_entity();
        let title: SharedString = t!("jobs.delete_title", name = job.config.name.as_str())
            .into_owned()
            .into();
        let body: SharedString = t!("jobs.delete_body").into_owned().into();
        let job_id = job.id.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (workspace, job_id) = (workspace.clone(), job_id.clone());
            alert
                .title(title.clone())
                .description(body.clone())
                .on_ok(|_, _, _| false)
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-delete-job")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-delete-job")
                                .danger()
                                .label(t!("action.delete").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let job_id = job_id.clone();
                                    let _ = workspace.update(cx, |_, cx| {
                                        let Some(requests) = AppBackend::requests(cx) else {
                                            return;
                                        };
                                        cx.spawn_in(window, async move |workspace, cx| {
                                            let result = requests.delete_saved_job(job_id).await;
                                            let _ =
                                                workspace.update_in(cx, |workspace, window, cx| {
                                                    match result {
                                                        Ok(()) => {
                                                            Self::notify(
                                                                NotificationType::Success,
                                                                t!("jobs.deleted").into_owned(),
                                                                window,
                                                                cx,
                                                            );
                                                            if let Some(view) = workspace
                                                                .jobs_view
                                                                .as_ref()
                                                                .and_then(WeakEntity::upgrade)
                                                            {
                                                                view.update(cx, |view, cx| {
                                                                    view.reload(cx)
                                                                });
                                                            }
                                                        }
                                                        Err(error) => Self::notify(
                                                            NotificationType::Error,
                                                            t!(
                                                                "jobs.delete_failed",
                                                                detail = brief_error(&error)
                                                            )
                                                            .into_owned(),
                                                            window,
                                                            cx,
                                                        ),
                                                    }
                                                });
                                        })
                                        .detach();
                                    });
                                }),
                        ),
                )
        });
    }
}
