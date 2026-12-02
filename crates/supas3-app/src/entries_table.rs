// SPDX-License-Identifier: AGPL-3.0-or-later
//! The table that shows the contents of one tab.

use crate::listing::{
    format_modified, format_size, matches_filter_lower, Entry, EntryKind, Sort, SortField,
};
use crate::location::Location;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
use gpui_kit::component::{h_flex, ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::collections::{BTreeSet, HashSet};
use std::rc::Rc;

/// Stable identity of a row within its location, used to preserve selection
/// across reloads, sorts, filters, and incremental pagination.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntryId {
    pub kind: EntryKind,
    /// Exact identity key within a location: prefers `entry.prefix` when
    /// `Some` (for remote folders with exact service prefixes), otherwise
    /// `entry.name`.
    pub key: String,
}

impl EntryId {
    pub fn of(entry: &Entry) -> Self {
        Self {
            kind: entry.kind,
            key: entry.prefix.clone().unwrap_or_else(|| entry.name.clone()),
        }
    }
}

/// Captured selection state before reloading the same location, restored as
/// pages arrive unless the user starts a new manual selection first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionSnapshot {
    pub location: Location,
    pub selected: HashSet<EntryId>,
    pub focused: Option<EntryId>,
    pub anchor: Option<EntryId>,
}

/// What `append` matched against a pending [`SelectionSnapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub restored_any: bool,
    pub focused_row: Option<usize>,
}

/// Pointer click metadata captured by `render_tr`'s `on_click` immediately
/// before `TableState::on_row_left_click` emits `TableEvent::SelectRow`.
#[derive(Debug, Clone, Copy)]
pub struct PendingRowClick {
    pub row_ix: usize,
    pub modifiers: Modifiers,
    pub click_count: usize,
}

/// What a row can ask its pane to do. Copy and delete carry the rows and the
/// location they were read from, captured when the user opened the menu: the
/// list may reload before the command is chosen, and a row number would then
/// point at something else.
#[derive(Debug, Clone)]
pub enum RowCommand {
    /// The table scrolled near the end and wants the next page.
    LoadMore,
    /// Toggle a single visible row's selection from the MARK checkbox or cell.
    ToggleMark(usize),
    /// Select or clear every currently visible row from the header checkbox.
    SelectAllVisible(bool),
    /// A column header asked for a different order.
    Sort(Sort),
    /// Copy these rows to the other pane.
    Copy(DraggedEntries),
    /// Move these rows to the other pane.
    Move(DraggedEntries),
    /// Delete these rows.
    Delete(DraggedEntries),
    /// Put the rows' addresses on the clipboard; `public` asks for the
    /// plain web address of each file instead.
    CopyAddresses { rows: DraggedEntries, public: bool },
    /// Generate presigned download links for multiple selected remote files.
    ShareMany(DraggedEntries),
    /// Batch edit tags or properties for multiple selected remote files.
    BatchProperties(DraggedEntries),
    /// Dragged rows were dropped directly onto a folder or bucket row.
    EntriesDroppedInto {
        dragged: DraggedEntries,
        target: Location,
        moving: bool,
    },
    /// OS files were dropped directly onto a folder or bucket row.
    FilesDroppedInto {
        paths: Vec<std::path::PathBuf>,
        target: Location,
    },
    /// Something for one row alone, whatever else is marked.
    One(RowAction, Location, Entry),
}

/// Resolves the destination [`Location`] represented by dropping onto (or
/// opening) `entry` inside `current`. Returns `None` for plain files.
pub fn row_target_location(current: &Location, entry: &Entry) -> Option<Location> {
    if !entry.opens_a_location() {
        return None;
    }
    Some(match (&entry.prefix, current) {
        // A remote folder targets the exact prefix reported by the service.
        (
            Some(prefix),
            Location::Objects {
                profile_id, bucket, ..
            },
        ) => Location::objects(profile_id, bucket, prefix),
        _ => current.child(&entry.name),
    })
}

/// What can be asked for a single row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    /// Show the file, for editing where that is possible.
    Open,
    /// Open the file in the operating system's default application.
    OpenExternal,
    /// Make links to the object.
    Share,
    /// Show the object's version history.
    Versions,
    /// Initiate or extend archive restore (`RestoreObject`).
    RestoreArchive,
    /// Open incomplete multipart uploads manager for a bucket.
    MultipartUploads,
    /// Open storage usage analytics for a bucket or folder.
    StorageStats,
    /// Sync the local folder to the other pane.
    Sync,
    /// Show what the service reports about the object.
    Properties,
    /// Give the file or folder a new name.
    Rename,
    /// Delete the bucket, which must be empty.
    DeleteBucket,
}

impl RowCommand {
    /// Returns a menu icon matching this row command for context menus and keyboard sheets.
    pub fn menu_icon(&self) -> Option<Icon> {
        Some(match self {
            Self::One(RowAction::Open, _, _) => Icon::new(IconName::FolderOpen),
            Self::One(RowAction::OpenExternal, _, _) => Icon::new(IconName::ExternalLink),
            Self::One(RowAction::Share, _, _) | Self::ShareMany(_) => Icon::new(IconName::Globe),
            Self::One(RowAction::Versions, _, _) => Icon::new(IconName::Redo2),
            Self::One(RowAction::RestoreArchive, _, _) => {
                Icon::default().path("icons/snowflake.svg")
            }
            Self::One(RowAction::Properties, _, _) | Self::BatchProperties(_) => {
                Icon::new(IconName::Info)
            }
            Self::One(RowAction::Sync, _, _) => Icon::default().path("icons/folder-sync.svg"),
            Self::One(RowAction::StorageStats, _, _) => Icon::new(IconName::ChartPie),
            Self::One(RowAction::MultipartUploads, _, _) => Icon::new(IconName::Inbox),
            Self::One(RowAction::DeleteBucket, _, _) | Self::Delete(_) => {
                Icon::new(IconName::Delete)
            }
            Self::One(RowAction::Rename, _, _) => return None,
            Self::Copy(_) => Icon::new(IconName::ArrowRight),
            Self::Move(_) => Icon::new(IconName::Replace),
            Self::CopyAddresses { .. } => Icon::new(IconName::Copy),
            Self::Sort(_)
            | Self::LoadMore
            | Self::SelectAllVisible(_)
            | Self::ToggleMark(_)
            | Self::EntriesDroppedInto { .. }
            | Self::FilesDroppedInto { .. } => return None,
        })
    }

    /// Whether this command permanently removes items or buckets.
    pub fn is_danger(&self) -> bool {
        matches!(
            self,
            Self::One(RowAction::DeleteBucket, _, _) | Self::Delete(_)
        )
    }
}

