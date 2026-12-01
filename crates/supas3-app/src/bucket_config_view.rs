// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket CORS and Lifecycle configuration dialog: structured read-only rule
//! summary, one-click templates, validated lossless JSON editor, and strict
//! read-only protection whenever unrecognized fields/XML/enums are detected.

use crate::error_details::ErrorDetails;
use crate::syntax;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::bucket_config::{
    cors_templates, lifecycle_templates, validate_and_parse_cors_json,
    validate_and_parse_lifecycle_json, BucketConfigRead, CorsConfigDto, ExpectedBucketConfig,
    LifecycleConfigDto, LifecycleStatusDto, TransitionDefaultMinSizeDto,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketConfigKind {
    Cors,
    Lifecycle,
}

pub enum BucketConfigEvent {
    /// Save validated JSON (or `None` to delete configuration) with mandatory expected snapshot.
    Save {
        kind: BucketConfigKind,
        config_json: Option<String>,
        expected: ExpectedBucketConfig,
    },
    /// Reload live server configuration after an optimistic-concurrency conflict.
    Reload { kind: BucketConfigKind },
}

#[derive(Debug, Clone)]
pub enum InitialBucketConfig {
    Cors(BucketConfigRead<CorsConfigDto>),
    Lifecycle(BucketConfigRead<LifecycleConfigDto>),
}

enum Mode {
    Editable { expected: ExpectedBucketConfig },
    ReadOnly { raw_summary: String, reason: String },
    Unavailable(String),
}

pub struct BucketConfigDialog {
    kind: BucketConfigKind,
    mode: Mode,
    baseline: String,
    active_lang: &'static str,
    text: Entity<EditorState>,
    highlight_degraded: bool,
    busy: bool,
    reloaded_notice: bool,
    problem: Option<String>,
    error: Option<String>,
    _changes: Subscription,
}

impl EventEmitter<BucketConfigEvent> for BucketConfigDialog {}

impl BucketConfigDialog {
    pub fn new(initial: InitialBucketConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (kind, mode, initial_text) = match initial {
            InitialBucketConfig::Cors(read) => match read {
                BucketConfigRead::Empty => (
                    BucketConfigKind::Cors,
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Absent,
                    },
                    String::new(),
                ),
                BucketConfigRead::Editable { json, .. } => (
                    BucketConfigKind::Cors,
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Present(json.clone()),
                    },
                    json,
                ),
                BucketConfigRead::ReadOnly {
                    raw_summary,
                    raw_content,
                    reason,
                } => (
                    BucketConfigKind::Cors,
                    Mode::ReadOnly {
                        raw_summary,
                        reason,
                    },
                    raw_content,
                ),
                BucketConfigRead::Unavailable(msg) => (
                    BucketConfigKind::Cors,
                    Mode::Unavailable(msg),
                    String::new(),
                ),
            },
            InitialBucketConfig::Lifecycle(read) => match read {
                BucketConfigRead::Empty => (
                    BucketConfigKind::Lifecycle,
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Absent,
                    },
                    String::new(),
                ),
                BucketConfigRead::Editable { json, .. } => (
                    BucketConfigKind::Lifecycle,
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Present(json.clone()),
                    },
                    json,
                ),
                BucketConfigRead::ReadOnly {
                    raw_summary,
                    raw_content,
                    reason,
                } => (
                    BucketConfigKind::Lifecycle,
                    Mode::ReadOnly {
                        raw_summary,
                        reason,
                    },
                    raw_content,
                ),
                BucketConfigRead::Unavailable(msg) => (
                    BucketConfigKind::Lifecycle,
                    Mode::Unavailable(msg),
                    String::new(),
                ),
            },
        };

        let desired_lang = if matches!(mode, Mode::ReadOnly { .. }) {
            "xml"
        } else {
            "json"
        };
        let baseline = initial_text.clone();
        let (lang, highlight_degraded) =
            syntax::effective_highlight_language(desired_lang, &initial_text);
        let text = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(lang)
                .folding(!highlight_degraded)
                .line_number(true)
                .indent_guides(true)
                .searchable(true)
                .default_value(initial_text)
        });
        let changes = cx.subscribe_in(
            &text,
            window,
            |dialog: &mut Self, text, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    dialog.problem = None;
                    dialog.error = None;
                    let desired = if matches!(dialog.mode, Mode::ReadOnly { .. }) {
                        "xml"
                    } else {
                        "json"
                    };
                    let (next_lang, next_degraded) = syntax::effective_highlight_language_for_rope(
                        desired,
                        text.read(cx).text(),
                    );
                    if dialog.active_lang != next_lang || dialog.highlight_degraded != next_degraded
                    {
                        dialog.active_lang = next_lang;
                        dialog.highlight_degraded = next_degraded;
                        text.update(cx, |ed, cx| {
                            ed.set_highlighter(next_lang, cx);
                            ed.set_folding(!next_degraded, window, cx);
                        });
                    }
                    cx.notify();
                }
            },
        );

        Self {
            kind,
            mode,
            baseline,
            active_lang: lang,
            text,
            highlight_degraded,
            busy: false,
            reloaded_notice: false,
            problem: None,
            error: None,
            _changes: changes,
        }
    }

    pub fn is_editable(&self) -> bool {
        matches!(self.mode, Mode::Editable { .. })
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        self.is_editable() && !syntax::rope_equals(self.text.read(cx).text(), &self.baseline)
    }

    pub fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.reloaded_notice = false;
        self.error = Some(error);
        cx.notify();
    }

    pub fn request_reload(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.problem = None;
        self.error = None;
        cx.emit(BucketConfigEvent::Reload { kind: self.kind });
        cx.notify();
    }

    /// Applies freshly fetched server state after a conflict reload while
    /// preserving the user's unsaved editor draft when still editable.
    pub fn apply_reloaded(
        &mut self,
        reloaded: InitialBucketConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        self.problem = None;
        self.error = None;
        let (next_mode, readonly_text) = match reloaded {
            InitialBucketConfig::Cors(read) => match read {
                BucketConfigRead::Empty => (
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Absent,
                    },
                    None,
                ),
                BucketConfigRead::Editable { json, .. } => (
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Present(json),
                    },
                    None,
                ),
                BucketConfigRead::ReadOnly {
                    raw_summary,
                    raw_content,
                    reason,
                } => (
                    Mode::ReadOnly {
                        raw_summary,
                        reason,
                    },
                    Some(raw_content),
                ),
                BucketConfigRead::Unavailable(msg) => (Mode::Unavailable(msg), None),
            },
            InitialBucketConfig::Lifecycle(read) => match read {
                BucketConfigRead::Empty => (
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Absent,
                    },
                    None,
                ),
                BucketConfigRead::Editable { json, .. } => (
                    Mode::Editable {
                        expected: ExpectedBucketConfig::Present(json),
                    },
                    None,
                ),
                BucketConfigRead::ReadOnly {
                    raw_summary,
                    raw_content,
                    reason,
                } => (
                    Mode::ReadOnly {
                        raw_summary,
                        reason,
                    },
                    Some(raw_content),
                ),
                BucketConfigRead::Unavailable(msg) => (Mode::Unavailable(msg), None),
            },
        };
        self.mode = next_mode;
        if let Some(raw) = readonly_text {
            self.baseline = raw.clone();
            let (next_lang, next_degraded) = syntax::effective_highlight_language("xml", &raw);
            self.active_lang = next_lang;
            self.highlight_degraded = next_degraded;
            self.text.update(cx, |state, cx| {
                state.set_value(raw, window, cx);
                state.set_highlighter(next_lang, cx);
                state.set_folding(!next_degraded, window, cx);
            });
        } else {
            let desired = if matches!(self.mode, Mode::ReadOnly { .. }) {
                "xml"
            } else {
                "json"
            };
            let (next_lang, next_degraded) =
                syntax::effective_highlight_language_for_rope(desired, self.text.read(cx).text());
            if self.active_lang != next_lang || self.highlight_degraded != next_degraded {
                self.active_lang = next_lang;
                self.highlight_degraded = next_degraded;
                self.text.update(cx, |state, cx| {
                    state.set_highlighter(next_lang, cx);
                    state.set_folding(!next_degraded, window, cx);
                });
            }
        }
        self.reloaded_notice = true;
        cx.notify();
    }

    pub fn apply_template(
        &mut self,
        template_json: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_editable() || self.busy {
            return;
        }
        let next = template_json.to_string();
        self.text
            .update(cx, |state, cx| state.set_value(next, window, cx));
        self.problem = None;
        self.error = None;
        cx.notify();
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Mode::Editable { expected } = &self.mode else {
            return;
        };
        let typed = self.text.read(cx).value().trim().to_string();
        let config_json = if typed.is_empty() {
            None
        } else {
            let canonical = match self.kind {
                BucketConfigKind::Cors => validate_and_parse_cors_json(&typed).and_then(|dto| {
                    if dto.rules.is_empty() {
                        Ok(None)
                    } else {
                        serde_json::to_string_pretty(&dto)
                            .map(Some)
                            .map_err(|e| supas3_core::error::AppError::ConfigError(e.to_string()))
                    }
                }),
                BucketConfigKind::Lifecycle => {
                    validate_and_parse_lifecycle_json(&typed).and_then(|dto| {
                        if dto.rules.is_empty() {
                            Ok(None)
                        } else {
                            serde_json::to_string_pretty(&dto).map(Some).map_err(|e| {
                                supas3_core::error::AppError::ConfigError(e.to_string())
                            })
                        }
                    })
                }
            };
            match canonical {
                Ok(val) => val,
                Err(err) => {
                    self.problem = Some(err.to_string());
                    cx.notify();
                    return;
                }
            }
        };

        let unchanged = match (&config_json, expected) {
            (None, ExpectedBucketConfig::Absent) => true,
            (Some(new_json), ExpectedBucketConfig::Present(old_json)) => new_json == old_json,
            _ => false,
        };
        if unchanged {
            self.problem = Some(t!("bucket_config.unchanged").into_owned());
            cx.notify();
            return;
        }

        self.busy = true;
        self.problem = None;
        self.error = None;
        cx.emit(BucketConfigEvent::Save {
            kind: self.kind,
            config_json,
            expected: expected.clone(),
        });
        cx.notify();
    }

    fn render_summary(&self, cx: &App) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let danger = cx.theme().danger;
        let warning = cx.theme().warning;

        match &self.mode {
            Mode::ReadOnly {
                raw_summary,
                reason,
            } => v_flex()
                .gap_1()
                .p_2()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(warning)
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(warning)
                        .child(t!("bucket_config.readonly_title").into_owned()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .whitespace_normal()
                        .child(format!("{raw_summary} — {reason}")),
                )
                .into_any_element(),
            Mode::Unavailable(msg) => {
                ErrorDetails::new("bucket-config-unavail", msg.clone()).into_any_element()
            }
            Mode::Editable { .. } => {
                let raw = self.text.read(cx).value().trim().to_string();
                if raw.is_empty() {
                    return div()
                        .p_2()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(border)
                        .text_xs()
                        .text_color(muted)
                        .child(t!("bucket_config.empty_summary").into_owned())
                        .into_any_element();
                }

                match self.kind {
                    BucketConfigKind::Cors => match validate_and_parse_cors_json(&raw) {
                        Ok(dto) => self.render_cors_summary(&dto, cx).into_any_element(),
                        Err(err) => div()
                            .p_2()
                            .rounded(cx.theme().radius)
                            .border_1()
                            .border_color(danger)
                            .text_xs()
                            .text_color(danger)
                            .whitespace_normal()
                            .child(err.to_string())
                            .into_any_element(),
                    },
                    BucketConfigKind::Lifecycle => match validate_and_parse_lifecycle_json(&raw) {
                        Ok(dto) => self.render_lifecycle_summary(&dto, cx).into_any_element(),
                        Err(err) => div()
                            .p_2()
                            .rounded(cx.theme().radius)
                            .border_1()
                            .border_color(danger)
                            .text_xs()
                            .text_color(danger)
                            .whitespace_normal()
                            .child(err.to_string())
                            .into_any_element(),
                    },
                }
            }
        }
    }

    fn render_cors_summary(&self, dto: &CorsConfigDto, cx: &App) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_1()
            .p_2()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .child(t!("bucket_config.rule_count", count = dto.rules.len()).into_owned()),
            )
            .children(dto.rules.iter().take(6).enumerate().map(|(i, rule)| {
                let id_label = rule.id.clone().unwrap_or_else(|| format!("#{}", i + 1));
                let origins = rule.allowed_origins.join(", ");
                let methods = rule.allowed_methods.join("/");
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .child(
                        Tag::new()
                            .with_variant(TagVariant::Secondary)
                            .child(id_label),
                    )
                    .child(
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .child(methods),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(muted)
                            .child(origins),
                    )
            }))
            .when(dto.rules.len() > 6, |this| {
                this.child(div().text_xs().text_color(muted).child(
                    t!("bucket_config.more_rules", count = dto.rules.len() - 6).into_owned(),
                ))
            })
    }

    fn render_lifecycle_summary(&self, dto: &LifecycleConfigDto, cx: &App) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let min_size_label = dto.transition_default_minimum_object_size.map(|v| match v {
            TransitionDefaultMinSizeDto::AllStorageClasses128K => "all_storage_classes_128K",
            TransitionDefaultMinSizeDto::VariesByStorageClass => "varies_by_storage_class",
        });

        v_flex()
            .gap_1()
            .p_2()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xs().font_semibold().child(
                        t!("bucket_config.rule_count", count = dto.rules.len()).into_owned(),
                    ))
                    .when_some(min_size_label, |this, label| {
                        this.child(
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(muted)
                                .child(format!("min-size: {label}")),
                        )
                    }),
            )
            .children(dto.rules.iter().take(6).enumerate().map(|(i, rule)| {
                let id_label = rule.id.clone().unwrap_or_else(|| format!("#{}", i + 1));
                let enabled = rule.status == LifecycleStatusDto::Enabled;
                let scope = summarize_lifecycle_scope(rule);
                let actions = summarize_lifecycle_actions(rule);
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .child(
                        Tag::new()
                            .with_variant(if enabled {
                                TagVariant::Success
                            } else {
                                TagVariant::Secondary
                            })
                            .child(if enabled {
                                t!("bucket_config.enabled").into_owned()
                            } else {
                                t!("bucket_config.disabled").into_owned()
                            }),
                    )
                    .child(div().font_semibold().child(id_label))
                    .child(div().text_color(muted).child(scope))
                    .child(div().flex_1().min_w_0().truncate().child(actions))
            }))
            .when(dto.rules.len() > 6, |this| {
                this.child(div().text_xs().text_color(muted).child(
                    t!("bucket_config.more_rules", count = dto.rules.len() - 6).into_owned(),
                ))
            })
    }
}

