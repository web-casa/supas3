// SPDX-License-Identifier: AGPL-3.0-or-later
//! In-pane filename filter bar and editable location path bar.

use super::{Pane, PaneEvent};
use crate::location::Location;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, ActiveTheme as _, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

impl Pane {
    pub(super) fn on_filter_input(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::Change = event {
            let text = input.read(cx).value().to_string();
            if text.is_empty() {
                self.filter_timer = None;
                self.apply_filter("", cx);
            } else {
                let tab = &self.tabs[self.active];
                let tab_id = tab.id;
                let location = tab.history.current().clone();
                let generation = tab.listing.generation();
                self.filter_timer = Some(cx.spawn(async move |pane, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(150))
                        .await;
                    let _ = pane.update(cx, |pane, cx| {
                        pane.filter_timer = None;
                        if !pane.filtering {
                            return;
                        }
                        let Some(active) = pane.tabs.get(pane.active) else {
                            return;
                        };
                        if active.id == tab_id
                            && *active.history.current() == location
                            && active.listing.generation() == generation
                        {
                            pane.apply_filter(&text, cx);
                        }
                    });
                }));
            }
        }
        let _ = window;
    }

    pub(super) fn apply_filter(&mut self, text: &str, cx: &mut Context<Self>) {
        let active = self.active;
        let table = self.tabs[active].table.clone();
        let next_focus = table.update(cx, |table, cx| {
            let current = table.selected_row();
            let next = table.delegate_mut().set_filter_preserving(text, current);
            cx.notify();
            next
        });
        self.sync_table_focus(active, next_focus, cx);
        self.reload_stale(cx);
        cx.emit(PaneEvent::SelectionChanged);
        cx.notify();
    }

    /// Shows the filter bar and puts the cursor in it.
    pub fn open_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rows_in_front() {
            return;
        }
        self.filtering = true;
        // Show the filter the tab in front has (none after navigating).
        let filter = self.tabs[self.active]
            .table
            .read(cx)
            .delegate()
            .filter()
            .to_string();
        let input = self.filter_input.clone();
        input.update(cx, |input, cx| {
            input.set_value(filter, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Hides the filter bar and shows every row again.
    pub(super) fn close_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filtering = false;
        self.filter_timer = None;
        self.filter_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.apply_filter("", cx);
        self.focus(window, cx);
    }

    pub(super) fn render_filter(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        let text = self.filter_input.read(cx).value().to_string();
        let remote = matches!(tab.history.current(), Location::Objects { .. });
        let more = tab.listing.has_more();
        let id = tab.id;
        h_flex()
            .w_full()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .w(rems(14.))
                    .flex_shrink_0()
                    .child(Input::new(&self.filter_input).small()),
            )
            .child(div().flex_1())
            .when(more && !tab.listing.is_busy(), |this| {
                this.child(
                    Button::new(self.id("load-all"))
                        .ghost()
                        .xsmall()
                        .label(t!("filter.load_all").into_owned())
                        .on_click(cx.listener(move |pane, _, _, cx| pane.load_all(id, cx))),
                )
            })
            .when(remote && !text.trim().is_empty(), |this| {
                let location = tab.history.current().clone();
                let query = text.trim().to_string();
                this.child(
                    Button::new(self.id("search"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Search)
                        .label(t!("filter.search_below").into_owned())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PaneEvent::SearchRequested(location.clone(), query.clone()));
                        })),
                )
            })
            .child(
                Button::new(self.id("close-filter"))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip(t!("filter.close").into_owned())
                    .on_click(cx.listener(|pane, _, window, cx| pane.close_filter(window, cx))),
            )
    }

    pub(super) fn on_path_input(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => {
                let text = input.read(cx).value();
                match self.location().resolve_path_text(&text) {
                    Some(location) => {
                        self.open(location, cx);
                        self.focus(window, cx);
                    }
                    None => {
                        self.editing_path = false;
                        self.focus(window, cx);
                        cx.notify();
                    }
                }
            }
            InputEvent::Blur => {
                self.editing_path = false;
                cx.notify();
            }
            _ => {}
        }
    }

    pub(super) fn edit_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.location().path_text();
        self.path_input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        self.editing_path = true;
        cx.notify();
    }

    /// Focuses the location / address bar for editing (`Cmd/Ctrl+L`).
    pub fn focus_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.front_editor.is_some() {
            return;
        }
        self.edit_path(window, cx);
    }
}
