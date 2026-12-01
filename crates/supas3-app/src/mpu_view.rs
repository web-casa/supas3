// SPDX-License-Identifier: AGPL-3.0-or-later
//! Incomplete / orphan multipart uploads manager dialog.
//!
//! Displays paginated `ListMultipartUploads` entries with ownership badges for
//! active and paused resumable transfers (whose checkboxes stay disabled so
//! `TransferManager` remains the sole writer of job/journal state), optional
//! on-demand `ListParts` inspection, ">7d orphan" quick selection, and
//! confirmed batch abort.

use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::{format_modified, format_size};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};
use supas3_core::commands::multipart::{
    AbortMultipartTarget, BatchAbortResult, MultipartOwnership, MultipartPartsSummary,
    MultipartUploadItem,
};

const SEVEN_DAYS_MILLIS: i64 = 7 * 24 * 60 * 60 * 1000;

enum PartsInspectState {
    Loading,
    Loaded(MultipartPartsSummary),
    Failed(String),
}

pub struct MultipartUploadsView {
    profile_id: String,
    bucket: String,
    prefix_input: Entity<InputState>,
    items: Vec<MultipartUploadItem>,
    selected: HashSet<(String, String)>,
    parts: HashMap<String, PartsInspectState>,
    next_key_marker: Option<String>,
    next_upload_id_marker: Option<String>,
    truncated: bool,
    scanned_pages: u32,
    loading: bool,
    aborting: bool,
    confirming_abort: bool,
    error: Option<String>,
    summary: Option<BatchAbortResult>,
    generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl MultipartUploadsView {
    pub fn new(
        profile_id: String,
        bucket: String,
        initial_prefix: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prefix_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_prefix.unwrap_or_default())
                .placeholder(t!("mpu.prefix_placeholder").into_owned())
        });
        let sub = cx.subscribe(
            &prefix_input,
            |view: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.reload(cx);
                }
            },
        );
        let mut view = Self {
            profile_id,
            bucket,
            prefix_input,
            items: Vec::new(),
            selected: HashSet::new(),
            parts: HashMap::new(),
            next_key_marker: None,
            next_upload_id_marker: None,
            truncated: false,
            scanned_pages: 0,
            loading: false,
            aborting: false,
            confirming_abort: false,
            error: None,
            summary: None,
            generation: 0,
            _subscriptions: vec![sub],
        };
        view.reload(cx);
        view
    }

    fn current_prefix(&self, cx: &App) -> Option<String> {
        let raw = self.prefix_input.read(cx).value().trim().to_string();
        (!raw.is_empty()).then_some(raw)
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.aborting {
            return;
        }
        self.generation += 1;
        self.items.clear();
        self.selected.clear();
        self.parts.clear();
        self.next_key_marker = None;
        self.next_upload_id_marker = None;
        self.truncated = false;
        self.scanned_pages = 0;
        self.confirming_abort = false;
        self.error = None;
        self.load_page(None, None, cx);
    }

    fn load_page(
        &mut self,
        key_marker: Option<String>,
        upload_id_marker: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        let generation = self.generation;
        self.loading = true;
        self.error = None;
        cx.notify();
        let profile_id = self.profile_id.clone();
        let bucket = self.bucket.clone();
        let prefix = self.current_prefix(cx);
        cx.spawn(async move |view, cx| {
            let result = requests
                .list_multipart_uploads(
                    profile_id,
                    bucket,
                    prefix,
                    key_marker,
                    upload_id_marker,
                    None,
                )
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                view.loading = false;
                match result {
                    Ok(page) => {
                        let mut existing: HashSet<(String, String)> = view
                            .items
                            .iter()
                            .map(|i| (i.key.clone(), i.upload_id.clone()))
                            .collect();
                        for item in page.items {
                            if existing.insert((item.key.clone(), item.upload_id.clone())) {
                                view.items.push(item);
                            }
                        }
                        view.truncated = page.truncated;
                        view.next_key_marker = page.next_key_marker;
                        view.next_upload_id_marker = page.next_upload_id_marker;
                        view.scanned_pages = view.scanned_pages.saturating_add(page.scanned_pages);
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn inspect_parts(&mut self, key: String, upload_id: String, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let generation = self.generation;
        self.parts
            .insert(upload_id.clone(), PartsInspectState::Loading);
        cx.notify();
        let profile_id = self.profile_id.clone();
        let bucket = self.bucket.clone();
        let uid = upload_id.clone();
        cx.spawn(async move |view, cx| {
            let result = requests
                .inspect_multipart_upload_parts(profile_id, bucket, key, uid.clone())
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                let state = match result {
                    Ok(summary) => PartsInspectState::Loaded(summary),
                    Err(err) => PartsInspectState::Failed(err),
                };
                view.parts.insert(uid, state);
                cx.notify();
            });
        })
        .detach();
    }

    fn select_older_than_7d(&mut self, cx: &mut Context<Self>) {
        let now_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        let cutoff = now_millis.saturating_sub(SEVEN_DAYS_MILLIS);
        self.selected.clear();
        for item in &self.items {
            if !item.ownership.is_protected()
                && item.initiated_millis.is_some_and(|ts| ts <= cutoff)
            {
                self.selected
                    .insert((item.key.clone(), item.upload_id.clone()));
            }
        }
        self.confirming_abort = false;
        cx.notify();
    }

    fn abort_selected(&mut self, cx: &mut Context<Self>) {
        if self.aborting || self.selected.is_empty() {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        let targets: Vec<AbortMultipartTarget> = self
            .items
            .iter()
            .filter(|item| {
                !item.ownership.is_protected()
                    && self
                        .selected
                        .contains(&(item.key.clone(), item.upload_id.clone()))
            })
            .map(|item| AbortMultipartTarget {
                key: item.key.clone(),
                upload_id: item.upload_id.clone(),
            })
            .collect();
        if targets.is_empty() {
            self.confirming_abort = false;
            self.error = Some(t!("mpu.none_eligible").into_owned());
            cx.notify();
            return;
        }
        let generation = self.generation;
        self.aborting = true;
        self.confirming_abort = false;
        self.error = None;
        self.summary = None;
        cx.notify();
        let profile_id = self.profile_id.clone();
        let bucket = self.bucket.clone();
        cx.spawn(async move |view, cx| {
            let result = requests
                .abort_multipart_uploads(profile_id, bucket, targets)
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                view.aborting = false;
                match result {
                    Ok(summary) => {
                        view.summary = Some(summary);
                        view.reload(cx);
                    }
                    Err(error) => {
                        view.error = Some(error);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn short_id(id: &str) -> String {
        if id.chars().count() <= 14 {
            id.to_string()
        } else {
            let head: String = id.chars().take(12).collect();
            format!("{head}…")
        }
    }

    fn render_row(
        &self,
        index: usize,
        item: &MultipartUploadItem,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let protected = item.ownership.is_protected();
        let pair = (item.key.clone(), item.upload_id.clone());
        let checked = self.selected.contains(&pair);
        let initiated = item
            .initiated
            .as_deref()
            .map(format_modified)
            .unwrap_or_else(|| t!("properties.unknown").into_owned());
        let parts_state = self.parts.get(&item.upload_id);

        let key_for_toggle = item.key.clone();
        let uid_for_toggle = item.upload_id.clone();
        let key_for_inspect = item.key.clone();
        let uid_for_inspect = item.upload_id.clone();

        let ownership_badge = match &item.ownership {
            MultipartOwnership::None => None,
            MultipartOwnership::ActiveTransfer { .. } => Some((
                TagVariant::Info,
                t!("mpu.badge_active").into_owned(),
                t!("mpu.protected_hint").into_owned(),
            )),
            MultipartOwnership::PausedResumable { .. } => Some((
                TagVariant::Warning,
                t!("mpu.badge_paused").into_owned(),
                t!("mpu.protected_hint").into_owned(),
            )),
        };

        v_flex()
            .w_full()
            .px_2()
            .py_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        Checkbox::new(("mpu-check", index))
                            .checked(checked)
                            .disabled(protected || self.aborting)
                            .on_click(cx.listener(move |view, next: &bool, _, cx| {
                                let pair = (key_for_toggle.clone(), uid_for_toggle.clone());
                                if *next {
                                    view.selected.insert(pair);
                                } else {
                                    view.selected.remove(&pair);
                                }
                                view.confirming_abort = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_family(mono.clone())
                                    .truncate()
                                    .child(item.key.clone()),
                            )
                            .child(
                                h_flex()
                                    .gap_3()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .child(Self::short_id(&item.upload_id)),
                                    )
                                    .child(div().font_family(mono.clone()).child(initiated))
                                    .when_some(item.storage_class.clone(), |this, sc| {
                                        this.child(div().child(sc))
                                    }),
                            ),
                    )
                    .when_some(ownership_badge, |this, (variant, label, hint)| {
                        this.child(
                            v_flex()
                                .items_end()
                                .gap_0p5()
                                .child(Tag::new().with_variant(variant).small().child(label))
                                .child(div().text_xs().text_color(muted).child(hint)),
                        )
                    })
                    .child(match parts_state {
                        None => Button::new(("mpu-inspect", index))
                            .ghost()
                            .xsmall()
                            .label(t!("mpu.inspect_parts").into_owned())
                            .disabled(self.aborting)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.inspect_parts(
                                    key_for_inspect.clone(),
                                    uid_for_inspect.clone(),
                                    cx,
                                );
                            }))
                            .into_any_element(),
                        Some(PartsInspectState::Loading) => div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("view.loading").into_owned())
                            .into_any_element(),
                        Some(PartsInspectState::Loaded(summary)) => {
                            let plus = if summary.truncated { "+" } else { "" };
                            div()
                                .text_xs()
                                .font_family(mono)
                                .text_color(muted)
                                .child(
                                    t!(
                                        "mpu.parts_summary",
                                        count = format!("{}{plus}", summary.part_count),
                                        size = format_size(summary.uploaded_bytes)
                                    )
                                    .into_owned(),
                                )
                                .into_any_element()
                        }
                        Some(PartsInspectState::Failed(err)) => div()
                            .max_w(rems(12.))
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().danger)
                            .child(err.clone())
                            .into_any_element(),
                    }),
            )
            .into_any_element()
    }
}

impl Render for MultipartUploadsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let border = cx.theme().border;
        let secondary_bg = cx.theme().secondary;
        let radius = cx.theme().radius;
        let selected_count = self.selected.len();
        let has_more = self.truncated && self.next_key_marker.is_some();
        let next_key = self.next_key_marker.clone();
        let next_uid = self.next_upload_id_marker.clone();

        let rows: Vec<AnyElement> = self
            .items
            .iter()
            .enumerate()
            .map(|(idx, item)| self.render_row(idx, item, cx))
            .collect();
        let empty = rows.is_empty() && !self.loading && self.error.is_none();

        let summary_text = self.summary.as_ref().map(|res| {
            t!(
                "mpu.abort_summary",
                aborted = res.aborted,
                gone = res.already_gone,
                protected = res.skipped_protected,
                failed = res.failed.len()
            )
            .into_owned()
        });

        v_flex()
            .w_full()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono)
                            .text_color(muted)
                            .child(self.bucket.clone()),
                    )
                    .child(div().flex_1().child(Input::new(&self.prefix_input).small()))
                    .child(
                        Button::new("mpu-filter-go")
                            .outline()
                            .small()
                            .label(t!("action.refresh").into_owned())
                            .disabled(self.loading || self.aborting)
                            .on_click(cx.listener(|view, _, _, cx| view.reload(cx))),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div().text_xs().text_color(muted).child(
                            t!(
                                "mpu.count_status",
                                count = self.items.len(),
                                selected = selected_count
                            )
                            .into_owned(),
                        ),
                    )
                    .child(
                        Button::new("mpu-select-old")
                            .ghost()
                            .xsmall()
                            .label(t!("mpu.select_older_7d").into_owned())
                            .disabled(self.loading || self.aborting || self.items.is_empty())
                            .on_click(cx.listener(|view, _, _, cx| view.select_older_than_7d(cx))),
                    ),
            )
            .when_some(summary_text, |this, text| {
                this.child(
                    div()
                        .p_2()
                        .rounded(radius)
                        .border_1()
                        .border_color(border)
                        .bg(secondary_bg)
                        .text_xs()
                        .child(text),
                )
            })
            .child(
                v_flex()
                    .w_full()
                    .max_h(rems(20.).to_pixels(window.rem_size()))
                    .overflow_y_scrollbar()
                    .border_1()
                    .border_color(border)
                    .rounded(radius)
                    .children(rows)
                    .when(empty, |this| {
                        this.child(
                            div()
                                .p_4()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("mpu.empty").into_owned()),
                        )
                    })
                    .when(self.loading, |this| {
                        this.child(
                            div()
                                .p_4()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("view.loading").into_owned()),
                        )
                    })
                    .when(has_more, |this| {
                        this.child(
                            h_flex().p_2().child(
                                Button::new("mpu-load-more")
                                    .ghost()
                                    .small()
                                    .label(t!("action.load_more").into_owned())
                                    .disabled(self.loading || self.aborting)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        if !view.loading && !view.aborting {
                                            view.load_page(next_key.clone(), next_uid.clone(), cx);
                                        }
                                    })),
                            ),
                        )
                    })
                    .when(self.truncated && !has_more && !self.loading, |this| {
                        this.child(
                            div()
                                .p_2()
                                .text_xs()
                                .text_color(muted)
                                .whitespace_normal()
                                .child(t!("mpu.truncated_no_marker").into_owned()),
                        )
                    }),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(ErrorDetails::new("mpu-error", error).danger())
            })
            .when(self.confirming_abort, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .p_2()
                        .gap_2()
                        .items_center()
                        .rounded(radius)
                        .border_1()
                        .border_color(cx.theme().danger)
                        .bg(secondary_bg)
                        .child(
                            div().flex_1().text_sm().whitespace_normal().child(
                                t!("mpu.abort_confirm", count = selected_count).into_owned(),
                            ),
                        )
                        .child(
                            Button::new("mpu-cancel-abort")
                                .outline()
                                .small()
                                .label(t!("action.cancel").into_owned())
                                .disabled(self.aborting)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.confirming_abort = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("mpu-confirm-abort")
                                .danger()
                                .small()
                                .label(
                                    t!("mpu.abort_confirm_button", count = selected_count)
                                        .into_owned(),
                                )
                                .loading(self.aborting)
                                .disabled(self.aborting)
                                .on_click(cx.listener(|view, _, _, cx| view.abort_selected(cx))),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        Button::new("mpu-abort-selected")
                            .danger()
                            .label(
                                t!("mpu.abort_selected_ellipsis", count = selected_count)
                                    .into_owned(),
                            )
                            .disabled(
                                selected_count == 0
                                    || self.loading
                                    || self.aborting
                                    || self.confirming_abort,
                            )
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.confirming_abort = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("mpu-close")
                            .outline()
                            .label(t!("action.close").into_owned())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    }
}
