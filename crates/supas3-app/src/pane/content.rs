// SPDX-License-Identifier: AGPL-3.0-or-later
//! Main pane content area: missing credentials, errors, empty/loading states, and data table.

use super::{can_hold_folders, Pane, PaneEvent};
use crate::error_details::ErrorDetails;
use crate::listing::LoadState;
use crate::location::Location;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::table::DataTable;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

impl Pane {
    pub(super) fn render_content(&self, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.tabs[self.active];
        let empty = tab.listing.count() == 0;
        // Without rows the table is not drawn; what is drawn instead keeps
        // its focus, so the keyboard still works in the pane.
        let focus = tab.table.focus_handle(cx);
        match tab.listing.state() {
            LoadState::MissingCredentials(_) => {
                let profile_id = tab.history.current().profile_id().map(str::to_string);
                v_flex()
                    .key_context("DataTable")
                    .track_focus(&focus)
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .p_6()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .large()
                            .text_color(cx.theme().warning),
                    )
                    .child(
                        div()
                            .font_medium()
                            .child(t!("connection.missing_credentials_title").into_owned()),
                    )
                    .child(
                        div()
                            .max_w(rems(32.))
                            .text_sm()
                            .text_center()
                            .text_color(cx.theme().muted_foreground)
                            .child(t!("connection.missing_credentials_body").into_owned()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .pt_1()
                            .when_some(profile_id, |this, pid| {
                                this.child(
                                    Button::new(self.id("enter-credentials"))
                                        .primary()
                                        .label(
                                            t!("connection.enter_credentials_ellipsis")
                                                .into_owned(),
                                        )
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(PaneEvent::EditConnectionRequested(
                                                pid.clone(),
                                            ));
                                        })),
                                )
                            })
                            .child(
                                Button::new(self.id("retry-missing-creds"))
                                    .outline()
                                    .label(t!("action.retry").into_owned())
                                    .on_click(cx.listener(|pane, _, _, cx| pane.refresh(cx))),
                            ),
                    )
                    .into_any_element()
            }
            LoadState::Failed(message) if empty => v_flex()
                .key_context("DataTable")
                .track_focus(&focus)
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .p_6()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .large()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(div().child(t!("list.failed").into_owned()))
                .child(
                    div()
                        .max_w(rems(36.))
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(ErrorDetails::new(self.id("load-error"), message.clone())),
                )
                .child({
                    let sso_profile_id = tab
                        .history
                        .current()
                        .profile_id()
                        .filter(|id| {
                            crate::connection::is_sso_expired_error(message)
                                && self.connections.read(cx).get(id).is_some_and(|p| {
                                    matches!(
                                        p.credential_type,
                                        supas3_core::credentials::CredentialType::SharedConfig { .. }
                                    )
                                })
                        })
                        .map(str::to_string);
                    h_flex()
                        .gap_2()
                        .when_some(sso_profile_id, |this, profile_id| {
                            this.child(
                                Button::new(self.id("sso-relogin"))
                                    .primary()
                                    .label(t!("sso.sign_in").into_owned())
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(PaneEvent::SsoLoginRequested(profile_id.clone()));
                                    })),
                            )
                        })
                        .child(
                            Button::new(self.id("retry"))
                                .label(t!("action.retry").into_owned())
                                .on_click(cx.listener(|pane, _, _, cx| pane.refresh(cx))),
                        )
                })
                .into_any_element(),
            LoadState::Loaded if empty => v_flex()
                .key_context("DataTable")
                .track_focus(&focus)
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(IconName::Inbox).large())
                .child(t!("list.empty").into_owned())
                .when(can_hold_folders(tab.history.current()), |this| {
                    let in_bucket = matches!(tab.history.current(), Location::Objects { .. });
                    let loc = tab.history.current().clone();
                    this.child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new(self.id("empty-new-folder"))
                                    .small()
                                    .outline()
                                    .icon(Icon::default().path("icons/folder-plus.svg"))
                                    .label(t!("action.new_folder_ellipsis").into_owned())
                                    .on_click(cx.listener(|pane, _, _, cx| pane.new_folder(cx))),
                            )
                            .when(in_bucket, |row| {
                                row.child(
                                    Button::new(self.id("empty-upload"))
                                        .small()
                                        .outline()
                                        .icon(IconName::ArrowUp)
                                        .label(t!("upload.files").into_owned())
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(PaneEvent::UploadRequested {
                                                location: loc.clone(),
                                                directories: false,
                                            });
                                        })),
                                )
                            }),
                    )
                })
                .into_any_element(),
            // Nothing loaded here yet: say so where the rows will be. A
            // reload of the same place keeps the table, so it does not flash.
            LoadState::Idle | LoadState::Loading
                if empty && tab.listed.as_ref() != Some(tab.history.current()) =>
            {
                v_flex()
                    .key_context("DataTable")
                    .track_focus(&focus)
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(cx.theme().muted_foreground)
                    .child(gpui_kit::component::spinner::Spinner::new())
                    .child(t!("status.loading").into_owned())
                    .into_any_element()
            }
            _ => DataTable::new(&tab.table)
                .stripe(false)
                .bordered(false)
                .into_any_element(),
        }
    }
}