/// Carries a row command to the owning pane.
pub type Commands = Rc<dyn Fn(RowCommand, &mut Window, &mut App)>;

/// Rows taken from a pane, with the location they were in.
#[derive(Debug, Clone)]
pub struct DraggedEntries {
    pub source: Location,
    pub entries: Rc<Vec<Entry>>,
}

/// Whether the keys held turn a drag into a move: Command on macOS, as in
/// the Finder; Shift elsewhere, as in Windows Explorer.
pub fn drag_moves(modifiers: &Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.platform
    } else {
        modifiers.shift
    }
}

/// What follows the pointer while rows are dragged.
struct DragLabel(SharedString);

impl Render for DragLabel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label: SharedString = if drag_moves(&window.modifiers()) {
            t!("drag.move", what = self.0.as_ref()).into_owned().into()
        } else {
            self.0.clone()
        };
        div()
            .px_2()
            .py_1()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .text_color(cx.theme().popover_foreground)
            .text_sm()
            .child(label)
    }
}

/// Rows and loading state for one tab's table. The pane that owns the tab
/// writes them; the table only reads.
pub struct EntriesDelegate {
    /// Every row loaded for the location.
    all: Vec<Entry>,
    /// Indices into `all` for the rows currently shown (those passing
    /// `filter`). Row numbers and marks refer to positions in `visible`, so a
    /// hidden row can never be acted on without duplicating `Entry` structs.
    visible: Vec<usize>,
    /// Text the shown rows' names contain; empty shows every row.
    filter: String,
    /// Pre-lowercased copy of `filter` for fast filtering.
    filter_lower: String,
    /// Selected rows, by visible position.
    marked: BTreeSet<usize>,
    /// Range-selection anchor (visible position) for Shift+Click / Shift+Up/Down.
    anchor: Option<usize>,
    /// Most recently focused visible row, preserved even if deselected so Space
    /// or Shift+Arrow still knows where the cursor is.
    cursor: Option<usize>,
    /// Click metadata captured in `render_tr` right before `TableState`'s row
    /// click listener fires `TableEvent::SelectRow`.
    pending_click: Option<PendingRowClick>,
    /// Pending identity-based restore across a same-location reload or sort.
    pending_restore: Option<SelectionSnapshot>,
    /// The marked rows, built once per change of marks rather than once per
    /// row that is drawn.
    marked_rows: std::cell::RefCell<Option<Rc<Vec<Entry>>>>,
    /// Where the rows are, for dragging them elsewhere.
    location: Location,
    /// Whether bucket rows may offer "Delete bucket…" (disabled for bucket-bound custom domains).
    allow_bucket_delete: bool,
    loading: bool,
    has_more: bool,
    /// The order the rows are in, shown in the column headers.
    sort: Sort,
    /// The window's rem size when the table was created. The table component
    /// sizes columns in pixels, so widths are derived from it to keep them in
    /// proportion to the text.
    rem_size: Pixels,
    commands: Commands,
}

const MARK: usize = 0;
const NAME: usize = 1;
const SIZE: usize = 2;

impl EntriesDelegate {
    pub fn new(
        rem_size: Pixels,
        location: Location,
        commands: impl Fn(RowCommand, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            all: Vec::new(),
            visible: Vec::new(),
            filter: String::new(),
            filter_lower: String::new(),
            marked: BTreeSet::new(),
            anchor: None,
            cursor: None,
            pending_click: None,
            pending_restore: None,
            marked_rows: Default::default(),
            location,
            allow_bucket_delete: true,
            loading: false,
            has_more: false,
            sort: Sort::default(),
            rem_size,
            commands: Rc::new(commands),
        }
    }

    pub fn set_sort(&mut self, sort: Sort) {
        self.sort = sort;
    }

    pub fn set_allow_bucket_delete(&mut self, allow: bool) {
        self.allow_bucket_delete = allow;
    }

    /// How a column header shows the order: arrows on the sorted column.
    fn column_sort(&self, field: SortField) -> ColumnSort {
        if self.sort.field != field {
            ColumnSort::Default
        } else if self.sort.descending {
            ColumnSort::Descending
        } else {
            ColumnSort::Ascending
        }
    }

    /// Where the rows are from.
    pub fn location(&self) -> &Location {
        &self.location
    }

    /// Captures the current selection and focus by stable [`EntryId`] before
    /// reloading or re-sorting the same location. If an earlier paginated
    /// reload snapshot is still pending (user has not manually changed
    /// selection yet), merges it so rapid re-refreshes never lose unreached
    /// selected items from later pages.
    pub fn snapshot(&self, focused_row: Option<usize>) -> Option<SelectionSnapshot> {
        let mut selected: HashSet<EntryId> = self
            .marked
            .iter()
            .filter_map(|&row| self.entry(row).map(EntryId::of))
            .collect();
        let mut focused = focused_row
            .and_then(|row| self.entry(row).map(EntryId::of))
            .or_else(|| {
                self.cursor
                    .filter(|row| self.marked.contains(row))
                    .and_then(|row| self.entry(row).map(EntryId::of))
            });
        let mut anchor = self.anchor.and_then(|row| self.entry(row).map(EntryId::of));
        if let Some(pending) = &self.pending_restore {
            if pending.location == self.location {
                selected.extend(pending.selected.iter().cloned());
                if focused.is_none() {
                    focused = pending.focused.clone();
                }
                if anchor.is_none() {
                    anchor = pending.anchor.clone();
                }
            }
        }
        if selected.is_empty() {
            if let Some(ref id) = focused {
                selected.insert(id.clone());
            } else {
                return None;
            }
        }
        Some(SelectionSnapshot {
            location: self.location.clone(),
            selected,
            focused,
            anchor,
        })
    }

    /// Drops the rows before `location` is loaded. Reloading the same
    /// location keeps the filter; another location starts unfiltered.
    #[cfg(test)]
    pub fn clear(&mut self, location: Location) {
        self.clear_with_restore(location, None);
    }

    /// Drops the rows before `location` is loaded, optionally keeping a
    /// [`SelectionSnapshot`] to restore matching rows as pages arrive.
    pub fn clear_with_restore(&mut self, location: Location, snapshot: Option<SelectionSnapshot>) {
        self.all.clear();
        self.visible.clear();
        if location != self.location {
            self.filter.clear();
            self.filter_lower.clear();
        }
        self.set_marks(BTreeSet::new());
        self.anchor = None;
        self.cursor = None;
        self.pending_click = None;
        self.pending_restore = snapshot.filter(|snap| snap.location == location);
        self.location = location;
    }

