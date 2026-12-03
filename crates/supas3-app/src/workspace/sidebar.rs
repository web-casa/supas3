// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{home, start_of, Side, Workspace};
use crate::location::Location;
use crate::places::{full_name, short_name};
use crate::settings::{Appearance, Language, Settings};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::sidebar::SidebarToggleButton;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, IconName, Sizable as _, StyledExt as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::credentials::Profile;

/// One row of the sidebar.
#[derive(Clone)]
enum SidebarRow {
    Home,
    Favorite(Location),
    Recent(Location),
    Connection(Box<Profile>),
}

impl Workspace {
    /// Shows the sidebar as icons only, or in full.
    pub fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Folded only for want of room: open or fold it for now, leaving
        // the preference as it is.
        if !self.settings.sidebar_collapsed && self.narrow_with_details(window) {
            self.sidebar_unsqueezed = !self.sidebar_unsqueezed;
            cx.notify();
            return;
        }
        self.store_settings(
            |settings| settings.sidebar_collapsed = !settings.sidebar_collapsed,
            window,
            cx,
        );
    }

    /// Tab and Shift+Tab move the keyboard between the sidebar and the two
    /// panes.
    pub(super) fn focus_region(
        &mut self,
        backwards: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[derive(Clone, Copy, PartialEq)]
        enum Region {
            Sidebar,
            Left,
            Right,
            Details,
            Tasks,
        }
        let mut regions = vec![Region::Sidebar, Region::Left, Region::Right];
        if self.settings.details_open {
            regions.push(Region::Details);
        }
        regions.push(Region::Tasks);
        let details = self.details.read(cx).focus_handle();
        let tasks = self.task_center.read(cx).focus_handle();
        let current = if self.sidebar_focus.contains_focused(window, cx) {
            Some(Region::Sidebar)
        } else if self.left.read(cx).contains_focus(window, cx) {
            Some(Region::Left)
        } else if self.right.read(cx).contains_focus(window, cx) {
            Some(Region::Right)
        } else if details.contains_focused(window, cx) {
            Some(Region::Details)
        } else if tasks.contains_focused(window, cx) {
            Some(Region::Tasks)
        } else {
            None
        };
        let count = regions.len();
        let next = match current.and_then(|at| regions.iter().position(|region| *region == at)) {
            None if backwards => count - 1,
            None => 0,
            Some(at) if backwards => (at + count - 1) % count,
            Some(at) => (at + 1) % count,
        };
        match regions[next] {
            Region::Sidebar => window.focus(&self.sidebar_focus, cx),
            Region::Details => window.focus(&details, cx),
            Region::Tasks => window.focus(&tasks, cx),
            side => {
                let side = if side == Region::Left {
                    Side::Left
                } else {
                    Side::Right
                };
                if self.activate(side, cx) {
                    self.remember_layout(side, cx);
                    self.refresh_details(cx);
                }
                self.pane(side)
                    .clone()
                    .update(cx, |pane, cx| pane.focus(window, cx));
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The sidebar's rows, in the order the keyboard moves through them.
    fn sidebar_rows(&self, cx: &App) -> Vec<SidebarRow> {
        let places = self.places.read(cx);
        let mut rows = vec![SidebarRow::Home];
        rows.extend(places.favorites.iter().cloned().map(SidebarRow::Favorite));
        // Favorites are already one click away; recent lists the others.
        rows.extend(
            places
                .recent
                .iter()
                .filter(|location| !places.favorites.contains(location))
                .take(5)
                .cloned()
                .map(SidebarRow::Recent),
        );
        rows.extend(
            self.connections
                .read(cx)
                .profiles()
                .iter()
                .cloned()
                .map(|profile| SidebarRow::Connection(Box::new(profile))),
        );
        rows
    }

    /// A row's label, icon and the full name of what it opens.
    fn sidebar_row_text(&self, row: &SidebarRow, cx: &App) -> (String, IconName, String) {
        let place = |location: &Location, icon: IconName| {
            let connection = location
                .profile_id()
                .map(|id| self.connections.read(cx).name_of(id))
                .unwrap_or_default();
            (
                short_name(location, &connection),
                icon,
                full_name(location, &connection),
            )
        };
        match row {
            SidebarRow::Home => {
                let label = t!("location.home").into_owned();
                (label.clone(), IconName::HardDrive, label)
            }
            SidebarRow::Favorite(location) => place(location, IconName::Star),
            SidebarRow::Recent(location) => place(
                location,
                match location {
                    Location::Local(_) => IconName::Folder,
                    _ => IconName::Globe,
                },
            ),
            SidebarRow::Connection(profile) => {
                (profile.name.clone(), IconName::Globe, profile.name.clone())
            }
        }
    }

    fn open_sidebar_row(&mut self, row: &SidebarRow, cx: &mut Context<Self>) {
        let location = match row {
            SidebarRow::Home => home(),
            SidebarRow::Favorite(location) | SidebarRow::Recent(location) => location.clone(),
            SidebarRow::Connection(profile) => start_of(profile),
        };
        self.open_in_active(location, cx);
    }

    /// Up and Down move through the rows, Home and End go to either end,
    /// Enter or Space opens one, and Shift+F10 or the Menu key lists what
    /// can be done with it.
    fn on_sidebar_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.sidebar_rows(cx);
        if rows.is_empty() {
            return;
        }
        let last = rows.len() - 1;
        let keystroke = &event.keystroke;
        let plain = !keystroke.modifiers.modified();
        let cursor = self.sidebar_cursor.min(last);
        match keystroke.key.as_str() {
            "down" if plain => self.sidebar_cursor = (cursor + 1).min(last),
            "up" if plain => self.sidebar_cursor = cursor.saturating_sub(1),
            "home" if plain => self.sidebar_cursor = 0,
            "end" if plain => self.sidebar_cursor = last,
            "enter" | "space" if plain => {
                let row = rows[cursor].clone();
                self.open_sidebar_row(&row, cx);
            }
            "f10" if keystroke.modifiers.shift => {
                self.show_sidebar_row_actions(rows[cursor].clone(), window, cx);
            }
            "menu" | "contextmenu" => {
                self.show_sidebar_row_actions(rows[cursor].clone(), window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// What can be done with a row, for the keyboard: the same choices as
    /// its context menu, as buttons.
    fn show_sidebar_row_actions(
        &mut self,
        row: SidebarRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (_, _, full) = self.sidebar_row_text(&row, cx);
        let sso_name = match &row {
            SidebarRow::Connection(profile) => self.sso_profile_name(profile),
            _ => None,
        };
        let missing_creds = match &row {
            SidebarRow::Connection(profile) => {
                self.connections.read(cx).is_secret_missing(&profile.id)
            }
            _ => false,
        };
        let title: SharedString = full.into();
        let workspace = cx.weak_entity();
        let places = self.places.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let open = {
                let (workspace, row) = (workspace.clone(), row.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    let _ =
                        workspace.update(cx, |workspace, cx| workspace.open_sidebar_row(&row, cx));
                }
            };
            let mut buttons = v_flex().gap_2().child(
                Button::new("row-open")
                    .primary()
                    .w_full()
                    .label(t!("action.open").into_owned())
                    .on_click(open),
            );
            match &row {
                SidebarRow::Connection(profile) => {
                    let sso_name = sso_name.clone();
                    let display_name = profile.name.clone();
                    let (edit, delete) = ((**profile).clone(), (**profile).clone());
                    let (sso_workspace, edit_workspace, delete_workspace) =
                        (workspace.clone(), workspace.clone(), workspace.clone());
                    if let Some(aws_profile) = sso_name {
                        buttons = buttons.child(
                            Button::new("row-sso-login")
                                .outline()
                                .w_full()
                                .label(t!("sso.sign_in_menu").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let aws_profile = aws_profile.clone();
                                    let display_name = display_name.clone();
                                    let _ = sso_workspace.update(cx, |workspace, cx| {
                                        workspace.show_sso_login(
                                            aws_profile,
                                            display_name,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        );
                    }
                    let edit_label = if missing_creds {
                        t!("connection.enter_credentials_ellipsis").into_owned()
                    } else {
                        t!("connection.edit").into_owned()
                    };
                    buttons = buttons
                        .child(
                            Button::new("row-edit")
                                .outline()
                                .w_full()
                                .label(edit_label)
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let profile = edit.clone();
                                    let _ = edit_workspace.update(cx, |workspace, cx| {
                                        workspace.show_form(Some(profile), window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("row-delete")
                                .outline()
                                .w_full()
                                .label(t!("connection.delete").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let profile = delete.clone();
                                    let _ = delete_workspace.update(cx, |workspace, cx| {
                                        workspace.confirm_delete(profile, window, cx);
                                    });
                                }),
                        );
                }
                SidebarRow::Favorite(location) => {
                    let (places, removed) = (places.clone(), location.clone());
                    buttons = buttons.child(
                        Button::new("row-unfavorite")
                            .outline()
                            .w_full()
                            .label(t!("places.remove_favorite").into_owned())
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                places.update(cx, |places, cx| {
                                    places.toggle_favorite(&removed);
                                    cx.notify();
                                });
                            }),
                    );
                }
                SidebarRow::Home | SidebarRow::Recent(_) => {}
            }
            dialog.title(title.clone()).child(buttons)
        });
    }

    /// One row of the sidebar.
    fn render_sidebar_row(
        &self,
        index: usize,
        row: &SidebarRow,
        active_location: &Location,
        keyboard_here: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let collapsed = self.sidebar_collapsed();
        let (label, icon, full) = self.sidebar_row_text(row, cx);
        let active = match row {
            SidebarRow::Home => matches!(active_location, Location::Local(_)),
            SidebarRow::Favorite(location) | SidebarRow::Recent(location) => {
                location == active_location
            }
            SidebarRow::Connection(profile) => {
                active_location.profile_id() == Some(profile.id.as_str())
            }
        };
        let theme = cx.theme();
        let (accent, accent_text, ring) = (
            theme.sidebar_accent,
            theme.sidebar_accent_foreground,
            theme.ring,
        );
        let clicked = row.clone();
        let tooltip: SharedString = match row {
            SidebarRow::Connection(profile)
                if self.connections.read(cx).is_secret_missing(&profile.id) =>
            {
                format!("{full} — {}", t!("connection.missing_credentials_tooltip")).into()
            }
            _ => full.clone().into(),
        };
        let mut element = h_flex()
            .id(("sidebar-row", index))
            .h_8()
            .px_2()
            .gap_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(if keyboard_here {
                ring
            } else {
                theme.transparent
            })
            .when(collapsed, |this| this.justify_center())
            .when(active, |this| this.bg(accent).text_color(accent_text))
            // Hovering is lighter than being where the pane is.
            .when(!active, |this| {
                this.hover(move |style| style.bg(accent.opacity(0.5)))
            })
            .child(
                gpui_kit::component::Icon::new(icon)
                    .size_4()
                    .flex_shrink_0(),
            )
            .when(!collapsed, |this| {
                this.child(div().flex_1().min_w_0().truncate().text_sm().child(label))
            })
            .when(collapsed, |this| {
                this.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            })
            .on_click(cx.listener(move |workspace, _, _, cx| {
                workspace.sidebar_cursor = index;
                workspace.open_sidebar_row(&clicked, cx);
            }));
        if let (SidebarRow::Connection(profile), false) = (row, collapsed) {
            let sso_name = self.sso_profile_name(profile);
            let missing_creds = self.connections.read(cx).is_secret_missing(&profile.id);
            let warning_color = theme.warning;
            let profile = (**profile).clone();
            let workspace = cx.weak_entity();
            if missing_creds {
                let tooltip_text: SharedString = t!("connection.missing_credentials_tooltip")
                    .into_owned()
                    .into();
                element = element.child(
                    div()
                        .id(SharedString::from(format!("missing-creds-{}", profile.id)))
                        .flex_shrink_0()
                        .tooltip(move |window, cx| {
                            Tooltip::new(tooltip_text.clone()).build(window, cx)
                        })
                        .child(
                            gpui_kit::component::Icon::new(IconName::TriangleAlert)
                                .size_3p5()
                                .text_color(warning_color),
                        ),
                );
            }
            element = element.child(
                Button::new(SharedString::from(format!("actions-{}", profile.id)))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Ellipsis)
                    .tooltip(t!("connection.actions", name = profile.name).into_owned())
                    .dropdown_menu(move |mut menu, _, _| {
                        let (edit_profile, delete_profile) = (profile.clone(), profile.clone());
                        let (sso_workspace, edit_workspace, delete_workspace) =
                            (workspace.clone(), workspace.clone(), workspace.clone());
                        if let Some(aws_profile) = sso_name.clone() {
                            let display_name = profile.name.clone();
                            menu = menu.item(
                                PopupMenuItem::new(t!("sso.sign_in_menu").into_owned()).on_click(
                                    move |_, window, cx| {
                                        let aws_profile = aws_profile.clone();
                                        let display_name = display_name.clone();
                                        let _ = sso_workspace.update(cx, |workspace, cx| {
                                            workspace.show_sso_login(
                                                aws_profile,
                                                display_name,
                                                window,
                                                cx,
                                            );
                                        });
                                    },
                                ),
                            );
                        }
                        let edit_label = if missing_creds {
                            t!("connection.enter_credentials_ellipsis").into_owned()
                        } else {
                            t!("connection.edit").into_owned()
                        };
                        menu.item(
                            PopupMenuItem::new(edit_label).on_click(move |_, window, cx| {
                                let profile = edit_profile.clone();
                                let _ = edit_workspace.update(cx, |workspace, cx| {
                                    workspace.show_form(Some(profile), window, cx);
                                });
                            }),
                        )
                        .separator()
                        .item(
                            PopupMenuItem::new(t!("connection.delete").into_owned()).on_click(
                                move |_, window, cx| {
                                    let profile = delete_profile.clone();
                                    let _ = delete_workspace.update(cx, |workspace, cx| {
                                        workspace.confirm_delete(profile, window, cx);
                                    });
                                },
                            ),
                        )
                    }),
            );
        }
        // The full place and removal are in the row's context menu, so
        // nothing inside the row competes with opening it.
        match row {
            SidebarRow::Favorite(location) | SidebarRow::Recent(location) => {
                let favorite = matches!(row, SidebarRow::Favorite(_));
                let (places, removed) = (self.places.clone(), location.clone());
                let full: SharedString = full.into();
                element
                    .context_menu(move |menu, _, _| {
                        let (places, removed) = (places.clone(), removed.clone());
                        let menu = menu.label(full.clone());
                        if favorite {
                            menu.separator().item(
                                PopupMenuItem::new(t!("places.remove_favorite").into_owned())
                                    .on_click(move |_, _, cx| {
                                        let removed = removed.clone();
                                        places.update(cx, |places, cx| {
                                            places.toggle_favorite(&removed);
                                            cx.notify();
                                        });
                                    }),
                            )
                        } else {
                            menu
                        }
                    })
                    .into_any_element()
            }
            _ => element.into_any_element(),
        }
    }

    /// Whether the sidebar shows icons only: as chosen, or for want of room.
    /// Whether the details panel is open in a window too narrow for it, the
    /// two panes and the full sidebar together.
    pub(super) fn narrow_with_details(&self, window: &Window) -> bool {
        self.settings.details_open
            && window.viewport_size().width < rems(90.).to_pixels(window.rem_size())
    }

    fn sidebar_collapsed(&self) -> bool {
        self.settings.sidebar_collapsed || self.sidebar_squeezed
    }

    pub(super) fn render_sidebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active_location = self.pane(self.active).read(cx).location().clone();
        let settings = self.settings.clone();
        let collapsed = self.sidebar_collapsed();
        let workspace = cx.weak_entity();
        let rows = self.sidebar_rows(cx);
        let keyboard = self.sidebar_focus.is_focused(window);
        let cursor = self.sidebar_cursor.min(rows.len().saturating_sub(1));
        let muted = cx.theme().muted_foreground;
        let group = |label: String| {
            div()
                .px_2()
                .pt_3()
                .pb_1()
                .text_xs()
                .text_color(muted)
                .child(label)
        };
        let mut list = v_flex()
            .id("sidebar-rows")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .gap_0p5();
        let mut previous: Option<&'static str> = None;
        for (index, row) in rows.iter().enumerate() {
            let heading = match row {
                SidebarRow::Home => "sidebar.places",
                SidebarRow::Favorite(_) => "sidebar.favorites",
                SidebarRow::Recent(_) => "sidebar.recent",
                SidebarRow::Connection(_) => "sidebar.connections",
            };
            if previous != Some(heading) {
                if heading == "sidebar.connections" || previous.is_none() || !collapsed {
                    list = list.child(if collapsed {
                        div().h_2().into_any_element()
                    } else {
                        group(t!(heading).into_owned()).into_any_element()
                    });
                }
                previous = Some(heading);
            }
            let here = keyboard && index == cursor;
            list = list.child(self.render_sidebar_row(index, row, &active_location, here, cx));
        }
        if !rows
            .iter()
            .any(|row| matches!(row, SidebarRow::Connection(_)))
            && !collapsed
        {
            list = list.child(group(t!("sidebar.connections").into_owned()));
        }
        let has_connections = !self.connections.read(cx).profiles().is_empty();
        let toggle_label = if collapsed {
            t!("sidebar.expand").into_owned()
        } else {
            t!("sidebar.collapse").into_owned()
        };
        let toggle = SidebarToggleButton::new()
            .collapsed(collapsed)
            .accessibility_label(toggle_label)
            .on_click(cx.listener(|workspace, _, window, cx| workspace.toggle_sidebar(window, cx)));
        let theme = cx.theme();
        let brand_mark = |size: Pixels| {
            div()
                .relative()
                .flex_shrink_0()
                .size(size)
                .child(
                    svg()
                        .path(crate::BRAND_LEFT_ICON)
                        .size_full()
                        .absolute()
                        .inset_0()
                        .text_color(theme.sidebar_foreground),
                )
                .child(
                    svg()
                        .path(crate::BRAND_RIGHT_ICON)
                        .size_full()
                        .absolute()
                        .inset_0()
                        .text_color(theme.primary),
                )
        };
        let header: AnyElement = if collapsed {
            v_flex()
                .px_2()
                .pb_1()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .py_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(brand_mark(px(18.))),
                )
                .child(toggle)
                .into_any_element()
        } else {
            h_flex()
                .px_2()
                .pb_1()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .child(brand_mark(px(18.)))
                        .child(div().font_semibold().child("supaS3")),
                )
                .child(toggle)
                .into_any_element()
        };
        v_flex()
            .id("sidebar")
            .track_focus(&self.sidebar_focus)
            .key_context("Sidebar")
            .on_key_down(cx.listener(Self::on_sidebar_key))
            .h_full()
            .flex_shrink_0()
            .w(if collapsed { rems(3.) } else { rems(15.) })
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .py_2()
            .child(header)
            .child(list)
            .child(
                v_flex()
                    .px_2()
                    .pt_2p5()
                    .w_full()
                    .gap_1p5()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .when(!has_connections && !collapsed, |this| {
                        this.child(
                            div()
                                .px_2()
                                .pb_1()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("sidebar.no_connections").into_owned()),
                        )
                    })
                    .child(
                        Button::new("add-connection")
                            .map(|b| if collapsed { b.ghost() } else { b.outline() })
                            .small()
                            .w_full()
                            .icon(IconName::Plus)
                            .when(!collapsed, |this| {
                                this.label(t!("sidebar.add_connection").into_owned())
                            })
                            .when(collapsed, |this| {
                                this.tooltip(t!("sidebar.add_connection").into_owned())
                            })
                            .on_click(cx.listener(|workspace, _, window, cx| {
                                workspace.show_form(None, window, cx);
                            })),
                    )
                    .map(|this| {
                        if collapsed {
                            this.child(
                                Button::new("scheduled-jobs")
                                    .w_full()
                                    .ghost()
                                    .small()
                                    .icon(IconName::Calendar)
                                    .tooltip(t!("sidebar.scheduled_jobs").into_owned())
                                    .on_click(cx.listener(|workspace, _, window, cx| {
                                        workspace.show_jobs(window, cx);
                                    })),
                            )
                            .child(self.preferences_button(workspace, settings, collapsed))
                        } else {
                            this.child(
                                h_flex()
                                    .w_full()
                                    .gap_1()
                                    .child(
                                        Button::new("scheduled-jobs")
                                            .flex_1()
                                            .ghost()
                                            .small()
                                            .icon(IconName::Calendar)
                                            .label(t!("sidebar.scheduled_jobs").into_owned())
                                            .on_click(cx.listener(|workspace, _, window, cx| {
                                                workspace.show_jobs(window, cx);
                                            })),
                                    )
                                    .child(self.preferences_button(workspace, settings, collapsed)),
                            )
                        }
                    }),
            )
    }

    fn preferences_button(
        &self,
        workspace: WeakEntity<Self>,
        settings: Settings,
        collapsed: bool,
    ) -> impl IntoElement {
        Button::new("preferences")
            .ghost()
            .small()
            .when(collapsed, |this| this.w_full())
            .icon(IconName::Settings)
            .tooltip(t!("sidebar.preferences").into_owned())
            .dropdown_menu(move |menu, _, _| {
                let pick = |workspace: &WeakEntity<Workspace>, change: fn(&mut Settings)| {
                    let workspace = workspace.clone();
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        let _ = workspace.update(cx, |workspace, cx| {
                            workspace.change_settings(change, window, cx);
                        });
                    }
                };
                menu.item(
                    PopupMenuItem::new(t!("settings.open_ellipsis").into_owned()).on_click({
                        let workspace = workspace.clone();
                        move |_, window, cx| {
                            let _ = workspace
                                .update(cx, |workspace, cx| workspace.show_settings(0, window, cx));
                        }
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("settings.network_ellipsis").into_owned()).on_click({
                        let workspace = workspace.clone();
                        move |_, window, cx| {
                            let _ = workspace
                                .update(cx, |workspace, cx| workspace.show_settings(2, window, cx));
                        }
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("settings.diagnostics_ellipsis").into_owned()).on_click(
                        {
                            let workspace = workspace.clone();
                            move |_, window, cx| {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    workspace.show_settings(3, window, cx)
                                });
                            }
                        },
                    ),
                )
                .separator()
                .label(t!("preferences.language").into_owned())
                .item(
                    PopupMenuItem::new(t!("preferences.follow_system").into_owned())
                        .checked(settings.language == Language::System)
                        .on_click(pick(&workspace, |s| s.language = Language::System)),
                )
                .item(
                    PopupMenuItem::new("English")
                        .checked(settings.language == Language::English)
                        .on_click(pick(&workspace, |s| s.language = Language::English)),
                )
                .item(
                    PopupMenuItem::new("简体中文")
                        .checked(settings.language == Language::SimplifiedChinese)
                        .on_click(pick(&workspace, |s| {
                            s.language = Language::SimplifiedChinese
                        })),
                )
                .separator()
                .label(t!("preferences.appearance").into_owned())
                .item(
                    PopupMenuItem::new(t!("preferences.follow_system").into_owned())
                        .checked(settings.appearance == Appearance::System)
                        .on_click(pick(&workspace, |s| s.appearance = Appearance::System)),
                )
                .item(
                    PopupMenuItem::new(t!("preferences.light").into_owned())
                        .checked(settings.appearance == Appearance::Light)
                        .on_click(pick(&workspace, |s| s.appearance = Appearance::Light)),
                )
                .item(
                    PopupMenuItem::new(t!("preferences.dark").into_owned())
                        .checked(settings.appearance == Appearance::Dark)
                        .on_click(pick(&workspace, |s| s.appearance = Appearance::Dark)),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t!("preferences.transfers").into_owned()).on_click({
                        let workspace = workspace.clone();
                        move |_, window, cx| {
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.show_transfer_settings(window, cx)
                            });
                        }
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("preferences.clear_preview_cache").into_owned())
                        .on_click({
                            let workspace = workspace.clone();
                            move |_, window, cx| {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    workspace.clear_preview_cache(window, cx)
                                });
                            }
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t!("config.export_menu").into_owned()).on_click({
                        let workspace = workspace.clone();
                        move |_, window, cx| {
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.show_export_config(window, cx)
                            });
                        }
                    }),
                )
                .item(
                    PopupMenuItem::new(t!("config.import_menu").into_owned()).on_click({
                        let workspace = workspace.clone();
                        move |_, window, cx| {
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.start_import_config(window, cx)
                            });
                        }
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t!("about.menu").into_owned())
                        .on_click(|_, window, cx| Self::show_about(window, cx)),
                )
            })
    }
}
