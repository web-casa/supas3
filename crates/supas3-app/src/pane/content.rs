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
        let theme = cx.theme();
        let card_radius = theme.radius_lg;
        let card_border = theme.border;
        let card_bg = theme.muted.opacity(0.32);
        let badge_bg = theme.secondary;
        let muted = theme.muted_foreground;
        let warning = theme.warning;
        let danger = theme.danger;
        let primary = theme.primary;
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
                    .p_6()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(rems(28.))
                            .items_center()
                            .gap_3()
                            .p_6()
                            .rounded(card_radius)
                            .border_1()
                            .border_color(card_border)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .size_11()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(card_border)
                                    .bg(badge_bg)
                                    .child(
                                        Icon::default()
                                            .path("icons/key-round.svg")
                                            .size_5()
                                            .text_color(warning),
                                    ),
                            )
                            .child(
                                div()
                                    .font_semibold()
                                    .text_center()
                                    .child(t!("connection.missing_credentials_title").into_owned()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_center()
                                    .text_color(muted)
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
                                                .small()
                                                .icon(Icon::default().path("icons/key-round.svg"))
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
                                            .small()
                                            .label(t!("action.retry").into_owned())
                                            .on_click(
                                                cx.listener(|pane, _, _, cx| pane.refresh(cx)),
                                            ),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            LoadState::Failed(message) if empty => {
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
                v_flex()
                    .key_context("DataTable")
                    .track_focus(&focus)
                    .size_full()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(rems(34.))
                            .items_center()
                            .gap_3()
                            .p_6()
                            .rounded(card_radius)
                            .border_1()
                            .border_color(card_border)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .size_11()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(card_border)
                                    .bg(badge_bg)
                                    .child(
                                        Icon::new(IconName::TriangleAlert)
                                            .size_5()
                                            .text_color(danger),
                                    ),
                            )
                            .child(div().font_semibold().child(t!("list.failed").into_owned()))
                            .child(
                                div().w_full().text_sm().text_color(muted).child(
                                    ErrorDetails::new(self.id("load-error"), message.clone()),
                                ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .pt_1()
                                    .when_some(sso_profile_id, |this, profile_id| {
                                        this.child(
                                            Button::new(self.id("sso-relogin"))
                                                .primary()
                                                .small()
                                                .label(t!("sso.sign_in").into_owned())
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(PaneEvent::SsoLoginRequested(
                                                        profile_id.clone(),
                                                    ));
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new(self.id("retry"))
                                            .outline()
                                            .small()
                                            .label(t!("action.retry").into_owned())
                                            .on_click(
                                                cx.listener(|pane, _, _, cx| pane.refresh(cx)),
                                            ),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            LoadState::Loaded if empty => v_flex()
                .key_context("DataTable")
                .track_focus(&focus)
                .size_full()
                .items_center()
                .justify_center()
                .p_6()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(rems(26.))
                        .items_center()
                        .gap_3()
                        .p_6()
                        .rounded(card_radius)
                        .border_1()
                        .border_color(card_border)
                        .bg(card_bg)
                        .child(
                            h_flex()
                                .size_11()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .border_1()
                                .border_color(card_border)
                                .bg(badge_bg)
                                .child(Icon::new(IconName::Inbox).size_5().text_color(primary)),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_medium()
                                .text_color(muted)
                                .child(t!("list.empty").into_owned()),
                        )
                        .when(can_hold_folders(tab.history.current()), |this| {
                            let in_bucket =
                                matches!(tab.history.current(), Location::Objects { .. });
                            let loc = tab.history.current().clone();
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .pt_1()
                                    .when(in_bucket, |row| {
                                        row.child(
                                            Button::new(self.id("empty-upload"))
                                                .small()
                                                .primary()
                                                .icon(Icon::default().path("icons/upload.svg"))
                                                .label(t!("upload.files").into_owned())
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(PaneEvent::UploadRequested {
                                                        location: loc.clone(),
                                                        directories: false,
                                                    });
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new(self.id("empty-new-folder"))
                                            .small()
                                            .outline()
                                            .icon(Icon::default().path("icons/folder-plus.svg"))
                                            .label(t!("action.new_folder_ellipsis").into_owned())
                                            .on_click(
                                                cx.listener(|pane, _, _, cx| pane.new_folder(cx)),
                                            ),
                                    ),
                            )
                        }),
                )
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