fn summarize_lifecycle_scope(
    rule: &supas3_core::commands::bucket_config::LifecycleRuleDto,
) -> String {
    if let Some(prefix) = &rule.prefix {
        return if prefix.is_empty() {
            "*".to_string()
        } else {
            format!("prefix:{prefix}")
        };
    }
    let Some(filter) = &rule.filter else {
        return "*".to_string();
    };
    if let Some(prefix) = &filter.prefix {
        return if prefix.is_empty() {
            "*".to_string()
        } else {
            format!("prefix:{prefix}")
        };
    }
    if let Some(tag) = &filter.tag {
        return format!("tag:{}={}", tag.key, tag.value);
    }
    if let Some(and) = &filter.and {
        let mut parts = Vec::new();
        if let Some(p) = &and.prefix {
            if !p.is_empty() {
                parts.push(format!("prefix:{p}"));
            }
        }
        if let Some(tags) = &and.tags {
            parts.push(format!("{} tag(s)", tags.len()));
        }
        if and.object_size_greater_than.is_some() || and.object_size_less_than.is_some() {
            parts.push("size".to_string());
        }
        return if parts.is_empty() {
            "*".to_string()
        } else {
            parts.join(" & ")
        };
    }
    if filter.object_size_greater_than.is_some() || filter.object_size_less_than.is_some() {
        return "size".to_string();
    }
    "*".to_string()
}

