// SPDX-License-Identifier: AGPL-3.0-or-later
//! Responsive modal text diff view for comparing two pinned S3 object versions.
//!
//! Security & responsiveness guarantees:
//! - Both versions are fetched once (`<= 2 MiB` each) and cached in memory for
//!   the lifetime of the dialog; toggling Split/Unified, Ignore CRLF/BOM, or
//!   Swapping `A ↔ B` never re-fetches over the network.
//! - Patch generation always passes fixed pure-ASCII synthetic headers
//!   (`"a/old"`, `"b/new"`) to `similar` and hides `Diff`'s built-in file
//!   header (`.header_visible(false)`), eliminating S3 object key newline/quote
//!   patch-header injection by construction.
//! - Triple performance guardrails: O(N) `MAX_DIFF_LINES = 20_000` pre-check,
//!   500ms Myers diff deadline, `MAX_PATCH_BYTES = 8 MiB` ceiling, and dual
//!   `syntect` line/byte caps (`4 KiB` line / `512 KiB` file).

use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::{format_modified, format_size};
use crate::object_actions::{short_version_id, ObjectRef};
use crate::syntax;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::diff::{Diff, DiffFile, DiffMode, DiffState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::borrow::Cow;
use std::time::{Duration, Instant};
use supas3_core::commands::versions::ObjectVersionText;

/// Maximum lines per version before skipping inline diff computation.
pub const MAX_DIFF_LINES: usize = 20_000;

/// Maximum unified patch size accepted into `DiffFile::parse` (8 MiB).
pub const MAX_PATCH_BYTES: usize = 8 * 1024 * 1024;

/// Wall-clock deadline for Myers line diffing on a background worker.
const DIFF_DEADLINE: Duration = Duration::from_millis(500);

/// Metadata summary of one version side shown in the diff header.
#[derive(Debug, Clone)]
pub struct DiffVersionMeta {
    pub version_id: String,
    pub modified: Option<String>,
    pub size: Option<u64>,
}

#[derive(Clone)]
pub enum ComputedDiff {
    Identical {
        normalized_eol_bom: bool,
    },
    TooManyLines {
        old_lines: usize,
        new_lines: usize,
    },
    PatchTooLarge,
    Ready {
        files: Vec<DiffFile>,
        additions: usize,
        deletions: usize,
        eol_bom_only: bool,
        highlight_language: &'static str,
        highlight_degraded: bool,
    },
}

fn count_lines_bounded(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let bytes = text.as_bytes();
    let mut lines = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            lines += 1;
            i += 1;
        } else if bytes[i] == b'\r' {
            lines += 1;
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if !bytes.ends_with(b"\n") && !bytes.ends_with(b"\r") {
        lines += 1;
    }
    lines
}

fn normalize_eol_and_bom(text: &str) -> Cow<'_, str> {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    if stripped.as_bytes().contains(&b'\r') {
        let mut out = String::with_capacity(stripped.len());
        let mut chars = stripped.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push('\n');
            } else {
                out.push(ch);
            }
        }
        Cow::Owned(out)
    } else if stripped.len() != text.len() {
        Cow::Borrowed(stripped)
    } else {
        Cow::Borrowed(text)
    }
}

