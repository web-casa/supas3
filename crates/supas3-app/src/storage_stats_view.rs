// SPDX-License-Identifier: AGPL-3.0-or-later
//! Cancellable O(1)-memory bucket/prefix storage usage analytics dialog.

use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::format_size;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use supas3_core::commands::storage_stats::{
    SharedStatsProgress, StorageUsageProgress, StorageUsageSummary,
};

pub enum StorageStatsEvent {
    RevealObject {
        profile_id: String,
        bucket: String,
        key: String,
    },
}

pub struct StorageStatsView {
    profile_id: String,
    bucket: String,
    prefix_input: Entity<InputState>,
    running: bool,
    cancelling: bool,
    cancel: Option<Arc<AtomicBool>>,
    progress_slot: Option<SharedStatsProgress>,
    live_progress: StorageUsageProgress,
    summary: Option<StorageUsageSummary>,
    error: Option<String>,
    generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<StorageStatsEvent> for StorageStatsView {}

impl Drop for StorageStatsView {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl StorageStatsView {
    pub fn new(
        profile_id: String,
        bucket: String,
        initial_prefix: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prefix_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_prefix)
                .placeholder(t!("stats.prefix_placeholder").into_owned())
        });
        let sub = cx.subscribe(
            &prefix_input,
            |view: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.start_scan(cx);
                }
            },
        );
        let mut view = Self {
            profile_id,
            bucket,
            prefix_input,
            running: false,
            cancelling: false,
            cancel: None,
            progress_slot: None,
            live_progress: StorageUsageProgress::default(),
            summary: None,
            error: None,
            generation: 0,
            _subscriptions: vec![sub],
        };
        view.start_scan(cx);
        view
    }

    fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Release);
            self.cancelling = true;
        }
        cx.notify();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        if let Some(prev) = self.cancel.take() {
            prev.store(true, Ordering::Release);
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress_slot: SharedStatsProgress = Arc::new(Mutex::new(None));
        self.running = true;
        self.cancelling = false;
        self.cancel = Some(cancel.clone());
        self.progress_slot = Some(progress_slot.clone());
        self.live_progress = StorageUsageProgress::default();
        self.summary = None;
        self.error = None;
        cx.notify();

        // Poll single-slot progress cleanly every 200ms while this scan runs.
        let poll_slot = progress_slot.clone();
        cx.spawn(async move |view, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let snap = poll_slot.lock().ok().and_then(|mut guard| guard.take());
            let keep_going = view
                .update(cx, |view, cx| {
                    if view.generation != generation || !view.running {
                        return false;
                    }
                    if let Some(progress) = snap {
                        view.live_progress = progress;
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();

        let profile_id = self.profile_id.clone();
        let bucket = self.bucket.clone();
        let raw_prefix = self.prefix_input.read(cx).value().trim().to_string();
        let prefix = (!raw_prefix.is_empty()).then_some(raw_prefix);
        cx.spawn(async move |view, cx| {
            let result = requests
                .analyze_prefix_storage_cancellable(
                    profile_id,
                    bucket,
                    prefix,
                    None,
                    cancel,
                    Some(progress_slot),
                )
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                view.running = false;
                view.cancelling = false;
                view.cancel = None;
                view.progress_slot = None;
                match result {
                    Ok(summary) => {
                        view.live_progress = StorageUsageProgress {
                            scanned_pages: summary.scanned_pages,
                            object_count: summary.object_count,
                            total_bytes: summary.total_bytes,
                        };
                        view.summary = Some(summary);
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for StorageStatsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let border = cx.theme().border;
        let secondary_bg = cx.theme().secondary;
        let primary = cx.theme().primary;
        let radius = cx.theme().radius;

        let metric = |label: String, value: String, mono: SharedString| {
            v_flex()
                .flex_1()
                .min_w_0()
                .p_2p5()
                .rounded(radius)
                .border_1()
                .border_color(border)
                .bg(secondary_bg)
                .gap_0p5()
                .child(div().text_xs().text_color(muted).child(label))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .font_family(mono)
                        .truncate()
                        .child(value),
                )
        };

        let total_bytes = self
            .summary
            .as_ref()
            .map_or(self.live_progress.total_bytes, |s| s.total_bytes);
        let object_count = self
            .summary
            .as_ref()
            .map_or(self.live_progress.object_count, |s| s.object_count);
        let scanned_pages = self
            .summary
            .as_ref()
            .map_or(self.live_progress.scanned_pages, |s| s.scanned_pages);

        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(mono.clone())
                                    .text_color(muted)
                                    .child(self.bucket.clone()),
                            )
                            .child(div().flex_1().child(Input::new(&self.prefix_input).small()))
                            .when(self.running, |this| {
                                this.child(
                                    Button::new("stats-cancel")
                                        .outline()
                                        .small()
                                        .loading(self.cancelling)
                                        .disabled(self.cancelling)
                                        .label(
                                            if self.cancelling {
                                                t!("stats.cancelling")
                                            } else {
                                                t!("action.cancel")
                                            }
                                            .into_owned(),
                                        )
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.cancel_scan(cx);
                                        })),
                                )
                            })
                            .when(!self.running, |this| {
                                this.child(
                                    Button::new("stats-scan")
                                        .outline()
                                        .small()
                                        .label(t!("stats.rescan").into_owned())
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.start_scan(cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("stats.prefix_scope_hint").into_owned()),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(metric(
                        t!("stats.total_size").into_owned(),
                        format_size(total_bytes),
                        mono.clone(),
                    ))
                    .child(metric(
                        t!("stats.objects").into_owned(),
                        object_count.to_string(),
                        mono.clone(),
                    ))
                    .child(metric(
                        t!("stats.pages").into_owned(),
                        scanned_pages.to_string(),
                        mono.clone(),
                    )),
            )
            .when(self.running, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("stats.scanning").into_owned()),
                )
            })
            .when_some(self.summary.clone(), |this, summary| {
                let profile_id = self.profile_id.clone();
                let bucket = self.bucket.clone();
                let total = summary.total_bytes.max(1);
                this.when(summary.cancelled || summary.truncated, |this| {
                    let note = if summary.cancelled {
                        t!("stats.cancelled_partial").into_owned()
                    } else {
                        t!("stats.truncated_notice").into_owned()
                    };
                    this.child(
                        div()
                            .p_2()
                            .rounded(radius)
                            .border_1()
                            .border_color(cx.theme().warning)
                            .bg(secondary_bg)
                            .text_xs()
                            .whitespace_normal()
                            .child(note),
                    )
                })
                .child(
                    v_flex()
                        .w_full()
                        .max_h(rems(20.).to_pixels(window.rem_size()))
                        .overflow_y_scrollbar()
                        .gap_3()
                        .pr_2()
                        .child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .child(t!("stats.by_storage_class").into_owned()),
                                )
                                .when(summary.by_storage_class.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(t!("stats.empty").into_owned()),
                                    )
                                })
                                .children(summary.by_storage_class.iter().map(|entry| {
                                    let ratio =
                                        (entry.total_bytes as f64 / total as f64).clamp(0.0, 1.0);
                                    let pct = (ratio * 100.0).round() as u32;
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .justify_between()
                                                .text_xs()
                                                .child(
                                                    div()
                                                        .font_family(mono.clone())
                                                        .child(entry.storage_class.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(mono.clone())
                                                        .text_color(muted)
                                                        .child(format!(
                                                            "{} · {} ({}%)",
                                                            format_size(entry.total_bytes),
                                                            t!(
                                                                "stats.object_count_short",
                                                                count = entry.object_count
                                                            ),
                                                            pct
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .h_1p5()
                                                .rounded_full()
                                                .bg(secondary_bg)
                                                .child(
                                                    div()
                                                        .h_full()
                                                        .rounded_full()
                                                        .bg(primary)
                                                        .w(relative(ratio as f32)),
                                                ),
                                        )
                                })),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .child(t!("stats.largest_objects").into_owned()),
                                )
                                .when(summary.largest_objects.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(t!("stats.empty").into_owned()),
                                    )
                                })
                                .children(summary.largest_objects.iter().enumerate().map(
                                    |(idx, obj)| {
                                        let key = obj.key.clone();
                                        let pid = profile_id.clone();
                                        let bkt = bucket.clone();
                                        let sc = obj.storage_class.clone();
                                        let size = u64::try_from(obj.size).unwrap_or(0);
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .gap_2()
                                            .py_1()
                                            .border_b_1()
                                            .border_color(border)
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .font_family(mono.clone())
                                                    .child(obj.key.clone()),
                                            )
                                            .when_some(sc, |this, sc| {
                                                this.child(
                                                    Tag::new()
                                                        .with_variant(TagVariant::Secondary)
                                                        .small()
                                                        .child(sc),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .w(rems(5.5))
                                                    .flex_shrink_0()
                                                    .text_right()
                                                    .text_xs()
                                                    .font_family(mono.clone())
                                                    .text_color(muted)
                                                    .child(format_size(size)),
                                            )
                                            .child(
                                                Button::new(("stats-reveal", idx))
                                                    .ghost()
                                                    .xsmall()
                                                    .label(t!("stats.locate").into_owned())
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        cx.emit(StorageStatsEvent::RevealObject {
                                                            profile_id: pid.clone(),
                                                            bucket: bkt.clone(),
                                                            key: key.clone(),
                                                        });
                                                    })),
                                            )
                                    },
                                )),
                        ),
                )
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(ErrorDetails::new("stats-error", error).danger())
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("stats-close")
                        .outline()
                        .label(t!("action.close").into_owned())
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.cancel_scan(cx);
                            window.close_dialog(cx);
                        })),
                ),
            )
    }
}