fn summarize_lifecycle_actions(
    rule: &supas3_core::commands::bucket_config::LifecycleRuleDto,
) -> String {
    let mut parts = Vec::new();
    if let Some(exp) = &rule.expiration {
        if let Some(days) = exp.days {
            parts.push(format!("expire {days}d"));
        } else if let Some(date) = &exp.date {
            parts.push(format!("expire {date}"));
        } else if exp.expired_object_delete_marker == Some(true) {
            parts.push("clean delete markers".to_string());
        }
    }
    if let Some(trs) = &rule.transitions {
        for tr in trs {
            if let Some(days) = tr.days {
                parts.push(format!("{}d → {}", days, tr.storage_class));
            } else if let Some(date) = &tr.date {
                parts.push(format!("{} → {}", date, tr.storage_class));
            }
        }
    }
    if let Some(nc) = &rule.noncurrent_version_expiration {
        if let Some(days) = nc.noncurrent_days {
            parts.push(format!("noncurrent expire {days}d"));
        }
    }
    if let Some(nc_trs) = &rule.noncurrent_version_transitions {
        for tr in nc_trs {
            if let Some(days) = tr.noncurrent_days {
                parts.push(format!("noncurrent {days}d → {}", tr.storage_class));
            }
        }
    }
    if let Some(abort) = &rule.abort_incomplete_multipart_upload {
        parts.push(format!("abort MPU {}d", abort.days_after_initiation));
    }
    parts.join(" · ")
}

