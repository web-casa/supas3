// SPDX-License-Identifier: AGPL-3.0-or-later
//! Location tabs and open editor tabs lifecycle.

use super::{EditorTab, Pane, PaneEvent, PaneTab};
use crate::entries_table::EntriesDelegate;
use crate::listing::{Listing, Sort};
use crate::location::{History, Location};
use gpui_kit::component::table::{TableEvent, TableState};
use gpui_kit::*;
use std::collections::VecDeque;

impl Pane {
    /// Follows a folder that was renamed: tabs inside it show the same
    /// place under its new name.
    pub fn relocate(&mut self, from: &Location, to: &Location, cx: &mut Context<Self>) {
        let moved: Vec<(u64, Location)> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                crate::places::relocated(tab.history.current(), from, to).map(|new| (tab.id, new))
            })
            .collect();
        for (id, new) in moved {
            if let Some(index) = self.tab_index(id) {
                self.tabs[index].history.visit(new);
                self.load(id, false, cx);
            }
        }
    }

    /// Opens a location in a new tab and shows it.
    pub fn add_tab(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        let sort = self
            .tabs
            .get(self.active)
            .map(|tab| tab.sort)
            .unwrap_or_default();
        self.add_sorted_tab(location, sort, window, cx);
    }

    pub(super) fn add_sorted_tab(
        &mut self,
        location: Location,
        sort: Sort,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let pane = cx.weak_entity();
        let delegate = EntriesDelegate::new(
            window.rem_size(),
            location.clone(),
            move |command, window, cx| {
                // Rows ask while the table is rendering or handling its own
                // event; answer once that has finished.
                let pane = pane.clone();
                window.defer(cx, move |_, cx| {
                    let _ = pane.update(cx, |pane, cx| pane.on_row_command(id, command, cx));
                });
            },
        );
        let mut delegate = delegate;
        delegate.set_sort(sort);
        let table = cx.new(|cx| TableState::new(delegate, window, cx));
        let table_events =
            cx.subscribe_in(&table, window, move |pane, _, event: &TableEvent, _, cx| {
                pane.on_table_event(id, event, cx);
            });
        self.tabs.push(PaneTab {
            id,
            history: History::new(location),
            listing: Listing::default(),
            stale: false,
            sort,
            load_all: false,
            listed: None,
            table,
            pending_sync_events: VecDeque::new(),
            _table_events: table_events,
        });
        self.active = self.tabs.len() - 1;
        self.front_editor = None;
        self.editing_path = false;
        self.load(id, false, cx);
    }

    /// Closes the front editor tab (asking before discarding unsaved edits),
    /// or the active location tab when more than one location tab is open.
    /// Returns `false` when only a single location tab remains.
    pub fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(editor_id) = self.front_editor {
            self.close_editor(editor_id, window, cx);
            return true;
        }
        if self.tabs.len() > 1 {
            let id = self.tabs[self.active].id;
            self.close_tab(id, cx);
            return true;
        }
        false
    }

    /// Closes a tab. The last tab stays: a pane always shows something.
    pub fn close_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.tabs.len() <= 1 {
            return;
        }
        let Some(index) = self.tab_index(id) else {
            return;
        };
        self.tabs.remove(index);
        if self.active > index || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.editing_path = false;
        cx.emit(PaneEvent::Moved);
        cx.emit(PaneEvent::SelectionChanged);
        cx.notify();
    }

    /// Shows a location in the active tab.
    pub fn open(&mut self, location: Location, cx: &mut Context<Self>) {
        // A place opened from elsewhere is shown, not hidden behind a file.
        self.front_editor = None;
        let tab = &mut self.tabs[self.active];
        tab.history.visit(location);
        let id = tab.id;
        self.editing_path = false;
        self.load(id, false, cx);
    }

    /// Whether the pane still shows only what it started with: one tab that
    /// has not been navigated.
    pub fn is_untouched(&self) -> bool {
        self.tabs.len() == 1 && self.tabs[0].history.is_single()
    }

    /// Removes a deleted connection from every tab: tabs showing it go to
    /// `fallback`, and no tab can go Back or Forward into it.
    pub fn leave_profile(&mut self, profile_id: &str, fallback: &Location, cx: &mut Context<Self>) {
        let mut reload = Vec::new();
        for tab in &mut self.tabs {
            let was_showing = tab.history.current().profile_id() == Some(profile_id);
            tab.history.forget_profile(profile_id, fallback);
            if was_showing {
                reload.push(tab.id);
            }
        }
        for id in reload {
            self.load(id, false, cx);
        }
        cx.notify();
    }

    /// Forgets every visit to a place that is `gone`, such as a deleted
    /// bucket; a tab left with nowhere to be shows `fallback`.
    pub fn leave_where(
        &mut self,
        gone: impl Fn(&Location) -> bool,
        fallback: &Location,
        cx: &mut Context<Self>,
    ) {
        let mut reload = Vec::new();
        for tab in &mut self.tabs {
            let was_showing = gone(tab.history.current());
            tab.history.forget_where(&gone, fallback);
            if was_showing {
                reload.push(tab.id);
            }
        }
        for id in reload {
            self.load(id, false, cx);
        }
        cx.notify();
    }

    /// Reloads every tab that shows an edited connection. Rows and paging
    /// tokens fetched with the old settings must not be mixed with the new.
    pub fn reload_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        let affected: Vec<u64> = self
            .tabs
            .iter()
            .filter(|tab| tab.history.current().profile_id() == Some(profile_id))
            .map(|tab| tab.id)
            .collect();
        for id in affected {
            self.load(id, true, cx);
        }
    }

    /// Re-reads translated labels the tables keep, after a language change.
    pub fn refresh_labels(&mut self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            tab.table.update(cx, |table, cx| table.refresh(cx));
        }
        cx.notify();
    }

    /// Puts keyboard focus on the table in front, on its selected row or
    /// the first one.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self
            .front_editor
            .and_then(|id| self.editors.iter().find(|tab| tab.id == id))
        {
            let view = tab.view.clone();
            view.update(cx, |view, cx| view.focus(window, cx));
            return;
        }
        self.editing_path = false;
        let active = self.active;
        let table = self.tabs[active].table.clone();
        let desired = table.update(cx, |table, cx| {
            if table.selected_row().is_some() || table.delegate().shown_count().0 == 0 {
                return None;
            }
            let next = if let Some(&first) = table.delegate().selected_indices().iter().next() {
                Some(first)
            } else {
                table.delegate_mut().select_only(0)
            };
            cx.notify();
            next
        });
        if let Some(row) = desired {
            self.sync_table_focus(active, Some(row), cx);
            cx.emit(PaneEvent::SelectionChanged);
        }
        let handle = table.focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Whether keyboard focus is anywhere in this pane.
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.editors
            .iter()
            .any(|tab| tab.view.read(cx).contains_focus(window, cx))
            || self
                .path_input
                .focus_handle(cx)
                .contains_focused(window, cx)
            || self
                .filter_input
                .focus_handle(cx)
                .contains_focused(window, cx)
            || self
                .tabs
                .iter()
                .any(|tab| tab.table.focus_handle(cx).contains_focused(window, cx))
    }

    /// Opens a file in a new tab in front.
    pub fn open_editor(
        &mut self,
        name: String,
        view: Entity<crate::object_view::ObjectView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::object_view::ObjectViewEvent;
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let subscriptions = vec![
            // The tab shows whether there are unsaved edits.
            cx.observe(&view, |_, _, cx| cx.notify()),
            cx.subscribe_in(&view, window, move |pane, _, event, window, cx| {
                if let ObjectViewEvent::CloseRequested = event {
                    pane.remove_editor(id, window, cx);
                }
            }),
        ];
        self.editors.push(EditorTab {
            id,
            name,
            view: view.clone(),
            _subscriptions: subscriptions,
        });
        self.front_editor = Some(id);
        // The text takes the keyboard once it has loaded.
        window.defer(cx, move |window, cx| {
            view.update(cx, |view, cx| view.focus(window, cx));
        });
        cx.emit(PaneEvent::Activated);
        cx.notify();
    }

    /// Asks the editor tab to close; it asks the user first if edits would
    /// be lost.
    pub(super) fn close_editor(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.editors.iter().find(|tab| tab.id == id) else {
            return;
        };
        let view = tab.view.clone();
        if view.read(cx).holds_work(cx) {
            // The question is asked in the tab; bring it to the front.
            self.front_editor = Some(id);
        }
        view.update(cx, |view, cx| view.close(window, cx));
        cx.notify();
    }

    pub(super) fn remove_editor(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.editors.retain(|tab| tab.id != id);
        if self.front_editor == Some(id) {
            self.front_editor = self.editors.last().map(|tab| tab.id);
            if self.front_editor.is_none() {
                self.focus(window, cx);
            }
        }
        cx.notify();
    }

    /// Every file open in a tab here, with its name.
    pub fn editors(&self) -> Vec<(String, Entity<crate::object_view::ObjectView>)> {
        self.editors
            .iter()
            .map(|tab| (tab.name.clone(), tab.view.clone()))
            .collect()
    }

    /// Closes the tabs of files that `close` picks, unasked: the caller has
    /// made sure nothing is lost.
    pub fn drop_editors(
        &mut self,
        close: impl Fn(&crate::object_view::ObjectView, &App) -> bool,
        cx: &mut Context<Self>,
    ) {
        self.editors.retain(|tab| !close(tab.view.read(cx), cx));
        if self
            .front_editor
            .is_some_and(|id| !self.editors.iter().any(|tab| tab.id == id))
        {
            self.front_editor = None;
        }
        cx.notify();
    }
}
