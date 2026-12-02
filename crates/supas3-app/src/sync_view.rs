// SPDX-License-Identifier: AGPL-3.0-or-later
//! One-way folder synchronization view (Local → Cloud Upload or Cloud → Local
//! Download): compare first, review every change, collision, archive state,
//! and verified target folder, then start. Lives inside a workspace dialog.

use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::format_size;
use crate::object_actions::{
    brief_error, split_patterns, sync_action_key, SyncCounts, SyncFilters, SyncPair,
};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::sync::Preview;

/// How many compared files are listed; the counts cover all of them.
const LISTED: usize = 200;

enum Comparison {
    NotRun,
    Running,
    Done(Preview),
    Failed(String),
}

/// Events emitted by [`SyncView`] to its parent workspace.
pub enum SyncViewEvent {
    /// Save the current folder pair and filters as a scheduled sync job.
    /// Deliberately excludes one-off `replace_agreed` so future scheduled
    /// replacements require fresh explicit consent.
    SaveAsJob(SyncPair, SyncFilters),
    /// Release a cached backend preview plan immediately when discarded.
    DiscardPlan(String),
}

pub struct SyncView {
    pair: SyncPair,
    /// Leave files that already exist on the destination side alone, without comparing.
    skip_existing: bool,
    include: Entity<InputState>,
    exclude: Entity<InputState>,
    comparison: Comparison,
    /// The user agreed to replace destination files that differ.
    replace_agreed: bool,
    /// In Download mode, the user acknowledged skipping archived objects.
    ack_skip_archived: bool,
    starting: bool,
    start_error: Option<String>,
    /// Counts comparisons, so only the latest answer is shown.
    generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SyncViewEvent> for SyncView {}

impl SyncView {
    pub fn new(pair: SyncPair, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pattern_input = |placeholder: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let include = pattern_input(t!("sync.include_placeholder").into_owned(), window, cx);
        let exclude = pattern_input(t!("sync.exclude_placeholder").into_owned(), window, cx);
        let subscriptions = vec![
            cx.subscribe(&include, Self::on_filter),
            cx.subscribe(&exclude, Self::on_filter),
        ];
        let mut view = Self {
            pair,
            skip_existing: false,
            include,
            exclude,
            _subscriptions: subscriptions,
            comparison: Comparison::NotRun,
            replace_agreed: false,
            ack_skip_archived: false,
            starting: false,
            start_error: None,
            generation: 0,
        };
        view.compare(cx);
        view
    }

    fn counts(&self) -> SyncCounts {
        match &self.comparison {
            Comparison::Done(preview) => SyncCounts {
                new_files: preview.new_files,
                changed_files: preview.changed_files,
                unverified_files: preview.unverified_files,
                archived_files: preview.archived_files,
                blocked_entries: preview.blocked_entries,
            },
            _ => SyncCounts::default(),
        }
    }

    fn target_verified(&self) -> bool {
        if self.pair.direction.is_upload() {
            return matches!(self.comparison, Comparison::Done(_));
        }
        matches!(
            &self.comparison,
            Comparison::Done(preview) if preview.target_folder_identity.is_some()
        )
    }

    /// Emits `DiscardPlan` for any cached preview plan and bumps `generation`
    /// so any still-running comparison will discard its late result immediately.
    pub fn discard_cached_plan(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        if let Comparison::Done(preview) = &self.comparison {
            let plan_id = preview.id.clone();
            cx.emit(SyncViewEvent::DiscardPlan(plan_id));
        }
    }

    /// Changed filters make the comparison out of date; Enter compares.
    fn on_filter(&mut self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>) {
        match event {
            InputEvent::Change => self.mark_stale(cx),
            InputEvent::PressEnter { .. } => self.compare(cx),
            _ => {}
        }
    }

    pub fn is_starting(&self) -> bool {
        self.starting
    }

    fn filters(&self, cx: &App) -> SyncFilters {
        SyncFilters {
            include: split_patterns(&self.include.read(cx).value()),
            exclude: split_patterns(&self.exclude.read(cx).value()),
            skip_existing: self.skip_existing,
        }
    }

    /// Drops a comparison that no longer matches the filters, so a sync
    /// cannot start from it.
    fn mark_stale(&mut self, cx: &mut Context<Self>) {
        self.discard_cached_plan(cx);
        self.generation += 1;
        self.replace_agreed = false;
        self.ack_skip_archived = false;
        self.comparison = Comparison::NotRun;
        cx.notify();
    }