/// Replaces lone `\r` (not immediately followed by `\n`) with visible `'␍'` so
/// `similar::diff_lines` and `DiffFile::parse` agree on `\n` line boundaries
/// while still surfacing `\r\n` vs `\n` differences when `ignore_eol_and_bom` is false.
fn sanitize_lone_cr(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let has_lone_cr = bytes
        .iter()
        .enumerate()
        .any(|(idx, &b)| b == b'\r' && bytes.get(idx + 1) != Some(&b'\n'));
    if !has_lone_cr {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' && chars.peek() != Some(&'\n') {
            out.push('␍');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Pure, bounded diff computation suitable for background execution and unit testing.
pub fn compute_safe_diff(
    filename_hint: &str,
    old_text: &str,
    new_text: &str,
    ignore_eol_and_bom: bool,
) -> ComputedDiff {
    if old_text == new_text {
        return ComputedDiff::Identical {
            normalized_eol_bom: false,
        };
    }

    let norm_old = normalize_eol_and_bom(old_text);
    let norm_new = normalize_eol_and_bom(new_text);
    let eol_bom_only = norm_old == norm_new;
    if eol_bom_only && ignore_eol_and_bom {
        return ComputedDiff::Identical {
            normalized_eol_bom: true,
        };
    }

    let (old_lines, new_lines) = if ignore_eol_and_bom {
        (
            count_lines_bounded(&norm_old),
            count_lines_bounded(&norm_new),
        )
    } else {
        (count_lines_bounded(old_text), count_lines_bounded(new_text))
    };
    if old_lines > MAX_DIFF_LINES || new_lines > MAX_DIFF_LINES {
        return ComputedDiff::TooManyLines {
            old_lines,
            new_lines,
        };
    }

    let raw_old = if ignore_eol_and_bom {
        Cow::Borrowed("")
    } else {
        sanitize_lone_cr(old_text)
    };
    let raw_new = if ignore_eol_and_bom {
        Cow::Borrowed("")
    } else {
        sanitize_lone_cr(new_text)
    };
    let (src_old, src_new): (&str, &str) = if ignore_eol_and_bom {
        (norm_old.as_ref(), norm_new.as_ref())
    } else {
        (raw_old.as_ref(), raw_new.as_ref())
    };

    let diff = similar::TextDiff::configure()
        .algorithm(similar::Algorithm::Myers)
        .deadline(Instant::now() + DIFF_DEADLINE)
        .diff_lines(src_old, src_new);

    // Fixed pure-ASCII synthetic headers guarantee zero header injection even
    // when S3 object keys contain `\n`, `\r`, quotes, or `+++ ` sequences.
    let patch = diff
        .unified_diff()
        .context_radius(3)
        .header("a/old", "b/new")
        .to_string();

    if patch.len() > MAX_PATCH_BYTES {
        return ComputedDiff::PatchTooLarge;
    }

    let parsed = match DiffFile::parse(&patch) {
        Ok(files) if !files.is_empty() => files,
        Ok(_) => {
            return ComputedDiff::Identical {
                normalized_eol_bom: ignore_eol_and_bom,
            }
        }
        Err(_) => return ComputedDiff::PatchTooLarge,
    };

    let desired_lang = syntax::infer_language(filename_hint);
    let highlight_degraded = desired_lang != "text"
        && (syntax::exceeds_highlight_limits(src_old) || syntax::exceeds_highlight_limits(src_new));
    let highlight_language = if highlight_degraded {
        "text"
    } else {
        desired_lang
    };

    let mut additions = 0usize;
    let mut deletions = 0usize;
    let files: Vec<DiffFile> = parsed
        .into_iter()
        .map(|f| {
            additions += f.additions();
            deletions += f.deletions();
            f.with_language(highlight_language)
        })
        .collect();

    ComputedDiff::Ready {
        files,
        additions,
        deletions,
        eol_bom_only,
        highlight_language,
        highlight_degraded,
    }
}

enum ViewPhase {
    Loading,
    Failed(String),
    Loaded {
        diff_state: Entity<DiffState>,
        outcome: ComputedDiff,
    },
}

pub struct VersionDiffView {
    object: ObjectRef,
    side_a: DiffVersionMeta,
    side_b: DiffVersionMeta,
    cached_texts: Option<(ObjectVersionText, ObjectVersionText)>,
    swapped: bool,
    mode: DiffMode,
    ignore_eol_bom: bool,
    phase: ViewPhase,
    generation: u64,
}

impl VersionDiffView {
    pub fn new(
        object: ObjectRef,
        side_a: DiffVersionMeta,
        side_b: DiffVersionMeta,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            object,
            side_a,
            side_b,
            cached_texts: None,
            swapped: false,
            mode: DiffMode::Split,
            ignore_eol_bom: false,
            phase: ViewPhase::Loading,
            generation: 0,
        };
        view.fetch_versions(cx);
        view
    }

    #[cfg(test)]
    pub(crate) fn from_loaded_for_test(
        object: ObjectRef,
        side_a: DiffVersionMeta,
        side_b: DiffVersionMeta,
        text_a: ObjectVersionText,
        text_b: ObjectVersionText,
        cx: &mut Context<Self>,
    ) -> Self {
        let outcome = compute_safe_diff(&object.key, &text_a.content, &text_b.content, false);
        let files = match &outcome {
            ComputedDiff::Ready { files, .. } => files.clone(),
            _ => Vec::new(),
        };
        let diff_state = cx.new(|cx| {
            DiffState::new(files, cx)
                .with_mode(DiffMode::Split)
                .with_syntax_max_line_length(syntax::HIGHLIGHT_MAX_LINE_BYTES)
                .with_inline_max_line_length(syntax::DIFF_INLINE_MAX_LINE_LEN)
        });
        Self {
            object,
            side_a,
            side_b,
            cached_texts: Some((text_a, text_b)),
            swapped: false,
            mode: DiffMode::Split,
            ignore_eol_bom: false,
            phase: ViewPhase::Loaded {
                diff_state,
                outcome,
            },
            generation: 1,
        }
    }

    fn fetch_versions(&mut self, cx: &mut Context<Self>) {
        if self.side_a.version_id == self.side_b.version_id {
            self.phase = ViewPhase::Failed("Cannot compare a version against itself.".into());
            cx.notify();
            return;
        }
        let max_bytes = supas3_core::commands::versions::MAX_VERSION_DIFF_BYTES;
        if let Some(oversize) = self
            .side_a
            .size
            .filter(|&s| s > max_bytes)
            .or_else(|| self.side_b.size.filter(|&s| s > max_bytes))
        {
            self.phase = ViewPhase::Failed(format!(
                "Version exceeds the 2 MiB diff size limit ({oversize} bytes). Download the version to compare locally."
            ));
            cx.notify();
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.phase = ViewPhase::Failed(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        self.phase = ViewPhase::Loading;
        cx.notify();

        let obj = self.object.clone();
        let vid_a = self.side_a.version_id.clone();
        let vid_b = self.side_b.version_id.clone();
        cx.spawn(async move |view, cx| {
            let res_a = requests.object_version_text(obj.clone(), vid_a).await;
            let text_a = match res_a {
                Ok(t) => t,
                Err(e) => {
                    let _ = view.update(cx, |v, cx| {
                        if v.generation == generation {
                            v.phase = ViewPhase::Failed(e);
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let res_b = requests.object_version_text(obj.clone(), vid_b).await;
            let text_b = match res_b {
                Ok(t) => t,
                Err(e) => {
                    let _ = view.update(cx, |v, cx| {
                        if v.generation == generation {
                            v.phase = ViewPhase::Failed(e);
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let key = obj.key.clone();
            let c_a = text_a.content.clone();
            let c_b = text_b.content.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move { compute_safe_diff(&key, &c_a, &c_b, false) })
                .await;

            let _ = view.update(cx, |v, cx| {
                if v.generation != generation {
                    return;
                }
                v.side_a.size = Some(text_a.size_bytes);
                v.side_b.size = Some(text_b.size_bytes);
                v.cached_texts = Some((text_a, text_b));
                v.apply_computed_diff(outcome, false, cx);
            });
        })
        .detach();
    }

    fn recompute_from_cache_with_swap(&mut self, target_swapped: bool, cx: &mut Context<Self>) {
        let Some((a, b)) = &self.cached_texts else {
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        let (old_text, new_text) = if target_swapped {
            (b.content.clone(), a.content.clone())
        } else {
            (a.content.clone(), b.content.clone())
        };
        let key = self.object.key.clone();
        let ignore = self.ignore_eol_bom;
        cx.spawn(async move |view, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { compute_safe_diff(&key, &old_text, &new_text, ignore) })
                .await;
            let _ = view.update(cx, |v, cx| {
                if v.generation == generation {
                    v.apply_computed_diff(outcome, target_swapped, cx);
                }
            });
        })
        .detach();
    }

    fn recompute_from_cache(&mut self, cx: &mut Context<Self>) {
        self.recompute_from_cache_with_swap(self.swapped, cx);
    }

    fn apply_computed_diff(
        &mut self,
        mut outcome: ComputedDiff,
        target_swapped: bool,
        cx: &mut Context<Self>,
    ) {
        self.swapped = target_swapped;
        let files = match &mut outcome {
            ComputedDiff::Ready { files, .. } => std::mem::take(files),
            _ => Vec::new(),
        };
        let mode = self.mode;
        match &mut self.phase {
            ViewPhase::Loaded {
                diff_state,
                outcome: prev_outcome,
            } => {
                diff_state.update(cx, |state, cx| {
                    state.set_syntax_max_line_length(syntax::HIGHLIGHT_MAX_LINE_BYTES, cx);
                    state.set_inline_max_line_length(syntax::DIFF_INLINE_MAX_LINE_LEN, cx);
                    state.set_mode(mode, cx);
                    state.set_files(files, cx);
                });
                *prev_outcome = outcome;
            }
            _ => {
                let diff_state = cx.new(|cx| {
                    DiffState::new(files, cx)
                        .with_mode(mode)
                        .with_syntax_max_line_length(syntax::HIGHLIGHT_MAX_LINE_BYTES)
                        .with_inline_max_line_length(syntax::DIFF_INLINE_MAX_LINE_LEN)
                });
                self.phase = ViewPhase::Loaded {
                    diff_state,
                    outcome,
                };
            }
        }
        cx.notify();
    }

    pub fn set_mode(&mut self, mode: DiffMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        if let ViewPhase::Loaded { diff_state, .. } = &self.phase {
            diff_state.update(cx, |s, cx| s.set_mode(mode, cx));
        }
        cx.notify();
    }

    pub fn swap_sides(&mut self, cx: &mut Context<Self>) {
        if self.cached_texts.is_none() {
            return;
        }
        self.recompute_from_cache_with_swap(!self.swapped, cx);
    }

    fn active_metas(&self) -> (&DiffVersionMeta, &DiffVersionMeta) {
        if self.swapped {
            (&self.side_b, &self.side_a)
        } else {
            (&self.side_a, &self.side_b)
        }
    }
}

impl Render for VersionDiffView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let mono = cx.theme().mono_font_family.clone();
        let diff_height = (window.viewport_size().height * 0.68)
            .max(rems(20.).to_pixels(window.rem_size()))
            .min(rems(38.).to_pixels(window.rem_size()));

        let (meta_a, meta_b) = self.active_metas();
        let format_meta = |meta: &DiffVersionMeta, key: &'static str| {
            let short = short_version_id(&meta.version_id);
            let mut parts = vec![t!(key, vid = short).into_owned()];
            if let Some(m) = meta.modified.as_deref() {
                parts.push(format_modified(m));
            }
            if let Some(sz) = meta.size {
                parts.push(format_size(sz));
            }
            parts.join(" · ")
        };
        let label_a = format_meta(meta_a, "diff.side_a");
        let label_b = format_meta(meta_b, "diff.side_b");

        let safe_key_display = syntax::sanitize_display_label(&self.object.display());

        let (stats_tag, has_changes, show_eol_banner, highlight_degraded) = match &self.phase {
            ViewPhase::Loaded {
                outcome:
                    ComputedDiff::Ready {
                        additions,
                        deletions,
                        eol_bom_only,
                        highlight_degraded,
                        ..
                    },
                ..
            } => (
                Some(
                    Tag::new()
                        .with_variant(TagVariant::Secondary)
                        .small()
                        .child(
                            t!("diff.stats", added = additions, removed = deletions).into_owned(),
                        ),
                ),
                *additions + *deletions > 0,
                *eol_bom_only,
                *highlight_degraded,
            ),
            ViewPhase::Loaded {
                outcome: ComputedDiff::Identical { normalized_eol_bom },
                ..
            } => (None, false, *normalized_eol_bom, false),
            _ => (None, false, false, false),
        };

        let toolbar = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .flex_wrap()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        TabBar::new("diff-view-mode")
                            .segmented()
                            .small()
                            .selected_index(if self.mode == DiffMode::Split { 0 } else { 1 })
                            .on_click(cx.listener(|view, idx: &usize, _, cx| {
                                let next = if *idx == 0 {
                                    DiffMode::Split
                                } else {
                                    DiffMode::Unified
                                };
                                view.set_mode(next, cx);
                            }))
                            .child(Tab::new().label(t!("diff.mode_split").into_owned()))
                            .child(Tab::new().label(t!("diff.mode_unified").into_owned())),
                    )
                    .child(
                        Button::new("diff-swap-sides")
                            .small()
                            .outline()
                            .label(t!("diff.swap_sides").into_owned())
                            .disabled(self.cached_texts.is_none())
                            .on_click(cx.listener(|view, _, _, cx| view.swap_sides(cx))),
                    )
                    .child(
                        Checkbox::new("diff-ignore-eol")
                            .label(t!("diff.ignore_eol").into_owned())
                            .checked(self.ignore_eol_bom)
                            .disabled(self.cached_texts.is_none())
                            .on_change(cx.listener(|view, checked: &bool, _, cx| {
                                view.ignore_eol_bom = *checked;
                                view.recompute_from_cache(cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .when_some(stats_tag, |this, tag| this.child(tag))
                    .child(
                        Button::new("diff-prev-change")
                            .small()
                            .ghost()
                            .icon(IconName::ChevronUp)
                            .tooltip(t!("diff.prev_change").into_owned())
                            .disabled(!has_changes)
                            .on_click(cx.listener(|view, _, _, cx| {
                                if let ViewPhase::Loaded { diff_state, .. } = &view.phase {
                                    diff_state.update(cx, |s, cx| s.previous_change(cx));
                                }
                            })),
                    )
                    .child(
                        Button::new("diff-next-change")
                            .small()
                            .ghost()
                            .icon(IconName::ChevronDown)
                            .tooltip(t!("diff.next_change").into_owned())
                            .disabled(!has_changes)
                            .on_click(cx.listener(|view, _, _, cx| {
                                if let ViewPhase::Loaded { diff_state, .. } = &view.phase {
                                    diff_state.update(cx, |s, cx| s.next_change(cx));
                                }
                            })),
                    ),
            );

        let version_strip = h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .justify_between()
            .p_2()
            .border_1()
            .border_color(border)
            .rounded_md()
            .text_xs()
            .font_family(mono.clone())
            .child(div().flex_1().min_w_0().truncate().child(label_a))
            .child(div().text_color(muted).child("→"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    .child(label_b),
            );

        let body: AnyElement = match &self.phase {
            ViewPhase::Loading => div()
                .py_8()
                .text_sm()
                .text_color(muted)
                .child(t!("diff.loading").into_owned())
                .into_any_element(),
            ViewPhase::Failed(err) => ErrorDetails::new("version-diff-error", err.clone())
                .danger()
                .into_any_element(),
            ViewPhase::Loaded {
                diff_state,
                outcome,
            } => match outcome {
                ComputedDiff::Identical { normalized_eol_bom } => Alert::info(
                    "diff-identical",
                    if *normalized_eol_bom {
                        t!("diff.eol_bom_only").into_owned()
                    } else {
                        t!("diff.identical").into_owned()
                    },
                )
                .into_any_element(),
                ComputedDiff::TooManyLines {
                    old_lines,
                    new_lines,
                } => Alert::warning(
                    "diff-too-many-lines",
                    t!(
                        "diff.too_many_lines",
                        limit = MAX_DIFF_LINES,
                        old_lines = old_lines,
                        new_lines = new_lines
                    )
                    .into_owned(),
                )
                .into_any_element(),
                ComputedDiff::PatchTooLarge => Alert::warning(
                    "diff-patch-too-large",
                    t!("diff.patch_too_large").into_owned(),
                )
                .into_any_element(),
                ComputedDiff::Ready {
                    highlight_language, ..
                } => div()
                    .w_full()
                    .h(diff_height)
                    .border_1()
                    .border_color(border)
                    .rounded_md()
                    .overflow_hidden()
                    .child(
                        Diff::new(diff_state)
                            .header_visible(false)
                            .line_number(true)
                            .syntax_highlight(*highlight_language != "text"),
                    )
                    .into_any_element(),
            },
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .font_family(mono)
                    .text_color(muted)
                    .truncate()
                    .child(safe_key_display),
            )
            .child(toolbar)
            .child(version_strip)
            .when(show_eol_banner, |this| {
                this.child(
                    Alert::info("diff-eol-banner", t!("diff.eol_bom_only").into_owned()).small(),
                )
            })
            .when(highlight_degraded, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("editor.highlight_degraded").into_owned()),
                )
            })
            .child(body)
            .child(
                h_flex().justify_end().child(
                    Button::new("close-version-diff")
                        .outline()
                        .label(t!("action.close").into_owned())
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_safe_diff, ComputedDiff, DiffVersionMeta, VersionDiffView, MAX_DIFF_LINES,
    };
    use crate::object_actions::ObjectRef;
    use gpui_kit::component::diff::DiffMode;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, TestAppContext, Window, WindowBounds, WindowOptions,
    };
    use std::time::Instant;
    use supas3_core::commands::versions::ObjectVersionText;

    #[test]
    fn compute_safe_diff_handles_identical_crlf_50k_line_guard_and_header_injection() {
        // 1. Exact identical short-circuit
        assert!(matches!(
            compute_safe_diff("config.json", "{\"a\":1}\n", "{\"a\":1}\n", false),
            ComputedDiff::Identical {
                normalized_eol_bom: false
            }
        ));

        // 2. BOM + CRLF difference detected, and ignored when requested
        let crlf_bom = "\u{feff}line1\r\nline2\r\n";
        let lf_clean = "line1\nline2\n";
        match compute_safe_diff("readme.md", crlf_bom, lf_clean, false) {
            ComputedDiff::Ready { eol_bom_only, .. } => assert!(eol_bom_only),
            _ => panic!("expected Ready with eol_bom_only=true"),
        }
        assert!(matches!(
            compute_safe_diff("readme.md", crlf_bom, lf_clean, true),
            ComputedDiff::Identical {
                normalized_eol_bom: true
            }
        ));

        // 3. 50,000-line completely disjoint input hits line cap immediately (< 50ms)
        let mut big_a = String::with_capacity(600_000);
        let mut big_b = String::with_capacity(600_000);
        for i in 0..50_000 {
            big_a.push_str(&format!("alpha-{i}\n"));
            big_b.push_str(&format!("omega-{i}\n"));
        }
        let start = Instant::now();
        let res = compute_safe_diff("huge.log", &big_a, &big_b, false);
        assert!(start.elapsed().as_millis() < 100);
        assert!(matches!(
            res,
            ComputedDiff::TooManyLines {
                old_lines: 50_000,
                new_lines: 50_000
            }
        ));
        const { assert!(50_000 > MAX_DIFF_LINES) };

        // 4. Adversarial S3 key with embedded newlines & unified-diff headers causes ZERO header injection!
        let evil_key = "dir/file.json\n--- a/injected\n+++ b/injected\n@@ -1,1 +1,1 @@\n\"quoted\"";
        match compute_safe_diff(evil_key, "{\n  \"v\": 1\n}\n", "{\n  \"v\": 2\n}\n", false) {
            ComputedDiff::Ready {
                files,
                additions,
                deletions,
                ..
            } => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].path().as_ref(), "new");
                assert!(!files[0].path().contains("injected"));
                assert_eq!(additions, 1);
                assert_eq!(deletions, 1);
            }
            _ => panic!("expected Ready"),
        }

        // 5. Bare `\r` progress output parses cleanly (never PatchTooLarge) and counts toward MAX_DIFF_LINES.
        match compute_safe_diff(
            "progress.log",
            "step 50%\rstep 100%\n",
            "step 50%\rstep 100%\ndone\n",
            false,
        ) {
            ComputedDiff::Ready { additions, .. } => assert_eq!(additions, 1),
            _ => panic!("bare CR log must parse cleanly as Ready"),
        }
        let cr_flood_a = "a\r".repeat(25_000);
        let cr_flood_b = "b\r".repeat(25_000);
        assert!(matches!(
            compute_safe_diff("cr.log", &cr_flood_a, &cr_flood_b, false),
            ComputedDiff::TooManyLines { .. }
        ));
    }

    #[gpui_kit::test]
    async fn version_diff_view_switches_split_unified_and_swaps_from_session_cache(
        cx: &mut TestAppContext,
    ) {
        struct Host {
            view: Entity<VersionDiffView>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p_4().child(self.view.clone())
            }
        }

        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(960.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |_, cx| {
                cx.new(|cx| {
                    let obj = ObjectRef {
                        profile_id: "p1".into(),
                        bucket: "b1".into(),
                        key: "src/config.json".into(),
                    };
                    let view = cx.new(|cx| {
                        VersionDiffView::from_loaded_for_test(
                            obj,
                            DiffVersionMeta {
                                version_id: "v-old".into(),
                                modified: None,
                                size: Some(14),
                            },
                            DiffVersionMeta {
                                version_id: "v-new".into(),
                                modified: None,
                                size: Some(15),
                            },
                            ObjectVersionText {
                                content: "{\n  \"k\": 1\n}\n".into(),
                                version_id: "v-old".into(),
                                e_tag: Some("\"1\"".into()),
                                content_type: Some("application/json".into()),
                                last_modified: None,
                                size_bytes: 13,
                            },
                            ObjectVersionText {
                                content: "{\n  \"k\": 2\n}\n".into(),
                                version_id: "v-new".into(),
                                e_tag: Some("\"2\"".into()),
                                content_type: Some("application/json".into()),
                                last_modified: None,
                                size_bytes: 13,
                            },
                            cx,
                        )
                    });
                    Host { view }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let view = host.read(cx).view.clone();
            assert_eq!(view.read(cx).mode, DiffMode::Split);
            view.update(cx, |v, cx| v.set_mode(DiffMode::Unified, cx));
            window.render_frame(cx);
            assert_eq!(view.read(cx).mode, DiffMode::Unified);

            // Swap A <-> B recomputes from cached_texts with zero backend/network dependency.
            window.click("diff-swap-sides", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(host.read(cx).view.read(cx).swapped);
        })
        .unwrap();
    }
}
