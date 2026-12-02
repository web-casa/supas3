// SPDX-License-Identifier: AGPL-3.0-or-later
//! The main window: connections on the side, two panes of tabs beside them.

mod buckets;
mod config_io;
mod connections;
mod details;
mod file_ops;
mod jobs;
mod lifecycle;
mod objects;
mod retries;
mod settings;
mod sidebar;
mod transfers;

#[cfg(test)]
mod tests;

use crate::app_state::{AppBackend, Connections};
use crate::backend::default_config_dir;
use crate::bucket_config_view::BucketConfigKind;
use crate::command_palette::{
    CommandPaletteEvent, CommandPaletteView, PaletteCommand, PaletteContext,
};
use crate::connection_form::ConnectionForm;
use crate::details_view::DetailsPanel;
use crate::entries_table::RowAction;
use crate::jobs_view::JobsView;
use crate::location::Location;
use crate::object_actions::brief_error;
use crate::pane::{can_hold_folders, Pane, PaneEvent};
use crate::places::{Layout, PaneLayout, Places};
use crate::settings::{Appearance, Settings};
use crate::task_center::{TaskCenter, TaskCenterEvent};
use crate::tasks::{EventQueue, TaskState};
use crate::transfer_plan::{plan, plan_drop};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, Theme,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::credentials::Profile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

pub struct Workspace {
    connections: Entity<Connections>,
    /// Favorites, recent places and the saved layout, written to disk on
    /// every change.
    places: Entity<Places>,
    /// Whether the panes were opened from a saved layout, which the first
    /// connection must not replace.
    restored: bool,
    left: Entity<Pane>,
    right: Entity<Pane>,
    task_center: Entity<TaskCenter>,
    details: Entity<DetailsPanel>,
    /// The sidebar takes keyboard focus; the cursor is the row it is on.
    sidebar_focus: FocusHandle,
    sidebar_cursor: usize,
    /// The pane that sidebar choices open in.
    active: Side,
    settings: Settings,
    /// Kept alive while its dialog is open.
    form: Option<Entity<ConnectionForm>>,
    /// Scheduled sync jobs dialog currently open, if any, for live reloads.
    jobs_view: Option<WeakEntity<JobsView>>,
    /// A problem that is not tied to one pane, shown above the panes.
    notice: Option<String>,
    /// Places could not be saved; said once, not on every navigation.
    places_unsaved: bool,
    /// Places changed since the last background write completed.
    places_dirty: bool,
    /// Debounced background writer for `places.json`.
    places_save_task: Option<Task<()>>,
    /// Settings changed since the last write completed (e.g., debounced resize).
    settings_dirty: bool,
    /// Temporary launch-time viewport clamped to fit a smaller display; kept so
    /// the initial `WM_SIZE` callback does not overwrite saved default dimensions.
    clamped_launch_viewport: Option<(u32, u32)>,
    /// Debounced trigger for saving window bounds changes.
    window_bounds_save_task: Option<Task<()>>,
    /// Background writer for `interface.json`.
    settings_save_task: Option<Task<()>>,
    /// Folder renames running as jobs, by job id: where from and where to.
    pending_renames: std::collections::HashMap<String, (Location, Location)>,
    /// Leaving waits for these saves to finish.
    leaving: Option<(Leave, std::collections::HashSet<EntityId>)>,
    /// The window the workspace is in.
    window: AnyWindowHandle,
    /// Which storage failures have been reported: the journal, saved jobs.
    storage_warned: [bool; 2],
    /// What the backend could not write, shown until the app restarts.
    storage_notice: Option<String>,
    /// Moves still running; the panes are reloaded when each ends.
    pending_moves: std::collections::HashSet<String>,
    /// Transfers retried on their own after a network failure, with how
    /// many retries led to each.
    retries: std::collections::HashMap<String, u32>,
    /// The window is too narrow for the full sidebar beside the details
    /// panel; the sidebar shows icons only, whatever the preference.
    sidebar_squeezed: bool,
    /// The user opened the squeezed sidebar anyway; lasts until the window
    /// has room again or the details panel closes. Not saved.
    sidebar_unsqueezed: bool,
    /// Counts connection reloads, so only the latest answer is applied.
    reload_generation: u64,
    /// Profile IDs whose open panes should be reloaded once the latest
    /// connection refresh commits (accumulated across overlapping reloads).
    pending_profile_reloads: std::collections::HashSet<String>,
    /// Names of AWS shared-config profiles that use IAM Identity Center (SSO),
    /// refreshed alongside connection reloads so sidebar rendering stays I/O-free.
    local_sso_profiles: std::collections::HashSet<String>,
    /// Guards asynchronous config export/import picker + preview lifecycles.
    config_io_busy: bool,
    config_io_gen: u64,
    _subscriptions: Vec<Subscription>,
}

/// The folder a local pane starts in.
fn home() -> Location {
    Location::Local(dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/")))
}

actions!(supas3, [FocusNextRegion, FocusPreviousRegion]);

/// How the app is being left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    Quit,
    CloseWindow,
}

