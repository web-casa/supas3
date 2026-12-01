// SPDX-License-Identifier: AGPL-3.0-or-later
//! One side of the workspace: a set of tabs, each showing a location.

mod chrome;
mod content;
mod filter;
mod listing;
mod selection;
mod status;
mod tabs;

#[cfg(test)]
mod tests;

use crate::app_state::Connections;
use crate::entries_table::{DraggedEntries, EntriesDelegate, RowAction};
use crate::listing::{Entry, Listing, Sort};
use crate::location::{History, Location};
use crate::places::{PaneLayout, Places};
use gpui_kit::component::input::InputState;
use gpui_kit::component::table::TableState;
use gpui_kit::component::{v_flex, ActiveTheme as _};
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
    pub(super) fn set_sort(&mut self, tab_id: u64, sort: Sort, cx: &mut Context<Self>) {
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

    /// An element id that is unique across both panes.
    pub(super) fn id(&self, name: &str) -> ElementId {
        SharedString::from(format!("{}-{name}", self.side)).into()
    }

    /// The rows a toolbar or keyboard action applies to, with where they are:
    /// the marked rows, or the selected row when nothing is marked.
    /// Whether the location's rows are what the keyboard acts on: not while
    /// a file is in front or the path is being typed.
    pub(super) fn rows_in_front(&self) -> bool {
        self.front_editor.is_none() && !self.editing_path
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

    pub(super) fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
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
