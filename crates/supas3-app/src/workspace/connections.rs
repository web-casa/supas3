// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{home, start_of, Workspace, FORM_WIDTH};
use crate::app_state::AppBackend;
use crate::connection_form::{ConnectionForm, ConnectionFormEvent};
use crate::location::Location;
use crate::object_actions::FileRef;
use crate::object_view::ObjectView;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, WindowExt as _};
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::credentials::Profile;

/// The connection of the object a file view shows, if it shows one.
fn editor_profile(view: &Entity<ObjectView>, cx: &App) -> Option<String> {
    match view.read(cx).file() {
        FileRef::Remote(object) => Some(object.profile_id.clone()),
        FileRef::Local(_) => None,
    }
}

impl Workspace {
    /// Reads the saved connections. On first load the right pane opens the
    /// first connection, so the window starts as "this computer | storage",
    /// unless the user has already gone somewhere in it.
    pub(super) fn reload_connections(&mut self, first_load: bool, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        self.reload_generation += 1;
        let generation = self.reload_generation;
        cx.spawn(async move |workspace, cx| {
            let result = requests.profiles().await;
            let _ = workspace.update(cx, |workspace, cx| {
                // A slower, earlier read must not replace a newer one.
                if generation != workspace.reload_generation {
                    return;
                }
                match result {
                    Ok(profiles) => {
                        workspace.connections.update(cx, |connections, cx| {
                            connections.set(profiles);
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
        let form = cx.new(|cx| ConnectionForm::new(existing, window, cx));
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
                workspace.reload_connections(false, cx);
                if editing {
                    // Tabs already showing this connection hold rows and
                    // paging tokens fetched with the old settings.
                    for pane in [workspace.left.clone(), workspace.right.clone()] {
                        pane.update(cx, |pane, cx| pane.reload_profile(&profile.id, cx));
                    }
                } else if is_open {
                    workspace.open_in_active(start_of(profile), cx);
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
}
