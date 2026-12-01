// SPDX-License-Identifier: AGPL-3.0-or-later
//! Navigation history, asynchronous directory/bucket listing, and reload state.

use super::{Pane, PaneEvent};
use crate::app_state::AppBackend;
use crate::entries_table::RowAction;
use crate::listing::{is_expired_listing, is_too_large_to_sort, LoadState, Page, Sort};
use crate::location::Location;
use gpui_kit::*;
use rust_i18n::t;

impl Pane {
    /// Whether a change in `changed` can affect what `shown` lists (either
    /// the same folder or a descendant folder created inside it).
    pub(super) fn location_touches(shown: &Location, changed: &Location) -> bool {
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
    pub(super) fn reload_stale(&mut self, cx: &mut Context<Self>) {
        let tab = &self.tabs[self.active];
        let multi_selected = tab.table.read(cx).delegate().marked_count() > 1;
        if tab.stale && !tab.listing.is_busy() && !multi_selected {
            let id = tab.id;
            self.load(id, true, cx);
        }
    }

    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active];
        if tab.history.go_back() {
            let id = tab.id;
            self.load(id, false, cx);
        }
    }

    pub(super) fn go_forward(&mut self, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[self.active];
        if tab.history.go_forward() {
            let id = tab.id;
            self.load(id, false, cx);
        }
    }

    pub(super) fn go_up(&mut self, cx: &mut Context<Self>) {
        if let Some(parent) = self.location().parent() {
            self.open(parent, cx);
        }
    }

    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn open_row(&mut self, tab_id: u64, row: usize, cx: &mut Context<Self>) {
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
    pub(super) fn load(&mut self, tab_id: u64, fresh: bool, cx: &mut Context<Self>) {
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

    pub(super) fn load_more(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        if let Some((generation, token)) = self.tabs[index].listing.begin_more() {
            self.sync_state(index, cx);
            self.request(tab_id, generation, Some(token), false, cx);
            cx.notify();
        }
    }

    /// Loads every remaining page, so the filter covers the whole location.
    pub(super) fn load_all(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(index) = self.tab_index(tab_id) {
            self.tabs[index].load_all = true;
            self.load_more(tab_id, cx);
        }
    }

    pub(super) fn request(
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

    pub(super) fn finish(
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
    pub(super) fn sync_state(&mut self, index: usize, cx: &mut Context<Self>) {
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
}