    /// Adds the rows of the page that just arrived, restoring any matching
    /// entries from a pending reload snapshot.
    pub fn append(&mut self, entries: Vec<Entry>) -> RestoreOutcome {
        let start = self.all.len();
        let vis_start = self.visible.len();
        self.all.extend(entries);
        for index in start..self.all.len() {
            if matches_filter_lower(&self.all[index], &self.filter_lower) {
                self.visible.push(index);
            }
        }
        let mut outcome = RestoreOutcome::default();
        if let Some(snapshot) = &self.pending_restore {
            if snapshot.location == self.location {
                let mut changed = false;
                for vis_row in vis_start..self.visible.len() {
                    let entry = &self.all[self.visible[vis_row]];
                    let id = EntryId::of(entry);
                    if snapshot.selected.contains(&id) && self.marked.insert(vis_row) {
                        changed = true;
                        outcome.restored_any = true;
                    }
                    if snapshot.anchor.as_ref() == Some(&id) {
                        self.anchor = Some(vis_row);
                    }
                    if snapshot.focused.as_ref() == Some(&id) {
                        self.cursor = Some(vis_row);
                        outcome.focused_row = Some(vis_row);
                    }
                }
                if changed {
                    self.marked_rows.replace(None);
                }
            } else {
                self.pending_restore = None;
            }
        }
        outcome
    }

    /// Called once all pages of a reload have arrived so any unfound entries
    /// are no longer waited for. Returns a fallback focus row if selection was
    /// restored but the previously focused row no longer exists.
    pub fn finish_restore(&mut self) -> Option<usize> {
        let had_pending = self.pending_restore.take().is_some();
        if !had_pending || self.marked.is_empty() {
            return None;
        }
        if self.cursor.is_none_or(|row| !self.marked.contains(&row)) {
            let first = *self.marked.iter().next()?;
            self.cursor = Some(first);
            if self.anchor.is_none() {
                self.anchor = Some(first);
            }
            return Some(first);
        }
        None
    }

    /// Shows only the rows whose names contain `filter`, preserving any
    /// selected rows that remain visible and dropping rows that become hidden.
    /// Returns the new focused visible row (if any).
    pub fn set_filter_preserving(
        &mut self,
        filter: &str,
        focused_row: Option<usize>,
    ) -> Option<usize> {
        if self.filter == filter {
            return focused_row.filter(|&row| row < self.visible.len());
        }
        self.pending_restore = None;
        let prev_selected: HashSet<EntryId> = self
            .marked
            .iter()
            .filter_map(|&row| self.entry(row).map(EntryId::of))
            .collect();
        let prev_focused = focused_row
            .and_then(|row| self.entry(row).map(EntryId::of))
            .or_else(|| {
                self.cursor
                    .filter(|row| self.marked.contains(row))
                    .and_then(|row| self.entry(row).map(EntryId::of))
            });
        let prev_anchor = self.anchor.and_then(|row| self.entry(row).map(EntryId::of));

        self.filter = filter.to_string();
        self.filter_lower = filter.to_lowercase();
        self.visible.clear();
        if self.filter_lower.is_empty() {
            self.visible.extend(0..self.all.len());
        } else {
            self.visible.extend(
                (0..self.all.len())
                    .filter(|&index| matches_filter_lower(&self.all[index], &self.filter_lower)),
            );
        }

        let mut next_marked = BTreeSet::new();
        let mut next_focused = None;
        let mut next_anchor = None;
        for (vis_row, &all_idx) in self.visible.iter().enumerate() {
            let id = EntryId::of(&self.all[all_idx]);
            if prev_selected.contains(&id) {
                next_marked.insert(vis_row);
            }
            if prev_focused.as_ref() == Some(&id) {
                next_focused = Some(vis_row);
            }
            if prev_anchor.as_ref() == Some(&id) {
                next_anchor = Some(vis_row);
            }
        }
        if next_focused.is_none() {
            next_focused = next_marked.iter().next().copied();
        }
        if let Some(focus) = next_focused {
            // Keep focus and selection aligned when a single focused row was
            // still visible after filtering.
            if !prev_selected.is_empty() || prev_focused.is_some() {
                next_marked.insert(focus);
            }
        }
        self.set_marks(next_marked);
        self.cursor = next_focused;
        self.anchor = next_anchor.or(next_focused);
        next_focused
    }

    /// Shows only the rows whose names contain `filter`, preserving selection
    /// for rows that remain visible.
    #[cfg(test)]
    pub fn set_filter(&mut self, filter: &str) {
        self.set_filter_preserving(filter, self.cursor);
    }

