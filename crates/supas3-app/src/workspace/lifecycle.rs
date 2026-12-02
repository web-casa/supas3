// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Leave, Workspace};
use crate::object_view::ObjectView;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

impl Workspace {
    /// Files open in tabs that hold unsaved edits or a save in flight.
    pub(super) fn unsaved_editors(&self, cx: &App) -> Vec<(String, Entity<ObjectView>)> {
        [&self.left, &self.right]
            .into_iter()
            .flat_map(|pane| pane.read(cx).editors())
            .filter(|(_, view)| view.read(cx).holds_work(cx))
            .collect()
    }

    /// Handles Cmd/Ctrl+W: closes the active pane's front editor (with unsaved
    /// confirmation) or active location tab when multiple tabs exist; if only
    /// a single location tab remains, routes through [`Self::leave`] so
    /// unsaved editors in the other pane keep full Save All / Discard / Cancel
    /// protection.
    pub fn close_active_tab_or_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_pane = self.pane(self.active).clone();
        let closed_tab = active_pane.update(cx, |pane, cx| pane.close_active_tab(window, cx));
        if !closed_tab {
            self.leave(Leave::CloseWindow, window, cx);
        }
    }

    /// Quits or closes the window, asking first what to do with unsaved
    /// edits: save them all, discard them, or stay.
    pub fn leave(&mut self, how: Leave, window: &mut Window, cx: &mut Context<Self>) {
        let unsaved = self.unsaved_editors(cx);
        if unsaved.is_empty() {
            let places = self.take_pending_places(cx);
            let settings = self.take_pending_settings(Some(window));
            crate::stash_pending_flush(cx, places, settings);
            Self::leave_now(how, window, cx);
            return;
        }
        let names: SharedString = unsaved
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            .into();
        // Saving all is offered only when every one of them can be saved.
        let savable = unsaved.iter().all(|(_, view)| {
            let view = view.read(cx);
            view.is_editable() && !view.is_saving()
        });
        let title: SharedString = t!("leave.title", count = unsaved.len()).into_owned().into();
        let workspace = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let muted = cx.theme().muted_foreground;
            let (save_workspace, discard_workspace) = (workspace.clone(), workspace.clone());
            let views: Vec<Entity<ObjectView>> =
                unsaved.iter().map(|(_, view)| view.clone()).collect();
            alert
                .title(title.clone())
                .on_ok(|_, _, _| false)
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_sm().child(t!("leave.body").into_owned()))
                        .child(div().text_sm().text_color(muted).child(names.clone())),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("leave-cancel")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("leave-discard")
                                .danger()
                                .label(t!("view.discard").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = discard_workspace.update(cx, |workspace, cx| {
                                        let places = workspace.take_pending_places(cx);
                                        let settings =
                                            workspace.take_pending_settings(Some(window));
                                        crate::stash_pending_flush(cx, places, settings);
                                        Self::leave_now(how, window, cx);
                                    });
                                }),
                        )
                        .when(savable, |this| {
                            this.child(
                                Button::new("leave-save")
                                    .primary()
                                    .label(t!("leave.save_all").into_owned())
                                    .on_click(move |_, window, cx| {
                                        window.close_dialog(cx);
                                        let views = views.clone();
                                        let _ = save_workspace.update(cx, |workspace, cx| {
                                            workspace.save_all_then(how, views, cx);
                                        });
                                    }),
                            )
                        }),
                )
        });
    }

    fn leave_now(how: Leave, window: &mut Window, cx: &mut App) {
        // Defer teardown until `workspace.update` finishes; shutdown flushes
        // pending state through `MainWorkspace` and panics on re-entrant update.
        match how {
            Leave::Quit => cx.defer(crate::quit),
            Leave::CloseWindow => {
                let handle = window.window_handle();
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                });
            }
        }
    }

    /// Saves every view, then leaves once all have been saved.
    fn save_all_then(
        &mut self,
        how: Leave,
        views: Vec<Entity<ObjectView>>,
        cx: &mut Context<Self>,
    ) {
        let pending: std::collections::HashSet<EntityId> = views
            .iter()
            .filter(|view| view.read(cx).is_dirty(cx))
            .map(|view| view.entity_id())
            .collect();
        self.leaving = Some((how, pending));
        for view in views {
            view.update(cx, |view, cx| view.save(cx));
        }
        // Nothing was left to save.
        self.saved_while_leaving(EntityId::from(0u64), cx);
    }

    /// One save finished; leave when it was the last one waited for.
    pub(super) fn saved_while_leaving(&mut self, id: EntityId, cx: &mut Context<Self>) {
        let Some((how, pending)) = &mut self.leaving else {
            return;
        };
        pending.remove(&id);
        if !pending.is_empty() {
            return;
        }
        let how = *how;
        self.leaving = None;
        // Asked again rather than left at once: something may have been
        // edited while the saves ran.
        let handle = self.window;
        let this = cx.entity();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                this.update(cx, |workspace, cx| workspace.leave(how, window, cx));
            });
        });
    }

    /// A save failed while leaving: stay, with the edits shown.
    pub(super) fn save_failed_while_leaving(&mut self, cx: &mut Context<Self>) {
        if self.leaving.take().is_none() {
            return;
        }
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let message = t!("leave.save_failed").into_owned();
                Self::notify(NotificationType::Error, message, window, cx);
            });
        });
    }
}
