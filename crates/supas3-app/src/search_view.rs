// SPDX-License-Identifier: AGPL-3.0-or-later
//! Searches a location and everything below it for names containing some
//! text, with instant client-side filtering (file category / custom extension,
//! size threshold, storage class), sorting, transparent unmappable/filtered/cap
//! counts, real backend cancellation, and direct row actions.

use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::{format_modified, format_size, Entry, EntryKind};
use crate::location::Location;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, IndexPath, Sizable as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use supas3_core::commands::objects::SearchObjectsResult;

/// How many filtered results are drawn at once.
const SHOWN: usize = 1000;
const TEN_MIB: u64 = 10 * 1024 * 1024;
const HUNDRED_MIB: u64 = 100 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchTypeFilter {
    #[default]
    All,
    Images,
    Documents,
    Archives,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchSizeFilter {
    #[default]
    All,
    Over10MiB,
    Over100MiB,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchClassFilter {
    #[default]
    All,
    Standard,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchSort {
    #[default]
    NameAsc,
    SizeDesc,
    ModifiedDesc,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchFilterSpec {
    pub file_type: SearchTypeFilter,
    pub custom_ext: String,
    pub size: SearchSizeFilter,
    pub storage_class: SearchClassFilter,
    pub sort: SearchSort,
}

/// Pre-resolved single-line search result row, built once when results arrive
/// so `uniform_list` only renders the visible window per frame.
#[derive(Clone)]
pub(crate) struct SearchRow {
    pub(crate) key: String,
    pub(crate) shown: String,
    pub(crate) size: String,
    pub(crate) raw_size: Option<u64>,
    pub(crate) modified: String,
    pub(crate) raw_modified: Option<String>,
    pub(crate) storage_class: Option<String>,
    pub(crate) ext_lower: String,
    pub(crate) folder: Location,
    pub(crate) entry: Entry,
}

pub enum SearchViewEvent {
    /// Open this file, which is in `Location`.
    Open(Location, Entry),
    /// Show the folder a result is in.
    Reveal(Location),
    /// Download this object.
    Download(Location, Entry),
    /// Copy the raw object key to the clipboard.
    CopyKey(String),
    /// Copy the object's public URL to the clipboard.
    CopyPublicUrl(Location, Entry),
    /// Open the Share dialog for this object.
    Share(Location, Entry),
    /// Delete this object (workspace opens standard confirmation dialog).
    Delete(Location, Entry),
}

enum State {
    Idle,
    Searching,
    Cancelled,
    Done {
        scanned_objects: u64,
        is_truncated: bool,
        total_matched: usize,
        skipped_unmappable: usize,
        all_rows: Vec<SearchRow>,
        visible_indices: Vec<usize>,
        filtered_out: usize,
        capped_hidden: usize,
    },
    Failed(String),
}

pub struct SearchView {
    /// Where the search started: a prefix in a bucket.
    location: Location,
    query: String,
    query_input: Entity<InputState>,
    ext_input: Entity<InputState>,
    type_select: Entity<SelectState<Vec<SharedString>>>,
    size_select: Entity<SelectState<Vec<SharedString>>>,
    class_select: Entity<SelectState<Vec<SharedString>>>,
    sort_select: Entity<SelectState<Vec<SharedString>>>,
    filter: SearchFilterSpec,
    state: State,
    generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    search_task: Option<Task<()>>,
    scroll_handle: UniformListScrollHandle,
    focus_pending: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SearchViewEvent> for SearchView {}

fn extract_ext_lower(key: &str) -> String {
    let name = key.rsplit('/').next().unwrap_or(key);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn is_archive_storage_class(sc: Option<&str>) -> bool {
    let Some(raw) = sc else {
        return false;
    };
    let lower: String = raw
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        lower.as_str(),
        "glacier" | "deeparchive" | "archive" | "coldarchive" | "deepcoldarchive" | "cold"
    )
}

fn row_matches_filter(row: &SearchRow, spec: &SearchFilterSpec) -> bool {
    // Custom extension overrides or narrows category match.
    let custom = spec
        .custom_ext
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if !custom.is_empty() && row.ext_lower != custom {
        return false;
    }

    match spec.file_type {
        SearchTypeFilter::All => {}
        SearchTypeFilter::Images => {
            if !matches!(
                row.ext_lower.as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico" | "avif" | "heic"
            ) {
                return false;
            }
        }
        SearchTypeFilter::Documents => {
            if !matches!(
                row.ext_lower.as_str(),
                "pdf"
                    | "txt"
                    | "md"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "csv"
                    | "xml"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
                    | "pptx"
                    | "log"
            ) {
                return false;
            }
        }
        SearchTypeFilter::Archives => {
            if !matches!(
                row.ext_lower.as_str(),
                "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar"
            ) {
                return false;
            }
        }
    }

    match spec.size {
        SearchSizeFilter::All => {}
        SearchSizeFilter::Over10MiB => {
            if row.raw_size.unwrap_or(0) < TEN_MIB {
                return false;
            }
        }
        SearchSizeFilter::Over100MiB => {
            if row.raw_size.unwrap_or(0) < HUNDRED_MIB {
                return false;
            }
        }
    }

    match spec.storage_class {
        SearchClassFilter::All => {}
        SearchClassFilter::Standard => {
            if is_archive_storage_class(row.storage_class.as_deref()) {
                return false;
            }
        }
        SearchClassFilter::Archived => {
            if !is_archive_storage_class(row.storage_class.as_deref()) {
                return false;
            }
        }
    }

    true
}

/// Parses an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`)
/// into UTC milliseconds since Unix epoch for accurate cross-timezone sorting.
fn parse_rfc3339_epoch_millis(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut pos = 19usize;
    let mut millis: i64 = 0;
    if b.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() {
            pos += 1;
        }
        let frac = s.get(frac_start..pos)?;
        let mut scale = 100i64;
        for ch in frac.bytes().take(3) {
            millis += i64::from(ch - b'0') * scale;
            scale /= 10;
        }
    }

    let tz = s.get(pos..)?;
    let tz_offset_secs: i64 = if tz.eq_ignore_ascii_case("z") {
        0
    } else if tz.len() == 6 && matches!(tz.as_bytes()[0], b'+' | b'-') && tz.as_bytes()[3] == b':' {
        let sign = if tz.as_bytes()[0] == b'+' { 1 } else { -1 };
        let th: i64 = tz.get(1..3)?.parse().ok()?;
        let tm: i64 = tz.get(4..6)?.parse().ok()?;
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };

    // Howard Hinnant's days-from-civil algorithm (days since 1970-01-01).
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let utc_secs = days * 86_400 + hour * 3600 + minute * 60 + second - tz_offset_secs;
    Some(utc_secs.saturating_mul(1000).saturating_add(millis))
}

pub(crate) fn filter_and_sort_rows(
    all_rows: &[SearchRow],
    spec: &SearchFilterSpec,
    limit: usize,
) -> (Vec<usize>, usize, usize) {
    let mut matched: Vec<usize> = all_rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| row_matches_filter(row, spec).then_some(idx))
        .collect();
    let filtered_out = all_rows.len().saturating_sub(matched.len());

    match spec.sort {
        SearchSort::NameAsc => matched.sort_by(|&a, &b| all_rows[a].shown.cmp(&all_rows[b].shown)),
        SearchSort::SizeDesc => matched.sort_by(|&a, &b| {
            all_rows[b]
                .raw_size
                .unwrap_or(0)
                .cmp(&all_rows[a].raw_size.unwrap_or(0))
                .then_with(|| all_rows[a].shown.cmp(&all_rows[b].shown))
        }),
        SearchSort::ModifiedDesc => matched.sort_by(|&a, &b| {
            let ta = all_rows[a]
                .raw_modified
                .as_deref()
                .and_then(parse_rfc3339_epoch_millis);
            let tb = all_rows[b]
                .raw_modified
                .as_deref()
                .and_then(parse_rfc3339_epoch_millis);
            tb.cmp(&ta)
                .then_with(|| {
                    all_rows[b]
                        .raw_modified
                        .as_deref()
                        .unwrap_or("")
                        .cmp(all_rows[a].raw_modified.as_deref().unwrap_or(""))
                })
                .then_with(|| all_rows[a].shown.cmp(&all_rows[b].shown))
        }),
    }

    let capped_hidden = matched.len().saturating_sub(limit);
    matched.truncate(limit);
    (matched, filtered_out, capped_hidden)
}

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
        let ext_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("search.ext_placeholder").into_owned())
        });
        let type_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    t!("search.type_all").into_owned().into(),
                    t!("search.type_images").into_owned().into(),
                    t!("search.type_documents").into_owned().into(),
                    t!("search.type_archives").into_owned().into(),
                ],
                Some(IndexPath::default().row(0)),
                window,
                cx,
            )
        });
        let size_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    t!("search.size_all").into_owned().into(),
                    t!("search.size_10m").into_owned().into(),
                    t!("search.size_100m").into_owned().into(),
                ],
                Some(IndexPath::default().row(0)),
                window,
                cx,
            )
        });
        let class_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    t!("search.class_all").into_owned().into(),
                    t!("search.class_standard").into_owned().into(),
                    t!("search.class_archived").into_owned().into(),
                ],
                Some(IndexPath::default().row(0)),
                window,
                cx,
            )
        });
        let sort_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    t!("search.sort_name").into_owned().into(),
                    t!("search.sort_size").into_owned().into(),
                    t!("search.sort_modified").into_owned().into(),
                ],
                Some(IndexPath::default().row(0)),
                window,
                cx,
            )
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(
            &query_input,
            |view: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.submit_query(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &ext_input,
            |view: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    view.filter.custom_ext = input.read(cx).value().to_string();
                    view.reapply_filters(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &type_select,
            |view: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                view.filter.file_type = match select.read(cx).selected_index(cx).map(|i| i.row) {
                    Some(1) => SearchTypeFilter::Images,
                    Some(2) => SearchTypeFilter::Documents,
                    Some(3) => SearchTypeFilter::Archives,
                    _ => SearchTypeFilter::All,
                };
                view.reapply_filters(cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &size_select,
            |view: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                view.filter.size = match select.read(cx).selected_index(cx).map(|i| i.row) {
                    Some(1) => SearchSizeFilter::Over10MiB,
                    Some(2) => SearchSizeFilter::Over100MiB,
                    _ => SearchSizeFilter::All,
                };
                view.reapply_filters(cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &class_select,
            |view: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                view.filter.storage_class = match select.read(cx).selected_index(cx).map(|i| i.row)
                {
                    Some(1) => SearchClassFilter::Standard,
                    Some(2) => SearchClassFilter::Archived,
                    _ => SearchClassFilter::All,
                };
                view.reapply_filters(cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &sort_select,
            |view: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                view.filter.sort = match select.read(cx).selected_index(cx).map(|i| i.row) {
                    Some(1) => SearchSort::SizeDesc,
                    Some(2) => SearchSort::ModifiedDesc,
                    _ => SearchSort::NameAsc,
                };
                view.reapply_filters(cx);
            },
        ));

        cx.on_release(|view: &mut Self, _| {
            if let Some(flag) = view.cancel.take() {
                flag.store(true, Ordering::Release);
            }
            view.search_task = None;
        })
        .detach();

        let trimmed = query.trim().to_string();
        let mut view = Self {
            location,
            query: trimmed.clone(),
            query_input,
            ext_input,
            type_select,
            size_select,
            class_select,
            sort_select,
            filter: SearchFilterSpec::default(),
            state: State::Idle,
            generation: 0,
            cancel: None,
            search_task: None,
            scroll_handle: UniformListScrollHandle::new(),
            focus_pending: true,
            _subscriptions: subscriptions,
        };
        if !trimmed.is_empty() {
            view.start_search(trimmed, cx);
        }
        view
    }

    fn reapply_filters(&mut self, cx: &mut Context<Self>) {
        if let State::Done {
            all_rows,
            visible_indices,
            filtered_out,
            capped_hidden,
            ..
        } = &mut self.state
        {
            let (next_visible, next_filtered, next_capped) =
                filter_and_sort_rows(all_rows, &self.filter, SHOWN);
            *visible_indices = next_visible;
            *filtered_out = next_filtered;
            *capped_hidden = next_capped;
        }
        cx.notify();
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
        let total_matched = found.objects.len();
        let mut skipped_unmappable = 0usize;
        let mut all_rows = Vec::with_capacity(total_matched);
        for object in &found.objects {
            let Some((folder, entry)) =
                self.place_of(&object.key, object.size, object.last_modified.clone())
            else {
                skipped_unmappable += 1;
                continue;
            };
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
            all_rows.push(SearchRow {
                key: object.key.clone(),
                ext_lower: extract_ext_lower(&object.key),
                shown,
                size,
                raw_size: entry.size,
                modified,
                raw_modified: object.last_modified.clone(),
                storage_class: object.storage_class.clone(),
                folder,
                entry,
            });
        }
        let (visible_indices, filtered_out, capped_hidden) =
            filter_and_sort_rows(&all_rows, &self.filter, SHOWN);
        State::Done {
            scanned_objects: found.scanned_objects,
            is_truncated: found.is_truncated,
            total_matched,
            skipped_unmappable,
            all_rows,
            visible_indices,
            filtered_out,
            capped_hidden,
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
        if key.is_empty() {
            return None;
        }
        let (folder, name) = match key.rsplit_once('/') {
            Some((folder, name)) => (format!("{folder}/"), name),
            None => (String::new(), key),
        };
        if name.is_empty() {
            return None;
        }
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
        let menu_folder = row.folder.clone();
        let menu_entry = row.entry.clone();
        let menu_key = row.key.clone();
        let view = cx.weak_entity();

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
                    .w(rems(5.5))
                    .flex_shrink_0()
                    .text_right()
                    .text_xs()
                    .font_family(mono.clone())
                    .text_color(muted)
                    .child(row.size.clone()),
            )
            .child(
                div()
                    .w(rems(9.5))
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
            .child(
                Button::new(("search-row-more", index))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Ellipsis)
                    .tooltip(t!("details.more").into_owned())
                    .dropdown_menu(move |menu, _, _| {
                        let emit = |ev: SearchViewEvent| {
                            let view = view.clone();
                            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                let _ = view.update(cx, |_, cx| cx.emit(ev.clone()));
                            }
                        };
                        menu.item(
                            PopupMenuItem::new(t!("details.download").into_owned()).on_click(emit(
                                SearchViewEvent::Download(menu_folder.clone(), menu_entry.clone()),
                            )),
                        )
                        .item(
                            PopupMenuItem::new(t!("search.copy_key").into_owned())
                                .on_click(emit(SearchViewEvent::CopyKey(menu_key.clone()))),
                        )
                        .item(
                            PopupMenuItem::new(t!("action.copy_public_address").into_owned())
                                .on_click(emit(SearchViewEvent::CopyPublicUrl(
                                    menu_folder.clone(),
                                    menu_entry.clone(),
                                ))),
                        )
                        .item(
                            PopupMenuItem::new(t!("action.share_ellipsis").into_owned()).on_click(
                                emit(SearchViewEvent::Share(
                                    menu_folder.clone(),
                                    menu_entry.clone(),
                                )),
                            ),
                        )
                        .separator()
                        .item(
                            PopupMenuItem::new(t!("action.delete_ellipsis").into_owned()).on_click(
                                emit(SearchViewEvent::Delete(
                                    menu_folder.clone(),
                                    menu_entry.clone(),
                                )),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Clone for SearchViewEvent {
    fn clone(&self) -> Self {
        match self {
            Self::Open(l, e) => Self::Open(l.clone(), e.clone()),
            Self::Reveal(l) => Self::Reveal(l.clone()),
            Self::Download(l, e) => Self::Download(l.clone(), e.clone()),
            Self::CopyKey(k) => Self::CopyKey(k.clone()),
            Self::CopyPublicUrl(l, e) => Self::CopyPublicUrl(l.clone(), e.clone()),
            Self::Share(l, e) => Self::Share(l.clone(), e.clone()),
            Self::Delete(l, e) => Self::Delete(l.clone(), e.clone()),
        }
    }
}

impl Render for SearchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            let input = self.query_input.clone();
            window.defer(cx, move |window, cx| {
                input.update(cx, |input, cx| input.focus(window, cx));
            });
        }
        let muted = cx.theme().muted_foreground;
        let searching = matches!(self.state, State::Searching);
        let can_search = !self.query_input.read(cx).value().trim().is_empty();
        let prefix = match &self.location {
            Location::Objects { prefix, .. } => prefix.clone(),
            _ => String::new(),
        };
        let body = match &self.state {
            State::Idle => div()
                .py_4()
                .text_sm()
                .text_color(muted)
                .child(t!("search.idle_hint").into_owned())
                .into_any_element(),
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
                scanned_objects,
                is_truncated,
                total_matched,
                skipped_unmappable,
                visible_indices,
                filtered_out,
                capped_hidden,
                ..
            } => {
                let summary = if *is_truncated {
                    t!(
                        "search.truncated",
                        count = *total_matched,
                        scanned = *scanned_objects
                    )
                    .into_owned()
                } else {
                    t!(
                        "search.complete",
                        count = *total_matched,
                        scanned = *scanned_objects
                    )
                    .into_owned()
                };
                let row_count = visible_indices.len();
                let skipped_unmappable = *skipped_unmappable;
                let filtered_out = *filtered_out;
                let capped_hidden = *capped_hidden;
                let row_px = rems(2.).to_pixels(window.rem_size());
                let max_px = rems(22.).to_pixels(window.rem_size());
                let list_height = (row_px * (row_count as f32)).min(max_px);
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .text_xs()
                            .text_color(muted)
                            .child(summary)
                            .when(filtered_out > 0, |this| {
                                this.child(
                                    t!("search.filtered_out", count = filtered_out).into_owned(),
                                )
                            })
                            .when(skipped_unmappable > 0, |this| {
                                this.child(
                                    t!("search.skipped_unmappable", count = skipped_unmappable)
                                        .into_owned(),
                                )
                            }),
                    )
                    .when(row_count > 0, |this| {
                        this.child(
                            uniform_list(
                                "search-results",
                                row_count,
                                cx.processor(|view, range: std::ops::Range<usize>, _, cx| {
                                    let State::Done {
                                        all_rows,
                                        visible_indices,
                                        ..
                                    } = &view.state
                                    else {
                                        return Vec::new();
                                    };
                                    range
                                        .filter_map(|pos| {
                                            let row_ix = *visible_indices.get(pos)?;
                                            all_rows
                                                .get(row_ix)
                                                .map(|row| view.render_row(pos, row, cx))
                                        })
                                        .collect()
                                }),
                            )
                            .w_full()
                            .h(list_height)
                            .track_scroll(&self.scroll_handle),
                        )
                    })
                    .when(row_count == 0 && filtered_out > 0, |this| {
                        this.child(
                            div()
                                .py_3()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("search.all_filtered").into_owned()),
                        )
                    })
                    .when(capped_hidden > 0, |this| {
                        this.child(
                            div()
                                .px_2()
                                .py_1()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("search.more", count = capped_hidden).into_owned()),
                        )
                    })
                    .into_any_element()
            }
        };

        v_flex()
            .w_full()
            .gap_2p5()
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
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .w(rems(7.5))
                            .child(Select::new(&self.type_select).small()),
                    )
                    .child(div().w(rems(6.)).child(Input::new(&self.ext_input).small()))
                    .child(
                        div()
                            .w(rems(7.5))
                            .child(Select::new(&self.size_select).small()),
                    )
                    .child(
                        div()
                            .w(rems(7.5))
                            .child(Select::new(&self.class_select).small()),
                    )
                    .child(
                        div()
                            .w(rems(8.))
                            .child(Select::new(&self.sort_select).small()),
                    ),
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

#[cfg(test)]
mod tests {
    use super::{
        extract_ext_lower, filter_and_sort_rows, SearchClassFilter, SearchFilterSpec, SearchRow,
        SearchSizeFilter, SearchSort, SearchTypeFilter,
    };
    use crate::listing::{format_size, Entry, EntryKind};
    use crate::location::Location;

    fn row(key: &str, size: u64, modified: &str, class: Option<&str>) -> SearchRow {
        SearchRow {
            key: key.into(),
            shown: key.into(),
            size: format_size(size),
            raw_size: Some(size),
            modified: modified.into(),
            raw_modified: Some(modified.into()),
            storage_class: class.map(str::to_string),
            ext_lower: extract_ext_lower(key),
            folder: Location::objects("p1", "b1", ""),
            entry: Entry {
                name: key.into(),
                kind: EntryKind::File,
                size: Some(size),
                modified: Some(modified.into()),
                prefix: None,
            },
        }
    }

    #[test]
    fn client_side_filters_and_sorting_work_accurately() {
        let rows = vec![
            row(
                "b.png",
                20 * 1024 * 1024,
                "2026-01-01T00:00:00Z",
                Some("STANDARD"),
            ),
            row(
                "a.tar.gz",
                150 * 1024 * 1024,
                "2026-03-01T00:00:00Z",
                Some("GLACIER"),
            ),
            row("c.json", 512, "2026-02-01T00:00:00Z", Some("STANDARD")),
        ];

        // Images filter
        let (vis, filtered, capped) = filter_and_sort_rows(
            &rows,
            &SearchFilterSpec {
                file_type: SearchTypeFilter::Images,
                ..Default::default()
            },
            100,
        );
        assert_eq!(vis, vec![0]);
        assert_eq!(filtered, 2);
        assert_eq!(capped, 0);

        // Custom ext filter (with leading dot)
        let (vis, _, _) = filter_and_sort_rows(
            &rows,
            &SearchFilterSpec {
                custom_ext: ".json".into(),
                ..Default::default()
            },
            100,
        );
        assert_eq!(vis, vec![2]);

        // Archived + Over 100 MiB
        let (vis, filtered, _) = filter_and_sort_rows(
            &rows,
            &SearchFilterSpec {
                size: SearchSizeFilter::Over100MiB,
                storage_class: SearchClassFilter::Archived,
                ..Default::default()
            },
            100,
        );
        assert_eq!(vis, vec![1]);
        assert_eq!(filtered, 2);

        // Sort by size descending with display cap
        let (vis, filtered, capped) = filter_and_sort_rows(
            &rows,
            &SearchFilterSpec {
                sort: SearchSort::SizeDesc,
                ..Default::default()
            },
            2,
        );
        assert_eq!(vis, vec![1, 0]);
        assert_eq!(filtered, 0);
        assert_eq!(capped, 1);

        // Sort by modified descending
        let (vis, _, _) = filter_and_sort_rows(
            &rows,
            &SearchFilterSpec {
                sort: SearchSort::ModifiedDesc,
                ..Default::default()
            },
            10,
        );
        assert_eq!(vis, vec![1, 2, 0]);
    }
}