    /// The names of every loaded row, shown or not.
    pub fn all_names(&self) -> Vec<String> {
        self.all.iter().map(|entry| entry.name.clone()).collect()
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// How many rows are shown, out of how many loaded.
    pub fn shown_count(&self) -> (usize, usize) {
        (self.visible.len(), self.all.len())
    }

    /// `loading`: a request is in flight. `load_more`: the table may ask for
    /// the next page on its own when it scrolls near the end.
    pub fn set_state(&mut self, loading: bool, load_more: bool) {
        self.loading = loading;
        self.has_more = load_more;
    }

    pub fn entry(&self, row: usize) -> Option<&Entry> {
        self.visible.get(row).and_then(|&index| self.all.get(index))
    }

    pub fn marked_count(&self) -> usize {
        self.marked.len()
    }

    pub fn selected_indices(&self) -> &BTreeSet<usize> {
        &self.marked
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    #[cfg(test)]
    pub fn has_pending_restore(&self) -> bool {
        self.pending_restore.is_some()
    }

    fn set_marks(&mut self, marked: BTreeSet<usize>) {
        self.marked = marked;
        self.marked_rows.replace(None);
    }

    pub fn note_row_click(&mut self, row_ix: usize, event: &ClickEvent) {
        self.pending_click = Some(PendingRowClick {
            row_ix,
            modifiers: event.modifiers(),
            click_count: event.click_count(),
        });
    }

    pub fn take_pending_row_click(&mut self, row_ix: usize) -> Option<PendingRowClick> {
        self.pending_click
            .take()
            .filter(|pending| pending.row_ix == row_ix)
    }

    /// Selects only `row`, resetting anchor and cursor to it.
    pub fn select_only(&mut self, row: usize) -> Option<usize> {
        self.pending_restore = None;
        if row < self.visible.len() {
            let mut marked = BTreeSet::new();
            marked.insert(row);
            self.set_marks(marked);
            self.anchor = Some(row);
            self.cursor = Some(row);
            Some(row)
        } else {
            self.set_marks(BTreeSet::new());
            self.anchor = None;
            self.cursor = None;
            None
        }
    }

    /// Toggles `row` in the selection set (used by Cmd/Ctrl+Click, MARK
    /// checkbox, MARK whitespace click, and Space). Returns the row that
    /// should hold focus afterwards so deselected rows never stay highlighted.
    pub fn toggle_select(&mut self, row: usize, current_focus: Option<usize>) -> Option<usize> {
        self.pending_restore = None;
        if row >= self.visible.len() {
            return current_focus.filter(|r| self.marked.contains(r));
        }
        let mut marked = std::mem::take(&mut self.marked);
        if marked.remove(&row) {
            self.set_marks(marked);
            if self.marked.is_empty() {
                self.anchor = None;
                self.cursor = Some(row);
                None
            } else if current_focus == Some(row)
                || current_focus.is_none_or(|f| !self.marked.contains(&f))
            {
                let next = self
                    .marked
                    .range(row..)
                    .next()
                    .or_else(|| self.marked.range(..row).next_back())
                    .copied();
                self.cursor = next;
                self.anchor = next;
                next
            } else {
                self.cursor = current_focus;
                current_focus
            }
        } else {
            marked.insert(row);
            self.set_marks(marked);
            self.anchor = Some(row);
            self.cursor = Some(row);
            Some(row)
        }
    }

    /// Extends or shrinks a contiguous range selection from the current anchor
    /// to `row`. When `additive` is true (Cmd/Ctrl+Shift+Click), merges the
    /// range into the existing selection; otherwise replaces it.
    pub fn select_range_to(
        &mut self,
        row: usize,
        additive: bool,
        current_focus: Option<usize>,
    ) -> Option<usize> {
        self.pending_restore = None;
        if self.visible.is_empty() || row >= self.visible.len() {
            return current_focus.filter(|r| self.marked.contains(r));
        }
        let last = self.visible.len() - 1;
        let anchor = self
            .anchor
            .or(current_focus)
            .or(self.cursor)
            .unwrap_or(row)
            .min(last);
        self.anchor = Some(anchor);
        self.cursor = Some(row);
        let (start, end) = (anchor.min(row), anchor.max(row));
        if additive {
            let mut marked = std::mem::take(&mut self.marked);
            marked.extend(start..=end);
            self.set_marks(marked);
        } else {
            self.set_marks((start..=end).collect());
        }
        Some(row)
    }

    /// Selects every currently visible row (never hidden filtered-out rows).
    pub fn select_all_visible(&mut self, current_focus: Option<usize>) -> Option<usize> {
        self.pending_restore = None;
        if self.visible.is_empty() {
            self.set_marks(BTreeSet::new());
            self.anchor = None;
            self.cursor = None;
            return None;
        }
        self.set_marks((0..self.visible.len()).collect());
        let focus = current_focus
            .filter(|&row| row < self.visible.len())
            .or_else(|| self.cursor.filter(|&row| row < self.visible.len()))
            .unwrap_or(0);
        self.cursor = Some(focus);
        self.anchor = self
            .anchor
            .filter(|&row| row < self.visible.len())
            .or(Some(focus));
        Some(focus)
    }

    /// Clears every selected row and cancels any pending restore.
    pub fn clear_all_selection(&mut self) {
        self.pending_restore = None;
        self.set_marks(BTreeSet::new());
        self.anchor = None;
    }

    /// Applies desktop right-click selection semantics: if `row` is already in
    /// the selection, preserves the multi-selection and returns `None`;
    /// otherwise switches selection to `row` alone and returns `Some(Some(row))`.
    pub fn ensure_right_click_selection(&mut self, row: usize) -> Option<Option<usize>> {
        if self.marked.contains(&row) {
            return None;
        }
        Some(self.select_only(row))
    }

    #[cfg(test)]
    pub fn toggle_mark(&mut self, row: usize) {
        self.toggle_select(row, self.cursor);
    }

    /// The rows an action applies to: the marked rows when `row` is one of
    /// them or there is no `row`, otherwise `row` alone. So acting on an
    /// unmarked row never silently includes rows marked elsewhere.
    pub fn selection(&self, row: Option<usize>) -> Rc<Vec<Entry>> {
        match row {
            Some(row) if !self.marked.contains(&row) => {
                Rc::new(self.entry(row).cloned().into_iter().collect())
            }
            _ => self
                .marked_rows
                .borrow_mut()
                .get_or_insert_with(|| {
                    Rc::new(
                        self.marked
                            .iter()
                            .filter_map(|row| self.entry(*row).cloned())
                            .collect(),
                    )
                })
                .clone(),
        }
    }

    /// The rows an action on `row` applies to, with where they are.
    fn taken(&self, row: Option<usize>) -> DraggedEntries {
        DraggedEntries {
            source: self.location.clone(),
            entries: self.selection(row),
        }
    }

    fn all_marked(&self) -> bool {
        !self.visible.is_empty() && self.marked.len() == self.visible.len()
    }
}

/// One entry of a row's menu.
#[derive(Debug, Clone)]
pub enum MenuEntry {
    Item(String, RowCommand),
    Separator,
}

impl EntriesDelegate {
    /// What the row menu offers for the row at `row_ix` and whatever else
    /// is marked: the right-click menu shows it, and the keyboard opens it
    /// as a list (Shift+F10 or the Menu key). What it acts on is fixed now,
    /// while the user is looking at it.
    pub fn menu_entries(&self, row_ix: usize) -> Vec<MenuEntry> {
        let taken = self.taken(Some(row_ix));
        let remote = matches!(self.location, Location::Objects { .. });
        let local = matches!(self.location, Location::Local(_));
        let mut entries = Vec::new();
        // Actions for the row under the pointer alone.
        if let Some(entry) = self.entry(row_ix) {
            let mut actions: Vec<(RowAction, &str)> = match entry.kind {
                EntryKind::File if remote => vec![
                    (RowAction::Open, "action.open"),
                    (RowAction::OpenExternal, "action.open_external"),
                    (RowAction::Share, "action.share_ellipsis"),
                    (RowAction::Versions, "action.versions_ellipsis"),
                    (
                        RowAction::RestoreArchive,
                        "action.unfreeze_archive_ellipsis",
                    ),
                    (RowAction::Properties, "action.properties_ellipsis"),
                    (RowAction::Rename, "action.rename_ellipsis"),
                ],
                EntryKind::File => vec![
                    (RowAction::Open, "action.open"),
                    (RowAction::OpenExternal, "action.open_external"),
                    (RowAction::Rename, "action.rename_ellipsis"),
                ],
                EntryKind::Folder if local => vec![
                    (RowAction::Sync, "action.sync_ellipsis"),
                    (RowAction::Rename, "action.rename_ellipsis"),
                ],
                EntryKind::Folder if remote => vec![
                    (RowAction::Sync, "action.sync_ellipsis"),
                    (RowAction::StorageStats, "action.storage_stats_ellipsis"),
                    (RowAction::Rename, "action.rename_ellipsis"),
                ],
                EntryKind::Bucket => {
                    let mut list = vec![
                        (RowAction::MultipartUploads, "action.mpu_ellipsis"),
                        (RowAction::StorageStats, "action.storage_stats_ellipsis"),
                    ];
                    if self.allow_bucket_delete {
                        list.push((RowAction::DeleteBucket, "bucket.delete_ellipsis"));
                    }
                    list
                }
                _ => Vec::new(),
            };
            for (action, label) in actions.drain(..) {
                entries.push(MenuEntry::Item(
                    t!(label).into_owned(),
                    RowCommand::One(action, self.location.clone(), entry.clone()),
                ));
            }
            if !entries.is_empty() {
                entries.push(MenuEntry::Separator);
            }
        }
        if remote
            && taken.entries.len() > 1
            && taken
                .entries
                .iter()
                .any(|entry| entry.kind == EntryKind::File)
        {
            entries.push(MenuEntry::Item(
                t!("action.share_links_ellipsis").into_owned(),
                RowCommand::ShareMany(taken.clone()),
            ));
            entries.push(MenuEntry::Item(
                t!("action.batch_properties_ellipsis").into_owned(),
                RowCommand::BatchProperties(taken.clone()),
            ));
            entries.push(MenuEntry::Separator);
        }
        entries.push(MenuEntry::Item(
            t!("action.copy_to_other").into_owned(),
            RowCommand::Copy(taken.clone()),
        ));
        entries.push(MenuEntry::Item(
            t!("action.move_to_other").into_owned(),
            RowCommand::Move(taken.clone()),
        ));
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::Item(
            t!("action.copy_address").into_owned(),
            RowCommand::CopyAddresses {
                rows: taken.clone(),
                public: false,
            },
        ));
        if remote {
            entries.push(MenuEntry::Item(
                t!("action.copy_public_address").into_owned(),
                RowCommand::CopyAddresses {
                    rows: taken.clone(),
                    public: true,
                },
            ));
        }
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::Item(
            t!("action.delete_ellipsis").into_owned(),
            RowCommand::Delete(taken),
        ));
        entries
    }

