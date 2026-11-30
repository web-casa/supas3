// SPDX-License-Identifier: AGPL-3.0-or-later
//! One side of the workspace: a set of tabs, each showing a location.

use crate::app_state::{AppBackend, Connections};
use crate::entries_table::{DraggedEntries, EntriesDelegate, RowAction, RowCommand};
use crate::error_details::ErrorDetails;
use crate::listing::Entry;
use crate::listing::{is_expired_listing, is_too_large_to_sort, Listing, LoadState, Page, Sort};
use crate::location::{collapse, CrumbSlot, History, Location};
use crate::places::{is_memorable, PaneLayout, Places};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    StyledExt as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::collections::VecDeque;

/// Programmatic `TableState` selection events initiated by `Pane` itself so
/// the `TableEvent` subscriber ignores them without disturbing user selection
/// or pending reload restoration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedTableEvent {
    SelectRow(usize),
    ClearSelection,
}

/// Whether folders can be created here: on this computer or in a bucket.
pub fn can_hold_folders(location: &Location) -> bool {
    matches!(location, Location::Local(_) | Location::Objects { .. })
}

/// How many breadcrumb slots a pane shows before collapsing middle ancestors
/// into a dropdown menu (root + ellipsis + parent + current).
const MAX_CRUMBS: usize = 4;

/// What a pane asks the workspace to do. Copying needs the other pane, and
/// deleting needs a confirmation, so neither is carried out here.
pub enum PaneEvent {
    /// The user started working in this pane.
    Activated,
    /// Copy these rows, read from the given location, to the other pane.
    CopyRequested(DraggedEntries),
    /// Delete these rows, read from the given location.
    DeleteRequested(DraggedEntries),
    /// Put these rows' addresses on the clipboard, or their plain web
    /// addresses when `public`.
    AddressesRequested { rows: DraggedEntries, public: bool },
    /// Generate presigned links for multiple selected remote files.
    ShareManyRequested(DraggedEntries),
    /// Batch edit tags or properties for multiple selected remote files.
    BatchPropertiesRequested(DraggedEntries),
    /// Files were dragged in from outside the application onto `target`.
    FilesDropped {
        paths: Vec<std::path::PathBuf>,
        target: Location,
    },
    /// Rows were dragged in from a pane onto `target`; `moving` is `true` when
    /// they are to be moved.
    EntriesDropped {
        dragged: DraggedEntries,
        target: Location,
        moving: bool,
    },
    /// Move these rows, read from the given location, to the other pane.
    MoveRequested(DraggedEntries),
    /// Do something with this one row of the given location.
    RowActionRequested(RowAction, Location, Entry),
    /// Sync the local folder this pane shows to the other pane.
    SyncRequested(Location),
    /// Import web addresses into this location of a bucket.
    ImportRequested(Location),
    /// Open a native file/folder picker to upload directly into this bucket location.
    UploadRequested {
        location: Location,
        directories: bool,
    },
    /// Make a bucket in this connection.
    NewBucketRequested(String),
    /// Sign in (or re-authenticate) with AWS SSO for this connection.
    SsoLoginRequested(String),
    /// Edit this connection to enter missing credentials.
    EditConnectionRequested(String),
    /// Re-probe connection credential states from the backend and reload this
    /// connection's panes (used when retrying from a MissingCredentials view).
    RefreshConnectionRequested(String),
    /// Backend reported missing credentials during a listing request; refresh
    /// the cached connection states so sidebar, jobs, and forms stay in sync.
    CredentialsMissingDetected,
    /// The tabs or what they show changed; the layout is worth saving.
    Moved,
    /// Create a folder in the location shown.
    NewFolderRequested(Location),
    /// Something the user should know that is not an error of this pane.
    Notice(String),
    /// Search for names containing this text under the location, at any
    /// depth.
    SearchRequested(Location, String),
    /// The selected or marked rows, or the rows loaded, changed.
    SelectionChanged,
}

struct PaneTab {
    /// Stable for the tab's lifetime; keys its elements and async answers.
    id: u64,
    history: History,
    listing: Listing,
    /// Something changed what this location holds while the tab could not
    /// be reloaded; it is reloaded as soon as that is safe.
    stale: bool,
    /// How the rows are ordered; kept when the tab moves elsewhere.
    sort: Sort,
    /// Keep loading pages until the location is complete.
    load_all: bool,
    /// The location last listed here. Reloading it keeps the table in
    /// place instead of showing the first-load spinner.
    listed: Option<Location>,
    table: Entity<TableState<EntriesDelegate>>,
    /// FIFO queue of programmatic `TableState` selection updates to ignore in
    /// the `TableEvent` subscriber.
    pending_sync_events: VecDeque<ExpectedTableEvent>,
    _table_events: Subscription,
}

/// A file open for reading or editing in a tab of its own.
struct EditorTab {
    id: u64,
    name: String,
    view: Entity<crate::object_view::ObjectView>,
    _subscriptions: Vec<Subscription>,
}