    fn choose_local_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.starting || matches!(self.comparison, Comparison::Running) {
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("jobs.choose_folder").into_owned().into()),
        });
        let generation = self.generation;
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation || view.starting {
                    return;
                }
                view.pair.local = folder;
                view.compare(cx);
            });
        })
        .detach();
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        self.discard_cached_plan(cx);
        self.generation += 1;
        let generation = self.generation;
        self.replace_agreed = false;
        self.ack_skip_archived = false;
        self.start_error = None;
        let Some(requests) = AppBackend::requests(cx) else {
            self.comparison = Comparison::Failed(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.comparison = Comparison::Running;
        cx.notify();
        let (pair, filters) = (self.pair.clone(), self.filters(cx));
        cx.spawn(async move |view, cx| {
            let requests_cleanup = requests.clone();
            let result = requests.compare_for_sync(pair, filters).await;
            let orphan_plan_id = result.as_ref().ok().map(|p| p.id.clone());
            if view
                .update(cx, |view, cx| {
                    if view.generation == generation {
                        view.comparison = match result {
                            Ok(preview) => Comparison::Done(preview),
                            Err(error) => Comparison::Failed(error),
                        };
                        cx.notify();
                    } else if let Ok(stale) = result {
                        cx.emit(SyncViewEvent::DiscardPlan(stale.id));
                    }
                })
                .is_err()
            {
                if let Some(plan_id) = orphan_plan_id {
                    let _ = requests_cleanup.discard_sync_plan(plan_id).await;
                }
            }
        })
        .detach();
    }

    pub fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Comparison::Done(preview) = &self.comparison else {
            return;
        };
        let counts = self.counts();
        if self.starting
            || !counts.may_start(
                self.replace_agreed,
                self.ack_skip_archived,
                self.target_verified(),
            )
        {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.start_error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        let (profile_id, plan_id) = (self.pair.profile_id.clone(), preview.id.clone());
        let replace = counts.replaced() > 0 && self.replace_agreed;
        let ack_archived = counts.archived_files > 0 && self.ack_skip_archived;
        let is_download = self.pair.direction.is_download();
        self.generation += 1;
        self.starting = true;
        self.start_error = None;
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let discard_plan_id = plan_id.clone();
            let requests_cleanup = requests.clone();
            let result = requests
                .start_sync(profile_id, plan_id, replace, ack_archived)
                .await;
            if result.is_err() {
                let _ = requests_cleanup.discard_sync_plan(discard_plan_id).await;
            }
            let _ = view.update_in(cx, |view, window, cx| {
                view.starting = false;
                match result {
                    Ok(count) => {
                        view.comparison = Comparison::NotRun;
                        window.close_dialog(cx);
                        let msg = if is_download {
                            t!("sync.dl_started", count = count).into_owned()
                        } else {
                            t!("sync.started", count = count).into_owned()
                        };
                        window.push_notification(
                            (NotificationType::Success, SharedString::from(msg)),
                            cx,
                        );
                    }
                    Err(error) => {
                        // A plan can be used once and expires; compare again.
                        view.start_error = Some(error);
                        view.comparison = Comparison::NotRun;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_summary(&self, preview: &Preview, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let is_download = self.pair.direction.is_download();
        let line = |label: String, count: usize| {
            h_flex()
                .gap_2()
                .text_sm()
                .child(div().w(rems(4.)).text_right().child(count.to_string()))
                .child(div().text_color(muted).child(label))
        };
        let new_label = if is_download {
            t!("sync.dl_count_new").into_owned()
        } else {
            t!("sync.count_new").into_owned()
        };
        let changed_label = if is_download {
            t!("sync.dl_count_changed").into_owned()
        } else {
            t!("sync.count_changed").into_owned()
        };
        let unverified_label = if is_download {
            t!("sync.dl_count_unverified").into_owned()
        } else {
            t!("sync.count_unverified").into_owned()
        };
        let skipped_label = if is_download {
            t!("sync.dl_count_skipped").into_owned()
        } else {
            t!("sync.count_skipped").into_owned()
        };
        let other_only_label = if is_download {
            t!("sync.dl_count_local_only").into_owned()
        } else {
            t!("sync.count_remote_only").into_owned()
        };
        let total_text = if is_download {
            t!("sync.dl_total", size = format_size(preview.transfer_bytes)).into_owned()
        } else {
            t!(
                "sync.upload_total",
                size = format_size(preview.transfer_bytes)
            )
            .into_owned()
        };
        v_flex()
            .gap_1()
            .child(line(new_label, preview.new_files))
            .child(line(changed_label, preview.changed_files))
            .when(preview.unverified_files > 0, |this| {
                this.child(line(unverified_label, preview.unverified_files))
            })
            .child(line(
                t!("sync.count_unchanged").into_owned(),
                preview.unchanged_files,
            ))
            .when(preview.skipped_files > 0, |this| {
                this.child(line(skipped_label, preview.skipped_files))
            })
            .when(preview.archived_files > 0, |this| {
                this.child(line(
                    t!("sync.dl_count_archived").into_owned(),
                    preview.archived_files,
                ))
            })
            .when(preview.blocked_entries > 0, |this| {
                this.child(line(
                    t!("sync.dl_count_blocked").into_owned(),
                    preview.blocked_entries,
                ))
            })
            .when(preview.other_side_only_files > 0, |this| {
                this.child(line(other_only_label, preview.other_side_only_files))
            })
            .child(div().pt_1().text_sm().child(total_text))
    }

    fn render_entries(
        &self,
        preview: &Preview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let warning = cx.theme().warning;
        let listed: Vec<_> = preview
            .entries
            .iter()
            .filter(|entry| entry.action != "Unchanged")
            .collect();
        let hidden = listed.len().saturating_sub(LISTED);
        let prefix_len = self.pair.prefix.len();
        v_flex()
            .w_full()
            .max_h(rems(12.).to_pixels(window.rem_size()))
            .overflow_y_scrollbar()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .children(listed.into_iter().take(LISTED).map(|entry| {
                let action_color = match entry.action.as_str() {
                    "Blocked" => danger,
                    "Archived" => warning,
                    _ => muted,
                };
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_3()
                    .text_xs()
                    .child(
                        div().flex_1().min_w(rems(8.)).truncate().child(
                            entry
                                .key
                                .get(prefix_len..)
                                .unwrap_or(&entry.key)
                                .to_string(),
                        ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(muted)
                            .child(format_size(entry.size)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_right()
                            .text_color(action_color)
                            .child(t!(sync_action_key(&entry.action)).into_owned()),
                    )
            }))
            .when(hidden > 0, |this| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("sync.more_not_listed", count = hidden).into_owned()),
                )
            })
    }
}

impl Render for SyncView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let is_download = self.pair.direction.is_download();
        let counts = self.counts();
        let verified = self.target_verified();
        let busy = self.starting || matches!(self.comparison, Comparison::Running);
        let save_as_job_disabled =
            self.starting || matches!(self.comparison, Comparison::NotRun | Comparison::Running);

        let local_display = match &self.comparison {
            Comparison::Done(preview) if is_download => preview
                .target_canonical_path
                .clone()
                .unwrap_or_else(|| self.pair.local.display().to_string()),
            _ => self.pair.local.display().to_string(),
        };
        let local_folder_leaf = self
            .pair
            .local
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("folder")
            .to_string();

        let result = match &self.comparison {
            Comparison::NotRun => div()
                .text_sm()
                .text_color(muted)
                .child(t!("sync.not_compared").into_owned())
                .into_any_element(),
            Comparison::Running => div()
                .text_sm()
                .text_color(muted)
                .child(t!("sync.comparing").into_owned())
                .into_any_element(),
            Comparison::Failed(error) => ErrorDetails::new("compare-error", error.clone())
                .danger()
                .into_any_element(),
            Comparison::Done(preview) => {
                let show_entries = counts.transfers() > 0
                    || preview.blocked_entries > 0
                    || preview.archived_files > 0;
                let foreign_non_empty = is_download
                    && preview.target_existing_files > 0
                    && !preview.target_has_prior_sync_records;
                v_flex()
                    .gap_2()
                    .when(is_download, |this| {
                        let status_text = if preview.target_existing_files == 0 {
                            t!("sync.dl_target_empty").into_owned()
                        } else {
                            t!(
                                "sync.dl_target_non_empty",
                                existing = preview.target_existing_files,
                                replaced = counts.replaced()
                            )
                            .into_owned()
                        };
                        this.child(div().text_xs().text_color(muted).child(status_text))
                    })
                    .when(foreign_non_empty, |this| {
                        this.child(
                            Alert::warning(
                                "sync-foreign-folder",
                                t!("sync.dl_target_foreign_warning").into_owned(),
                            )
                            .small(),
                        )
                    })
                    .when(preview.blocked_entries > 0, |this| {
                        this.child(
                            Alert::error(
                                "sync-blocked-alert",
                                t!("sync.blocked_alert", count = preview.blocked_entries)
                                    .into_owned(),
                            )
                            .small(),
                        )
                    })
                    .when(preview.archived_files > 0, |this| {
                        this.child(
                            Alert::warning(
                                "sync-archived-alert",
                                t!("sync.archived_alert", count = preview.archived_files)
                                    .into_owned(),
                            )
                            .small(),
                        )
                    })
                    .child(self.render_summary(preview, cx))
                    .when(show_entries, |this| {
                        this.child(self.render_entries(preview, window, cx))
                    })
                    .when(
                        counts.transfers() == 0
                            && preview.blocked_entries == 0
                            && preview.archived_files == 0,
                        |this| {
                            let nothing_text = match (is_download, preview.skipped_files > 0) {
                                (true, true) => t!("sync.dl_nothing_with_options").into_owned(),
                                (true, false) => t!("sync.dl_nothing").into_owned(),
                                (false, true) => t!("sync.nothing_with_options").into_owned(),
                                (false, false) => t!("sync.nothing_to_upload").into_owned(),
                            };
                            this.child(div().text_sm().text_color(muted).child(nothing_text))
                        },
                    )
                    .into_any_element()
            }
        };

        let (from_value, to_value) = if is_download {
            (self.pair.target_display(), local_display)
        } else {
            (local_display, self.pair.target_display())
        };
        let direction_badge = if is_download {
            Tag::info()
                .small()
                .child(t!("sync.direction_download").into_owned())
        } else {
            Tag::secondary()
                .small()
                .child(t!("sync.direction_upload").into_owned())
        };
        let one_way_note = if is_download {
            t!("sync.dl_one_way_note").into_owned()
        } else {
            t!("sync.one_way_note").into_owned()
        };
        let skip_existing_label = if is_download {
            t!("sync.dl_skip_existing").into_owned()
        } else {
            t!("sync.skip_existing").into_owned()
        };
        let replace_label = if is_download {
            t!(
                "sync.agree_replace_local",
                count = counts.replaced(),
                folder = local_folder_leaf
            )
            .into_owned()
        } else {
            t!("sync.agree_replace", count = counts.replaced()).into_owned()
        };

        let border = cx.theme().border;
        let radius_lg = cx.theme().radius_lg;
        let card_bg = cx.theme().muted.opacity(0.26);
        let mono = cx.theme().mono_font_family.clone();

        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .w_full()
                    .gap_2p5()
                    .p_3()
                    .rounded(radius_lg)
                    .border_1()
                    .border_color(border)
                    .bg(card_bg)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(direction_badge)
                            .child(div().text_xs().text_color(muted).child(one_way_note)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .w(rems(4.))
                                    .flex_shrink_0()
                                    .text_color(muted)
                                    .child(t!("sync.from").into_owned()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(mono.clone())
                                    .text_xs()
                                    .truncate()
                                    .child(from_value),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_sm()
                            .child(
                                div()
                                    .w(rems(4.))
                                    .flex_shrink_0()
                                    .text_color(muted)
                                    .child(t!("sync.to").into_owned()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(mono)
                                    .text_xs()
                                    .truncate()
                                    .child(to_value),
                            )
                            .when(is_download, |this| {
                                this.child(
                                    Button::new("change-local-target")
                                        .outline()
                                        .xsmall()
                                        .label(t!("sync.change_folder_ellipsis").into_owned())
                                        .disabled(busy)
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.choose_local_target(window, cx);
                                        })),
                                )
                            }),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_2p5()
                    .p_3()
                    .rounded(radius_lg)
                    .border_1()
                    .border_color(border)
                    .bg(card_bg)
                    .child(
                        Checkbox::new("skip-existing")
                            .label(skip_existing_label)
                            .checked(self.skip_existing)
                            .disabled(busy)
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                view.skip_existing = *checked;
                                view.compare(cx);
                            })),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(t!("sync.include").into_owned()),
                                    )
                                    .child(
                                        Input::new(&self.include).small().disabled(self.starting),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(t!("sync.exclude").into_owned()),
                                    )
                                    .child(
                                        Input::new(&self.exclude).small().disabled(self.starting),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("sync.patterns_hint").into_owned()),
                    ),
            )
            .child(result)
            .when(
                counts.archived_files > 0 && counts.blocked_entries == 0,
                |this| {
                    this.child(
                        Checkbox::new("ack-skip-archived")
                            .label(
                                t!("sync.ack_skip_archived", count = counts.archived_files)
                                    .into_owned(),
                            )
                            .checked(self.ack_skip_archived)
                            .disabled(busy)
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                view.ack_skip_archived = *checked;
                                cx.notify();
                            })),
                    )
                },
            )
            .when(
                counts.replaced() > 0 && counts.blocked_entries == 0,
                |this| {
                    this.child(
                        Checkbox::new("agree-replace")
                            .label(replace_label)
                            .checked(self.replace_agreed)
                            .disabled(busy)
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                view.replace_agreed = *checked;
                                cx.notify();
                            })),
                    )
                },
            )
            .when_some(self.start_error.clone(), |this, error| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(t!("sync.start_failed", detail = brief_error(&error)).into_owned()),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        Button::new("save-as-job")
                            .ghost()
                            .label(t!("sync.save_as_job").into_owned())
                            .disabled(save_as_job_disabled)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.discard_cached_plan(cx);
                                cx.emit(SyncViewEvent::SaveAsJob(
                                    view.pair.clone(),
                                    view.filters(cx),
                                ));
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("compare-again")
                            .ghost()
                            .label(t!("sync.compare_again").into_owned())
                            .disabled(busy)
                            .on_click(cx.listener(|view, _, _, cx| view.compare(cx))),
                    )
                    .child(
                        Button::new("cancel-sync")
                            .ghost()
                            .label(t!("action.cancel").into_owned())
                            .disabled(self.starting)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.discard_cached_plan(cx);
                                window.close_dialog(cx);
                            })),
                    )
                    .child(
                        Button::new("start-sync")
                            .primary()
                            .label(t!("sync.start").into_owned())
                            .loading(self.starting)
                            .disabled(
                                busy || !counts.may_start(
                                    self.replace_agreed,
                                    self.ack_skip_archived,
                                    verified,
                                ),
                            )
                            .on_click(cx.listener(|view, _, window, cx| view.start(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Comparison, SyncView, SyncViewEvent};
    use crate::object_actions::SyncPair;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, Window, WindowBounds, WindowOptions,
    };
    use rust_i18n::t;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use supas3_core::commands::sync::{Entry, Preview};
    use supas3_core::fsutil::FolderIdentity;
    use supas3_core::transfer::controls::SyncDirection;

    fn sample_download_preview(blocked: usize, archived: usize, verified: bool) -> Preview {
        Preview {
            id: "plan-dl-42".into(),
            direction: SyncDirection::Download,
            target_canonical_path: Some("/tmp/local-mirror".into()),
            target_folder_identity: verified.then_some(FolderIdentity {
                volume: 1,
                index: 2,
            }),
            target_existing_files: 5,
            target_has_prior_sync_records: false,
            new_files: 2,
            changed_files: 1,
            unverified_files: 0,
            unchanged_files: 3,
            other_side_only_files: 4,
            transfer_bytes: 1024,
            filtered_files: 0,
            skipped_files: 0,
            archived_files: archived,
            blocked_entries: blocked,
            entries: vec![
                Entry {
                    key: "docs/readme.md".into(),
                    action: "new".into(),
                    size: 512,
                    detail: None,
                },
                Entry {
                    key: "cold/glacier.bin".into(),
                    action: "archived".into(),
                    size: 2048,
                    detail: Some("GLACIER".into()),
                },
            ],
        }
    }

    #[test]
    fn download_locale_copy_contains_no_upload_terminology() {
        for locale in ["en", "zh-CN"] {
            let keys = [
                t!(
                    "sync.dl_summary",
                    locale = locale,
                    new = 1,
                    changed = 2,
                    unchanged = 3,
                    size = "1 KB"
                ),
                t!("sync.dl_skip_existing", locale = locale),
                t!("sync.dl_target_label", locale = locale),
                t!("sync.dl_foreign_folder_warn", locale = locale, count = 5),
                t!("sync.dl_action_new", locale = locale),
                t!("sync.dl_action_changed", locale = locale),
                t!("sync.dl_action_unverified", locale = locale),
                t!("sync.dl_other_side_note", locale = locale, count = 4),
                t!("sync.dl_unchanged_summary", locale = locale, count = 3),
                t!("sync.dl_skipped_summary", locale = locale, count = 2),
                t!("sync.agree_replace_local", locale = locale, count = 1),
                t!("sync.direction_download", locale = locale),
            ];
            for text in keys {
                let lower = text.to_lowercase();
                assert!(
                    !lower.contains("upload") && !text.contains("上传"),
                    "download locale string ({locale}) must not mention upload: {text}"
                );
            }
        }
    }

    #[gpui_kit::test]
    async fn download_sync_view_gates_start_and_emits_discard_plan(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        struct Host {
            view: Entity<SyncView>,
        }

        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p_4().child(self.view.clone())
            }
        }

        cx.update(gpui_kit::init);
        let discarded: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let discarded_sub = discarded.clone();
        let pair = SyncPair {
            direction: SyncDirection::Download,
            local: PathBuf::from("/tmp/local-mirror"),
            profile_id: "p1".into(),
            bucket: "media".into(),
            prefix: "releases/".into(),
        };

        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let view = cx.new(|cx| SyncView::new(pair.clone(), window, cx));
                    cx.subscribe(&view, move |_, _, event: &SyncViewEvent, _| {
                        if let SyncViewEvent::DiscardPlan(id) = event {
                            discarded_sub.borrow_mut().push(id.clone());
                        }
                    })
                    .detach();
                    Host { view }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            let view = host.read(cx).view.clone();

            // 1. Blocked entries hard-block Start even with all consents checked.
            view.update(cx, |v, cx| {
                v.comparison = Comparison::Done(sample_download_preview(1, 1, true));
                v.replace_agreed = true;
                v.ack_skip_archived = true;
                cx.notify();
            });
            window.render_frame(cx);
            {
                let v = view.read(cx);
                assert!(
                    !v.counts().may_start(
                        v.replace_agreed,
                        v.ack_skip_archived,
                        v.target_verified()
                    ),
                    "blocked entries must hard-block Start"
                );
            }

            // 2. Unverified target folder blocks Start in Download mode.
            view.update(cx, |v, cx| {
                v.comparison = Comparison::Done(sample_download_preview(0, 0, false));
                v.replace_agreed = true;
                cx.notify();
            });
            window.render_frame(cx);
            {
                let v = view.read(cx);
                assert!(
                    !v.target_verified(),
                    "Download preview without folder identity must be unverified"
                );
                assert!(!v.counts().may_start(
                    v.replace_agreed,
                    v.ack_skip_archived,
                    v.target_verified()
                ));
            }

            // 3. Archived objects require ack_skip_archived; verified + all consents allow Start.
            view.update(cx, |v, cx| {
                v.comparison = Comparison::Done(sample_download_preview(0, 2, true));
                v.replace_agreed = true;
                v.ack_skip_archived = false;
                cx.notify();
            });
            window.render_frame(cx);
            {
                let v = view.read(cx);
                assert!(!v.counts().may_start(
                    v.replace_agreed,
                    v.ack_skip_archived,
                    v.target_verified()
                ));
            }
            view.update(cx, |v, cx| {
                v.ack_skip_archived = true;
                cx.notify();
            });
            window.render_frame(cx);
            {
                let v = view.read(cx);
                assert!(v.counts().may_start(
                    v.replace_agreed,
                    v.ack_skip_archived,
                    v.target_verified()
                ));
            }

            // 4. Discarding cached plan emits DiscardPlan with the preview ID.
            view.update(cx, |v, cx| v.mark_stale(cx));
            window.render_frame(cx);
        })
        .unwrap();

        assert_eq!(*discarded.borrow(), vec!["plan-dl-42".to_string()]);
    }
}
