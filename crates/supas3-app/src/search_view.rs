// SPDX-License-Identifier: AGPL-3.0-or-later
//! Searches a location and everything below it for names containing some
//! text, and lists what was found. Supports in-place re-search and real
//! backend cancellation. Lives inside a dialog the workspace opens; opening a
//! result or its folder is left to the workspace.

use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::{format_modified, format_size, Entry, EntryKind};
use crate::location::Location;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use supas3_core::commands::objects::SearchObjectsResult;

/// How many results are drawn; the count covers all of them.
const SHOWN: usize = 1000;

/// Pre-resolved single-line search result row, built once when results arrive
/// so `uniform_list` only renders the visible window per frame.
struct SearchRow {
    shown: String,
    size: String,
    modified: String,
    folder: Location,
    entry: Entry,
}

pub enum SearchViewEvent {
    /// Open this file, which is in `Location`.
    Open(Location, Entry),
    /// Show the folder a result is in.
    Reveal(Location),
}

enum State {
    Searching,
    Cancelled,
    Done {
        summary: String,
        rows: Vec<SearchRow>,
        hidden: usize,
    },
    Failed(String),
}

pub struct SearchView {
    /// Where the search started: a prefix in a bucket.
    location: Location,
    query: String,
    query_input: Entity<InputState>,
    state: State,
    generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    search_task: Option<Task<()>>,
    scroll_handle: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SearchViewEvent> for SearchView {}

impl SearchView {
    pub fn new(
        location: Location,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial = query.clone();
        let query_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("search.placeholder").into_owned())
                .default_value(initial)
        });
        let input_sub = cx.subscribe(&query_input, |view, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                view.submit_query(cx);
            }
        });
        cx.on_release(|view: &mut Self, _| {
            if let Some(flag) = view.cancel.take() {
                flag.store(true, Ordering::Release);
            }
            view.search_task = None;
        })
        .detach();
        let mut view = Self {
            location,
            query: query.clone(),
            query_input,
            state: State::Searching,
            generation: 0,
            cancel: None,
            search_task: None,
            scroll_handle: UniformListScrollHandle::new(),
            _subscriptions: vec![input_sub],
        };
        view.start_search(query, cx);
        view
    }

    /// Cancels any active search request immediately and stops backend paging.
    fn abort_active(&mut self) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        self.search_task = None;
    }

    pub fn submit_query(&mut self, cx: &mut Context<Self>) {
        let next = self.query_input.read(cx).value().trim().to_string();
        if next.is_empty() {
            return;
        }
        self.start_search(next, cx);
    }

    pub fn cancel_search(&mut self, cx: &mut Context<Self>) {
        self.abort_active();
        self.generation += 1;
        self.state = State::Cancelled;
        cx.notify();
    }

    fn start_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.abort_active();
        self.generation += 1;
        let generation = self.generation;
        self.query = query.clone();
        self.state = State::Searching;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        let Some(requests) = AppBackend::requests(cx) else {
            self.state = State::Failed(t!("error.backend_stopped").into_owned());
            self.cancel = None;
            cx.notify();
            return;
        };
        let location = self.location.clone();
        self.search_task = Some(cx.spawn(async move |view, cx| {
            let result = requests.search_cancellable(location, query, cancel).await;
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                view.cancel = None;
                view.search_task = None;
                view.state = match result {
                    Ok(found) => view.build_done(found),
                    Err(error) => State::Failed(error),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn build_done(&self, found: SearchObjectsResult) -> State {
        let prefix = match &self.location {
            Location::Objects { prefix, .. } => prefix.as_str(),
            _ => "",
        };
        let summary = if found.is_truncated {
            t!(
                "search.truncated",
                count = found.objects.len(),
                scanned = found.scanned_objects
            )
            .into_owned()
        } else {
            t!(
                "search.complete",
                count = found.objects.len(),
                scanned = found.scanned_objects
            )
            .into_owned()
        };
        let hidden = found.objects.len().saturating_sub(SHOWN);
        let rows = found
            .objects
            .iter()
            .take(SHOWN)
            .filter_map(|object| {
                let (folder, entry) =
                    self.place_of(&object.key, object.size, object.last_modified.clone())?;
                let shown = object
                    .key
                    .strip_prefix(prefix)
                    .unwrap_or(&object.key)
                    .to_string();
                let size = entry.size.map(format_size).unwrap_or_default();
                let modified = entry
                    .modified
                    .as_deref()
                    .map(format_modified)
                    .unwrap_or_default();
                Some(SearchRow {
                    shown,
                    size,
                    modified,
                    folder,
                    entry,
                })
            })
            .collect();
        State::Done {
            summary,
            rows,
            hidden,
        }
    }

    /// The folder holding `key`, and the row that stands for it there.
    fn place_of(
        &self,
        key: &str,
        size: i64,
        modified: Option<String>,
    ) -> Option<(Location, Entry)> {
        let Location::Objects {
            profile_id, bucket, ..
        } = &self.location
        else {
            return None;
        };
        let (folder, name) = match key.rsplit_once('/') {
            Some((folder, name)) => (format!("{folder}/"), name),
            None => (String::new(), key),
        };
        Some((
            Location::objects(profile_id, bucket, &folder),
            Entry {
                name: name.to_string(),
                kind: EntryKind::File,
                size: u64::try_from(size).ok(),
                modified,
                prefix: None,
            },
        ))
    }

    fn render_row(&self, index: usize, row: &SearchRow, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let open_folder = row.folder.clone();
        let open_entry = row.entry.clone();
        let reveal_folder = row.folder.clone();
        h_flex()
            .w_full()
            .h(rems(2.))
            .px_2()
            .gap_2()
            .items_center()
            .text_sm()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().flex_1().min_w_0().truncate().child(row.shown.clone()))
            .child(
                div()
                    .w(rems(6.))
                    .flex_shrink_0()
                    .text_right()
                    .text_xs()
                    .font_family(mono.clone())
                    .text_color(muted)
                    .child(row.size.clone()),
            )
            .child(
                div()
                    .w(rems(10.))
                    .flex_shrink_0()
                    .text_xs()
                    .font_family(mono)
                    .text_color(muted)
                    .child(row.modified.clone()),
            )
            .child(
                Button::new(("open-result", index))
                    .ghost()
                    .xsmall()
                    .label(t!("action.open").into_owned())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SearchViewEvent::Open(
                            open_folder.clone(),
                            open_entry.clone(),
                        ));
                    })),
            )
            .child(
                Button::new(("reveal-result", index))
                    .ghost()
                    .xsmall()
                    .label(t!("search.show_folder").into_owned())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SearchViewEvent::Reveal(reveal_folder.clone()));
                    })),
            )
            .into_any_element()
    }
}