/// What the menu and shortcuts ask of the active pane.
#[derive(Debug, Clone, Copy)]
pub enum PaneCommand {
    NewFolder,
    Rename,
    Filter,
    Copy,
    Move,
}

/// Dialog widths in rems: confirmations keep the dialog's own width; a
/// dialog with fields is a form; one with a list or a viewer is wide.
pub(crate) const FORM_WIDTH: f32 = 32.;
pub(crate) const WIDE_WIDTH: f32 = 44.;

/// Where a connection opens: its default bucket when it has one, otherwise
/// its list of buckets.
fn start_of(profile: &Profile) -> Location {
    match &profile.compat.default_bucket {
        Some(bucket) => {
            let prefix = supas3_core::credentials::normalize_default_prefix(
                profile.compat.default_prefix.as_deref(),
            )
            .ok()
            .flatten()
            .unwrap_or_default();
            Location::objects(&profile.id, bucket, &prefix)
        }
        None => Location::Buckets {
            profile_id: profile.id.clone(),
        },
    }
}

impl Workspace {
    pub fn new(
        settings: Settings,
        events: std::sync::Arc<EventQueue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let connections = cx.new(|_| Connections::default());
        let mut saved = default_config_dir()
            .map(|dir| Places::load(&dir))
            .unwrap_or_default();
        let restored = saved.layout.is_some();
        let layout = saved.layout.clone().unwrap_or_default();
        let pane_layout = |pane: &PaneLayout| {
            // A folder on this computer may have gone since the last run.
            let mut pane = pane.usable(&home());
            for tab in &mut pane.tabs {
                if matches!(tab, Location::Local(path) if !path.is_dir()) {
                    *tab = home();
                }
            }
            pane
        };
        let (left_layout, right_layout) = (pane_layout(&layout.left), pane_layout(&layout.right));
        // Keep the layout as opened, so a later save writes it back intact.
        if restored {
            saved.layout = Some(Layout {
                left: left_layout.clone(),
                right: right_layout.clone(),
                left_active: layout.left_active,
            });
        }
        let places = cx.new(|_| saved);
        let left = cx.new(|cx| {
            Pane::new(
                "left",
                left_layout,
                connections.clone(),
                places.clone(),
                window,
                cx,
            )
        });
        let right = cx.new(|cx| {
            Pane::new(
                "right",
                right_layout,
                connections.clone(),
                places.clone(),
                window,
                cx,
            )
        });
        let task_center =
            cx.new(|cx| TaskCenter::new(events, settings.task_panel_height, window, cx));
        let details = cx.new(DetailsPanel::new);
        let subscriptions = vec![
            cx.subscribe_in(&details, window, |workspace, _, event, window, cx| {
                workspace.on_details_event(event, window, cx);
            }),
            cx.subscribe_in(&left, window, |workspace, _, event, window, cx| {
                workspace.on_pane_event(Side::Left, event, window, cx);
            }),
            cx.subscribe_in(&right, window, |workspace, _, event, window, cx| {
                workspace.on_pane_event(Side::Right, event, window, cx);
            }),
            // A finished transfer may have changed what a pane shows.
            cx.subscribe_in(
                &task_center,
                window,
                |workspace, _, event: &TaskCenterEvent, window, cx| match event {
                    TaskCenterEvent::TransfersFinished { locations, settled } => {
                        for pane in [workspace.left.clone(), workspace.right.clone()] {
                            pane.update(cx, |pane, cx| {
                                pane.locations_changed(locations.as_deref(), *settled, cx);
                            });
                        }
                        if workspace.settings.details_open {
                            workspace
                                .details
                                .update(cx, |details, cx| details.reload(cx));
                        }
                    }
                    TaskCenterEvent::StorageFailed(errors) => {
                        workspace.storage_failed(errors, cx);
                    }
                    TaskCenterEvent::JobsUpdated { finished } => {
                        if let Some(view) =
                            workspace.jobs_view.as_ref().and_then(WeakEntity::upgrade)
                        {
                            view.update(cx, |view, cx| view.reload(cx));
                        }
                        for job in finished {
                            let status = job
                                .last_run
                                .as_ref()
                                .map(|run| run.status.as_str())
                                .unwrap_or("Completed");
                            let detail = job
                                .last_run
                                .as_ref()
                                .map(|run| brief_error(&run.message))
                                .unwrap_or_default();
                            let (kind, message) = match status {
                                "Completed" => (
                                    NotificationType::Success,
                                    t!(
                                        "jobs.finished_ok",
                                        name = job.config.name.as_str(),
                                        detail = detail.as_str()
                                    )
                                    .into_owned(),
                                ),
                                "Cancelled" => (
                                    NotificationType::Warning,
                                    t!("jobs.finished_cancelled", name = job.config.name.as_str())
                                        .into_owned(),
                                ),
                                _ => (
                                    NotificationType::Error,
                                    t!(
                                        "jobs.finished_failed",
                                        name = job.config.name.as_str(),
                                        detail = detail.as_str()
                                    )
                                    .into_owned(),
                                ),
                            };
                            Self::notify(kind, message, window, cx);
                        }
                    }
                    TaskCenterEvent::HeightCommitted(height) => {
                        workspace.store_settings(
                            |settings| settings.task_panel_height = Some(*height),
                            window,
                            cx,
                        );
                    }
                    TaskCenterEvent::Ended(ended) => {
                        for (id, state) in ended {
                            if state.is_settled() {
                                workspace.retries.remove(id);
                                crate::auto_retry::forget(id);
                            }
                        }
                        let failed = ended
                            .iter()
                            .filter_map(|(id, state)| match state {
                                TaskState::Failed(message) => Some((id.clone(), message.clone())),
                                _ => None,
                            })
                            .collect();
                        workspace.consider_retries(failed, cx);
                        // Completed moves already triggered a refresh via
                        // `TransfersFinished`; only non-completed ones (partial
                        // moves) need a separate reload here.
                        let partial_move = ended
                            .iter()
                            .filter(|(id, state)| {
                                workspace.pending_moves.remove(id) && *state != TaskState::Completed
                            })
                            .count();
                        let mut needs_reload = partial_move > 0;
                        for (id, state) in ended {
                            if let Some((from, to)) = workspace.pending_renames.remove(id) {
                                // Only a completed rename moves the places; a
                                // partial one leaves the old folder in place.
                                if *state == TaskState::Completed {
                                    workspace.relocate(&from, &to, cx);
                                } else {
                                    // Whatever the outcome, objects may have moved.
                                    needs_reload = true;
                                }
                            }
                        }
                        if needs_reload {
                            for pane in [workspace.left.clone(), workspace.right.clone()] {
                                pane.update(cx, |pane, cx| {
                                    pane.locations_changed(None, true, cx);
                                });
                            }
                        }
                    }
                },
            ),
            cx.observe(&connections, |_, _, cx| cx.notify()),
            // Places are persisted off the UI thread with a short debounce so
            // navigation never blocks on disk fsync.
            cx.observe(&places, |workspace, _, cx| {
                workspace.schedule_places_save(cx);
                cx.notify();
            }),
            cx.observe_window_appearance(window, |workspace, window, cx| {
                if workspace.settings.appearance == Appearance::System {
                    Theme::sync_system_appearance(Some(window), cx);
                }
            }),
            cx.observe_window_bounds(window, |workspace, window, cx| {
                workspace.on_window_bounds_changed(window, cx);
            }),
        ];
        let mut workspace = Self {
            connections,
            places,
            restored,
            left,
            right,
            task_center,
            details,
            sidebar_focus: cx.focus_handle(),
            sidebar_cursor: 0,
            active: if layout.left_active {
                Side::Left
            } else {
                Side::Right
            },
            settings,
            form: None,
            jobs_view: None,
            notice: AppBackend::start_error(cx)
                .map(|error| t!("error.backend_failed", error = error).into_owned()),
            reload_generation: 0,
            pending_profile_reloads: std::collections::HashSet::new(),
            local_sso_profiles: std::collections::HashSet::new(),
            config_io_busy: false,
            config_io_gen: 0,
            places_unsaved: false,
            places_dirty: false,
            places_save_task: None,
            settings_dirty: false,
            clamped_launch_viewport: None,
            window_bounds_save_task: None,
            settings_save_task: None,
            pending_renames: Default::default(),
            pending_moves: Default::default(),
            retries: Default::default(),
            sidebar_squeezed: false,
            sidebar_unsqueezed: false,
            storage_warned: [false; 2],
            leaving: None,
            window: window.window_handle(),
            storage_notice: None,
            _subscriptions: subscriptions,
        };
        workspace.apply_appearance(window, cx);
        workspace.reload_connections(true, cx);
        // Closing the window from its title bar asks about unsaved edits too,
        // and stashes any pending places/window-bounds snapshot before the
        // window tears down so shutdown flushes it reliably.
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let unsaved = this
                .read_with(cx, |workspace, cx| {
                    !workspace.unsaved_editors(cx).is_empty()
                })
                .unwrap_or(false);
            if unsaved {
                let this = this.clone();
                window.defer(cx, move |window, cx| {
                    let _ = this.update(cx, |workspace, cx| {
                        workspace.leave(Leave::CloseWindow, window, cx);
                    });
                });
            } else {
                let pending = this
                    .update(cx, |workspace, cx| {
                        (
                            workspace.take_pending_places(cx),
                            workspace.take_pending_settings(Some(window)),
                        )
                    })
                    .ok();
                if let Some((places, settings)) = pending {
                    crate::stash_pending_flush(cx, places, settings);
                }
            }
            !unsaved
        });
        // The keyboard starts in the active pane.
        let first = workspace.pane(workspace.active).clone();
        window.defer(cx, move |window, cx| {
            first.update(cx, |pane, cx| pane.focus(window, cx));
        });
        workspace
    }

    fn pane(&self, side: Side) -> &Entity<Pane> {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    /// Makes a pane the active one; true if it was not already.
    fn activate(&mut self, side: Side, cx: &mut Context<Self>) -> bool {
        if self.active != side {
            self.active = side;
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Shows a notification in the workspace's window, from where no
    /// window is at hand.
    fn notify_in_window(&self, kind: NotificationType, message: String, cx: &mut Context<Self>) {
        let _ = self.window.update(cx, |_, window, cx| {
            Self::notify(kind, message, window, cx);
        });
    }

    fn other(side: Side) -> Side {
        match side {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }

    fn on_pane_event(
        &mut self,
        side: Side,
        event: &PaneEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A pane whose tabs moved on their own, as after a rename elsewhere,
        // does not become the active one.
        let changed = !matches!(event, PaneEvent::Moved | PaneEvent::SelectionChanged)
            && self.activate(side, cx);
        if changed || (side == self.active && matches!(event, PaneEvent::SelectionChanged)) {
            self.refresh_details(cx);
        }
        match event {
            PaneEvent::Activated => {
                if changed {
                    self.remember_layout(side, cx);
                }
            }
            PaneEvent::Moved => self.remember_layout(side, cx),
            // Each request names the location its rows were read from, which
            // may no longer be what the pane shows.
            PaneEvent::CopyRequested(taken) => {
                let target_side = Self::other(side);
                let target = self.pane(target_side).read(cx).location().clone();
                self.start_copy(plan(&taken.source, &taken.entries, &target), window, cx);
            }
            PaneEvent::AddressesRequested { rows, public } => {
                self.copy_addresses(rows.clone(), *public, window, cx);
            }
            PaneEvent::ShareManyRequested(rows) => {
                self.show_share_many_rows(rows.clone(), window, cx);
            }
            PaneEvent::BatchPropertiesRequested(rows) => {
                self.show_batch_properties_rows(rows.clone(), window, cx);
            }
            PaneEvent::MoveRequested(taken) => {
                let target = self.pane(Self::other(side)).read(cx).location().clone();
                let planned = plan(&taken.source, &taken.entries, &target);
                self.start_move(planned, &taken.source, window, cx);
            }
            PaneEvent::EntriesDropped {
                dragged,
                target,
                moving,
            } => {
                // Dropping rows back where they came from does nothing.
                if dragged.source != *target {
                    let planned = plan(&dragged.source, &dragged.entries, target);
                    if *moving {
                        self.start_move(planned, &dragged.source, window, cx);
                    } else {
                        self.start_copy(planned, window, cx);
                    }
                }
            }
            PaneEvent::FilesDropped { paths, target } => {
                let target = target.clone();
                let paths = paths.clone();
                cx.spawn_in(window, async move |workspace, cx| {
                    let classified = cx
                        .background_executor()
                        .spawn(async move {
                            paths
                                .into_iter()
                                .map(|path| {
                                    let is_dir = path.is_dir();
                                    (path, is_dir)
                                })
                                .collect::<Vec<_>>()
                        })
                        .await;
                    let _ = workspace.update_in(cx, |workspace, window, cx| {
                        workspace.start_copy(plan_drop(classified, &target), window, cx);
                    });
                })
                .detach();
            }
            PaneEvent::DeleteRequested(taken) => {
                self.confirm_delete_rows(&taken.source, &taken.entries, window, cx);
            }
            PaneEvent::SearchRequested(location, query) => {
                self.show_search(side, location.clone(), query.clone(), window, cx);
            }
            PaneEvent::Notice(message) => {
                Self::notify(NotificationType::Info, message.clone(), window, cx);
            }
            PaneEvent::NewFolderRequested(location) => {
                self.show_new_folder(side, location.clone(), window, cx);
            }
            PaneEvent::RowActionRequested(RowAction::Rename, source, entry) => {
                self.show_rename(side, source.clone(), entry.clone(), window, cx);
            }
            PaneEvent::RowActionRequested(RowAction::Sync, source, entry) => {
                self.show_sync(side, source, Some(entry), window, cx);
            }
            PaneEvent::RowActionRequested(
                RowAction::DeleteBucket,
                Location::Buckets { profile_id },
                entry,
            ) => self.confirm_delete_bucket(profile_id.clone(), entry.name.clone(), window, cx),
            PaneEvent::RowActionRequested(
                RowAction::MultipartUploads,
                Location::Buckets { profile_id },
                entry,
            ) => self.show_multipart_uploads(
                profile_id.clone(),
                entry.name.clone(),
                None,
                window,
                cx,
            ),
            PaneEvent::RowActionRequested(
                RowAction::StorageStats,
                Location::Buckets { profile_id },
                entry,
            ) => self.show_storage_stats(
                profile_id.clone(),
                entry.name.clone(),
                String::new(),
                window,
                cx,
            ),
            PaneEvent::RowActionRequested(
                RowAction::StorageStats,
                Location::Objects {
                    profile_id,
                    bucket,
                    prefix,
                },
                entry,
            ) => {
                let folder_prefix = entry.prefix.clone().unwrap_or_else(|| {
                    let mut p = format!("{prefix}{}", entry.name);
                    if !p.ends_with('/') {
                        p.push('/');
                    }
                    p
                });
                self.show_storage_stats(
                    profile_id.clone(),
                    bucket.clone(),
                    folder_prefix,
                    window,
                    cx,
                );
            }
            PaneEvent::RowActionRequested(action, source, entry) => {
                self.show_file(*action, source, entry, window, cx);
            }
            PaneEvent::SyncRequested(source) => self.show_sync(side, source, None, window, cx),
            PaneEvent::ImportRequested(location) => self.show_import(location.clone(), window, cx),
            PaneEvent::UploadRequested {
                location,
                directories,
            } => self.prompt_upload(location.clone(), *directories, window, cx),
            PaneEvent::NewBucketRequested(profile_id) => {
                self.show_create_bucket(side, profile_id.clone(), window, cx)
            }
            PaneEvent::SsoLoginRequested(profile_id) => {
                self.show_sso_login_for_profile(profile_id, window, cx)
            }
            PaneEvent::EditConnectionRequested(profile_id) => {
                self.edit_connection_by_id(profile_id, window, cx)
            }
            PaneEvent::RefreshConnectionRequested(profile_id) => {
                self.reload_connections_and_panes(false, vec![profile_id.clone()], cx)
            }
            PaneEvent::CredentialsMissingDetected => self.reload_connections(false, cx),
            PaneEvent::SelectionChanged => {}
        }
    }

    fn notify(
        kind: NotificationType,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.push_notification((kind, message.into()), cx);
    }

    /// A location as the user would name it, for confirmations.
    fn describe(&self, location: &Location, cx: &App) -> String {
        match location {
            Location::Local(path) => path.to_string_lossy().into_owned(),
            Location::Buckets { profile_id } => self.connections.read(cx).name_of(profile_id),
            Location::Objects {
                profile_id,
                bucket,
                prefix,
            } => format!(
                "{} / {bucket}/{prefix}",
                self.connections.read(cx).name_of(profile_id)
            ),
        }
    }

    fn open_in_active(&mut self, location: Location, cx: &mut Context<Self>) {
        self.pane(self.active)
            .clone()
            .update(cx, |pane, cx| pane.open(location, cx));
    }

    /// Runs a command of the menu or a shortcut on the active pane. Nothing
    /// happens behind an open dialog.
    pub fn pane_command(
        &mut self,
        command: PaneCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let pane = self.pane(self.active).clone();
        pane.update(cx, |pane, cx| match command {
            PaneCommand::NewFolder => pane.new_folder(cx),
            PaneCommand::Rename => pane.rename_selected(cx),
            PaneCommand::Filter => pane.open_filter(window, cx),
            PaneCommand::Copy => pane.copy_selection(cx),
            PaneCommand::Move => pane.move_selection(cx),
        });
    }

    /// Opens a new tab in the active pane (`Cmd/Ctrl+T`). Ignored while a modal dialog is open.
    pub fn new_tab_in_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let side = self.active;
        let current = self.pane(side).read(cx).location().clone();
        self.pane(side)
            .clone()
            .update(cx, |pane, cx| pane.add_tab(current, window, cx));
        self.remember_layout(side, cx);
    }

    /// Focuses the location / address bar in the active pane (`Cmd/Ctrl+L`).
    pub fn focus_active_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let side = self.active;
        self.pane(side)
            .clone()
            .update(cx, |pane, cx| pane.focus_location(window, cx));
    }

    /// Opens the global prefix search dialog on the active pane (`Cmd/Ctrl+Shift+F`).
    pub fn open_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let side = self.active;
        let location = self.pane(side).read(cx).location().clone();
        if matches!(location, Location::Objects { .. }) {
            self.show_search(side, location, String::new(), window, cx);
        } else {
            Self::notify(
                NotificationType::Info,
                t!("search.objects_only").into_owned(),
                window,
                cx,
            );
        }
    }

    /// Opens the unified Settings dialog (`Cmd/Ctrl+,`).
    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_settings(0, window, cx);
    }

    /// Opens the modal global Command Palette (`Cmd/Ctrl+K`).
    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let active_location = self.pane(self.active).read(cx).location().clone();
        let connections_ref = self.connections.read(cx);
        let connections: Vec<(String, Location)> = connections_ref
            .profiles()
            .iter()
            .map(|p| (p.name.clone(), start_of(p)))
            .collect();
        let places = self.places.read(cx);
        let describe_place = |loc: &Location| -> String {
            let conn = loc
                .profile_id()
                .map(|id| connections_ref.name_of(id))
                .unwrap_or_default();
            crate::places::full_name(loc, &conn)
        };
        let favorites: Vec<(String, Location)> = places
            .favorites
            .iter()
            .map(|loc| (describe_place(loc), loc.clone()))
            .collect();
        let recent: Vec<(String, Location)> = places
            .recent
            .iter()
            .filter(|loc| !places.favorites.contains(loc))
            .take(5)
            .map(|loc| (describe_place(loc), loc.clone()))
            .collect();
        let ctx = PaletteContext {
            connections,
            favorites,
            recent,
            active_location,
        };
        let palette = cx.new(|cx| CommandPaletteView::new(ctx, window, cx));
        cx.subscribe_in(
            &palette,
            window,
            |workspace, _, event: &CommandPaletteEvent, window, cx| {
                let CommandPaletteEvent::Run(cmd) = event;
                let cmd = cmd.clone();
                window.close_dialog(cx);
                workspace.execute_palette_command(cmd, window, cx);
            },
        )
        .detach();
        let width = rems(36.).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(t!("palette.title").into_owned())
                .width(width)
                .on_ok(|_, _, _| false)
                .child(palette.clone())
        });
    }

    fn execute_palette_command(
        &mut self,
        cmd: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let side = self.active;
        let loc = self.pane(side).read(cx).location().clone();
        match cmd {
            PaletteCommand::OpenLocation(target) => self.open_in_active(target, cx),
            PaletteCommand::NewTab => self.new_tab_in_active(window, cx),
            PaletteCommand::FocusLocation => self.focus_active_location(window, cx),
            PaletteCommand::NewFolder => self.pane_command(PaneCommand::NewFolder, window, cx),
            PaletteCommand::UploadFiles => self.prompt_upload(loc, false, window, cx),
            PaletteCommand::UploadFolder => self.prompt_upload(loc, true, window, cx),
            PaletteCommand::GlobalSearch => self.open_global_search(window, cx),
            PaletteCommand::OpenMultipartUploads {
                profile_id,
                bucket,
                prefix,
            } => self.show_multipart_uploads(profile_id, bucket, prefix, window, cx),
            PaletteCommand::OpenStorageStats {
                profile_id,
                bucket,
                prefix,
            } => self.show_storage_stats(profile_id, bucket, prefix, window, cx),
            PaletteCommand::EditPolicy { profile_id, bucket } => {
                self.show_policy(profile_id, bucket, window, cx)
            }
            PaletteCommand::EditCors { profile_id, bucket } => {
                self.show_bucket_config(profile_id, bucket, BucketConfigKind::Cors, window, cx)
            }
            PaletteCommand::EditLifecycle { profile_id, bucket } => {
                self.show_bucket_config(profile_id, bucket, BucketConfigKind::Lifecycle, window, cx)
            }
            PaletteCommand::EditEncryption { profile_id, bucket } => {
                self.show_bucket_encryption(profile_id, bucket, window, cx)
            }
            PaletteCommand::EditPublicAccessBlock { profile_id, bucket } => {
                self.show_public_access_block(profile_id, bucket, window, cx)
            }
            PaletteCommand::EditBucketObjectLock { profile_id, bucket } => {
                self.show_bucket_object_lock(profile_id, bucket, window, cx)
            }
            PaletteCommand::AddConnection => self.show_form(None, window, cx),
            PaletteCommand::FocusTaskCenter => {
                let focus = self.task_center.read(cx).focus_handle();
                window.focus(&focus, cx);
            }
            PaletteCommand::OpenScheduledJobs => self.show_jobs(window, cx),
            PaletteCommand::ExportConfig => self.show_export_config(window, cx),
            PaletteCommand::ImportConfig => self.start_import_config(window, cx),
            PaletteCommand::OpenSettings => self.show_settings(0, window, cx),
            PaletteCommand::ToggleSidebar => self.toggle_sidebar(window, cx),
            PaletteCommand::ToggleDetails => self.toggle_details(window, cx),
            PaletteCommand::ToggleTheme => {
                let next = match self.settings.appearance {
                    Appearance::Dark => Appearance::Light,
                    Appearance::Light | Appearance::System => Appearance::Dark,
                };
                self.change_settings(move |s| s.appearance = next, window, cx);
            }
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_pane = self.pane(self.active).clone();
        let active_read = active_pane.read(cx);
        let location = active_read.location().clone();
        let has_selection = active_read.has_selection(cx);
        let is_local = matches!(location, Location::Local(_));
        let in_bucket = matches!(location, Location::Objects { .. });
        let holds_folders = can_hold_folders(&location);
        let bucket_list_profile = match &location {
            Location::Buckets { profile_id }
                if self.connections.read(cx).get(profile_id).is_none_or(|p| {
                    p.compat.addressing != supas3_core::credentials::Addressing::BucketDomain
                }) =>
            {
                Some(profile_id.clone())
            }
            _ => None,
        };
        let transfer_icon = if self.active == Side::Left {
            IconName::ArrowRight
        } else {
            IconName::ArrowLeft
        };
        let is_dark = cx.theme().mode.is_dark();
        let details_open = self.settings.details_open;
        let active_side = self.active;
        let theme = cx.theme();

        let primary_action: AnyElement = if in_bucket {
            let workspace = cx.weak_entity();
            let loc = location.clone();
            Button::new("toolbar-upload")
                .primary()
                .small()
                .icon(Icon::default().path("icons/upload.svg"))
                .label(t!("upload.button").into_owned())
                .dropdown_menu(move |menu, _, _| {
                    let emit_upload = |directories: bool| {
                        let (workspace, loc) = (workspace.clone(), loc.clone());
                        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.prompt_upload(loc.clone(), directories, window, cx);
                            });
                        }
                    };
                    let (import_ws, import_loc) = (workspace.clone(), loc.clone());
                    menu.item(
                        PopupMenuItem::new(t!("upload.files").into_owned())
                            .icon(Icon::default().path("icons/upload.svg"))
                            .on_click(emit_upload(false)),
                    )
                    .item(
                        PopupMenuItem::new(t!("upload.folder").into_owned())
                            .icon(Icon::default().path("icons/folder-plus.svg"))
                            .on_click(emit_upload(true)),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(t!("import.button").into_owned())
                            .icon(IconName::Globe)
                            .on_click(move |_, window, cx| {
                                let _ = import_ws.update(cx, |workspace, cx| {
                                    workspace.show_import(import_loc.clone(), window, cx);
                                });
                            }),
                    )
                })
                .into_any_element()
        } else if let Some(profile_id) = bucket_list_profile {
            Button::new("toolbar-new-bucket")
                .primary()
                .small()
                .icon(IconName::Plus)
                .label(t!("bucket.new_ellipsis").into_owned())
                .on_click(cx.listener(move |workspace, _, window, cx| {
                    workspace.show_create_bucket(active_side, profile_id.clone(), window, cx);
                }))
                .into_any_element()
        } else {
            Button::new("toolbar-transfer-primary")
                .primary()
                .small()
                .icon(transfer_icon.clone())
                .label(t!("toolbar.transfer").into_owned())
                .disabled(!has_selection)
                .on_click(cx.listener(|workspace, _, window, cx| {
                    workspace.pane_command(PaneCommand::Copy, window, cx);
                }))
                .into_any_element()
        };

        h_flex()
            .w_full()
            .h_10()
            .flex_shrink_0()
            .px_3()
            .gap_1p5()
            .items_center()
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.title_bar_border)
            .child(primary_action)
            .when(holds_folders, |this| {
                this.child(
                    Button::new("toolbar-new-folder")
                        .outline()
                        .small()
                        .icon(Icon::default().path("icons/folder-plus.svg"))
                        .label(t!("action.new_folder_ellipsis").into_owned())
                        .on_click(cx.listener(|workspace, _, window, cx| {
                            workspace.pane_command(PaneCommand::NewFolder, window, cx);
                        })),
                )
            })
            .when(is_local || in_bucket, |this| {
                let loc = location.clone();
                let hint_key = if is_local {
                    "sync.button_hint"
                } else {
                    "sync.dl_button_hint"
                };
                this.child(
                    Button::new("toolbar-sync")
                        .ghost()
                        .small()
                        .icon(Icon::default().path("icons/folder-sync.svg"))
                        .label(t!("action.sync_ellipsis").into_owned())
                        .tooltip(t!(hint_key).into_owned())
                        .on_click(cx.listener(move |workspace, _, window, cx| {
                            workspace.show_sync(active_side, &loc, None, window, cx);
                        })),
                )
            })
            .when(in_bucket, |this| {
                this.child(
                    Button::new("toolbar-transfer")
                        .ghost()
                        .small()
                        .icon(transfer_icon)
                        .label(t!("toolbar.transfer").into_owned())
                        .disabled(!has_selection)
                        .on_click(cx.listener(|workspace, _, window, cx| {
                            workspace.pane_command(PaneCommand::Copy, window, cx);
                        })),
                )
            })
            .child(
                Button::new("toolbar-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RotateCw)
                    .tooltip(t!("nav.refresh").into_owned())
                    .on_click(cx.listener(|workspace, _, _, cx| {
                        let pane = workspace.pane(workspace.active).clone();
                        pane.update(cx, |pane, cx| pane.refresh(cx));
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("toolbar-ak-sk")
                    .outline()
                    .small()
                    .icon(Icon::default().path("icons/key-round.svg"))
                    .label(t!("toolbar.ak_sk").into_owned())
                    .tooltip(t!("toolbar.ak_sk_tooltip").into_owned())
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.show_form(None, window, cx);
                    })),
            )
            .child(
                Button::new("toolbar-theme")
                    .ghost()
                    .small()
                    .icon(if is_dark {
                        IconName::Sun
                    } else {
                        IconName::Moon
                    })
                    .label(
                        if is_dark {
                            t!("toolbar.theme_light")
                        } else {
                            t!("toolbar.theme_dark")
                        }
                        .into_owned(),
                    )
                    .tooltip(
                        if is_dark {
                            t!("toolbar.theme_to_light")
                        } else {
                            t!("toolbar.theme_to_dark")
                        }
                        .into_owned(),
                    )
                    .on_click(cx.listener(move |workspace, _, window, cx| {
                        let next = if is_dark {
                            Appearance::Light
                        } else {
                            Appearance::Dark
                        };
                        workspace.change_settings(move |s| s.appearance = next, window, cx);
                    })),
            )
            .child(
                Button::new("toolbar-details")
                    .small()
                    .when(details_open, |b| b.secondary())
                    .when(!details_open, |b| b.ghost())
                    .icon(if details_open {
                        IconName::PanelRightClose
                    } else {
                        IconName::PanelRight
                    })
                    .label(t!("toolbar.details").into_owned())
                    .tooltip(t!("menu.toggle_details").into_owned())
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.toggle_details(window, cx);
                    })),
            )
            .child({
                let (shortcut_label, tooltip_shortcut) = if cfg!(target_os = "macos") {
                    ("K", "⌘K")
                } else {
                    ("Ctrl+K", "Ctrl+K")
                };
                let btn = Button::new("toolbar-command-palette")
                    .ghost()
                    .small()
                    .label(shortcut_label)
                    .tooltip(
                        t!(
                            "toolbar.command_palette_tooltip",
                            shortcut = tooltip_shortcut
                        )
                        .into_owned(),
                    )
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.open_command_palette(window, cx);
                    }));
                if cfg!(target_os = "macos") {
                    btn.icon(Icon::default().path("icons/command.svg"))
                } else {
                    btn.icon(IconName::Search)
                }
            })
    }

    fn render_pane(&self, side: Side, cx: &mut Context<Self>) -> impl IntoElement {
        // Active pane uses a crisp top accent bar instead of a noisy 4-sided box.
        let top_accent = if self.active == side {
            cx.theme().primary
        } else {
            cx.theme().transparent
        };
        div()
            .size_full()
            .border_t_2()
            .border_color(top_accent)
            .child(self.pane(side).clone())
    }
}

