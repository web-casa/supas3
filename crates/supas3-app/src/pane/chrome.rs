// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pane tab bar and breadcrumb navigation bar.

use super::{Pane, PaneEvent, MAX_CRUMBS};
use crate::location::{collapse, CrumbSlot, Location};
use crate::places::is_memorable;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    h_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

impl Pane {
    /// What a tab is called: the last step of its location.
    pub(super) fn tab_label(&self, location: &Location, cx: &App) -> SharedString {
        match location {
            Location::Buckets { profile_id } => {
                self.connections.read(cx).name_of(profile_id).into()
            }
            Location::Local(path) if path.parent().is_none() => {
                t!("location.this_computer").into_owned().into()
            }
            _ => location
                .crumbs()
                .last()
                .map(|crumb| crumb.label.clone())
                .unwrap_or_default()
                .into(),
        }
    }

    pub(super) fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let closable = self.tabs.len() > 1;
        let selected = match self
            .front_editor
            .and_then(|id| self.editors.iter().position(|tab| tab.id == id))
        {
            Some(position) => self.tabs.len() + position,
            None => self.active,
        };
        let editor_tabs: Vec<Tab> = self
            .editors
            .iter()
            .map(|tab| {
                let id = tab.id;
                let view = tab.view.read(cx);
                let label = if view.holds_work(cx) {
                    format!("{} •", tab.name)
                } else {
                    tab.name.clone()
                };
                Tab::new()
                    .prefix(Icon::new(IconName::File).xsmall())
                    .label(label)
                    .suffix(
                        Button::new(self.id(&format!("close-editor-{id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(t!("tab.close").into_owned())
                            .on_click(cx.listener(move |pane, _, window, cx| {
                                cx.stop_propagation();
                                pane.close_editor(id, window, cx);
                            })),
                    )
            })
            .collect();
        TabBar::new(self.id("tabs"))
            .w_full()
            .selected_index(selected)
            .on_click(cx.listener(|pane, index: &usize, window, cx| {
                if let Some(tab) = index
                    .checked_sub(pane.tabs.len())
                    .and_then(|position| pane.editors.get(position))
                {
                    pane.front_editor = Some(tab.id);
                    let view = tab.view.clone();
                    view.update(cx, |view, cx| view.focus(window, cx));
                    cx.emit(PaneEvent::Activated);
                    cx.emit(PaneEvent::SelectionChanged);
                    cx.notify();
                    return;
                }
                pane.front_editor = None;
                pane.active = (*index).min(pane.tabs.len() - 1);
                pane.editing_path = false;
                // The bar shows the filter of the tab now in front.
                let filter = pane.tabs[pane.active]
                    .table
                    .read(cx)
                    .delegate()
                    .filter()
                    .to_string();
                pane.filtering = !filter.is_empty();
                pane.filter_input
                    .update(cx, |input, cx| input.set_value(filter, window, cx));
                pane.reload_stale(cx);
                cx.emit(PaneEvent::Activated);
                cx.emit(PaneEvent::Moved);
                cx.emit(PaneEvent::SelectionChanged);
                cx.notify();
            }))
            .children(self.tabs.iter().map(|tab| {
                let id = tab.id;
                let label = self.tab_label(tab.history.current(), cx);
                Tab::new().label(label).when(closable, |this| {
                    this.suffix(
                        Button::new(self.id(&format!("close-{id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(t!("tab.close").into_owned())
                            .on_click(cx.listener(move |pane, _, _, cx| {
                                cx.stop_propagation();
                                pane.close_tab(id, cx);
                            })),
                    )
                })
            }))
            .children(editor_tabs)
            .suffix(
                h_flex().px_1().child(
                    Button::new(self.id("new-tab"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .tooltip(t!("tab.new").into_owned())
                        .on_click(cx.listener(|pane, _, window, cx| {
                            let location = pane.location().clone();
                            pane.add_tab(location, window, cx);
                            cx.emit(PaneEvent::Activated);
                        })),
                ),
            )
    }

    pub(super) fn render_navigation(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        let location = tab.history.current();
        let nav_button = |name: &'static str, icon: IconName, tooltip: String| {
            Button::new(self.id(name))
                .ghost()
                .small()
                .icon(icon)
                .tooltip(tooltip)
        };

        let path = if self.editing_path {
            Input::new(&self.path_input).small().into_any_element()
        } else {
            let current = location.clone();
            let crumb_label = |crumb: &crate::location::Crumb| -> SharedString {
                match &crumb.location {
                    Location::Buckets { profile_id } => {
                        self.connections.read(cx).name_of(profile_id).into()
                    }
                    _ => crumb.label.clone().into(),
                }
            };
            let slots = collapse(location.crumbs(), MAX_CRUMBS);
            let last_index = slots.len().saturating_sub(1);
            let mut bar = h_flex().w_full().min_w_0().items_center().gap_0p5();
            for (idx, slot) in slots.into_iter().enumerate() {
                if idx > 0 {
                    bar = bar.child(
                        Icon::new(IconName::ChevronRight)
                            .xsmall()
                            .flex_shrink_0()
                            .text_color(cx.theme().muted_foreground),
                    );
                }
                match slot {
                    CrumbSlot::Gap(hidden) => {
                        let pane = cx.weak_entity();
                        let items: Vec<(SharedString, Location)> = hidden
                            .into_iter()
                            .map(|crumb| (crumb_label(&crumb), crumb.location))
                            .collect();
                        bar = bar.child(
                            Button::new(self.id("crumbs-gap"))
                                .ghost()
                                .small()
                                .label("…")
                                .tooltip(t!("nav.hidden_folders").into_owned())
                                .dropdown_menu(move |mut menu, _, _| {
                                    for (label, target) in items.iter().cloned() {
                                        let pane = pane.clone();
                                        menu = menu.item(PopupMenuItem::new(label).on_click(
                                            move |_, _, cx| {
                                                let _ = pane.update(cx, |pane, cx| {
                                                    pane.open(target.clone(), cx);
                                                });
                                            },
                                        ));
                                    }
                                    menu
                                }),
                        );
                    }
                    CrumbSlot::Step(crumb) => {
                        let label = crumb_label(&crumb);
                        let is_current = idx == last_index && crumb.location == current;
                        if is_current {
                            bar = bar.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_1()
                                    .text_sm()
                                    .font_medium()
                                    .text_color(cx.theme().foreground)
                                    .truncate()
                                    .child(label),
                            );
                        } else {
                            let target = crumb.location.clone();
                            bar = bar.child(
                                Button::new((
                                    SharedString::from(format!("{}-crumb", self.side)),
                                    idx,
                                ))
                                .ghost()
                                .small()
                                .max_w(rems(10.))
                                .label(label)
                                .on_click(cx.listener(
                                    move |pane, _, _, cx| {
                                        pane.open(target.clone(), cx);
                                    },
                                )),
                            );
                        }
                    }
                }
            }
            bar.into_any_element()
        };

        h_flex()
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .bg(cx.theme().background)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                nav_button("back", IconName::ArrowLeft, t!("nav.back").into_owned())
                    .disabled(!tab.history.can_go_back())
                    .on_click(cx.listener(|pane, _, _, cx| pane.go_back(cx))),
            )
            .child(
                nav_button(
                    "forward",
                    IconName::ArrowRight,
                    t!("nav.forward").into_owned(),
                )
                .disabled(!tab.history.can_go_forward())
                .on_click(cx.listener(|pane, _, _, cx| pane.go_forward(cx))),
            )
            .child(
                nav_button("up", IconName::ArrowUp, t!("nav.up").into_owned())
                    .disabled(location.parent().is_none())
                    .on_click(cx.listener(|pane, _, _, cx| pane.go_up(cx))),
            )
            .child(
                nav_button(
                    "refresh",
                    IconName::RotateCw,
                    t!("nav.refresh").into_owned(),
                )
                .disabled(tab.listing.is_busy())
                .on_click(cx.listener(|pane, _, _, cx| pane.refresh(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_1()
                    .overflow_hidden()
                    .child(path),
            )
            .when(!self.editing_path, |this| {
                this.child(
                    nav_button("filter", IconName::Search, t!("filter.open").into_owned())
                        .on_click(cx.listener(|pane, _, window, cx| pane.open_filter(window, cx))),
                )
            })
            .when(!self.editing_path && is_memorable(location), |this| {
                let favorite = self.places.read(cx).is_favorite(location);
                let target = location.clone();
                this.child(
                    nav_button(
                        "favorite",
                        if favorite {
                            IconName::StarFill
                        } else {
                            IconName::Star
                        },
                        if favorite {
                            t!("places.remove_favorite").into_owned()
                        } else {
                            t!("places.add_favorite").into_owned()
                        },
                    )
                    .on_click(cx.listener(move |pane, _, _, cx| {
                        let target = target.clone();
                        pane.places.update(cx, |places, cx| {
                            places.toggle_favorite(&target);
                            cx.notify();
                        });
                    })),
                )
            })
            .when(!self.editing_path, |this| {
                this.child(
                    Button::new(self.id("edit-path"))
                        .ghost()
                        .small()
                        .label(t!("nav.go_to").into_owned())
                        .on_click(cx.listener(|pane, _, window, cx| pane.edit_path(window, cx))),
                )
            })
    }
}