impl Render for BucketConfigDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let editable = self.is_editable();
        let height = rems(16.).to_pixels(window.rem_size());
        let templates = match self.kind {
            BucketConfigKind::Cors => cors_templates(),
            BucketConfigKind::Lifecycle => lifecycle_templates(),
        };

        v_flex()
            .w_full()
            .gap_3()
            .on_action(
                cx.listener(|dialog, _: &gpui_kit::component::input::Escape, _, cx| {
                    if dialog.text.read(cx).search_session().open {
                        dialog.text.update(cx, |ed, cx| ed.close_search(cx));
                    } else {
                        cx.propagate();
                    }
                }),
            )
            .on_action(
                cx.listener(|dialog, _: &gpui_kit::base::actions::Cancel, _, cx| {
                    if dialog.text.read(cx).search_session().open {
                        dialog.text.update(cx, |ed, cx| ed.close_search(cx));
                    } else {
                        cx.propagate();
                    }
                }),
            )
            .child(self.render_summary(cx))
            .when(editable, |this| {
                this.child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("bucket_config.templates").into_owned()),
                        )
                        .children(templates.iter().enumerate().map(|(idx, tpl)| {
                            let tpl_json = tpl.json;
                            let label_key = format!("bucket_config.tpl_{}", tpl.id);
                            Button::new(("cfg-tpl", idx))
                                .outline()
                                .xsmall()
                                .disabled(self.busy)
                                .label(t!(label_key).into_owned())
                                .on_click(cx.listener(move |dialog, _, window, cx| {
                                    dialog.apply_template(tpl_json, window, cx);
                                }))
                        }))
                        .child(
                            Button::new("cfg-clear")
                                .ghost()
                                .xsmall()
                                .disabled(self.busy)
                                .label(t!("bucket_config.clear").into_owned())
                                .on_click(cx.listener(|dialog, _, window, cx| {
                                    dialog.apply_template("", window, cx);
                                })),
                        ),
                )
            })
            .when(self.highlight_degraded, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t!("editor.highlight_degraded").into_owned()),
                )
            })
            .when(!matches!(self.mode, Mode::Unavailable(_)), |this| {
                this.child(
                    Editor::new(&self.text)
                        .font_family(cx.theme().mono_font_family.clone())
                        .h(height)
                        .readonly(!editable)
                        .disabled(self.busy),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(t!("bucket_config.concurrency_note").into_owned()),
            )
            .when(self.reloaded_notice, |this| {
                this.child(
                    Alert::info(
                        "bucket-config-reloaded",
                        t!("bucket_security.reloaded_notice").into_owned(),
                    )
                    .small(),
                )
            })
            .when_some(self.problem.clone(), |this, problem| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(danger)
                        .whitespace_normal()
                        .child(problem),
                )
            })
            .when_some(self.error.clone(), |this, error| {
                let conflict = crate::bucket_security_views::is_concurrency_conflict_error(&error);
                this.child(ErrorDetails::new("bucket-config-error", error).danger())
                    .when(conflict, |this| {
                        this.child(
                            h_flex().justify_end().child(
                                Button::new("reload-bucket-config")
                                    .small()
                                    .outline()
                                    .label(t!("bucket_security.reload_latest").into_owned())
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|dialog, _, _, cx| {
                                        dialog.request_reload(cx);
                                    })),
                            ),
                        )
                    })
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-bucket-config")
                            .outline()
                            .label(if editable {
                                t!("action.cancel").into_owned()
                            } else {
                                t!("action.close").into_owned()
                            })
                            .disabled(self.busy)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .when(editable, |this| {
                        this.child(
                            Button::new("save-bucket-config")
                                .primary()
                                .label(t!("action.save").into_owned())
                                .loading(self.busy)
                                .disabled(self.busy)
                                .on_click(cx.listener(|dialog, _, _, cx| dialog.submit(cx))),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{BucketConfigDialog, BucketConfigEvent, BucketConfigKind, InitialBucketConfig};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, Subscription, TestAppContext, Window, WindowBounds,
        WindowOptions,
    };
    use supas3_core::commands::bucket_config::{
        BucketConfigRead, CorsConfigDto, ExpectedBucketConfig,
    };

    struct Host {
        dialog: Entity<BucketConfigDialog>,
        saved: Vec<(BucketConfigKind, Option<String>, ExpectedBucketConfig)>,
        _events: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.dialog.clone())
        }
    }

    fn open_host(
        initial: InitialBucketConfig,
        cx: &mut TestAppContext,
    ) -> (gpui_kit::AnyWindowHandle, Entity<Host>) {
        cx.update(gpui_kit::init);
        cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(720.), px(640.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog = cx.new(|cx| BucketConfigDialog::new(initial, window, cx));
                    let events = cx.subscribe(&dialog, |host: &mut Host, _, event, _| {
                        if let BucketConfigEvent::Save {
                            kind,
                            config_json,
                            expected,
                        } = event
                        {
                            host.saved
                                .push((*kind, config_json.clone(), expected.clone()));
                        }
                    });
                    Host {
                        dialog,
                        saved: Vec::new(),
                        _events: events,
                    }
                })
            })
            .expect("open test window")
        })
    }

    #[gpui_kit::test]
    async fn bucket_config_dialog_applies_template_rejects_typo_and_saves(cx: &mut TestAppContext) {
        let (window, host) = open_host(InitialBucketConfig::Cors(BucketConfigRead::Empty), cx);

        // Unknown field typo must be rejected before emitting Save.
        cx.update_window(window, |_, window, cx| {
            let text = host.read(cx).dialog.read(cx).text.clone();
            text.update(cx, |t, cx| {
                t.set_value(
                    r#"{"rules":[{"allow_origins":["*"],"allowed_methods":["GET"]}]}"#,
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            window.click("save-bucket-config", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(host.read(cx).saved.is_empty());
            assert!(host.read(cx).dialog.read(cx).problem.is_some());
        });

        // Clicking template 0 fills valid JSON and saves with ExpectedBucketConfig::Absent.
        cx.update_window(window, |_, window, cx| {
            window.click(("cfg-tpl", 0usize), cx);
            window.render_frame(cx);
            window.click("save-bucket-config", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let saved = &host.read(cx).saved;
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].0, BucketConfigKind::Cors);
            assert!(saved[0]
                .1
                .as_deref()
                .unwrap_or("")
                .contains("browser-read-only"));
            assert_eq!(saved[0].2, ExpectedBucketConfig::Absent);
        });
    }

    #[gpui_kit::test]
    async fn readonly_bucket_config_never_emits_save(cx: &mut TestAppContext) {
        let (window, host) = open_host(
            InitialBucketConfig::Cors(BucketConfigRead::<CorsConfigDto>::ReadOnly {
                raw_summary: "Unknown XML element".into(),
                raw_content: "<CORSConfiguration><Custom/></CORSConfiguration>".into(),
                reason: "Unrecognized XML element <Custom>".into(),
            }),
            cx,
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let dialog = host.read(cx).dialog.clone();
            assert!(!dialog.read(cx).is_editable());
            dialog.update(cx, |d, cx| d.submit(cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert!(host.read(cx).saved.is_empty()));
    }

    #[gpui_kit::test]
    async fn editor_modal_supports_readonly_search_escape_dismissal_and_focus_return(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::{Focusable as _, InteractiveElement as _, Keystroke};

        struct ModalHost {
            opener_focus: gpui_kit::FocusHandle,
            dialog: Entity<BucketConfigDialog>,
        }
        impl Render for ModalHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().track_focus(&self.opener_focus)
            }
        }

        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(800.), px(640.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog = cx.new(|cx| {
                        BucketConfigDialog::new(
                            InitialBucketConfig::Cors(BucketConfigRead::<CorsConfigDto>::ReadOnly {
                                raw_summary: "1 rule".into(),
                                raw_content:
                                    "<CORSConfiguration><AllowedOrigin>*</AllowedOrigin></CORSConfiguration>"
                                        .into(),
                                reason: "Unknown XML".into(),
                            }),
                            window,
                            cx,
                        )
                    });
                    ModalHost {
                        opener_focus: cx.focus_handle(),
                        dialog,
                    }
                })
            })
            .expect("open root test window")
        });

        // Focus opener, open modal, open in-editor search, verify Esc closes search BEFORE modal!
        cx.update_window(window, |_, window, cx| {
            let focus = host.read(cx).opener_focus.clone();
            window.focus(&focus, cx);
            let dialog = host.read(cx).dialog.clone();
            window.open_dialog(cx, move |modal, _, _| {
                modal
                    .title("CORS")
                    .on_ok(|_, _, _| false)
                    .child(dialog.clone())
            });
            window.render_frame(cx);

            let editor = host.read(cx).dialog.read(cx).text.clone();
            let ed_focus = editor.focus_handle(cx);
            window.focus(&ed_focus, cx);
            editor.update(cx, |ed, cx| {
                ed.open_search(false, cx);
                ed.set_search_query("AllowedOrigin", false, cx);
            });
            window.render_frame(cx);
            assert!(editor.read(cx).search_session().open);
            assert_eq!(editor.read(cx).search_session().matcher.len(), 2);
            assert!(window.has_active_dialog(cx));

            // Move keyboard focus back into the editor body while search bar remains open:
            // first Esc MUST still close the search bar rather than closing the modal!
            window.focus(&ed_focus, cx);
            window.render_frame(cx);
            window.dispatch_keystroke(Keystroke::parse("escape").unwrap(), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            let editor = host.read(cx).dialog.read(cx).text.clone();
            assert!(
                !editor.read(cx).search_session().open,
                "first Esc must dismiss the in-editor search bar"
            );
            assert!(
                window.has_active_dialog(cx),
                "first Esc must not dismiss the modal while search bar was open"
            );

            // Second Esc dismisses the modal and returns focus to opener!
            window.dispatch_keystroke(Keystroke::parse("escape").unwrap(), cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            assert!(!window.has_active_dialog(cx));
            assert!(
                host.read(cx).opener_focus.is_focused(window),
                "closing modal must return keyboard focus to the element that opened it"
            );
        })
        .unwrap();
    }
}
