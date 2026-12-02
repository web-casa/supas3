// SPDX-License-Identifier: AGPL-3.0-or-later
//! Table selection, focus synchronization, keyboard handling, and row menus.

use super::{can_hold_folders, ExpectedTableEvent, Pane, PaneEvent};
use crate::entries_table::{DraggedEntries, RowAction, RowCommand};
use crate::location::Location;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::table::TableEvent;
use gpui_kit::component::{v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::*;

impl Pane {
    pub(super) fn consume_sync_event(&mut self, index: usize, event: ExpectedTableEvent) -> bool {
        let queue = &mut self.tabs[index].pending_sync_events;
        if queue.front().copied() == Some(event) {
            queue.pop_front();
            true
        } else {
            queue.clear();
            false
        }
    }

    /// Synchronizes `TableState`'s focused row without re-triggering user
    /// selection transitions inside [`Self::on_table_event`].
    pub(super) fn sync_table_focus(
        &mut self,
        index: usize,
        focus: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let table = self.tabs[index].table.clone();
        let current = table.read(cx).selected_row();
        if current == focus {
            return;
        }
        let expected = match focus {
            Some(row) => ExpectedTableEvent::SelectRow(row),
            None => ExpectedTableEvent::ClearSelection,
        };
        self.tabs[index].pending_sync_events.push_back(expected);
        table.update(cx, |table, cx| {
            match focus {
                Some(row) => table.set_selected_row(row, cx),
                None => table.clear_selection(cx),
            }
            cx.notify();
        });
    }

    pub(super) fn on_table_event(
        &mut self,
        tab_id: u64,
        event: &TableEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        match event {
            TableEvent::DoubleClickedRow(row) => self.open_row(tab_id, *row, cx),
            TableEvent::RightClickedRow(Some(row)) => {
                let row = *row;
                let table = self.tabs[index].table.clone();
                let switch_focus = table.update(cx, |table, cx| {
                    let result = table.delegate_mut().ensure_right_click_selection(row);
                    cx.notify();
                    result
                });
                if let Some(focus) = switch_focus {
                    self.sync_table_focus(index, focus, cx);
                    // `set_selected_row` inside `sync_table_focus` resets
                    // `TableState::right_clicked_row` to `None`; restore `row`
                    // so `ContextMenu`'s deferred builder opens a non-empty
                    // menu on the first right-click of an unselected row.
                    table.update(cx, |table, cx| {
                        table.set_right_clicked_row(Some(row), cx);
                    });
                    self.reload_stale(cx);
                    cx.emit(PaneEvent::SelectionChanged);
                    cx.notify();
                }
            }
            TableEvent::SelectRow(row) => {
                let row = *row;
                if self.consume_sync_event(index, ExpectedTableEvent::SelectRow(row)) {
                    return;
                }
                let table = self.tabs[index].table.clone();
                let desired = table.update(cx, |table, cx| {
                    let pending = table.delegate_mut().take_pending_row_click(row);
                    let prev_focus = table.delegate().cursor();
                    let desired = match pending {
                        Some(click) if click.click_count >= 2 => {
                            table.delegate_mut().select_only(row)
                        }
                        Some(click) if click.modifiers.shift => table
                            .delegate_mut()
                            .select_range_to(row, click.modifiers.secondary(cx), prev_focus),
                        Some(click) if click.modifiers.secondary(cx) => {
                            table.delegate_mut().toggle_select(row, prev_focus)
                        }
                        _ => table.delegate_mut().select_only(row),
                    };
                    cx.notify();
                    desired
                });
                if desired != Some(row) {
                    self.sync_table_focus(index, desired, cx);
                }
                self.reload_stale(cx);
                cx.emit(PaneEvent::SelectionChanged);
                cx.notify();
            }
            TableEvent::ClearSelection => {
                if self.consume_sync_event(index, ExpectedTableEvent::ClearSelection) {
                    return;
                }
                let table = self.tabs[index].table.clone();
                table.update(cx, |table, cx| {
                    table.delegate_mut().clear_all_selection();
                    cx.notify();
                });
                self.reload_stale(cx);
                cx.emit(PaneEvent::SelectionChanged);
                cx.notify();
            }
            _ => {}
        }
    }

    pub(super) fn on_row_command(
        &mut self,
        tab_id: u64,
        command: RowCommand,
        cx: &mut Context<Self>,
    ) {
        match command {
            RowCommand::LoadMore => self.load_more(tab_id, cx),
            RowCommand::Sort(sort) => self.set_sort(tab_id, sort, cx),
            RowCommand::ToggleMark(row) => {
                let Some(index) = self.tab_index(tab_id) else {
                    return;
                };
                let table = self.tabs[index].table.clone();
                let desired = table.update(cx, |table, cx| {
                    let current = table.selected_row();
                    let next = table.delegate_mut().toggle_select(row, current);
                    cx.notify();
                    next
                });
                self.sync_table_focus(index, desired, cx);
                self.reload_stale(cx);
                cx.emit(PaneEvent::SelectionChanged);
                cx.notify();
            }
            RowCommand::SelectAllVisible(select_all) => {
                let Some(index) = self.tab_index(tab_id) else {
                    return;
                };
                let table = self.tabs[index].table.clone();
                let desired = table.update(cx, |table, cx| {
                    let next = if select_all {
                        let current = table.selected_row();
                        table.delegate_mut().select_all_visible(current)
                    } else {
                        table.delegate_mut().clear_all_selection();
                        None
                    };
                    cx.notify();
                    next
                });
                self.sync_table_focus(index, desired, cx);
                self.reload_stale(cx);
                cx.emit(PaneEvent::SelectionChanged);
                cx.notify();
            }
            RowCommand::Copy(rows) => cx.emit(PaneEvent::CopyRequested(rows)),
            RowCommand::Move(rows) => cx.emit(PaneEvent::MoveRequested(rows)),
            RowCommand::Delete(rows) => cx.emit(PaneEvent::DeleteRequested(rows)),
            RowCommand::CopyAddresses { rows, public } => {
                cx.emit(PaneEvent::AddressesRequested { rows, public })
            }
            RowCommand::ShareMany(rows) => cx.emit(PaneEvent::ShareManyRequested(rows)),
            RowCommand::BatchProperties(rows) => cx.emit(PaneEvent::BatchPropertiesRequested(rows)),
            RowCommand::EntriesDroppedInto {
                dragged,
                target,
                moving,
            } => {
                cx.emit(PaneEvent::Activated);
                cx.emit(PaneEvent::EntriesDropped {
                    dragged,
                    target,
                    moving,
                });
            }
            RowCommand::FilesDroppedInto { paths, target } => {
                cx.emit(PaneEvent::Activated);
                cx.emit(PaneEvent::FilesDropped { paths, target });
            }
            RowCommand::One(action, location, entry) => {
                cx.emit(PaneEvent::RowActionRequested(action, location, entry));
            }
        }
    }

    /// Asks to rename the one selected row.
    pub fn rename_selected(&mut self, cx: &mut Context<Self>) {
        if !self.rows_in_front() || matches!(self.location(), Location::Buckets { .. }) {
            return;
        }
        let rows = self.selection(cx);
        if let [entry] = rows.entries.as_slice() {
            cx.emit(PaneEvent::RowActionRequested(
                RowAction::Rename,
                rows.source.clone(),
                entry.clone(),
            ));
        }
    }

    /// Asks for a new folder in the location shown.
    pub fn new_folder(&mut self, cx: &mut Context<Self>) {
        if !self.rows_in_front() {
            return;
        }
        let location = self.location().clone();
        if can_hold_folders(&location) {
            cx.emit(PaneEvent::NewFolderRequested(location));
        }
    }

    pub fn has_selection(&self, cx: &App) -> bool {
        !self.selection(cx).entries.is_empty()
    }

    pub(super) fn selection(&self, cx: &App) -> DraggedEntries {
        let tab = &self.tabs[self.active];
        let table = tab.table.read(cx);
        let delegate = table.delegate();
        DraggedEntries {
            source: tab.history.current().clone(),
            entries: if delegate.marked_count() > 0 {
                delegate.selection(None)
            } else {
                delegate.selection(table.selected_row())
            },
        }
    }

    /// The selected row's menu as a list of buttons: GPUI Kit opens context
    /// menus only from the pointer.
    pub(super) fn show_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::entries_table::MenuEntry;
        let table = self.tabs[self.active].table.read(cx);
        let Some(row) = table.selected_row() else {
            return;
        };
        let delegate = table.delegate();
        let entries = delegate.menu_entries(row);
        let commands = delegate.commands();
        let name = delegate
            .entry(row)
            .map(|entry| entry.name.clone())
            .unwrap_or_default();
        let width = rems(crate::workspace::FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, cx| {
            let border = cx.theme().border;
            let mut list = v_flex().gap_1();
            for (index, entry) in entries.iter().enumerate() {
                list = match entry {
                    MenuEntry::Separator => list.child(div().h_px().my_1().bg(border)),
                    MenuEntry::Item(label, command) => {
                        let (commands, command) = (commands.clone(), command.clone());
                        let mut button = Button::new(("row-menu", index))
                            .ghost()
                            .w_full()
                            .justify_start()
                            .label(label.clone());
                        if let Some(icon) = command.menu_icon() {
                            button = button.icon(icon);
                        }
                        if command.is_danger() {
                            button = button.text_color(cx.theme().danger);
                        }
                        list.child(button.on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            commands(command.clone(), window, cx);
                        }))
                    }
                };
            }
            dialog
                .title(name.clone())
                .w(width)
                .on_ok(|_, _, _| false)
                .child(list)
        });
    }

    /// Whether the active location's table (rather than a text input or open
    /// editor tab) currently owns keyboard shortcuts like Cmd/Ctrl+A or Space.
    pub(super) fn table_owns_keyboard(&self, window: &Window, cx: &App) -> bool {
        self.rows_in_front()
            && !self
                .path_input
                .focus_handle(cx)
                .contains_focused(window, cx)
            && !self
                .filter_input
                .focus_handle(cx)
                .contains_focused(window, cx)
    }

    pub(super) fn select_all_visible(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if !self.table_owns_keyboard(window, cx) {
            return false;
        }
        let active = self.active;
        let table = self.tabs[active].table.clone();
        let desired = table.update(cx, |table, cx| {
            let current = table.selected_row();
            let next = table.delegate_mut().select_all_visible(current);
            cx.notify();
            next
        });
        self.sync_table_focus(active, desired, cx);
        cx.emit(PaneEvent::SelectionChanged);
        cx.notify();
        true
    }

    pub(super) fn extend_selection_by(&mut self, delta: isize, cx: &mut Context<Self>) {
        let active = self.active;
        let table = self.tabs[active].table.clone();
        let desired = table.update(cx, |table, cx| {
            let shown = table.delegate().shown_count().0;
            if shown == 0 {
                return None;
            }
            let current = table.selected_row().or_else(|| table.delegate().cursor());
            let target = match current {
                Some(row) => {
                    if delta < 0 {
                        row.saturating_sub(delta.unsigned_abs())
                    } else {
                        row.saturating_add(delta as usize).min(shown - 1)
                    }
                }
                None => 0,
            };
            let next = table.delegate_mut().select_range_to(target, false, current);
            cx.notify();
            next
        });
        self.sync_table_focus(active, desired, cx);
        cx.emit(PaneEvent::SelectionChanged);
        cx.notify();
    }

    /// Keyboard navigation for the pane. Keys reach here only when the focused
    /// control (the table, a button) did not use them itself.
    pub(super) fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(PaneEvent::Activated);
        if self.front_editor.is_some() {
            return;
        }
        let keystroke = &event.keystroke;
        let plain = !keystroke.modifiers.modified();
        let shift_only = keystroke.modifiers.shift
            && !keystroke.modifiers.secondary(cx)
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.control;
        let filter_focused = self
            .filter_input
            .focus_handle(cx)
            .contains_focused(window, cx);
        match keystroke.key.as_str() {
            "escape" if self.editing_path => {
                self.editing_path = false;
                self.focus(window, cx);
                cx.notify();
            }
            _ if self.editing_path => return,
            "a" if keystroke.modifiers.secondary(cx)
                && !keystroke.modifiers.shift
                && !keystroke.modifiers.alt
                && !filter_focused =>
            {
                if !self.select_all_visible(window, cx) {
                    return;
                }
            }
            "up" if shift_only && !filter_focused => {
                self.extend_selection_by(-1, cx);
            }
            "down" if shift_only && !filter_focused => {
                self.extend_selection_by(1, cx);
            }
            "enter" if plain => {
                let tab = &self.tabs[self.active];
                if let Some(row) = tab.table.read(cx).selected_row() {
                    self.open_row(tab.id, row, cx);
                }
            }
            "backspace" if plain => self.go_up(cx),
            "backspace"
                if cfg!(target_os = "macos")
                    && keystroke.modifiers.platform
                    && !keystroke.modifiers.shift
                    && !keystroke.modifiers.alt
                    && !keystroke.modifiers.control =>
            {
                let rows = self.selection(cx);
                if !rows.entries.is_empty() {
                    cx.emit(PaneEvent::DeleteRequested(rows));
                }
            }
            // The row menu, from the keyboard.
            "f10" if keystroke.modifiers.shift && !keystroke.modifiers.secondary(cx) => {
                self.show_row_menu(window, cx)
            }
            "menu" | "contextmenu" if plain => self.show_row_menu(window, cx),
            "space" if plain && !filter_focused => {
                let active = self.active;
                let table = self.tabs[active].table.clone();
                let desired = table.update(cx, |table, cx| {
                    let current = table.selected_row();
                    let target = current.or_else(|| table.delegate().cursor());
                    let next = target
                        .map(|row| table.delegate_mut().toggle_select(row, current))
                        .unwrap_or(None);
                    cx.notify();
                    next
                });
                self.sync_table_focus(active, desired, cx);
                self.reload_stale(cx);
                cx.emit(PaneEvent::SelectionChanged);
                cx.notify();
            }
            "delete" if plain => {
                let rows = self.selection(cx);
                if !rows.entries.is_empty() {
                    cx.emit(PaneEvent::DeleteRequested(rows));
                }
            }
            "left" if keystroke.modifiers.alt => self.go_back(cx),
            "[" if cfg!(target_os = "macos")
                && keystroke.modifiers.platform
                && !keystroke.modifiers.shift
                && !keystroke.modifiers.alt
                && !keystroke.modifiers.control =>
            {
                self.go_back(cx)
            }
            "right" if keystroke.modifiers.alt => self.go_forward(cx),
            "]" if cfg!(target_os = "macos")
                && keystroke.modifiers.platform
                && !keystroke.modifiers.shift
                && !keystroke.modifiers.alt
                && !keystroke.modifiers.control =>
            {
                self.go_forward(cx)
            }
            "up" if keystroke.modifiers.alt => self.go_up(cx),
            "up" if cfg!(target_os = "macos")
                && keystroke.modifiers.platform
                && !keystroke.modifiers.shift
                && !keystroke.modifiers.alt
                && !keystroke.modifiers.control =>
            {
                self.go_up(cx)
            }
            "f5" => self.refresh(cx),
            "r" if keystroke.modifiers.secondary(cx)
                && !keystroke.modifiers.shift
                && !keystroke.modifiers.alt =>
            {
                self.refresh(cx)
            }
            "f" if keystroke.modifiers.secondary(cx) && !keystroke.modifiers.shift => {
                self.open_filter(window, cx);
            }
            "escape" if self.filtering => self.close_filter(window, cx),
            "f2" if plain => self.rename_selected(cx),
            "n" if keystroke.modifiers.secondary(cx) && keystroke.modifiers.shift => {
                self.new_folder(cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Asks to copy the marked rows, or the selected one, to the other pane.
    pub fn copy_selection(&mut self, cx: &mut Context<Self>) {
        if !self.rows_in_front() {
            return;
        }
        let rows = self.selection(cx);
        if !rows.entries.is_empty() {
            cx.emit(PaneEvent::CopyRequested(rows));
        }
    }

    /// Asks to move the marked rows, or the selected one, to the other pane.
    pub fn move_selection(&mut self, cx: &mut Context<Self>) {
        if !self.rows_in_front() {
            return;
        }
        let rows = self.selection(cx);
        if !rows.entries.is_empty() {
            cx.emit(PaneEvent::MoveRequested(rows));
        }
    }
}