    /// Where the menu's commands go, to run one as the menu would.
    pub fn commands(&self) -> Commands {
        self.commands.clone()
    }
}

impl TableDelegate for EntriesDelegate {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, _: &App) -> usize {
        self.visible.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            MARK => Column::new("mark", "")
                .width(self.rem_size * 2.25)
                .p_0()
                .resizable(false)
                .movable(false),
            NAME => Column::new("name", t!("column.name").into_owned())
                .width(self.rem_size * 13.5)
                .sort(self.column_sort(SortField::Name)),
            SIZE => Column::new("size", t!("column.size").into_owned())
                .width(self.rem_size * 5.75)
                .sort(self.column_sort(SortField::Size)),
            _ => Column::new("modified", t!("column.modified").into_owned())
                .width(self.rem_size * 9.75)
                .sort(self.column_sort(SortField::Modified)),
        }
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let field = match col_ix {
            NAME => SortField::Name,
            SIZE => SortField::Size,
            MARK => return,
            _ => SortField::Modified,
        };
        // Clearing the order means the ordinary one: name, ascending.
        let wanted = match sort {
            ColumnSort::Default => Sort::default(),
            ColumnSort::Ascending => Sort {
                field,
                descending: false,
            },
            ColumnSort::Descending => Sort {
                field,
                descending: true,
            },
        };
        (self.commands)(RowCommand::Sort(wanted), window, cx);
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if col_ix == MARK {
            let all = self.all_marked();
            return h_flex()
                .size_full()
                .justify_center()
                .child(
                    Checkbox::new("mark-all")
                        .checked(all)
                        .accessibility_label(t!("select.all").into_owned())
                        .on_change(cx.listener(|table, checked: &bool, window, cx| {
                            cx.stop_propagation();
                            let commands = table.delegate().commands.clone();
                            commands(RowCommand::SelectAllVisible(*checked), window, cx);
                        })),
                )
                .into_any_element();
        }
        let name = self.column(col_ix, cx).name;
        h_flex()
            .size_full()
            .when(col_ix == SIZE, |this| this.justify_end())
            .child(name)
            .into_any_element()
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let row = div().id(("row", row_ix));
        // The table renders filler rows below the last entry; they carry no
        // item and must not start an empty "0 items" drag.
        if row_ix >= self.visible.len() {
            return row;
        }
        let selected = self.marked.contains(&row_ix);
        let selected_bg = if cx.theme().list.active_highlight {
            cx.theme().tokens.table_active
        } else {
            cx.theme().tokens.accent
        };
        let dragged = self.taken(Some(row_ix));
        let label: SharedString = match dragged.entries.as_slice() {
            [only] => only.name.clone().into(),
            many => t!("drag.items", count = many.len()).into_owned().into(),
        };
        let drop_target = self
            .entry(row_ix)
            .and_then(|entry| row_target_location(&self.location, entry));
        row.when(selected, |this| this.bg(selected_bg))
            .on_click(cx.listener(move |table, event: &ClickEvent, _, _| {
                table.delegate_mut().note_row_click(row_ix, event);
            }))
            .on_drag(dragged, move |_, _, _, cx| {
                cx.new(|_| DragLabel(label.clone()))
            })
            .when_some(drop_target, |this, target| {
                let commands_entries = self.commands.clone();
                let commands_files = self.commands.clone();
                let target_entries = target.clone();
                let target_files = target;
                this.drag_over::<DraggedEntries>(|style, _, _, cx| {
                    style
                        .bg(cx.theme().drop_target)
                        .border_1()
                        .border_color(cx.theme().drag_border)
                })
                .drag_over::<ExternalPaths>(|style, _, _, cx| {
                    style
                        .bg(cx.theme().drop_target)
                        .border_1()
                        .border_color(cx.theme().drag_border)
                })
                .on_drop(move |dragged: &DraggedEntries, window, cx| {
                    let moving = drag_moves(&window.modifiers());
                    commands_entries(
                        RowCommand::EntriesDroppedInto {
                            dragged: dragged.clone(),
                            target: target_entries.clone(),
                            moving,
                        },
                        window,
                        cx,
                    );
                })
                .on_drop(move |paths: &ExternalPaths, window, cx| {
                    commands_files(
                        RowCommand::FilesDroppedInto {
                            paths: paths.paths().to_vec(),
                            target: target_files.clone(),
                        },
                        window,
                        cx,
                    );
                })
            })
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let mut menu = menu;
        for entry in self.menu_entries(row_ix) {
            menu = match entry {
                MenuEntry::Separator => menu.separator(),
                MenuEntry::Item(label, command) => {
                    let commands = self.commands.clone();
                    let mut item = PopupMenuItem::new(label);
                    if let Some(icon) = command.menu_icon() {
                        item = item.icon(icon);
                    }
                    if command.is_danger() {
                        item = item.danger();
                    }
                    menu.item(item.on_click(move |_, window, cx| {
                        commands(command.clone(), window, cx);
                    }))
                }
            };
        }
        menu
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(entry) = self.entry(row_ix) else {
            return div().into_any_element();
        };
        match col_ix {
            MARK => h_flex()
                .id(("mark-cell", row_ix))
                .size_full()
                .justify_center()
                .items_center()
                .on_click(cx.listener(move |table, event: &ClickEvent, window, cx| {
                    // Clicking whitespace in the MARK cell toggles the row's
                    // mark without wiping other selected rows or triggering a
                    // row open.
                    cx.stop_propagation();
                    if event.click_count() == 1 {
                        let commands = table.delegate().commands.clone();
                        commands(RowCommand::ToggleMark(row_ix), window, cx);
                    }
                }))
                .child(
                    Checkbox::new(("mark", row_ix))
                        .checked(self.marked.contains(&row_ix))
                        .accessibility_label(
                            t!("select.item", name = entry.name.as_str()).into_owned(),
                        )
                        .on_change(cx.listener(move |table, _: &bool, window, cx| {
                            cx.stop_propagation();
                            let commands = table.delegate().commands.clone();
                            commands(RowCommand::ToggleMark(row_ix), window, cx);
                        })),
                )
                .into_any_element(),
            NAME => {
                let (icon, icon_color) = match entry.kind {
                    EntryKind::Bucket => (IconName::HardDrive, cx.theme().info),
                    EntryKind::Folder => (IconName::Folder, cx.theme().primary),
                    EntryKind::File => (IconName::File, cx.theme().muted_foreground),
                };
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(Icon::new(icon).small().text_color(icon_color))
                    .child(div().truncate().child(entry.name.clone()))
                    .into_any_element()
            }
            // Sizes are compared down the column, so they align on the right.
            SIZE => h_flex()
                .w_full()
                .justify_end()
                .text_xs()
                .font_family(cx.theme().mono_font_family.clone())
                .text_color(cx.theme().muted_foreground)
                .child(entry.size.map(format_size).unwrap_or_default())
                .into_any_element(),
            _ => div()
                .text_xs()
                .font_family(cx.theme().mono_font_family.clone())
                .text_color(cx.theme().muted_foreground)
                .child(
                    entry
                        .modified
                        .as_deref()
                        .map(format_modified)
                        .unwrap_or_default(),
                )
                .into_any_element(),
        }
    }

    fn loading(&self, _: &App) -> bool {
        // The first page replaces the table with a loading state; further
        // pages load while the rows stay visible.
        self.loading && self.visible.is_empty()
    }

    fn has_more(&self, _: &App) -> bool {
        self.has_more
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        (self.commands)(RowCommand::LoadMore, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::EntriesDelegate;
    use crate::listing::{Entry, EntryKind};
    use crate::location::Location;

    fn delegate(names: &[&str]) -> EntriesDelegate {
        let location = Location::Local(std::env::temp_dir());
        let mut delegate = EntriesDelegate::new(gpui_kit::px(16.), location, |_, _, _| {});
        delegate.append(
            names
                .iter()
                .map(|name| Entry {
                    name: name.to_string(),
                    kind: EntryKind::File,
                    size: None,
                    modified: None,
                    prefix: None,
                })
                .collect(),
        );
        delegate
    }

    fn names(entries: std::rc::Rc<Vec<Entry>>) -> Vec<String> {
        entries.iter().map(|entry| entry.name.clone()).collect()
    }

    #[test]
    fn an_action_on_a_marked_row_covers_all_marked_rows() {
        let mut delegate = delegate(&["a", "b", "c"]);
        delegate.toggle_mark(0);
        delegate.toggle_mark(2);
        assert_eq!(delegate.marked_count(), 2);
        assert_eq!(names(delegate.selection(Some(2))), ["a", "c"]);
        assert_eq!(names(delegate.selection(None)), ["a", "c"]);
    }

    #[test]
    fn an_action_on_an_unmarked_row_covers_only_that_row() {
        let mut delegate = delegate(&["a", "b", "c"]);
        delegate.toggle_mark(0);
        assert_eq!(names(delegate.selection(Some(1))), ["b"]);
        assert!(names(delegate.selection(Some(9))).is_empty());
    }

    #[test]
    fn marks_toggle_and_are_dropped_with_the_rows() {
        let mut delegate = delegate(&["a", "b"]);
        delegate.toggle_mark(1);
        delegate.toggle_mark(1);
        delegate.toggle_mark(7);
        assert_eq!(delegate.marked_count(), 0);
        assert!(names(delegate.selection(None)).is_empty());

        delegate.toggle_mark(0);
        delegate.clear(Location::Local(std::env::temp_dir()));
        assert_eq!(delegate.marked_count(), 0);
        assert!(delegate.entry(0).is_none());
    }

    #[test]
    fn rows_taken_for_a_command_do_not_change_when_the_list_does() {
        let mut delegate = delegate(&["a", "b", "c"]);
        delegate.toggle_mark(1);
        let taken = delegate.taken(Some(1));
        let single = delegate.taken(Some(2));

        // The list reloads with different content before the command runs.
        delegate.clear(Location::Local(std::env::temp_dir().join("elsewhere")));
        delegate.append(vec![]);

        assert_eq!(names(taken.entries.clone()), ["b"]);
        assert_eq!(names(single.entries), ["c"]);
        assert_eq!(taken.source, Location::Local(std::env::temp_dir()));
    }

    #[test]
    fn marks_keep_pointing_at_the_same_rows_when_a_page_is_appended() {
        let mut delegate = delegate(&["a", "b"]);
        delegate.toggle_mark(1);
        assert_eq!(names(delegate.selection(None)), ["b"]);
        delegate.append(vec![Entry {
            name: "c".into(),
            kind: EntryKind::File,
            size: None,
            modified: None,
            prefix: None,
        }]);
        delegate.toggle_mark(2);
        assert_eq!(names(delegate.selection(None)), ["b", "c"]);
    }

    #[test]
    fn entry_id_prefers_prefix_and_distinguishes_kinds() {
        use super::EntryId;
        let file = Entry {
            name: "logs".into(),
            kind: EntryKind::File,
            size: Some(12),
            modified: None,
            prefix: None,
        };
        let folder = Entry {
            name: "logs".into(),
            kind: EntryKind::Folder,
            size: None,
            modified: None,
            prefix: Some("logs/".into()),
        };
        let folder_nested = Entry {
            name: "logs".into(),
            kind: EntryKind::Folder,
            size: None,
            modified: None,
            prefix: Some("2026/logs/".into()),
        };
        assert_ne!(EntryId::of(&file), EntryId::of(&folder));
        assert_ne!(EntryId::of(&folder), EntryId::of(&folder_nested));
        assert_eq!(EntryId::of(&folder).key, "logs/");
        assert_eq!(EntryId::of(&folder_nested).key, "2026/logs/");
    }

    #[test]
    fn identity_restore_survives_reorder_pagination_and_manual_cancellation() {
        let loc = Location::objects("p1", "b1", "");
        let mk = |name: &str, kind: EntryKind, prefix: Option<&str>| Entry {
            name: name.into(),
            kind,
            size: None,
            modified: None,
            prefix: prefix.map(str::to_string),
        };
        let mut d = EntriesDelegate::new(gpui_kit::px(16.), loc.clone(), |_, _, _| {});
        d.append(vec![
            mk("alpha", EntryKind::Folder, Some("alpha/")),
            mk("alpha", EntryKind::File, None),
            mk("beta.txt", EntryKind::File, None),
            mk("gamma.txt", EntryKind::File, None),
        ]);
        d.select_only(0);
        d.toggle_select(3, Some(0));
        assert_eq!(
            d.selected_indices().iter().copied().collect::<Vec<_>>(),
            [0, 3]
        );

        // Snapshot and reload same location in reversed order across 2 pages.
        let snap = d.snapshot(Some(3)).expect("snapshot");
        d.clear_with_restore(loc.clone(), Some(snap));
        let p1 = d.append(vec![
            mk("beta.txt", EntryKind::File, None),
            mk("alpha", EntryKind::File, None),
        ]);
        assert!(!p1.restored_any);
        assert_eq!(p1.focused_row, None);

        let p2 = d.append(vec![
            mk("gamma.txt", EntryKind::File, None),
            mk("alpha", EntryKind::Folder, Some("alpha/")),
        ]);
        assert!(p2.restored_any);
        assert_eq!(p2.focused_row, Some(2));
        assert_eq!(
            d.selected_indices().iter().copied().collect::<Vec<_>>(),
            [2, 3]
        );
        assert_eq!(d.finish_restore(), None);

        // If user manually changes selection while page 2 is still pending,
        // pending restore is cancelled and page 2 must not re-select old rows.
        let snap2 = d.snapshot(Some(2)).expect("snapshot2");
        d.clear_with_restore(loc.clone(), Some(snap2));
        d.append(vec![mk("beta.txt", EntryKind::File, None)]);
        assert!(d.has_pending_restore());
        d.select_only(0);
        assert!(!d.has_pending_restore());
        let p2_after_cancel = d.append(vec![
            mk("gamma.txt", EntryKind::File, None),
            mk("alpha", EntryKind::Folder, Some("alpha/")),
        ]);
        assert!(!p2_after_cancel.restored_any);
        assert_eq!(
            d.selected_indices().iter().copied().collect::<Vec<_>>(),
            [0]
        );
    }

    #[test]
    fn filter_preserves_still_visible_selection_and_drops_hidden_rows() {
        let mut d = delegate(&["alpha.txt", "beta.log", "alpine.txt", "gamma.log"]);
        d.select_only(0);
        d.toggle_select(1, Some(0));
        d.toggle_select(2, Some(1));
        assert_eq!(
            names(d.selection(None)),
            ["alpha.txt", "beta.log", "alpine.txt"]
        );

        let focus = d.set_filter_preserving("alp", Some(1));
        // beta.log was hidden, so focus moves to a visible selected row (alpha.txt at 0).
        assert_eq!(focus, Some(0));
        assert_eq!(names(d.selection(None)), ["alpha.txt", "alpine.txt"]);

        // Clearing filter shows all rows again without reviving dropped hidden marks.
        let focus_after_clear = d.set_filter_preserving("", focus);
        assert_eq!(focus_after_clear, Some(0));
        assert_eq!(names(d.selection(None)), ["alpha.txt", "alpine.txt"]);
    }

    #[test]
    fn shift_range_extends_shrinks_and_cmd_toggle_relocates_focus() {
        let mut d = delegate(&["r0", "r1", "r2", "r3", "r4"]);
        assert_eq!(d.select_only(1), Some(1));
        assert_eq!(d.select_range_to(4, false, Some(1)), Some(4));
        assert_eq!(
            d.selected_indices().iter().copied().collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        // Shrink range back towards anchor 1.
        assert_eq!(d.select_range_to(2, false, Some(4)), Some(2));
        assert_eq!(
            d.selected_indices().iter().copied().collect::<Vec<_>>(),
            [1, 2]
        );
        // Reverse range past anchor 1.
        assert_eq!(d.select_range_to(0, false, Some(2)), Some(0));
        assert_eq!(
            d.selected_indices().iter().copied().collect::<Vec<_>>(),
            [0, 1]
        );
        // Cmd/Ctrl+Click on focused row 0 removes it and relocates focus to row 1.
        assert_eq!(d.toggle_select(0, Some(0)), Some(1));
        assert_eq!(
            d.selected_indices().iter().copied().collect::<Vec<_>>(),
            [1]
        );
        // Cmd/Ctrl+Click on last selected row 1 clears focus cleanly.
        assert_eq!(d.toggle_select(1, Some(1)), None);
        assert!(d.selected_indices().is_empty());
        assert_eq!(d.cursor(), Some(1));
    }

    /// Verifies the real GPUI Kit event ordering between `render_tr::on_click`,
    /// `TableState` row selection (`TableEvent::SelectRow` / `DoubleClickedRow`),
    /// `Checkbox::on_change`, `MARK` cell whitespace click isolation, and
    /// `MouseButton::Right` (`TableEvent::RightClickedRow`).
    #[gpui_kit::test]
    async fn headless_table_event_order_and_mark_cell_isolation(cx: &mut gpui_kit::TestAppContext) {
        use super::RowCommand;
        use gpui_kit::component::table::{DataTable, TableEvent, TableState};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{
            div, point, px, size, AppContext as _, Bounds, Context, Entity, IntoElement,
            ParentElement as _, Point, Render, Styled as _, Subscription, Window, WindowBounds,
            WindowOptions,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Host {
            table: Entity<TableState<EntriesDelegate>>,
            _sub: Subscription,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(DataTable::new(&self.table).stripe(false).bordered(false))
            }
        }

        cx.update(gpui_kit::init);
        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(360.)),
                })),
                ..Default::default()
            };
            let events_for_host = events.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    let events_cmd = events_for_host.clone();
                    let mut d = EntriesDelegate::new(
                        window.rem_size(),
                        Location::Local(std::env::temp_dir()),
                        move |cmd, _, _| {
                            if let RowCommand::ToggleMark(r) = cmd {
                                events_cmd.borrow_mut().push(format!("toggle-mark:{r}"));
                            }
                        },
                    );
                    d.append(vec![
                        Entry {
                            name: "alpha.txt".into(),
                            kind: EntryKind::File,
                            size: Some(10),
                            modified: None,
                            prefix: None,
                        },
                        Entry {
                            name: "beta.txt".into(),
                            kind: EntryKind::File,
                            size: Some(20),
                            modified: None,
                            prefix: None,
                        },
                    ]);
                    let table = cx.new(|cx| TableState::new(d, window, cx));
                    let events_sub = events_for_host.clone();
                    let sub =
                        cx.subscribe(
                            &table,
                            move |_, table, event: &TableEvent, cx| match event {
                                TableEvent::SelectRow(row) => {
                                    let had_pending = table
                                        .update(cx, |t, _| {
                                            t.delegate_mut().take_pending_row_click(*row)
                                        })
                                        .is_some();
                                    events_sub
                                        .borrow_mut()
                                        .push(format!("select-row:{row}:pending={had_pending}"));
                                }
                                TableEvent::DoubleClickedRow(row) => {
                                    events_sub.borrow_mut().push(format!("double-click:{row}"));
                                }
                                TableEvent::RightClickedRow(Some(row)) => {
                                    events_sub.borrow_mut().push(format!("right-click:{row}"));
                                }
                                _ => {}
                            },
                        );
                    Host { table, _sub: sub }
                })
            })
            .expect("open test window")
        });

        // 1. Clicking a row's NAME area fires render_tr::on_click BEFORE TableState::SelectRow.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(("row", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            ["select-row:0:pending=true"],
            "render_tr::on_click must populate pending_click before TableEvent::SelectRow fires"
        );
        events.borrow_mut().clear();

        // 2. Clicking the MARK Checkbox fires ToggleMark ONCE and MUST NOT fire row SelectRow.
        cx.update_window(window, |_, window, cx| {
            window.click(("mark", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            ["toggle-mark:1"],
            "Checkbox click must not bubble to row SelectRow or double-toggle via mark-cell"
        );
        events.borrow_mut().clear();

        // 3. Clicking whitespace in the MARK cell (2px from the row's left edge,
        //    outside the centered Checkbox) toggles mark once and MUST NOT bubble
        //    to row SelectRow.
        cx.update_window(window, |_, window, cx| {
            let row_bounds = window.find(("row", 1usize)).bounds();
            let mark_bounds = window.find(("mark", 1usize)).bounds();
            assert!(
                mark_bounds.left() > row_bounds.left() + px(2.),
                "expected whitespace left of centered MARK checkbox"
            );
            let whitespace = point(row_bounds.left() + px(2.), row_bounds.center().y);
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseDown(gpui_kit::MouseDownEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: whitespace,
                    modifiers: gpui_kit::Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseUp(gpui_kit::MouseUpEvent {
                    button: gpui_kit::MouseButton::Left,
                    position: whitespace,
                    modifiers: gpui_kit::Modifiers::none(),
                    click_count: 1,
                }),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            ["toggle-mark:1"],
            "MARK cell whitespace click must toggle mark without firing row SelectRow"
        );
        events.borrow_mut().clear();

        // 4. Double-clicking a row fires SelectRow then DoubleClickedRow cleanly.
        cx.update_window(window, |_, window, cx| {
            window.double_click(("row", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            events.borrow().iter().any(|e| e == "double-click:1"),
            "double-click on row must emit DoubleClickedRow: {:?}",
            events.borrow()
        );
        events.borrow_mut().clear();

        // 5. Right-clicking a row emits RightClickedRow(Some(row)).
        cx.update_window(window, |_, window, cx| {
            window.right_click(("row", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(events.borrow().as_slice(), ["right-click:0"]);
        let _ = host;
    }

    #[test]
    fn menu_entries_offers_batch_actions_only_for_multi_selected_remote_files() {
        use super::{MenuEntry, RowCommand};
        use gpui_kit::px;
        let row = |name: &str, kind: EntryKind| Entry {
            name: name.into(),
            kind,
            size: (kind == EntryKind::File).then_some(10),
            modified: None,
            prefix: None,
        };
        let mut remote =
            EntriesDelegate::new(px(14.), Location::objects("p", "b", "docs/"), |_, _, _| {});
        remote.append(vec![
            row("a.txt", EntryKind::File),
            row("b.txt", EntryKind::File),
            row("sub", EntryKind::Folder),
        ]);
        // Single selection: no batch actions.
        let single_menu = remote.menu_entries(0);
        assert!(!single_menu.iter().any(|m| matches!(
            m,
            MenuEntry::Item(_, RowCommand::ShareMany(_) | RowCommand::BatchProperties(_))
        )));

        // Multi-selecting a file + folder includes ShareMany & BatchProperties.
        remote.toggle_mark(0);
        remote.toggle_mark(2);
        let mixed_menu = remote.menu_entries(0);
        assert!(mixed_menu
            .iter()
            .any(|m| matches!(m, MenuEntry::Item(_, RowCommand::ShareMany(_)))));
        assert!(mixed_menu
            .iter()
            .any(|m| matches!(m, MenuEntry::Item(_, RowCommand::BatchProperties(_)))));

        // Multi-selecting folders only: no batch actions.
        let mut folders_only =
            EntriesDelegate::new(px(14.), Location::objects("p", "b", "docs/"), |_, _, _| {});
        folders_only.append(vec![
            row("sub1", EntryKind::Folder),
            row("sub2", EntryKind::Folder),
        ]);
        folders_only.toggle_mark(0);
        folders_only.toggle_mark(1);
        assert!(!folders_only.menu_entries(0).iter().any(|m| matches!(
            m,
            MenuEntry::Item(_, RowCommand::ShareMany(_) | RowCommand::BatchProperties(_))
        )));

        // Multi-selecting local files: no batch actions.
        let mut local = EntriesDelegate::new(
            px(14.),
            Location::Local(std::path::PathBuf::from("/tmp")),
            |_, _, _| {},
        );
        local.append(vec![
            row("a.txt", EntryKind::File),
            row("b.txt", EntryKind::File),
        ]);
        local.toggle_mark(0);
        local.toggle_mark(1);
        assert!(!local.menu_entries(0).iter().any(|m| matches!(
            m,
            MenuEntry::Item(_, RowCommand::ShareMany(_) | RowCommand::BatchProperties(_))
        )));
    }
}
