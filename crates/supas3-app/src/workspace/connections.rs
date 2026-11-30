// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{home, start_of, Workspace, FORM_WIDTH};
use crate::app_state::AppBackend;
use crate::aws_profiles;
use crate::connection_form::{ConnectionForm, ConnectionFormEvent};
use crate::error_details::ErrorDetails;
use crate::location::Location;
use crate::object_actions::FileRef;
use crate::object_view::ObjectView;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::credentials::{CredentialType, Profile};

enum SsoDialogEvent {
    Succeeded,
    Closed,
}

struct SsoLoginDialog {
    aws_profile: String,
    running: bool,
    cancel: Option<tokio::sync::watch::Sender<bool>>,
    url: Option<String>,
    code: Option<String>,
    status: Option<String>,
    error: Option<String>,
    code_copied: bool,
}

impl Drop for SsoLoginDialog {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(true);
        }
    }
}

impl EventEmitter<SsoDialogEvent> for SsoLoginDialog {}

impl SsoLoginDialog {
    fn new(aws_profile: String, cx: &mut Context<Self>) -> Self {
        let mut dialog = Self {
            aws_profile,
            running: false,
            cancel: None,
            url: None,
            code: None,
            status: Some(t!("sso.signing_in").into_owned()),
            error: None,
            code_copied: false,
        };
        dialog.start(cx);
        dialog
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.status = None;
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        static NEXT_SSO_SESSION: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel::<
            supas3_core::commands::profiles::SsoLoginEvent,
        >();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let aws_profile = self.aws_profile.clone();
        let session_id = format!(
            "workspace-sso-{}",
            NEXT_SSO_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        self.running = true;
        self.cancel = Some(cancel_tx);
        self.url = None;
        self.code = None;
        self.status = Some(t!("sso.signing_in").into_owned());
        self.error = None;
        self.code_copied = false;
        cx.notify();

        cx.spawn(async move |dialog, cx| {
            while let Some(event) = progress_rx.recv().await {
                let keep = dialog
                    .update(cx, |dialog, cx| {
                        if let Some(url) = event.url {
                            dialog.url = Some(url);
                        }
                        if let Some(code) = event.user_code {
                            dialog.code = Some(code);
                        }
                        if !event.line.is_empty() {
                            dialog.status = Some(event.line);
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |dialog, cx| {
            let result = requests
                .login_sso(aws_profile, session_id, progress_tx, cancel_rx)
                .await;
            let _ = dialog.update(cx, |dialog, cx| {
                dialog.running = false;
                dialog.cancel = None;
                match result {
                    Ok(_) => cx.emit(SsoDialogEvent::Succeeded),
                    Err(message) => {
                        if message.contains("cancelled") {
                            cx.emit(SsoDialogEvent::Closed);
                        } else {
                            dialog.status = None;
                            dialog.error = Some(message);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn cancel_login(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(true);
            cx.notify();
        } else {
            cx.emit(SsoDialogEvent::Closed);
        }
    }
}

impl Render for SsoLoginDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.secondary;
        let muted = theme.muted_foreground;
        let code_copied = self.code_copied;
        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .when_some(self.code.clone(), |this, code| {
                        let copy = code.clone();
                        this.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(t!("sso.device_code").into_owned()),
                                        )
                                        .child(div().text_sm().font_semibold().child(code)),
                                )
                                .child(
                                    Button::new("dialog-sso-copy")
                                        .ghost()
                                        .xsmall()
                                        .label(
                                            if code_copied {
                                                t!("sso.code_copied")
                                            } else {
                                                t!("sso.copy_code")
                                            }
                                            .into_owned(),
                                        )
                                        .on_click(cx.listener(move |dialog, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy.clone(),
                                            ));
                                            dialog.code_copied = true;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when_some(self.url.clone(), |this, url| {
                        let open = url.clone();
                        this.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(url),
                                )
                                .child(
                                    Button::new("dialog-sso-open")
                                        .ghost()
                                        .xsmall()
                                        .label(t!("sso.open_browser").into_owned())
                                        .on_click(move |_, _, cx| cx.open_url(&open)),
                                ),
                        )
                    })
                    .when_some(self.status.clone(), |this, status| {
                        this.child(div().text_xs().text_color(muted).child(status))
                    }),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(ErrorDetails::new("dialog-sso-error", error).danger())
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .when(!self.running && self.error.is_some(), |this| {
                        this.child(
                            Button::new("dialog-sso-retry")
                                .primary()
                                .label(t!("action.retry").into_owned())
                                .on_click(cx.listener(|dialog, _, _, cx| dialog.start(cx))),
                        )
                    })
                    .child(
                        Button::new("dialog-sso-cancel")
                            .outline()
                            .label(
                                if self.running {
                                    t!("sso.cancel")
                                } else {
                                    t!("action.cancel")
                                }
                                .into_owned(),
                            )
                            .disabled(false)
                            .on_click(cx.listener(|dialog, _, _, cx| dialog.cancel_login(cx))),
                    ),
            )
    }
}

/// The connection of the object a file view shows, if it shows one.
pub(super) fn editor_profile(view: &Entity<ObjectView>, cx: &App) -> Option<String> {
    match view.read(cx).file() {
        FileRef::Remote(object) => Some(object.profile_id.clone()),
        FileRef::Local(_) => None,
    }
}

impl Workspace {
    /// Reads the saved connections and their secret storage states. On first
    /// load the right pane opens the first connection, so the window starts as
    /// "this computer | storage", unless the user has already gone somewhere in it.
    pub(super) fn reload_connections(&mut self, first_load: bool, cx: &mut Context<Self>) {
        self.reload_connections_and_panes(first_load, Vec::new(), cx);
    }

    pub(super) fn reload_connections_and_panes(
        &mut self,
        first_load: bool,
        reload_profile_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.pending_profile_reloads.extend(reload_profile_ids);
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        self.reload_generation += 1;
        let generation = self.reload_generation;
        self.local_sso_profiles = aws_profiles::discover()
            .into_iter()
            .flatten()
            .filter(|profile| profile.is_sso)
            .map(|profile| profile.name)
            .collect();
        cx.spawn(async move |workspace, cx| {
            let result = requests.profiles_with_secret_states().await;
            let _ = workspace.update(cx, |workspace, cx| {
                // A slower, earlier read must not replace a newer one.
                if generation != workspace.reload_generation {
                    return;
                }
                match result {
                    Ok(profiles_with_states) => {
                        workspace.connections.update(cx, |connections, cx| {
                            connections.set_with_states(profiles_with_states);
                            cx.notify();
                        });
                        let first = workspace
                            .connections
                            .read(cx)
                            .profiles()
                            .first()
                            .map(start_of);
                        workspace.forget_missing_connections(cx);
                        let untouched =
                            !workspace.restored && workspace.right.read(cx).is_untouched();
                        if let (true, true, Some(location)) = (first_load, untouched, first) {
                            workspace
                                .right
                                .update(cx, |pane, cx| pane.open(location, cx));
                        }
                        let to_reload = std::mem::take(&mut workspace.pending_profile_reloads);
                        for id in &to_reload {
                            for pane in [workspace.left.clone(), workspace.right.clone()] {
                                pane.update(cx, |pane, cx| pane.reload_profile(id, cx));
                            }
                        }
                        // A connection's name or endpoint may have changed.
                        workspace.refresh_details(cx);
                    }
                    Err(error) => {
                        workspace.notice =
                            Some(t!("connection.load_failed", detail = error).into_owned());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn edit_connection_by_id(
        &mut self,
        profile_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.connections.read(cx).get(profile_id).cloned() else {
            return;
        };
        self.show_form(Some(profile), window, cx);
    }
    /// Closes tabs, favorites and recent places of connections that no
    /// longer exist, for example after the profile file was replaced.
    fn forget_missing_connections(&mut self, cx: &mut Context<Self>) {
        let known: Vec<String> = self
            .connections
            .read(cx)
            .profiles()
            .iter()
            .map(|profile| profile.id.clone())
            .collect();
        // No connections at all is more likely an unreadable profile file
        // than every connection deleted; keep the places until it is clear.
        // Deleting a connection forgets its places on its own.
        if known.is_empty() {
            return;
        }
        let mut missing: Vec<String> = Vec::new();
        {
            let places = self.places.read(cx);
            let mut consider = |location: &Location| {
                if let Some(id) = location.profile_id() {
                    if !known.iter().any(|known| known == id) && !missing.iter().any(|m| m == id) {
                        missing.push(id.to_string());
                    }
                }
            };
            places.favorites.iter().for_each(&mut consider);
            places.recent.iter().for_each(&mut consider);
            for pane in [&self.left, &self.right] {
                pane.read(cx).layout().tabs.iter().for_each(&mut consider);
            }
        }
        for id in missing {
            for pane in [self.left.clone(), self.right.clone()] {
                pane.update(cx, |pane, cx| pane.leave_profile(&id, &home(), cx));
            }
            self.places.update(cx, |places, cx| {
                places.forget_profile(&id);
                cx.notify();
            });
        }
    }
    pub(super) fn show_form(
        &mut self,
        existing: Option<Profile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title: SharedString = match &existing {
            Some(profile) => t!("connection.edit_title", name = profile.name)
                .into_owned()
                .into(),
            None => t!("connection.add_title").into_owned().into(),
        };
        let editing = existing.is_some();
        let secret_state = existing
            .as_ref()
            .map(|profile| self.connections.read(cx).secret_state(&profile.id))
            .unwrap_or(supas3_core::credentials::SecretState::NotNeeded);
        let form = cx.new(|cx| ConnectionForm::new(existing, secret_state, window, cx));
        cx.subscribe_in(&form, window, move |workspace, form, event, window, cx| {
            // The dialog on top belongs to this form only while the workspace
            // still holds it; an answer that arrives after the form was
            // closed must not close whatever is open now.
            let is_open = workspace
                .form
                .as_ref()
                .is_some_and(|open| open.entity_id() == form.entity_id());
            if is_open {
                window.close_dialog(cx);
                workspace.form = None;
            }
            if let ConnectionFormEvent::Saved(profile) = event {
                let saved_profile = (**profile).clone();
                let saved_id = saved_profile.id.clone();
                let saved_identity = saved_profile.cache_identity();
                // Optimistically update secret state so immediate pane reloads
                // leave the missing-credentials screen right away.
                workspace.connections.update(cx, |connections, cx| {
                    connections.update_saved_profile(saved_profile.clone());
                    cx.notify();
                });
                workspace.reload_connections(false, cx);
                if editing {
                    // Tabs already showing this connection hold rows and
                    // paging tokens fetched with the old settings.
                    for pane in [workspace.left.clone(), workspace.right.clone()] {
                        pane.update(cx, |pane, cx| pane.reload_profile(&saved_id, cx));
                    }
                    // Inform the user if editing this connection caused saved
                    // sync jobs to require destination re-approval.
                    if let Some(requests) = AppBackend::requests(cx) {
                        cx.spawn_in(window, async move |_, cx| {
                            if let Ok(jobs) = requests.list_saved_jobs().await {
                                let drifted = jobs
                                    .iter()
                                    .filter(|job| {
                                        job.config.profile_id == saved_id
                                            && job.profile_identity != saved_identity
                                    })
                                    .count();
                                if drifted > 0 {
                                    let _ = cx.update(|window, cx| {
                                        Self::notify(
                                            NotificationType::Info,
                                            t!("jobs.drifted_after_edit", count = drifted)
                                                .into_owned(),
                                            window,
                                            cx,
                                        );
                                    });
                                }
                            }
                        })
                        .detach();
                    }
                } else if is_open {
                    workspace.open_in_active(start_of(&saved_profile), cx);
                }
            }
        })
        .detach();
        self.form = Some(form.clone());
        let workspace = cx.weak_entity();
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, cx| {
            let submit = form.clone();
            let (closed_form, closed_workspace) = (form.clone(), workspace.clone());
            let busy = form.read(cx).is_busy();
            dialog
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .child(form.clone())
                // Enter saves through the form, which closes the dialog only
                // after the connection has been stored.
                .on_ok(move |_, _, cx| {
                    submit.update(cx, |form, cx| form.save(cx));
                    false
                })
                // Escape, the close button and a click outside all end here:
                // let go of the form so it is not kept alive behind the scenes.
                .on_close(move |_, _, cx| {
                    let _ = closed_workspace.update(cx, |workspace, _| {
                        let is_this = workspace
                            .form
                            .as_ref()
                            .is_some_and(|open| open.entity_id() == closed_form.entity_id());
                        if is_this {
                            workspace.form = None;
                        }
                    });
                })
        });
    }

    pub(super) fn confirm_delete(
        &mut self,
        profile: Profile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Edits to its objects would have nowhere to be saved.
        let unsaved = self
            .unsaved_editors(cx)
            .into_iter()
            .any(|(_, view)| editor_profile(&view, cx) == Some(profile.id.clone()));
        if unsaved {
            let message = t!("connection.unsaved_edits").into_owned();
            Self::notify(NotificationType::Info, message, window, cx);
            return;
        }
        let workspace = cx.weak_entity();
        let title: SharedString = t!("connection.delete_title", name = profile.name)
            .into_owned()
            .into();
        let body: SharedString = t!("connection.delete_body").into_owned().into();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let workspace = workspace.clone();
            let profile_id = profile.id.clone();
            alert
                .title(title.clone())
                .description(body.clone())
                .on_ok(|_, _, _| false)
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-delete")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-delete")
                                .danger()
                                .label(t!("action.delete").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let profile_id = profile_id.clone();
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.delete_connection(profile_id, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn delete_connection(&mut self, profile_id: String, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        cx.spawn(async move |workspace, cx| {
            let result = requests.delete_profile(profile_id.clone()).await;
            let _ = workspace.update(cx, |workspace, cx| match result {
                Ok(()) => {
                    // Tabs showing the removed connection have nothing to show.
                    for pane in [workspace.left.clone(), workspace.right.clone()] {
                        pane.update(cx, |pane, cx| {
                            pane.leave_profile(&profile_id, &home(), cx);
                            // Files edited meanwhile stay open with their
                            // text; only the others go.
                            pane.drop_editors(
                                |view, cx| {
                                    matches!(view.file(), FileRef::Remote(object)
                                        if object.profile_id == profile_id)
                                        && !view.holds_work(cx)
                                },
                                cx,
                            );
                        });
                    }
                    workspace.places.update(cx, |places, cx| {
                        places.forget_profile(&profile_id);
                        cx.notify();
                    });
                    workspace.reload_connections(false, cx);
                }
                Err(error) => {
                    workspace.notice =
                        Some(t!("connection.delete_failed", detail = error).into_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Returns the AWS shared-config profile name if this connection is backed
    /// by an IAM Identity Center (SSO) profile.
    pub(super) fn sso_profile_name(&self, profile: &Profile) -> Option<String> {
        match &profile.credential_type {
            CredentialType::SharedConfig { profile_name } => {
                let name = profile_name.as_deref().unwrap_or("default");
                self.local_sso_profiles
                    .contains(name)
                    .then(|| name.to_string())
            }
            _ => None,
        }
    }

    pub(super) fn show_sso_login_for_profile(
        &mut self,
        profile_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.connections.read(cx).get(profile_id).cloned() else {
            return;
        };
        let CredentialType::SharedConfig { profile_name } = &profile.credential_type else {
            return;
        };
        let aws_name = profile_name
            .clone()
            .unwrap_or_else(|| "default".to_string());
        self.show_sso_login(aws_name, profile.name.clone(), window, cx);
    }

    pub(super) fn show_sso_login(
        &mut self,
        aws_profile: String,
        display_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dialog = cx.new(|cx| SsoLoginDialog::new(aws_profile.clone(), cx));
        cx.subscribe_in(&dialog, window, |workspace, _, event, window, cx| {
            window.close_dialog(cx);
            if matches!(event, SsoDialogEvent::Succeeded) {
                Self::notify(
                    NotificationType::Success,
                    t!("sso.signed_in").into_owned(),
                    window,
                    cx,
                );
                let shared_ids: Vec<String> = workspace
                    .connections
                    .read(cx)
                    .profiles()
                    .iter()
                    .filter(|p| matches!(p.credential_type, CredentialType::SharedConfig { .. }))
                    .map(|p| p.id.clone())
                    .collect();
                for id in shared_ids {
                    for pane in [workspace.left.clone(), workspace.right.clone()] {
                        pane.update(cx, |pane, cx| pane.reload_profile(&id, cx));
                    }
                }
            }
        })
        .detach();
        let title: SharedString = t!("sso.dialog_title", name = display_name)
            .into_owned()
            .into();
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, cx| {
            let running = dialog.read(cx).running;
            modal
                .title(title.clone())
                .width(width)
                .keyboard(!running)
                .overlay_closable(!running)
                .close_button(!running)
                .on_ok(|_, _, _| false)
                .child(dialog.clone())
        });
    }
}