/// For launch checks: SUPAS3_LAUNCH_REPORT names a file written once the
/// main window has drawn its first frame, which a check can wait for on
/// systems where the window itself cannot be inspected.
fn report_first_frame() {
    static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if let Some(path) = std::env::var_os("SUPAS3_LAUNCH_REPORT") {
        let _ = std::fs::write(path, "drawn\n");
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Painting follows this render; report once it is on screen.
        window.on_next_frame(|_, _| report_first_frame());
        // Narrower than this, a pane's navigation bar no longer fits.
        let min_pane = rems(18.).to_pixels(window.rem_size());
        let details_open = self.settings.details_open;
        // Two panes, the details panel and the full sidebar need about
        // 90rem to leave each pane room; below that the sidebar gives way
        // first.
        let narrow = self.narrow_with_details(window);
        if !narrow {
            self.sidebar_unsqueezed = false;
        }
        self.sidebar_squeezed = narrow && !self.sidebar_unsqueezed;
        let details_width = rems(20.).to_pixels(window.rem_size());
        let (min_details, max_details) = (
            rems(15.).to_pixels(window.rem_size()),
            rems(36.).to_pixels(window.rem_size()),
        );
        h_flex()
            .items_stretch()
            .size_full()
            // Tab is bound here, closer than the window's own Tab.
            .key_context("Workspace")
            .on_action(cx.listener(|workspace, _: &FocusNextRegion, window, cx| {
                workspace.focus_region(false, window, cx);
            }))
            .on_action(
                cx.listener(|workspace, _: &FocusPreviousRegion, window, cx| {
                    workspace.focus_region(true, window, cx);
                }),
            )
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_sidebar(window, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(self.render_toolbar(cx))
                    // Lasting problems, until the user has read them.
                    .when_some(self.notice.clone(), |this, notice| {
                        let workspace = cx.weak_entity();
                        this.child(
                            gpui_kit::component::alert::Alert::error("workspace-notice", notice)
                                .banner()
                                .on_close(move |_, _, cx| {
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.notice = None;
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                    .when_some(self.storage_notice.clone(), |this, notice| {
                        let workspace = cx.weak_entity();
                        this.child(
                            gpui_kit::component::alert::Alert::error("storage-notice", notice)
                                .banner()
                                .on_close(move |_, _, cx| {
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.storage_notice = None;
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                    .child(
                        div().flex_1().min_h_0().child(
                            // Panel sizes are kept per arrangement, so the
                            // panes do not inherit the details panel's width.
                            h_resizable(if details_open {
                                "panes-details"
                            } else {
                                "panes"
                            })
                            .child(
                                resizable_panel()
                                    .size_range(min_pane..Pixels::MAX)
                                    .child(self.render_pane(Side::Left, cx)),
                            )
                            .child(
                                resizable_panel()
                                    .size_range(min_pane..Pixels::MAX)
                                    .child(self.render_pane(Side::Right, cx)),
                            )
                            .when(details_open, |this| {
                                this.child(
                                    resizable_panel()
                                        .size(details_width)
                                        .size_range(min_details..max_details)
                                        .child(self.details.clone()),
                                )
                            }),
                        ),
                    )
                    .child(self.task_center.clone()),
            )
    }
}