pub struct Pane {
    /// Distinguishes the two panes' element ids.
    side: &'static str,
    /// The status bar was too narrow for all its commands when last drawn;
    /// the minor ones go into a "More" menu.
    status_narrow: std::rc::Rc<std::cell::Cell<bool>>,
    /// Files open in tabs after the location tabs. They are not part of the
    /// saved layout.
    editors: Vec<EditorTab>,
    /// The editor tab in front, if one is; otherwise the location tab
    /// `active` is.
    front_editor: Option<u64>,
    connections: Entity<Connections>,
    places: Entity<Places>,
    tabs: Vec<PaneTab>,
    active: usize,
    next_tab_id: u64,
    path_input: Entity<InputState>,
    editing_path: bool,
    filter_input: Entity<InputState>,
    /// The filter bar is shown.
    filtering: bool,
    /// Debounces filter keystrokes over large listings, bound to
    /// `(tab_id, location, generation)` so stale timers never cross tabs.
    filter_timer: Option<Task<()>>,
    /// Coalesces automatic reloads during bulk transfers so listings are not
    /// re-fetched every 200 ms.
    refresh_timer: Option<Task<()>>,
    last_auto_refresh: Option<std::time::Instant>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PaneEvent> for Pane {}

impl Pane {
    /// Opens the tabs of `layout`, which must have at least one.
    pub fn new(
        side: &'static str,
        layout: PaneLayout,
        connections: Entity<Connections>,
        places: Entity<Places>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path_input = cx.new(|cx| InputState::new(window, cx));
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("filter.placeholder").into_owned())
        });
        let subscriptions = vec![
            cx.subscribe_in(&path_input, window, Self::on_path_input),
            cx.subscribe_in(&filter_input, window, Self::on_filter_input),
            // Connection names appear in tabs and breadcrumbs; bucket-delete
            // availability also follows connection settings.
            cx.observe(&connections, |pane, _, cx| {
                for index in 0..pane.tabs.len() {
                    pane.sync_state(index, cx);
                }
                cx.notify();
            }),
            // The favorite mark follows changes made anywhere.
            cx.observe(&places, |_, _, cx| cx.notify()),
        ];
        let mut pane = Self {
            side,
            editors: Vec::new(),
            front_editor: None,
            status_narrow: Default::default(),
            connections,
            places,
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 0,
            path_input,
            editing_path: false,
            filter_input,
            filtering: false,
            filter_timer: None,
            refresh_timer: None,
            last_auto_refresh: None,
            _subscriptions: subscriptions,
        };
        for (location, sort) in layout.tabs.into_iter().zip(layout.sorts) {
            pane.add_sorted_tab(location, sort, window, cx);
        }
        pane.active = layout.active.min(pane.tabs.len().saturating_sub(1));
        pane
    }

    /// Orders a tab's rows anew: reloads it from the start in that order.
    fn set_sort(&mut self, tab_id: u64, sort: Sort, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        self.tabs[index].sort = sort;
        self.tabs[index].table.update(cx, |table, cx| {
            table.delegate_mut().set_sort(sort);
            // The column headers show the order.
            table.refresh(cx);
        });
        self.load(tab_id, false, cx);
    }

    /// The names of the rows loaded in the active tab.
    pub fn loaded_names(&self, cx: &App) -> Vec<String> {
        self.tabs[self.active].table.read(cx).delegate().all_names()
    }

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

    /// The tabs as they would be restored.
    pub fn layout(&self) -> PaneLayout {
        PaneLayout {
            tabs: self
                .tabs
                .iter()
                .map(|tab| tab.history.current().clone())
                .collect(),
            active: self.active,
            sorts: self.tabs.iter().map(|tab| tab.sort).collect(),
        }
    }

    /// The location of the active tab.
    pub fn location(&self) -> &Location {
        self.tabs[self.active].history.current()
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

    fn add_sorted_tab(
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

    /// An element id that is unique across both panes.
    fn id(&self, name: &str) -> ElementId {
        SharedString::from(format!("{}-{name}", self.side)).into()
    }

    fn consume_sync_event(&mut self, index: usize, event: ExpectedTableEvent) -> bool {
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
    fn sync_table_focus(&mut self, index: usize, focus: Option<usize>, cx: &mut Context<Self>) {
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

    fn on_table_event(&mut self, tab_id: u64, event: &TableEvent, cx: &mut Context<Self>) {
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

    fn on_row_command(&mut self, tab_id: u64, command: RowCommand, cx: &mut Context<Self>) {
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

    /// The rows a toolbar or keyboard action applies to, with where they are:
    /// the marked rows, or the selected row when nothing is marked.
    /// Whether the location's rows are what the keyboard acts on: not while
    /// a file is in front or the path is being typed.
    fn rows_in_front(&self) -> bool {
        self.front_editor.is_none() && !self.editing_path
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
    fn close_editor(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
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

    fn remove_editor(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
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

    /// What the details panel describes for this pane: the selected rows,
    /// or the location when none is selected.
    pub fn details_subject(&self, cx: &App) -> (Location, crate::details::Subject) {
        // A file in front is what the pane shows.
        if let Some(tab) = self
            .front_editor
            .and_then(|id| self.editors.iter().find(|tab| tab.id == id))
        {
            use crate::object_actions::FileRef;
            let entry = Entry {
                name: tab.name.clone(),
                kind: crate::listing::EntryKind::File,
                size: None,
                modified: None,
                prefix: None,
            };
            match tab.view.read(cx).file().clone() {
                FileRef::Remote(object) => {
                    let parent = object
                        .key
                        .rsplit_once('/')
                        .map(|(parent, _)| format!("{parent}/"))
                        .unwrap_or_default();
                    let source = Location::objects(&object.profile_id, &object.bucket, &parent);
                    return (source, crate::details::Subject::Object { object, entry });
                }
                FileRef::Local(path) => {
                    let source = Location::Local(
                        path.parent()
                            .map(|parent| parent.to_path_buf())
                            .unwrap_or_default(),
                    );
                    return (source, crate::details::Subject::LocalFile { path, entry });
                }
            }
        }
        let rows = self.selection(cx);
        let loaded = self.tabs[self.active]
            .table
            .read(cx)
            .delegate()
            .shown_count()
            .1;
        let subject = crate::details::subject(&rows.source, &rows.entries, loaded);
        (rows.source, subject)
    }

    fn selection(&self, cx: &App) -> DraggedEntries {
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

    /// Whether a change in `changed` can affect what `shown` lists (either
    /// the same folder or a descendant folder created inside it).
    fn location_touches(shown: &Location, changed: &Location) -> bool {
        match (shown, changed) {
            (Location::Local(shown), Location::Local(changed)) => {
                changed == shown || changed.starts_with(shown)
            }
            (
                Location::Objects {
                    profile_id: shown_profile,
                    bucket: shown_bucket,
                    prefix: shown_prefix,
                },
                Location::Objects {
                    profile_id: changed_profile,
                    bucket: changed_bucket,
                    prefix: changed_prefix,
                },
            ) => {
                shown_profile == changed_profile
                    && shown_bucket == changed_bucket
                    && (shown_prefix.is_empty() || changed_prefix.starts_with(shown_prefix))
            }
            (
                Location::Buckets {
                    profile_id: shown_profile,
                },
                Location::Buckets {
                    profile_id: changed_profile,
                },
            ) => shown_profile == changed_profile,
            _ => false,
        }
    }

    /// Notes that what a location holds has changed, and reloads the tabs
    /// showing it. `location` of `None` means any location may have changed.
    /// A tab that is loading or has marked rows is reloaded later, when that
    /// no longer disturbs the user; `now` reloads it regardless, for when the
    /// user's own action has made its rows and marks out of date.
    pub fn location_changed(
        &mut self,
        location: Option<&Location>,
        now: bool,
        cx: &mut Context<Self>,
    ) {
        for tab in &mut self.tabs {
            if location.is_none_or(|changed| tab.history.current() == changed) {
                tab.stale = true;
            }
        }
        if now {
            self.refresh_timer = None;
            let tab = &self.tabs[self.active];
            if tab.stale {
                let id = tab.id;
                self.load(id, true, cx);
                return;
            }
        }
        self.reload_stale(cx);
    }

    /// Marks tabs touched by completed transfers as stale and reloads the
    /// active tab at most once per 1.5 s while a batch is still running, or
    /// immediately once the batch has settled.
    pub fn locations_changed(
        &mut self,
        locations: Option<&[Location]>,
        settled: bool,
        cx: &mut Context<Self>,
    ) {
        for tab in &mut self.tabs {
            let matches = match locations {
                None => true,
                Some(list) => list
                    .iter()
                    .any(|changed| Self::location_touches(tab.history.current(), changed)),
            };
            if matches {
                tab.stale = true;
            }
        }
        let tab = &self.tabs[self.active];
        // A single selected row is restored by EntryId across reloads; only an
        // active multi-row selection defers background refreshes.
        let multi_selected = tab.table.read(cx).delegate().marked_count() > 1;
        if !tab.stale || tab.listing.is_busy() || multi_selected {
            return;
        }
        const COALESCE: std::time::Duration = std::time::Duration::from_millis(1500);
        let due_now = settled
            || self
                .last_auto_refresh
                .is_none_or(|last| last.elapsed() >= COALESCE);
        if due_now {
            self.refresh_timer = None;
            self.last_auto_refresh = Some(std::time::Instant::now());
            self.reload_stale(cx);
        } else if self.refresh_timer.is_none() {
            let wait = self
                .last_auto_refresh
                .map(|last| COALESCE.saturating_sub(last.elapsed()))
                .unwrap_or(COALESCE);
            self.refresh_timer = Some(cx.spawn(async move |pane, cx| {
                cx.background_executor().timer(wait).await;
                let _ = pane.update(cx, |pane, cx| {
                    pane.refresh_timer = None;
                    pane.last_auto_refresh = Some(std::time::Instant::now());
                    pane.reload_stale(cx);
                });
            }));
        }
    }

    /// Reloads the active tab if it is stale and reloading is safe.
    fn reload_stale(&mut self, cx: &mut Context<Self>) {
        let tab = &self.tabs[self.active];
        let multi_selected = tab.table.read(cx).delegate().marked_count() > 1;
        if tab.stale && !tab.listing.is_busy() && !multi_selected {
            let id = tab.id;
            self.load(id, true, cx);
        }
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active];
        if tab.history.go_back() {
            let id = tab.id;
            self.load(id, false, cx);
        }
    }

    fn go_forward(&mut self, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active];
        if tab.history.go_forward() {
            let id = tab.id;
            self.load(id, false, cx);
        }
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if let Some(parent) = self.location().parent() {
            self.open(parent, cx);
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let tab = &self.tabs[self.active];
        if matches!(tab.listing.state(), LoadState::MissingCredentials(_)) {
            if let Some(profile_id) = tab.history.current().profile_id() {
                cx.emit(PaneEvent::RefreshConnectionRequested(
                    profile_id.to_string(),
                ));
                return;
            }
        }
        let id = tab.id;
        self.load(id, true, cx);
    }

    fn open_row(&mut self, tab_id: u64, row: usize, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let tab = &self.tabs[index];
        let current = tab.history.current();
        let Some(entry) = tab.table.read(cx).delegate().entry(row).cloned() else {
            return;
        };
        let Some(target) = crate::entries_table::row_target_location(current, &entry) else {
            // A file: show it.
            let event = PaneEvent::RowActionRequested(RowAction::Open, current.clone(), entry);
            cx.emit(event);
            return;
        };
        self.active = index;
        self.open(target, cx);
    }

    /// Loads a tab's current location from the start.
    fn load(&mut self, tab_id: u64, fresh: bool, cx: &mut Context<Self>) {
        if !fresh {
            cx.emit(PaneEvent::Moved);
        }
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let location = self.tabs[index].history.current().clone();
        // A new location starts unfiltered, and the table drops the filter
        // too; reloading or re-sorting the same one keeps it and preserves the
        // current selection by EntryId.
        let moved = self.tabs[index].table.read(cx).delegate().location() != &location;
        if moved && index == self.active {
            self.filtering = false;
        }
        let snapshot = if moved {
            None
        } else {
            let table = self.tabs[index].table.read(cx);
            table.delegate().snapshot(table.selected_row())
        };
        // Loading every page was asked for the location as it was.
        self.tabs[index].load_all = false;
        self.tabs[index].stale = false;
        if let Some(profile_id) = location.profile_id() {
            if self.connections.read(cx).is_secret_missing(profile_id) {
                if index == self.active {
                    self.filtering = false;
                    self.filter_timer = None;
                }
                self.tabs[index].listing.set_missing_credentials(
                    t!("connection.missing_credentials_body").into_owned(),
                );
                self.tabs[index].listed = None;
                self.tabs[index].table.update(cx, |table, cx| {
                    table.delegate_mut().clear_with_restore(location, None);
                    table.delegate_mut().set_filter_preserving("", None);
                    cx.notify();
                });
                self.sync_table_focus(index, None, cx);
                self.sync_state(index, cx);
                cx.emit(PaneEvent::SelectionChanged);
                cx.notify();
                return;
            }
        }
        let generation = self.tabs[index].listing.begin();
        self.tabs[index].table.update(cx, |table, cx| {
            table.delegate_mut().clear_with_restore(location, snapshot);
            cx.notify();
        });
        self.sync_table_focus(index, None, cx);
        self.sync_state(index, cx);
        self.request(tab_id, generation, None, fresh, cx);
        cx.emit(PaneEvent::SelectionChanged);
        cx.notify();
    }

    fn load_more(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        if let Some((generation, token)) = self.tabs[index].listing.begin_more() {
            self.sync_state(index, cx);
            self.request(tab_id, generation, Some(token), false, cx);
            cx.notify();
        }
    }

    fn request(
        &mut self,
        tab_id: u64,
        generation: u64,
        token: Option<String>,
        fresh: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let location = self.tabs[index].history.current().clone();
        let sort = self.tabs[index].sort;
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            self.finish(
                tab_id,
                generation,
                Err(crate::backend::BackendError::other(message)),
                cx,
            );
            return;
        };
        cx.spawn(async move |pane, cx| {
            let result = requests.list_typed(location, token, fresh, sort).await;
            let _ = pane.update(cx, |pane, cx| pane.finish(tab_id, generation, result, cx));
        })
        .detach();
    }

    fn finish(
        &mut self,
        tab_id: u64,
        generation: u64,
        result: Result<Page, crate::backend::BackendError>,
        cx: &mut Context<Self>,
    ) {
        // The tab may have been closed while the request was running.
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let missing_credentials = result
            .as_ref()
            .err()
            .is_some_and(crate::backend::BackendError::is_missing_credentials);
        if let Err(error) = &result {
            let current = self.tabs[index].listing.generation() == generation;
            // The backend dropped the sorted listing being paged through:
            // start over rather than stop with an error.
            if current
                && *self.tabs[index].listing.state() == LoadState::LoadingMore
                && is_expired_listing(&error.message)
            {
                self.load(tab_id, true, cx);
                return;
            }
            // Too large to read whole: fall back to name order and say so.
            if current
                && is_too_large_to_sort(&error.message)
                && self.tabs[index].sort != Sort::default()
            {
                cx.emit(PaneEvent::Notice(t!("sort.too_large").into_owned()));
                self.set_sort(tab_id, Sort::default(), cx);
                return;
            }
        }
        if result.is_err() && self.tabs[index].listing.generation() == generation {
            self.tabs[index].load_all = false;
        }
        let Some(rows) = self.tabs[index].listing.finish_typed(generation, result) else {
            return;
        };
        if missing_credentials {
            let location = self.tabs[index].history.current().clone();
            if index == self.active {
                self.filtering = false;
                self.filter_timer = None;
            }
            self.tabs[index].listed = None;
            self.tabs[index].table.update(cx, |table, cx| {
                table.delegate_mut().clear_with_restore(location, None);
                table.delegate_mut().set_filter_preserving("", None);
                cx.notify();
            });
            self.sync_table_focus(index, None, cx);
            self.sync_state(index, cx);
            cx.emit(PaneEvent::CredentialsMissingDetected);
            cx.emit(PaneEvent::SelectionChanged);
            cx.notify();
            return;
        }
        self.tabs[index].listed = Some(self.tabs[index].history.current().clone());
        let has_more = self.tabs[index].listing.has_more();
        let (outcome, fallback_focus) = self.tabs[index].table.update(cx, |table, cx| {
            let outcome = table.delegate_mut().append(rows);
            let fallback = if has_more {
                None
            } else {
                table.delegate_mut().finish_restore()
            };
            cx.notify();
            (outcome, fallback)
        });
        if let Some(focus) = outcome.focused_row {
            self.sync_table_focus(index, Some(focus), cx);
        } else if let Some(fallback) = fallback_focus {
            if self.tabs[index].table.read(cx).selected_row().is_none() {
                self.sync_table_focus(index, Some(fallback), cx);
            }
        }
        self.sync_state(index, cx);
        cx.emit(PaneEvent::SelectionChanged);
        if self.tabs[index].load_all {
            if self.tabs[index].listing.has_more() {
                self.load_more(tab_id, cx);
            } else {
                self.tabs[index].load_all = false;
            }
        }
        // A change that arrived while this was loading is picked up now.
        self.reload_stale(cx);
        cx.notify();
    }

    /// Tells a tab's table whether it is loading and whether it may ask for
    /// more rows. Rows are handed over once, when they arrive; they are not
    /// copied again, and column widths the user adjusted are left alone.
    fn sync_state(&mut self, index: usize, cx: &mut Context<Self>) {
        let tab = &self.tabs[index];
        let loading = tab.listing.is_busy();
        let load_more = tab.listing.may_load_more_automatically();
        let allow_bucket_delete = match tab.history.current() {
            Location::Buckets { profile_id } => {
                self.connections.read(cx).get(profile_id).is_none_or(|p| {
                    p.compat.addressing != supas3_core::credentials::Addressing::BucketDomain
                })
            }
            _ => true,
        };
        tab.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.set_state(loading, load_more);
            delegate.set_allow_bucket_delete(allow_bucket_delete);
            cx.notify();
        });
    }

    /// The selected row's menu as a list of buttons: GPUI Kit opens context
    /// menus only from the pointer.
    fn show_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                        list.child(
                            Button::new(("row-menu", index))
                                .ghost()
                                .w_full()
                                .justify_start()
                                .label(label.clone())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    commands(command.clone(), window, cx);
                                }),
                        )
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
    fn table_owns_keyboard(&self, window: &Window, cx: &App) -> bool {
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

    fn select_all_visible(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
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

    fn extend_selection_by(&mut self, delta: isize, cx: &mut Context<Self>) {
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
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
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

    fn on_filter_input(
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

    fn apply_filter(&mut self, text: &str, cx: &mut Context<Self>) {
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

    /// How many rows the tab in front shows, out of how many it loaded.
    #[cfg(test)]
    pub fn shown_count(&self, cx: &App) -> (usize, usize) {
        self.tabs[self.active]
            .table
            .read(cx)
            .delegate()
            .shown_count()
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
    fn close_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filtering = false;
        self.filter_timer = None;
        self.filter_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.apply_filter("", cx);
        self.focus(window, cx);
    }

    /// Loads every remaining page, so the filter covers the whole location.
    fn load_all(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(index) = self.tab_index(tab_id) {
            self.tabs[index].load_all = true;
            self.load_more(tab_id, cx);
        }
    }

    fn render_filter(&self, cx: &mut Context<Self>) -> impl IntoElement {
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

    fn on_path_input(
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

    fn edit_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.location().path_text();
        self.path_input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        self.editing_path = true;
        cx.notify();
    }

    /// What a tab is called: the last step of its location.
    fn tab_label(&self, location: &Location, cx: &App) -> SharedString {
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

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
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

    fn render_navigation(&self, cx: &mut Context<Self>) -> impl IntoElement {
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

    fn render_content(&self, cx: &mut Context<Self>) -> AnyElement {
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

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        let count = tab.listing.count();
        let (text, failed) = match tab.listing.state() {
            LoadState::Idle | LoadState::Loading => (t!("status.loading").into_owned(), false),
            LoadState::LoadingMore => {
                (t!("status.loading_more", count = count).into_owned(), false)
            }
            LoadState::Failed(message) if count > 0 => (
                t!(
                    "status.more_failed",
                    count = count,
                    error = crate::error_details::summary(message)
                )
                .into_owned(),
                true,
            ),
            LoadState::MissingCredentials(_) => (
                t!("connection.missing_credentials_title").into_owned(),
                false,
            ),
            LoadState::Failed(_) => (String::new(), false),
            LoadState::Loaded if tab.listing.has_more() => {
                (t!("status.items_more", count = count).into_owned(), false)
            }
            LoadState::Loaded if count == 1 => (t!("status.items_one").into_owned(), false),
            LoadState::Loaded => (t!("status.items", count = count).into_owned(), false),
        };
        let can_load_more = tab.listing.has_more() && !tab.listing.is_busy();
        // A later page failed: the rows stay, and the error is one click away.
        let more_failure = match tab.listing.state() {
            LoadState::Failed(message) if count > 0 => Some(message.clone()),
            _ => None,
        };
        let marked = tab.table.read(cx).delegate().marked_count();
        let has_selection = !self.selection(cx).entries.is_empty();
        let (shown, loaded) = tab.table.read(cx).delegate().shown_count();
        let filtered = !tab.table.read(cx).delegate().filter().is_empty();
        let is_missing_creds = matches!(tab.listing.state(), LoadState::MissingCredentials(_));
        let (text, show_failed) = if is_missing_creds {
            (text, false)
        } else if marked > 1 || (marked == 1 && !failed && !tab.listing.is_busy()) {
            let total = if filtered { shown } else { count };
            (
                t!("status.marked", marked = marked, count = total).into_owned(),
                false,
            )
        } else if filtered && tab.listing.has_more() {
            (
                t!("filter.partial", shown = shown, loaded = loaded).into_owned(),
                false,
            )
        } else if filtered {
            (
                t!("filter.complete", shown = shown, loaded = loaded).into_owned(),
                false,
            )
        } else {
            (text, failed)
        };
        let is_local = matches!(tab.history.current(), Location::Local(_));
        let narrow = self.status_narrow.get();
        let bucket_list = match tab.history.current() {
            Location::Buckets { profile_id }
                if self.connections.read(cx).get(profile_id).is_none_or(|p| {
                    p.compat.addressing != supas3_core::credentials::Addressing::BucketDomain
                }) =>
            {
                Some(profile_id.clone())
            }
            _ => None,
        };
        let in_bucket = matches!(tab.history.current(), Location::Objects { .. });
        let holds_folders = can_hold_folders(tab.history.current());
        // The arrow points at the other pane.
        let copy_icon = if self.side == "left" {
            IconName::ArrowRight
        } else {
            IconName::ArrowLeft
        };
        // Measured as it is drawn: whether everything fits.
        let measured = self.status_narrow.clone();
        let fits = canvas(
            move |bounds, window, _| {
                let narrow = bounds.size.width < rems(28.).to_pixels(window.rem_size());
                if measured.replace(narrow) != narrow {
                    window.refresh();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        h_flex()
            .relative()
            .child(fits)
            .w_full()
            .h_7()
            .px_3()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .text_xs()
            .text_color(if show_failed {
                cx.theme().danger
            } else {
                cx.theme().muted_foreground
            })
            // The count keeps room for itself; the commands give way.
            .child(div().flex_1().min_w(rems(4.5)).truncate().child(text))
            .when_some(more_failure, |this, error| {
                this.child(
                    Button::new(self.id("failure-details"))
                        .ghost()
                        .xsmall()
                        .label(t!("error.show_details").into_owned())
                        .on_click(move |_, window, cx| {
                            let error = error.clone();
                            window.open_dialog(cx, move |dialog, _, _| {
                                dialog
                                    .title(t!("status.more_failed_title").into_owned())
                                    .on_ok(|_, _, _| false)
                                    .child(ErrorDetails::new("more-failed", error.clone()))
                            });
                        }),
                )
            })
            .when(can_load_more, |this| {
                let id = tab.id;
                this.child(
                    Button::new(self.id("load-more"))
                        .ghost()
                        .xsmall()
                        .label(t!("action.load_more").into_owned())
                        .on_click(cx.listener(move |pane, _, _, cx| pane.load_more(id, cx))),
                )
            })
            .when(holds_folders && !narrow, |this| {
                this.child(
                    Button::new(self.id("new-folder"))
                        .ghost()
                        .xsmall()
                        .icon(Icon::default().path("icons/folder-plus.svg"))
                        .tooltip(t!("action.new_folder_ellipsis").into_owned())
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let location = pane.location().clone();
                            cx.emit(PaneEvent::NewFolderRequested(location));
                        })),
                )
            })
            .when_some(
                bucket_list.clone().filter(|_| !narrow),
                |this, profile_id| {
                    this.child(
                        Button::new(self.id("new-bucket"))
                            .ghost()
                            .xsmall()
                            .label(t!("bucket.new_ellipsis").into_owned())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(PaneEvent::NewBucketRequested(profile_id.clone()));
                            })),
                    )
                },
            )
            .when(in_bucket && !narrow, |this| {
                let pane = cx.weak_entity();
                this.child(
                    Button::new(self.id("upload"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::ArrowUp)
                        .label(t!("upload.button").into_owned())
                        .dropdown_menu(move |menu, _, _| {
                            let emit = |directories: bool| {
                                let pane = pane.clone();
                                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                    let _ = pane.update(cx, |pane, cx| {
                                        cx.emit(PaneEvent::UploadRequested {
                                            location: pane.location().clone(),
                                            directories,
                                        });
                                    });
                                }
                            };
                            menu.item(
                                PopupMenuItem::new(t!("upload.files").into_owned())
                                    .on_click(emit(false)),
                            )
                            .item(
                                PopupMenuItem::new(t!("upload.folder").into_owned())
                                    .on_click(emit(true)),
                            )
                        }),
                )
                .child(
                    Button::new(self.id("import"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Globe)
                        .tooltip(t!("import.button").into_owned())
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let location = pane.location().clone();
                            cx.emit(PaneEvent::ImportRequested(location));
                        })),
                )
            })
            .when(is_local && !narrow, |this| {
                this.child(
                    Button::new(self.id("sync"))
                        .ghost()
                        .xsmall()
                        .label(t!("action.sync_ellipsis").into_owned())
                        .tooltip(t!("sync.button_hint").into_owned())
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let location = pane.location().clone();
                            cx.emit(PaneEvent::SyncRequested(location));
                        })),
                )
            })
            .child(
                Button::new(self.id("copy"))
                    .xsmall()
                    .icon(copy_icon)
                    .label(t!("action.copy_to_other").into_owned())
                    .disabled(!has_selection)
                    .on_click(cx.listener(|pane, _, _, cx| {
                        let rows = pane.selection(cx);
                        cx.emit(PaneEvent::CopyRequested(rows));
                    })),
            )
            .when(!narrow, |this| {
                this.child(
                    Button::new(self.id("delete"))
                        .ghost()
                        .xsmall()
                        .label(t!("action.delete_ellipsis").into_owned())
                        .disabled(!has_selection)
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let rows = pane.selection(cx);
                            cx.emit(PaneEvent::DeleteRequested(rows));
                        })),
                )
            })
            .when(narrow, |this| {
                let pane = cx.weak_entity();
                this.child(
                    Button::new(self.id("status-more"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Ellipsis)
                        .tooltip(t!("details.more").into_owned())
                        .dropdown_menu(move |menu, _, _| {
                            let emit = |make: fn(&Pane, &App) -> Option<PaneEvent>| {
                                let pane = pane.clone();
                                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                    let _ = pane.update(cx, |pane, cx| {
                                        if let Some(event) = make(pane, cx) {
                                            cx.emit(event);
                                        }
                                    });
                                }
                            };
                            menu.when(holds_folders, |menu| {
                                menu.item(
                                    PopupMenuItem::new(
                                        t!("action.new_folder_ellipsis").into_owned(),
                                    )
                                    .on_click(emit(
                                        |pane, _| {
                                            Some(PaneEvent::NewFolderRequested(
                                                pane.location().clone(),
                                            ))
                                        },
                                    )),
                                )
                            })
                            .when(bucket_list.is_some(), |menu| {
                                menu.item(
                                    PopupMenuItem::new(t!("bucket.new_ellipsis").into_owned())
                                        .on_click(emit(|pane, _| match pane.location() {
                                            Location::Buckets { profile_id } => Some(
                                                PaneEvent::NewBucketRequested(profile_id.clone()),
                                            ),
                                            _ => None,
                                        })),
                                )
                            })
                            .when(in_bucket, |menu| {
                                menu.item(
                                    PopupMenuItem::new(t!("upload.files").into_owned()).on_click(
                                        emit(|pane, _| {
                                            Some(PaneEvent::UploadRequested {
                                                location: pane.location().clone(),
                                                directories: false,
                                            })
                                        }),
                                    ),
                                )
                                .item(
                                    PopupMenuItem::new(t!("upload.folder").into_owned()).on_click(
                                        emit(|pane, _| {
                                            Some(PaneEvent::UploadRequested {
                                                location: pane.location().clone(),
                                                directories: true,
                                            })
                                        }),
                                    ),
                                )
                                .item(
                                    PopupMenuItem::new(t!("import.button").into_owned()).on_click(
                                        emit(|pane, _| {
                                            Some(PaneEvent::ImportRequested(
                                                pane.location().clone(),
                                            ))
                                        }),
                                    ),
                                )
                            })
                            .when(is_local, |menu| {
                                menu.item(
                                    PopupMenuItem::new(t!("action.sync_ellipsis").into_owned())
                                        .on_click(emit(|pane, _| {
                                            Some(PaneEvent::SyncRequested(pane.location().clone()))
                                        })),
                                )
                            })
                            .separator()
                            .item(
                                PopupMenuItem::new(t!("action.delete_ellipsis").into_owned())
                                    .disabled(!has_selection)
                                    .on_click(emit(|pane, cx| {
                                        Some(PaneEvent::DeleteRequested(pane.selection(cx)))
                                    })),
                            )
                        }),
                )
            })
    }
}