impl Render for SearchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let searching = matches!(self.state, State::Searching);
        let can_search = !self.query_input.read(cx).value().trim().is_empty();
        let prefix = match &self.location {
            Location::Objects { prefix, .. } => prefix.clone(),
            _ => String::new(),
        };
        let body = match &self.state {
            State::Searching => div()
                .py_4()
                .text_sm()
                .text_color(muted)
                .child(t!("search.running").into_owned())
                .into_any_element(),
            State::Cancelled => div()
                .py_4()
                .text_sm()
                .text_color(muted)
                .child(t!("search.cancelled").into_owned())
                .into_any_element(),
            State::Failed(error) => ErrorDetails::new("search-error", error.clone())
                .danger()
                .into_any_element(),
            State::Done {
                summary,
                rows,
                hidden,
            } => {
                let summary = summary.clone();
                let row_count = rows.len();
                let hidden = *hidden;
                let row_px = rems(2.).to_pixels(window.rem_size());
                let max_px = rems(24.).to_pixels(window.rem_size());
                let list_height = (row_px * (row_count as f32)).min(max_px);
                v_flex()
                    .gap_2()
                    .child(div().text_sm().text_color(muted).child(summary))
                    .when(row_count > 0, |this| {
                        this.child(
                            uniform_list(
                                "search-results",
                                row_count,
                                cx.processor(|view, range: std::ops::Range<usize>, _, cx| {
                                    let State::Done { rows, .. } = &view.state else {
                                        return Vec::new();
                                    };
                                    range
                                        .filter_map(|index| {
                                            rows.get(index)
                                                .map(|row| view.render_row(index, row, cx))
                                        })
                                        .collect()
                                }),
                            )
                            .w_full()
                            .h(list_height)
                            .track_scroll(&self.scroll_handle),
                        )
                    })
                    .when(hidden > 0, |this| {
                        this.child(
                            div()
                                .px_2()
                                .py_1()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("search.more", count = hidden).into_owned()),
                        )
                    })
                    .into_any_element()
            }
        };
        v_flex()
            .w_full()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.query_input).id("search-query").small()),
                    )
                    .child(
                        Button::new("search-run")
                            .primary()
                            .small()
                            .icon(IconName::Search)
                            .label(t!("search.button").into_owned())
                            .disabled(!can_search)
                            .on_click(cx.listener(|view, _, _, cx| view.submit_query(cx))),
                    )
                    .when(searching, |this| {
                        this.child(
                            Button::new("search-cancel")
                                .outline()
                                .small()
                                .label(t!("action.cancel").into_owned())
                                .on_click(cx.listener(|view, _, _, cx| view.cancel_search(cx))),
                        )
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(muted)
                    .truncate()
                    .child(
                        t!(
                            "search.where",
                            query = self.query.as_str(),
                            prefix = prefix.as_str()
                        )
                        .into_owned(),
                    ),
            )
            .child(body)
            .child(
                h_flex().justify_end().child(
                    Button::new("close-search")
                        .outline()
                        .small()
                        .label(t!("action.close").into_owned())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.abort_active();
                            window.close_dialog(cx);
                        })),
                ),
            )
    }
}