impl Render for Pane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_w_0()
            .bg(cx.theme().background)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(PaneEvent::Activated)),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(
                |pane, _: &gpui_kit::component::input::SelectAll, window, cx| {
                    if !pane.select_all_visible(window, cx) {
                        cx.propagate();
                    }
                },
            ))
            // Dropping onto a pane copies into the location it shows.
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .drag_over::<DraggedEntries>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .on_drop(cx.listener(|pane, paths: &ExternalPaths, _, cx| {
                let target = pane.location().clone();
                cx.emit(PaneEvent::Activated);
                cx.emit(PaneEvent::FilesDropped {
                    paths: paths.paths().to_vec(),
                    target,
                });
            }))
            .on_drop(cx.listener(|pane, dragged: &DraggedEntries, window, cx| {
                let target = pane.location().clone();
                let moving = crate::entries_table::drag_moves(&window.modifiers());
                cx.emit(PaneEvent::Activated);
                cx.emit(PaneEvent::EntriesDropped {
                    dragged: dragged.clone(),
                    target,
                    moving,
                });
            }))
            .child(self.render_tabs(cx))
            .map(|this| {
                let front = self
                    .front_editor
                    .and_then(|id| self.editors.iter().find(|tab| tab.id == id));
                match front {
                    Some(tab) => this.child(div().flex_1().min_h_0().child(tab.view.clone())),
                    None => this
                        .child(self.render_navigation(cx))
                        .when(self.filtering, |this| this.child(self.render_filter(cx)))
                        .child(div().flex_1().min_h_0().child(self.render_content(cx)))
                        .child(self.render_status(cx)),
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{Pane, PaneEvent};
    use crate::app_state::Connections;
    use crate::entries_table::RowAction;
    use crate::listing::{Entry, EntryKind, Page};
    use crate::location::Location;
    use crate::places::{PaneLayout, Places};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        px, size, AnyWindowHandle, AppContext as _, Bounds, Entity, Modifiers, MouseButton,
        MouseDownEvent, MouseUpEvent, Point, TestAppContext, WindowBounds, WindowOptions,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    fn entry(name: &str, kind: EntryKind) -> Entry {
        Entry {
            name: name.into(),
            kind,
            size: (kind == EntryKind::File).then_some(42),
            modified: None,
            prefix: (kind == EntryKind::Folder).then(|| format!("{name}/")),
        }
    }

    fn open_pane_with_rows(
        cx: &mut TestAppContext,
        location: Location,
        rows: Vec<Entry>,
    ) -> (AnyWindowHandle, Entity<Pane>, Rc<RefCell<Vec<String>>>) {
        cx.update(gpui_kit::init);
        let log: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let log_sub = log.clone();
        let (window, pane) = cx.update(|cx| {
            let connections = cx.new(|_| Connections::default());
            let places = cx.new(|_| Places::default());
            let layout = PaneLayout {
                tabs: vec![location.clone()],
                active: 0,
                sorts: vec![Default::default()],
            };
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(720.), px(460.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let pane = cx.new(|cx| Pane::new("left", layout, connections, places, window, cx));
                cx.subscribe(&pane, move |_, event: &PaneEvent, _| {
                    if let PaneEvent::RowActionRequested(RowAction::Open, _, entry) = event {
                        log_sub.borrow_mut().push(format!("open:{}", entry.name));
                    }
                })
                .detach();
                pane
            })
            .expect("open pane window")
        });
        cx.run_until_parked();
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                let tab = &mut pane.tabs[0];
                let generation = tab.listing.begin();
                let tab_id = tab.id;
                pane.finish(
                    tab_id,
                    generation,
                    Ok(Page {
                        entries: rows,
                        next_token: None,
                    }),
                    cx,
                );
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        (window, pane, log)
    }

    fn click_row_with_modifiers(
        window: &mut gpui_kit::Window,
        row: usize,
        modifiers: Modifiers,
        cx: &mut gpui_kit::App,
    ) {
        let pos = window.find(("row", row)).bounds().center();
        window.dispatch_event(
            gpui_kit::PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: pos,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            gpui_kit::PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: pos,
                modifiers,
                click_count: 1,
            }),
            cx,
        );
    }

    fn selected_names(cx: &mut TestAppContext, pane: &Entity<Pane>) -> Vec<String> {
        cx.update(|cx| {
            pane.read(cx)
                .selection(cx)
                .entries
                .iter()
                .map(|e| e.name.clone())
                .collect()
        })
    }

    fn focused_row(cx: &mut TestAppContext, pane: &Entity<Pane>) -> Option<usize> {
        cx.update(|cx| pane.read(cx).tabs[0].table.read(cx).selected_row())
    }

    #[gpui_kit::test]
    async fn desktop_multi_selection_interaction_matrix(cx: &mut TestAppContext) {
        let loc = Location::objects("p1", "bucket", "");
        let rows = vec![
            entry("a.txt", EntryKind::File),
            entry("b.txt", EntryKind::File),
            entry("c.txt", EntryKind::File),
            entry("d.txt", EntryKind::File),
            entry("e.txt", EntryKind::File),
        ];
        let (window, pane, log) = open_pane_with_rows(cx, loc, rows);

        let secondary = cx.read(Modifiers::secondary_key);

        // 1. Plain click selects only row 1.
        cx.update_window(window, |_, window, cx| {
            click_row_with_modifiers(window, 1, Modifiers::none(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["b.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(1));

        // 2. Cmd/Ctrl+Click adds row 3.
        cx.update_window(window, |_, window, cx| {
            click_row_with_modifiers(window, 3, secondary, cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["b.txt", "d.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(3));

        // 3. Cmd/Ctrl+Click on currently focused row 3 removes it and relocates focus to row 1.
        cx.update_window(window, |_, window, cx| {
            click_row_with_modifiers(window, 3, secondary, cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["b.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(1));

        // 4. Shift+Click extends from anchor 1 to 4, then shrinks to 2.
        cx.update_window(window, |_, window, cx| {
            click_row_with_modifiers(window, 4, Modifiers::shift(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            selected_names(cx, &pane),
            ["b.txt", "c.txt", "d.txt", "e.txt"]
        );
        assert_eq!(focused_row(cx, &pane), Some(4));

        cx.update_window(window, |_, window, cx| {
            click_row_with_modifiers(window, 2, Modifiers::shift(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["b.txt", "c.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(2));

        // 5. Right-click on already-selected row 1 preserves multi-selection {1, 2}.
        cx.update_window(window, |_, window, cx| {
            window.right_click(("row", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["b.txt", "c.txt"]);

        // Dismiss the context menu before right-clicking another row.
        cx.update_window(window, |_, window, cx| {
            window.press("escape", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        // 6. Right-click on unselected row 4 switches selection to {4}.
        cx.update_window(window, |_, window, cx| {
            window.right_click(("row", 4usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["e.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(4));

        // Dismiss the context menu before keyboard tests.
        cx.update_window(window, |_, window, cx| {
            window.press("escape", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        // 7. Shift+Up / Shift+Down extends and shrinks keyboard range from anchor 4.
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| pane.focus(window, cx));
            window.press("shift-up", cx);
            window.press("shift-up", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["c.txt", "d.txt", "e.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(2));

        cx.update_window(window, |_, window, cx| {
            window.press("shift-down", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["d.txt", "e.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(3));

        // 8. Space toggles focused row 3 off cleanly (focus moves to remaining row 4).
        cx.update_window(window, |_, window, cx| {
            window.press("space", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["e.txt"]);
        assert_eq!(focused_row(cx, &pane), Some(4));

        // 9. MARK checkbox toggles row 0 without clearing row 4.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(("mark", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["a.txt", "e.txt"]);

        // 10. Cmd/Ctrl+A selects visible rows only when filtered, and never
        //     intercepts Cmd/Ctrl+A while editing the filter input.
        cx.update(|cx| {
            pane.update(cx, |pane, cx| pane.apply_filter("a", cx));
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.focus(window, cx));
            window.press("secondary-a", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["a.txt"]);

        // Clear filter and verify Cmd/Ctrl+A selects all 5 visible rows.
        cx.update(|cx| {
            pane.update(cx, |pane, cx| pane.apply_filter("", cx));
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            pane.update(cx, |pane, cx| pane.focus(window, cx));
            window.press("secondary-a", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            selected_names(cx, &pane),
            ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]
        );

        // When filter input is focused, secondary-a stays inside the Input
        // and does not change the table's selection.
        cx.update_window(window, |_, window, cx| {
            click_row_with_modifiers(window, 0, Modifiers::none(), cx);
            pane.update(cx, |pane, cx| pane.open_filter(window, cx));
            window.render_frame(cx);
            window.press("secondary-a", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(selected_names(cx, &pane), ["a.txt"]);

        // 11. Double-clicking a file row opens it cleanly.
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| pane.close_filter(window, cx));
            window.render_frame(cx);
            window.double_click(("row", 2usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(log.borrow().as_slice(), ["open:c.txt"]);
    }

    #[gpui_kit::test]
    async fn row_level_drop_targets_folders_and_buckets_without_double_firing_parent(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{ExternalPaths, FileDropEvent};
        use std::path::PathBuf;

        let root_loc = Location::objects("p1", "bucket-a", "dir/");
        let rows = vec![
            Entry {
                name: "sub".into(),
                kind: EntryKind::Folder,
                size: None,
                modified: None,
                prefix: Some("dir/sub/".into()),
            },
            entry("readme.txt", EntryKind::File),
        ];

        cx.update(gpui_kit::init);
        let drops: Rc<RefCell<Vec<(String, Location)>>> = Rc::new(RefCell::new(Vec::new()));
        let drops_sub = drops.clone();
        let (window, pane) = cx.update(|cx| {
            let connections = cx.new(|_| Connections::default());
            let places = cx.new(|_| Places::default());
            let layout = PaneLayout {
                tabs: vec![root_loc.clone()],
                active: 0,
                sorts: vec![Default::default()],
            };
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(720.), px(460.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let pane = cx.new(|cx| Pane::new("left", layout, connections, places, window, cx));
                cx.subscribe(&pane, move |_, event: &PaneEvent, _| match event {
                    PaneEvent::EntriesDropped {
                        dragged, target, ..
                    } => {
                        let names = dragged
                            .entries
                            .iter()
                            .map(|e| e.name.as_str())
                            .collect::<Vec<_>>()
                            .join(",");
                        drops_sub
                            .borrow_mut()
                            .push((format!("entries:{names}"), target.clone()));
                    }
                    PaneEvent::FilesDropped { paths, target } => {
                        let names = paths
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(",");
                        drops_sub
                            .borrow_mut()
                            .push((format!("files:{names}"), target.clone()));
                    }
                    _ => {}
                })
                .detach();
                pane
            })
            .expect("open pane window")
        });
        cx.run_until_parked();
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                let tab = &mut pane.tabs[0];
                let generation = tab.listing.begin();
                let tab_id = tab.id;
                pane.finish(
                    tab_id,
                    generation,
                    Ok(Page {
                        entries: rows,
                        next_token: None,
                    }),
                    cx,
                );
            });
        });
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();

        // 1. Internal DraggedEntries dragged from file row (1) onto folder row (0):
        //    must emit EntriesDropped ONCE targeting dir/sub/, NOT parent dir/.
        cx.update_window(window, |_, window, cx| {
            window.drag_to(("row", 1usize), ("row", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            drops.borrow().as_slice(),
            [(
                "entries:readme.txt".to_string(),
                Location::objects("p1", "bucket-a", "dir/sub/"),
            )],
            "dropping onto folder row must fire once for the folder, never also parent Pane"
        );
        drops.borrow_mut().clear();

        // 2. ExternalPaths dropped onto folder row (0):
        //    must emit FilesDropped ONCE targeting dir/sub/.
        cx.update_window(window, |_, window, cx| {
            let folder_pos = window.find(("row", 0usize)).bounds().center();
            let paths = ExternalPaths([PathBuf::from("/tmp/hello.txt")].into_iter().collect());
            window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(FileDropEvent::Entered {
                    position: folder_pos,
                    paths,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(FileDropEvent::Submit {
                    position: folder_pos,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            drops.borrow().as_slice(),
            [(
                "files:/tmp/hello.txt".to_string(),
                Location::objects("p1", "bucket-a", "dir/sub/"),
            )],
            "OS file drop onto folder row must fire once for the folder, never also parent Pane"
        );
        drops.borrow_mut().clear();

        // 3. ExternalPaths dropped onto plain file row (1):
        //    plain files are NOT drop targets, so drop falls through to parent Pane (dir/).
        cx.update_window(window, |_, window, cx| {
            let file_pos = window.find(("row", 1usize)).bounds().center();
            let paths = ExternalPaths([PathBuf::from("/tmp/plain.txt")].into_iter().collect());
            window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(FileDropEvent::Entered {
                    position: file_pos,
                    paths,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(FileDropEvent::Submit { position: file_pos }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            drops.borrow().as_slice(),
            [(
                "files:/tmp/plain.txt".to_string(),
                Location::objects("p1", "bucket-a", "dir/"),
            )],
            "dropping onto plain file row must bubble once to parent Pane"
        );
        drops.borrow_mut().clear();

        // 4. Bucket row drop target: switch pane to Buckets list and drop OS file onto bucket row.
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.open(
                    Location::Buckets {
                        profile_id: "p2".into(),
                    },
                    cx,
                );
                let tab = &mut pane.tabs[0];
                let generation = tab.listing.begin();
                let tab_id = tab.id;
                pane.finish(
                    tab_id,
                    generation,
                    Ok(Page {
                        entries: vec![Entry {
                            name: "archive-bucket".into(),
                            kind: EntryKind::Bucket,
                            size: None,
                            modified: None,
                            prefix: None,
                        }],
                        next_token: None,
                    }),
                    cx,
                );
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let bucket_pos = window.find(("row", 0usize)).bounds().center();
            let paths = ExternalPaths([PathBuf::from("/tmp/up.bin")].into_iter().collect());
            window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(FileDropEvent::Entered {
                    position: bucket_pos,
                    paths,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::FileDrop(FileDropEvent::Submit {
                    position: bucket_pos,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            drops.borrow().as_slice(),
            [(
                "files:/tmp/up.bin".to_string(),
                Location::objects("p2", "archive-bucket", ""),
            )],
            "dropping onto bucket row must target bucket root once"
        );
    }

    #[test]
    fn row_target_location_plans_cross_profile_cross_bucket_and_refuses_into_itself() {
        use crate::entries_table::row_target_location;
        use crate::transfer_plan::{plan, Plan, Refusal};

        let src_dir = Location::objects("p1", "b1", "a/");
        let sub_entry = Entry {
            name: "sub".into(),
            kind: EntryKind::Folder,
            size: None,
            modified: None,
            prefix: Some("a/sub/".into()),
        };
        let file_entry = entry("doc.txt", EntryKind::File);
        assert_eq!(row_target_location(&src_dir, &file_entry), None);
        let sub_target = row_target_location(&src_dir, &sub_entry).unwrap();
        assert_eq!(sub_target, Location::objects("p1", "b1", "a/sub/"));

        // Dropping folder `sub` onto itself -> Refusal::IntoItself.
        assert_eq!(
            plan(&src_dir, std::slice::from_ref(&sub_entry), &sub_target),
            Err(Refusal::IntoItself)
        );
        // Dropping file onto subfolder -> Plan::CopyWithin.
        assert!(matches!(
            plan(&src_dir, std::slice::from_ref(&file_entry), &sub_target),
            Ok(Plan::CopyWithin { .. })
        ));
        // Dropping onto bucket row in another connection -> Plan::CopyAcross.
        let other_buckets = Location::Buckets {
            profile_id: "p2".into(),
        };
        let bucket_row = Entry {
            name: "b2".into(),
            kind: EntryKind::Bucket,
            size: None,
            modified: None,
            prefix: None,
        };
        let bucket_target = row_target_location(&other_buckets, &bucket_row).unwrap();
        assert_eq!(bucket_target, Location::objects("p2", "b2", ""));
        assert!(matches!(
            plan(&src_dir, &[file_entry], &bucket_target),
            Ok(Plan::CopyAcross { .. })
        ));
    }

    #[gpui_kit::test]
    async fn breadcrumb_ellipsis_dropdown_navigates_to_hidden_ancestors(cx: &mut TestAppContext) {
        let deep = Location::objects("p1", "archive", "2024/q1/reports/final/");
        let (window, pane, _) = open_pane_with_rows(cx, deep, vec![]);

        // Deep path (6 crumbs: root, archive, 2024, q1, reports, final) renders
        // root + ellipsis gap + parent ("reports") + current ("final").
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find("left-crumbs-gap");
            // Open the ellipsis dropdown menu and navigate to hidden ancestor "2024"
            // (second item in hidden list: [archive, 2024, q1]).
            window.click("left-crumbs-gap", cx);
            window.render_frame(cx);
            window.press("down", cx);
            window.press("down", cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();

        let now = cx.update(|cx| pane.read(cx).location().clone());
        assert_eq!(
            now,
            Location::objects("p1", "archive", "2024/"),
            "selecting hidden ancestor from ellipsis dropdown must navigate directly to it"
        );
    }

    #[gpui_kit::test]
    async fn missing_credentials_pane_renders_recovery_and_emits_edit_request(
        cx: &mut TestAppContext,
    ) {
        use crate::backend::{BackendError, BackendErrorKind};
        use crate::listing::LoadState;
        use supas3_core::credentials::{CredentialType, Profile, SecretState};

        cx.update(|cx| {
            gpui_kit::init(cx);
        });
        let edited: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let edited_sub = edited.clone();

        let mut profile = Profile::new(
            "Imported MinIO".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "http://127.0.0.1:9000".into(),
                access_key_id: "demo-user".into(),
                secret_access_key: String::new(),
            },
            Some("us-east-1".into()),
        );
        profile.id = "p-missing".into();
        profile.credentials_missing = true;

        let connections = cx.update(|cx| {
            let conns = cx.new(|_| Connections::default());
            conns.update(cx, |c, cx| {
                c.set_with_states(vec![(profile.clone(), SecretState::Missing)]);
                cx.notify();
            });
            conns
        });
        let places = cx.update(|cx| cx.new(|_| Places::default()));

        let (window, pane) = cx.update(|cx| {
            let layout = PaneLayout {
                tabs: vec![Location::objects("p-missing", "demo-bucket", "")],
                active: 0,
                sorts: vec![Default::default()],
            };
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(900.), px(600.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let pane = cx.new(|cx| {
                    Pane::new(
                        "left",
                        layout,
                        connections.clone(),
                        places.clone(),
                        window,
                        cx,
                    )
                });
                cx.subscribe(&pane, move |_, event, _| {
                    if let PaneEvent::EditConnectionRequested(id) = event {
                        edited_sub.borrow_mut().push(id.clone());
                    }
                })
                .detach();
                pane
            })
            .expect("open pane window")
        });
        cx.run_until_parked();

        // 1. Opening a connection whose cached SecretState is Missing immediately
        //    enters LoadState::MissingCredentials without hitting the backend.
        let is_missing = cx.update(|cx| {
            matches!(
                pane.read(cx).tabs[0].listing.state(),
                LoadState::MissingCredentials(_)
            )
        });
        assert!(
            is_missing,
            "pane must proactively enter MissingCredentials state"
        );

        // 2. Clicking the primary recovery CTA emits PaneEvent::EditConnectionRequested.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("left-enter-credentials", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(edited.borrow().as_slice(), ["p-missing"]);

        // 3. Even if rows were already populated (e.g. secret became Missing after an overwrite),
        //    receiving a typed MissingCredentials backend error clears stale rows & listed state.
        cx.update(|cx| {
            connections.update(cx, |c, cx| {
                c.set_with_states(vec![(profile.clone(), SecretState::Saved)]);
                cx.notify();
            });
            pane.update(cx, |pane, cx| {
                let tab_id = pane.tabs[0].id;
                let g1 = pane.tabs[0].listing.begin();
                pane.finish(
                    tab_id,
                    g1,
                    Ok(Page {
                        entries: vec![entry("stale.txt", EntryKind::File)],
                        next_token: None,
                    }),
                    cx,
                );
                assert_eq!(pane.tabs[0].table.read(cx).delegate().shown_count().1, 1);
                let g2 = pane.tabs[0].listing.begin();
                pane.finish(
                    tab_id,
                    g2,
                    Err(BackendError {
                        kind: BackendErrorKind::MissingCredentials,
                        message: "missing secret".into(),
                    }),
                    cx,
                );
                assert!(matches!(
                    pane.tabs[0].listing.state(),
                    LoadState::MissingCredentials(_)
                ));
                assert!(pane.tabs[0].listed.is_none());
                assert_eq!(pane.tabs[0].table.read(cx).delegate().shown_count().1, 0);
            });
        });
    }
}
