// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket Advanced Security & Compliance dialogs:
//! - [`BucketEncryptionDialog`]: Default SSE-S3 / SSE-KMS / DSSE-KMS (`?encryption`)
//! - [`PublicAccessBlockDialog`]: 4 S3 public-access guardrails (`?publicAccessBlock`)
//! - [`BucketObjectLockDialog`]: Bucket WORM lock & default retention (`?object-lock`)
//! - [`ObjectLockDialog`]: Object version WORM Retention (`?retention`, `Set` vs
//!   `Clear`) & independent Legal Hold (`?legal-hold`).
//!
//! Every dialog uses explicit custom action buttons (`on_ok(|_, _, _| false)` on
//! the enclosing modal so Enter never triggers irreversible mutations),
//! optimistic-concurrency conflict recovery ("Reload latest from server"), and
//! strict read-only degradation when unrecognized XML/enums are encountered.

use crate::error_details::ErrorDetails;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::bucket_config::{
    format_rfc3339_utc_and_local, future_rfc3339_after_days, parse_rfc3339_instant,
    validate_bucket_encryption_dto, BucketConfigRead, BucketEncryptionAlgorithm,
    BucketEncryptionDto, BucketObjectLockConfigDto, DefaultRetentionDto, ExpectedBucketConfig,
    ObjectLegalHoldDto, ObjectLockRead, ObjectRetentionDto, ObjectRetentionMode,
    ObjectRetentionUpdate, PublicAccessBlockDto,
};

/// Fixed uppercase ASCII confirmation token required for irreversible
/// `COMPLIANCE` / WORM operations (deliberately never localized).
pub const COMPLIANCE_CONFIRM_TOKEN: &str = "COMPLIANCE";

/// Detects optimistic-concurrency mismatch errors returned by `supas3-core`
/// (`verify_expected_bucket_config` / `verify_expected_object_lock`).
pub fn is_concurrency_conflict_error(error: &str) -> bool {
    error.contains("Reload before saving")
}

/// Formats an RFC 3339 timestamp into `(utc_display, local_display)` so WORM
/// retention deadlines are always unambiguous across time zones.
pub fn format_dual_utc_local(raw: &str) -> Option<(String, String)> {
    format_rfc3339_utc_and_local(raw)
}

fn render_error_with_reload<V: 'static>(
    id_prefix: &'static str,
    reload_btn_id: &'static str,
    error: Option<String>,
    reloaded_notice: bool,
    busy: bool,
    on_reload: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> AnyElement {
    v_flex()
        .gap_2()
        .when(reloaded_notice, |this| {
            this.child(
                Alert::info(
                    (id_prefix, 1usize),
                    t!("bucket_security.reloaded_notice").into_owned(),
                )
                .small(),
            )
        })
        .when_some(error, |this, err| {
            let conflict = is_concurrency_conflict_error(&err);
            this.when(conflict, |this| {
                this.child(
                    Alert::warning(
                        (id_prefix, 2usize),
                        t!("bucket_security.conflict_alert").into_owned(),
                    )
                    .small(),
                )
            })
            .child(ErrorDetails::new((id_prefix, 3usize), err).danger())
            .when(conflict, |this| {
                this.child(
                    h_flex().justify_end().child(
                        Button::new(reload_btn_id)
                            .small()
                            .outline()
                            .label(t!("bucket_security.reload_latest").into_owned())
                            .disabled(busy)
                            .on_click(cx.listener(on_reload)),
                    ),
                )
            })
        })
        .into_any_element()
}

// ===========================================================================
// 1. Bucket Default Encryption Dialog (`?encryption`)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncryptionChoice {
    None,
    Aes256,
    AwsKms,
    AwsKmsDsse,
}

pub enum BucketEncryptionEvent {
    Save {
        config: Option<BucketEncryptionDto>,
        expected: ExpectedBucketConfig,
    },
    Reload,
}

enum ConfigMode<T> {
    Editable {
        loaded: Option<T>,
        expected: ExpectedBucketConfig,
    },
    ReadOnly {
        raw_summary: String,
        reason: String,
    },
    Unavailable(String),
}

pub struct BucketEncryptionDialog {
    mode: ConfigMode<BucketEncryptionDto>,
    choice: EncryptionChoice,
    kms_key_id: Entity<InputState>,
    bucket_key_enabled: bool,
    raw_view: Entity<TextareaState>,
    busy: bool,
    reloaded_notice: bool,
    problem: Option<String>,
    error: Option<String>,
    _sub: Subscription,
}

impl EventEmitter<BucketEncryptionEvent> for BucketEncryptionDialog {}

impl BucketEncryptionDialog {
    pub fn new(
        read: BucketConfigRead<BucketEncryptionDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let kms_key_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("bucket_security.kms_key_placeholder").into_owned())
        });
        let raw_view = cx.new(|cx| TextareaState::new(window, cx));
        let sub = cx.subscribe(
            &kms_key_id,
            |dialog: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    dialog.problem = None;
                    dialog.error = None;
                    cx.notify();
                }
            },
        );
        let mut dialog = Self {
            mode: ConfigMode::Unavailable(String::new()),
            choice: EncryptionChoice::None,
            kms_key_id,
            bucket_key_enabled: false,
            raw_view,
            busy: false,
            reloaded_notice: false,
            problem: None,
            error: None,
            _sub: sub,
        };
        dialog.load_state(read, window, cx);
        dialog
    }

    fn load_state(
        &mut self,
        read: BucketConfigRead<BucketEncryptionDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match read {
            BucketConfigRead::Empty => {
                self.mode = ConfigMode::Editable {
                    loaded: None,
                    expected: ExpectedBucketConfig::Absent,
                };
                self.choice = EncryptionChoice::None;
                self.kms_key_id
                    .update(cx, |i, cx| i.set_value("", window, cx));
                self.bucket_key_enabled = false;
            }
            BucketConfigRead::Editable { config, json } => {
                self.choice = match config.algorithm {
                    BucketEncryptionAlgorithm::Aes256 => EncryptionChoice::Aes256,
                    BucketEncryptionAlgorithm::AwsKms => EncryptionChoice::AwsKms,
                    BucketEncryptionAlgorithm::AwsKmsDsse => EncryptionChoice::AwsKmsDsse,
                };
                let key = config.kms_master_key_id.clone().unwrap_or_default();
                self.kms_key_id
                    .update(cx, |i, cx| i.set_value(key, window, cx));
                self.bucket_key_enabled = config.bucket_key_enabled.unwrap_or(false);
                self.mode = ConfigMode::Editable {
                    loaded: Some(config),
                    expected: ExpectedBucketConfig::Present(json),
                };
            }
            BucketConfigRead::ReadOnly {
                raw_summary,
                raw_content,
                reason,
            } => {
                self.raw_view
                    .update(cx, |t, cx| t.set_value(raw_content, window, cx));
                self.mode = ConfigMode::ReadOnly {
                    raw_summary,
                    reason,
                };
            }
            BucketConfigRead::Unavailable(msg) => {
                self.mode = ConfigMode::Unavailable(msg);
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn is_editable(&self) -> bool {
        matches!(self.mode, ConfigMode::Editable { .. })
    }

    pub fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.reloaded_notice = false;
        self.error = Some(error);
        cx.notify();
    }

    pub fn apply_reloaded(
        &mut self,
        read: BucketConfigRead<BucketEncryptionDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        self.problem = None;
        self.error = None;
        self.load_state(read, window, cx);
        self.reloaded_notice = true;
        cx.notify();
    }

    fn request_reload(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.problem = None;
        self.error = None;
        cx.emit(BucketEncryptionEvent::Reload);
        cx.notify();
    }

    fn build_candidate(&self, cx: &App) -> Result<Option<BucketEncryptionDto>, String> {
        let alg = match self.choice {
            EncryptionChoice::None => return Ok(None),
            EncryptionChoice::Aes256 => BucketEncryptionAlgorithm::Aes256,
            EncryptionChoice::AwsKms => BucketEncryptionAlgorithm::AwsKms,
            EncryptionChoice::AwsKmsDsse => BucketEncryptionAlgorithm::AwsKmsDsse,
        };
        let (kms_master_key_id, bucket_key_enabled) = if alg.uses_kms() {
            let raw = self.kms_key_id.read(cx).value().trim().to_string();
            (
                (!raw.is_empty()).then_some(raw),
                Some(self.bucket_key_enabled),
            )
        } else {
            // Preserve `Some(false)` when AWS S3 returned `<BucketKeyEnabled>false</BucketKeyEnabled>`
            // on an AES256 bucket so the unchanged check matches `expected` accurately.
            let preserved = match &self.mode {
                ConfigMode::Editable {
                    loaded:
                        Some(BucketEncryptionDto {
                            algorithm: BucketEncryptionAlgorithm::Aes256,
                            bucket_key_enabled: Some(false),
                            ..
                        }),
                    ..
                } => Some(false),
                _ => None,
            };
            (None, preserved)
        };
        validate_bucket_encryption_dto(&BucketEncryptionDto {
            algorithm: alg,
            kms_master_key_id,
            bucket_key_enabled,
        })
        .map(Some)
        .map_err(|e| e.to_string())
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let ConfigMode::Editable { expected, .. } = &self.mode else {
            return;
        };
        let config = match self.build_candidate(cx) {
            Ok(c) => c,
            Err(problem) => {
                self.problem = Some(problem);
                cx.notify();
                return;
            }
        };
        let unchanged = match (&config, expected) {
            (None, ExpectedBucketConfig::Absent) => true,
            (Some(dto), ExpectedBucketConfig::Present(old_json)) => {
                serde_json::to_string_pretty(dto).ok().as_ref() == Some(old_json)
            }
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
        cx.emit(BucketEncryptionEvent::Save {
            config,
            expected: expected.clone(),
        });
        cx.notify();
    }
}

impl Render for BucketEncryptionDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editable = self.is_editable();
        let danger = cx.theme().danger;
        let uses_kms = matches!(
            self.choice,
            EncryptionChoice::AwsKms | EncryptionChoice::AwsKmsDsse
        );

        let body: AnyElement = match &self.mode {
            ConfigMode::Unavailable(msg) => {
                Alert::warning("enc-unavail", msg.clone()).into_any_element()
            }
            ConfigMode::ReadOnly {
                raw_summary,
                reason,
            } => v_flex()
                .gap_2()
                .child(div().text_sm().font_semibold().child(raw_summary.clone()))
                .child(
                    Alert::warning(
                        "enc-readonly",
                        t!("bucket_security.readonly_alert", reason = reason.as_str()).into_owned(),
                    )
                    .small(),
                )
                .child(
                    Textarea::new(&self.raw_view)
                        .font_family(cx.theme().mono_font_family.clone())
                        .h(rems(12.))
                        .readonly(true),
                )
                .into_any_element(),
            ConfigMode::Editable { .. } => {
                let choice_btn = |id: &'static str, c: EncryptionChoice, label: String| {
                    let selected = self.choice == c;
                    let btn = Button::new(id)
                        .small()
                        .label(label)
                        .disabled(self.busy)
                        .on_click(cx.listener(move |dialog, _, _, cx| {
                            dialog.choice = c;
                            dialog.problem = None;
                            dialog.error = None;
                            cx.notify();
                        }));
                    if selected {
                        btn.primary()
                    } else {
                        btn.outline()
                    }
                };
                v_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(choice_btn(
                                "enc-choice-none",
                                EncryptionChoice::None,
                                t!("bucket_security.enc_none").into_owned(),
                            ))
                            .child(choice_btn(
                                "enc-choice-aes256",
                                EncryptionChoice::Aes256,
                                t!("bucket_security.enc_aes256").into_owned(),
                            ))
                            .child(choice_btn(
                                "enc-choice-kms",
                                EncryptionChoice::AwsKms,
                                t!("bucket_security.enc_kms").into_owned(),
                            ))
                            .child(choice_btn(
                                "enc-choice-dsse",
                                EncryptionChoice::AwsKmsDsse,
                                t!("bucket_security.enc_dsse").into_owned(),
                            )),
                    )
                    .when(uses_kms, |this| {
                        this.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .text_sm()
                                        .child(t!("bucket_security.kms_key_label").into_owned()),
                                )
                                .child(Input::new(&self.kms_key_id).disabled(self.busy))
                                .child(
                                    Checkbox::new("enc-bucket-key")
                                        .label(
                                            t!("bucket_security.bucket_key_enabled").into_owned(),
                                        )
                                        .checked(self.bucket_key_enabled)
                                        .disabled(self.busy)
                                        .on_change(cx.listener(|dialog, checked: &bool, _, cx| {
                                            dialog.bucket_key_enabled = *checked;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .into_any_element()
            }
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(body)
            .when_some(self.problem.clone(), |this, problem| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(danger)
                        .whitespace_normal()
                        .child(problem),
                )
            })
            .child(render_error_with_reload(
                "enc-err",
                "reload-encryption",
                self.error.clone(),
                self.reloaded_notice,
                self.busy,
                |dialog, _, _, cx| dialog.request_reload(cx),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-encryption")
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
                            Button::new("save-encryption")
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

// ===========================================================================
// 2. Bucket Public Access Block Dialog (`?publicAccessBlock`)
// ===========================================================================

pub enum PublicAccessBlockEvent {
    Save {
        config: Option<PublicAccessBlockDto>,
        expected: ExpectedBucketConfig,
        confirm_relaxation: bool,
    },
    Reload,
}

pub struct PublicAccessBlockDialog {
    mode: ConfigMode<PublicAccessBlockDto>,
    remove_config: bool,
    draft: PublicAccessBlockDto,
    confirm_relaxation: bool,
    raw_view: Entity<TextareaState>,
    busy: bool,
    reloaded_notice: bool,
    problem: Option<String>,
    error: Option<String>,
}

impl EventEmitter<PublicAccessBlockEvent> for PublicAccessBlockDialog {}

impl PublicAccessBlockDialog {
    pub fn new(
        read: BucketConfigRead<PublicAccessBlockDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let raw_view = cx.new(|cx| TextareaState::new(window, cx));
        let mut dialog = Self {
            mode: ConfigMode::Unavailable(String::new()),
            remove_config: false,
            draft: PublicAccessBlockDto::block_all(),
            confirm_relaxation: false,
            raw_view,
            busy: false,
            reloaded_notice: false,
            problem: None,
            error: None,
        };
        dialog.load_state(read, window, cx);
        dialog
    }

    fn load_state(
        &mut self,
        read: BucketConfigRead<PublicAccessBlockDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_relaxation = false;
        match read {
            BucketConfigRead::Empty => {
                self.remove_config = false;
                self.draft = PublicAccessBlockDto::block_all();
                self.mode = ConfigMode::Editable {
                    loaded: None,
                    expected: ExpectedBucketConfig::Absent,
                };
            }
            BucketConfigRead::Editable { config, json } => {
                self.remove_config = false;
                self.draft = config;
                self.mode = ConfigMode::Editable {
                    loaded: Some(config),
                    expected: ExpectedBucketConfig::Present(json),
                };
            }
            BucketConfigRead::ReadOnly {
                raw_summary,
                raw_content,
                reason,
            } => {
                self.raw_view
                    .update(cx, |t, cx| t.set_value(raw_content, window, cx));
                self.mode = ConfigMode::ReadOnly {
                    raw_summary,
                    reason,
                };
            }
            BucketConfigRead::Unavailable(msg) => {
                self.mode = ConfigMode::Unavailable(msg);
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn is_editable(&self) -> bool {
        matches!(self.mode, ConfigMode::Editable { .. })
    }

    pub fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.reloaded_notice = false;
        self.error = Some(error);
        cx.notify();
    }

    pub fn apply_reloaded(
        &mut self,
        read: BucketConfigRead<PublicAccessBlockDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        self.problem = None;
        self.error = None;
        self.load_state(read, window, cx);
        self.reloaded_notice = true;
        cx.notify();
    }

    fn request_reload(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.problem = None;
        self.error = None;
        cx.emit(PublicAccessBlockEvent::Reload);
        cx.notify();
    }

    fn candidate(&self) -> Option<PublicAccessBlockDto> {
        (!self.remove_config).then_some(self.draft)
    }

    pub fn needs_relaxation_confirm(&self) -> bool {
        match &self.mode {
            ConfigMode::Editable { loaded, .. } => {
                let next = self.candidate();
                PublicAccessBlockDto::relaxes_from(loaded.as_ref(), next.as_ref())
            }
            _ => false,
        }
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let ConfigMode::Editable { loaded, expected } = &self.mode else {
            return;
        };
        let next = self.candidate();
        if &next == loaded {
            self.problem = Some(t!("bucket_config.unchanged").into_owned());
            cx.notify();
            return;
        }
        let needs_relax = PublicAccessBlockDto::relaxes_from(loaded.as_ref(), next.as_ref());
        if needs_relax && !self.confirm_relaxation {
            return;
        }
        self.busy = true;
        self.problem = None;
        self.error = None;
        cx.emit(PublicAccessBlockEvent::Save {
            config: next,
            expected: expected.clone(),
            confirm_relaxation: needs_relax && self.confirm_relaxation,
        });
        cx.notify();
    }
}

impl Render for PublicAccessBlockDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editable = self.is_editable();
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let needs_relax = self.needs_relaxation_confirm();

        let body: AnyElement = match &self.mode {
            ConfigMode::Unavailable(msg) => {
                Alert::warning("pab-unavail", msg.clone()).into_any_element()
            }
            ConfigMode::ReadOnly {
                raw_summary,
                reason,
            } => v_flex()
                .gap_2()
                .child(div().text_sm().font_semibold().child(raw_summary.clone()))
                .child(
                    Alert::warning(
                        "pab-readonly",
                        t!("bucket_security.readonly_alert", reason = reason.as_str()).into_owned(),
                    )
                    .small(),
                )
                .child(
                    Textarea::new(&self.raw_view)
                        .font_family(cx.theme().mono_font_family.clone())
                        .h(rems(10.))
                        .readonly(true),
                )
                .into_any_element(),
            ConfigMode::Editable { loaded, .. } => {
                let has_existing = loaded.is_some();
                v_flex()
                    .gap_3()
                    .when(!has_existing, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("bucket_security.pab_empty_note").into_owned()),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("pab-block-all")
                                    .small()
                                    .outline()
                                    .label(t!("bucket_security.pab_block_all").into_owned())
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|dialog, _, _, cx| {
                                        dialog.remove_config = false;
                                        dialog.draft = PublicAccessBlockDto::block_all();
                                        dialog.confirm_relaxation = false;
                                        dialog.problem = None;
                                        cx.notify();
                                    })),
                            )
                            .when(has_existing, |this| {
                                this.child(
                                    Checkbox::new("pab-remove-config")
                                        .label(t!("bucket_security.pab_remove_config").into_owned())
                                        .checked(self.remove_config)
                                        .disabled(self.busy)
                                        .on_change(cx.listener(|dialog, checked: &bool, _, cx| {
                                            dialog.remove_config = *checked;
                                            dialog.confirm_relaxation = false;
                                            dialog.problem = None;
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .when(!self.remove_config, |this| {
                        this.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    Checkbox::new("pab-block-public-acls")
                                        .label(
                                            t!("bucket_security.pab_block_public_acls")
                                                .into_owned(),
                                        )
                                        .checked(self.draft.block_public_acls)
                                        .disabled(self.busy)
                                        .on_change(cx.listener(|d, v: &bool, _, cx| {
                                            d.draft.block_public_acls = *v;
                                            d.confirm_relaxation = false;
                                            d.problem = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Checkbox::new("pab-ignore-public-acls")
                                        .label(
                                            t!("bucket_security.pab_ignore_public_acls")
                                                .into_owned(),
                                        )
                                        .checked(self.draft.ignore_public_acls)
                                        .disabled(self.busy)
                                        .on_change(cx.listener(|d, v: &bool, _, cx| {
                                            d.draft.ignore_public_acls = *v;
                                            d.confirm_relaxation = false;
                                            d.problem = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Checkbox::new("pab-block-public-policy")
                                        .label(
                                            t!("bucket_security.pab_block_public_policy")
                                                .into_owned(),
                                        )
                                        .checked(self.draft.block_public_policy)
                                        .disabled(self.busy)
                                        .on_change(cx.listener(|d, v: &bool, _, cx| {
                                            d.draft.block_public_policy = *v;
                                            d.confirm_relaxation = false;
                                            d.problem = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Checkbox::new("pab-restrict-public-buckets")
                                        .label(
                                            t!("bucket_security.pab_restrict_public_buckets")
                                                .into_owned(),
                                        )
                                        .checked(self.draft.restrict_public_buckets)
                                        .disabled(self.busy)
                                        .on_change(cx.listener(|d, v: &bool, _, cx| {
                                            d.draft.restrict_public_buckets = *v;
                                            d.confirm_relaxation = false;
                                            d.problem = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when(needs_relax, |this| {
                        this.child(
                            Alert::warning(
                                "pab-relax-warn",
                                t!("bucket_security.pab_relax_warn").into_owned(),
                            )
                            .small(),
                        )
                        .child(
                            Checkbox::new("confirm-pab-relaxation")
                                .label(t!("bucket_security.pab_confirm_relax").into_owned())
                                .checked(self.confirm_relaxation)
                                .disabled(self.busy)
                                .on_change(cx.listener(|d, v: &bool, _, cx| {
                                    d.confirm_relaxation = *v;
                                    cx.notify();
                                })),
                        )
                    })
                    .into_any_element()
            }
        };

        let save_ready = !self.busy && (!needs_relax || self.confirm_relaxation);
        v_flex()
            .w_full()
            .gap_3()
            .child(body)
            .when_some(self.problem.clone(), |this, problem| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(danger)
                        .whitespace_normal()
                        .child(problem),
                )
            })
            .child(render_error_with_reload(
                "pab-err",
                "reload-pab",
                self.error.clone(),
                self.reloaded_notice,
                self.busy,
                |dialog, _, _, cx| dialog.request_reload(cx),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-pab")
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
                        let btn = Button::new("save-pab")
                            .label(t!("action.save").into_owned())
                            .loading(self.busy)
                            .disabled(!save_ready)
                            .on_click(cx.listener(|dialog, _, _, cx| dialog.submit(cx)));
                        this.child(if needs_relax {
                            btn.danger()
                        } else {
                            btn.primary()
                        })
                    }),
            )
    }
}

// ===========================================================================
// 3. Bucket Object Lock Configuration Dialog (`?object-lock`)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefaultRetentionChoice {
    None,
    Governance,
    Compliance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurationUnit {
    Days,
    Years,
}

pub enum BucketObjectLockEvent {
    Save {
        config: BucketObjectLockConfigDto,
        expected: ExpectedBucketConfig,
        confirm_irreversible: bool,
        confirm_relaxation: bool,
    },
    Reload,
}

pub struct BucketObjectLockDialog {
    mode: ConfigMode<BucketObjectLockConfigDto>,
    enable_checked: bool,
    retention_choice: DefaultRetentionChoice,
    unit: DurationUnit,
    duration_input: Entity<InputState>,
    confirm_irreversible: bool,
    confirm_relaxation: bool,
    compliance_typed: Entity<InputState>,
    raw_view: Entity<TextareaState>,
    busy: bool,
    reloaded_notice: bool,
    problem: Option<String>,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<BucketObjectLockEvent> for BucketObjectLockDialog {}

impl BucketObjectLockDialog {
    pub fn new(
        read: BucketConfigRead<BucketObjectLockConfigDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let duration_input = cx.new(|cx| InputState::new(window, cx).default_value("30"));
        let compliance_typed =
            cx.new(|cx| InputState::new(window, cx).placeholder(COMPLIANCE_CONFIRM_TOKEN));
        let raw_view = cx.new(|cx| TextareaState::new(window, cx));
        // Deliberately ignore InputEvent::PressEnter so pressing Enter NEVER submits
        // an irreversible WORM or COMPLIANCE operation.
        let subs = vec![
            cx.subscribe_in(
                &duration_input,
                window,
                |dialog: &mut Self, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        dialog.reset_confirmations(window, cx);
                        dialog.problem = None;
                        dialog.error = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe(
                &compliance_typed,
                |dialog: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        dialog.problem = None;
                        cx.notify();
                    }
                },
            ),
        ];
        let mut dialog = Self {
            mode: ConfigMode::Unavailable(String::new()),
            enable_checked: false,
            retention_choice: DefaultRetentionChoice::None,
            unit: DurationUnit::Days,
            duration_input,
            confirm_irreversible: false,
            confirm_relaxation: false,
            compliance_typed,
            raw_view,
            busy: false,
            reloaded_notice: false,
            problem: None,
            error: None,
            _subs: subs,
        };
        dialog.load_state(read, window, cx);
        dialog
    }

    fn reset_confirmations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_irreversible = false;
        self.confirm_relaxation = false;
        if !self.compliance_typed.read(cx).value().is_empty() {
            self.compliance_typed
                .update(cx, |i, cx| i.set_value("", window, cx));
        }
    }

    fn load_state(
        &mut self,
        read: BucketConfigRead<BucketObjectLockConfigDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_confirmations(window, cx);
        match read {
            BucketConfigRead::Empty => {
                self.enable_checked = false;
                self.retention_choice = DefaultRetentionChoice::None;
                self.unit = DurationUnit::Days;
                self.duration_input
                    .update(cx, |i, cx| i.set_value("30", window, cx));
                self.mode = ConfigMode::Editable {
                    loaded: None,
                    expected: ExpectedBucketConfig::Absent,
                };
            }
            BucketConfigRead::Editable { config, json } => {
                self.enable_checked = true;
                match config.default_retention {
                    None => {
                        self.retention_choice = DefaultRetentionChoice::None;
                    }
                    Some(ret) => {
                        self.retention_choice = match ret.mode {
                            ObjectRetentionMode::Governance => DefaultRetentionChoice::Governance,
                            ObjectRetentionMode::Compliance => DefaultRetentionChoice::Compliance,
                        };
                        if let Some(y) = ret.years {
                            self.unit = DurationUnit::Years;
                            self.duration_input
                                .update(cx, |i, cx| i.set_value(y.to_string(), window, cx));
                        } else if let Some(d) = ret.days {
                            self.unit = DurationUnit::Days;
                            self.duration_input
                                .update(cx, |i, cx| i.set_value(d.to_string(), window, cx));
                        }
                    }
                }
                self.mode = ConfigMode::Editable {
                    loaded: Some(config),
                    expected: ExpectedBucketConfig::Present(json),
                };
            }
            BucketConfigRead::ReadOnly {
                raw_summary,
                raw_content,
                reason,
            } => {
                self.raw_view
                    .update(cx, |t, cx| t.set_value(raw_content, window, cx));
                self.mode = ConfigMode::ReadOnly {
                    raw_summary,
                    reason,
                };
            }
            BucketConfigRead::Unavailable(msg) => {
                self.mode = ConfigMode::Unavailable(msg);
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn is_editable(&self) -> bool {
        matches!(self.mode, ConfigMode::Editable { .. })
    }

    pub fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.reloaded_notice = false;
        self.error = Some(error);
        cx.notify();
    }

    pub fn apply_reloaded(
        &mut self,
        read: BucketConfigRead<BucketObjectLockConfigDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        self.problem = None;
        self.error = None;
        self.load_state(read, window, cx);
        self.reloaded_notice = true;
        cx.notify();
    }

    fn request_reload(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.problem = None;
        self.error = None;
        cx.emit(BucketObjectLockEvent::Reload);
        cx.notify();
    }

    fn build_candidate(&self, cx: &App) -> Result<BucketObjectLockConfigDto, String> {
        let default_retention = match self.retention_choice {
            DefaultRetentionChoice::None => None,
            choice => {
                let mode = match choice {
                    DefaultRetentionChoice::Governance => ObjectRetentionMode::Governance,
                    DefaultRetentionChoice::Compliance => ObjectRetentionMode::Compliance,
                    DefaultRetentionChoice::None => unreachable!(),
                };
                let num = self
                    .duration_input
                    .read(cx)
                    .value()
                    .trim()
                    .parse::<i32>()
                    .map_err(|_| {
                        "Enter a positive whole number for the default retention duration."
                            .to_string()
                    })?;
                let (days, years) = match self.unit {
                    DurationUnit::Days => (Some(num), None),
                    DurationUnit::Years => (None, Some(num)),
                };
                let dto = DefaultRetentionDto { mode, days, years };
                dto.validate().map_err(|e| e.to_string())?;
                Some(dto)
            }
        };
        let cfg = BucketObjectLockConfigDto {
            enabled: self.enable_checked,
            default_retention,
        };
        cfg.validate().map_err(|e| e.to_string())?;
        Ok(cfg)
    }

    fn compliance_token_matches(&self, cx: &App) -> bool {
        self.compliance_typed.read(cx).value() == COMPLIANCE_CONFIRM_TOKEN
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let ConfigMode::Editable { loaded, expected } = &self.mode else {
            return;
        };
        let cfg = match self.build_candidate(cx) {
            Ok(c) => c,
            Err(problem) => {
                self.problem = Some(problem);
                cx.notify();
                return;
            }
        };
        if loaded.as_ref() == Some(&cfg) {
            self.problem = Some(t!("bucket_config.unchanged").into_owned());
            cx.notify();
            return;
        }
        let needs_irrev = cfg.requires_irreversible_confirmation(loaded.as_ref());
        let needs_compliance_token =
            needs_irrev && self.retention_choice == DefaultRetentionChoice::Compliance;
        let needs_relax = cfg.relaxes_from(loaded.as_ref());

        if (needs_irrev && !self.confirm_irreversible)
            || (needs_compliance_token && !self.compliance_token_matches(cx))
            || (needs_relax && !self.confirm_relaxation)
        {
            return;
        }
        self.busy = true;
        self.problem = None;
        self.error = None;
        cx.emit(BucketObjectLockEvent::Save {
            config: cfg,
            expected: expected.clone(),
            confirm_irreversible: needs_irrev && self.confirm_irreversible,
            confirm_relaxation: needs_relax && self.confirm_relaxation,
        });
        cx.notify();
    }
}

impl Render for BucketObjectLockDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editable = self.is_editable();
        let danger = cx.theme().danger;
        let muted = cx.theme().muted_foreground;

        let (needs_irrev, needs_compliance_token, needs_relax, candidate_valid) = match &self.mode {
            ConfigMode::Editable { loaded, .. } => match self.build_candidate(cx) {
                Ok(cfg) => {
                    let irrev = cfg.requires_irreversible_confirmation(loaded.as_ref());
                    let token =
                        irrev && self.retention_choice == DefaultRetentionChoice::Compliance;
                    let relax = cfg.relaxes_from(loaded.as_ref());
                    (irrev, token, relax, true)
                }
                Err(_) => (
                    loaded.is_none() || self.retention_choice == DefaultRetentionChoice::Compliance,
                    self.retention_choice == DefaultRetentionChoice::Compliance,
                    false,
                    false,
                ),
            },
            _ => (false, false, false, false),
        };

        let body: AnyElement = match &self.mode {
            ConfigMode::Unavailable(msg) => {
                Alert::warning("lock-unavail", msg.clone()).into_any_element()
            }
            ConfigMode::ReadOnly {
                raw_summary,
                reason,
            } => v_flex()
                .gap_2()
                .child(div().text_sm().font_semibold().child(raw_summary.clone()))
                .child(
                    Alert::warning(
                        "lock-readonly",
                        t!("bucket_security.readonly_alert", reason = reason.as_str()).into_owned(),
                    )
                    .small(),
                )
                .child(
                    Textarea::new(&self.raw_view)
                        .font_family(cx.theme().mono_font_family.clone())
                        .h(rems(10.))
                        .readonly(true),
                )
                .into_any_element(),
            ConfigMode::Editable { loaded, .. } => {
                let already_enabled = loaded.is_some();
                let mode_btn = |id: &'static str, c: DefaultRetentionChoice, label: String| {
                    let selected = self.retention_choice == c;
                    let btn = Button::new(id)
                        .small()
                        .label(label)
                        .disabled(self.busy || !self.enable_checked)
                        .on_click(cx.listener(move |d, _, window, cx| {
                            if d.retention_choice != c {
                                d.retention_choice = c;
                                d.reset_confirmations(window, cx);
                                d.problem = None;
                                cx.notify();
                            }
                        }));
                    if selected {
                        btn.primary()
                    } else {
                        btn.outline()
                    }
                };
                v_flex()
                    .gap_3()
                    .child(if already_enabled {
                        h_flex()
                            .child(
                                Tag::new()
                                    .with_variant(TagVariant::Success)
                                    .child(t!("bucket_security.lock_status_enabled").into_owned()),
                            )
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .whitespace_normal()
                                    .child(t!("bucket_security.lock_status_empty").into_owned()),
                            )
                            .child(
                                Checkbox::new("bucket-lock-enable")
                                    .label(t!("bucket_security.lock_enable_checkbox").into_owned())
                                    .checked(self.enable_checked)
                                    .disabled(self.busy)
                                    .on_change(cx.listener(|d, v: &bool, window, cx| {
                                        d.enable_checked = *v;
                                        d.reset_confirmations(window, cx);
                                        d.problem = None;
                                        cx.notify();
                                    })),
                            )
                            .into_any_element()
                    })
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .child(mode_btn(
                                "lock-ret-none",
                                DefaultRetentionChoice::None,
                                t!("bucket_security.lock_default_none").into_owned(),
                            ))
                            .child(mode_btn(
                                "lock-ret-gov",
                                DefaultRetentionChoice::Governance,
                                t!("bucket_security.lock_mode_governance").into_owned(),
                            ))
                            .child(mode_btn(
                                "lock-ret-comp",
                                DefaultRetentionChoice::Compliance,
                                t!("bucket_security.lock_mode_compliance").into_owned(),
                            )),
                    )
                    .when(
                        self.enable_checked
                            && self.retention_choice != DefaultRetentionChoice::None,
                        |this| {
                            this.child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child(
                                        t!("bucket_security.lock_duration_label").into_owned(),
                                    ))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div().w(rems(8.)).child(
                                                    Input::new(&self.duration_input)
                                                        .disabled(self.busy),
                                                ),
                                            )
                                            .child({
                                                let b = Button::new("lock-unit-days")
                                                    .small()
                                                    .label(
                                                        t!("bucket_security.lock_unit_days")
                                                            .into_owned(),
                                                    )
                                                    .disabled(self.busy)
                                                    .on_click(cx.listener(|d, _, window, cx| {
                                                        if d.unit != DurationUnit::Days {
                                                            d.unit = DurationUnit::Days;
                                                            d.reset_confirmations(window, cx);
                                                            cx.notify();
                                                        }
                                                    }));
                                                if self.unit == DurationUnit::Days {
                                                    b.primary()
                                                } else {
                                                    b.outline()
                                                }
                                            })
                                            .child({
                                                let b = Button::new("lock-unit-years")
                                                    .small()
                                                    .label(
                                                        t!("bucket_security.lock_unit_years")
                                                            .into_owned(),
                                                    )
                                                    .disabled(self.busy)
                                                    .on_click(cx.listener(|d, _, window, cx| {
                                                        if d.unit != DurationUnit::Years {
                                                            d.unit = DurationUnit::Years;
                                                            d.reset_confirmations(window, cx);
                                                            cx.notify();
                                                        }
                                                    }));
                                                if self.unit == DurationUnit::Years {
                                                    b.primary()
                                                } else {
                                                    b.outline()
                                                }
                                            }),
                                    ),
                            )
                        },
                    )
                    .when(self.enable_checked && needs_relax, |this| {
                        this.child(
                            Alert::warning(
                                "lock-relax-warn",
                                t!("bucket_security.lock_relax_warn").into_owned(),
                            )
                            .small(),
                        )
                        .child(
                            Checkbox::new("confirm-lock-relaxation")
                                .label(t!("bucket_security.lock_confirm_relax").into_owned())
                                .checked(self.confirm_relaxation)
                                .disabled(self.busy)
                                .on_change(cx.listener(|d, v: &bool, _, cx| {
                                    d.confirm_relaxation = *v;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(self.enable_checked && needs_irrev, |this| {
                        this.child(
                            Alert::error(
                                "lock-irrev-warn",
                                t!("bucket_security.lock_irreversible_warn").into_owned(),
                            )
                            .small(),
                        )
                        .child(
                            Checkbox::new("confirm-worm-irreversible")
                                .label(t!("bucket_security.lock_confirm_irreversible").into_owned())
                                .checked(self.confirm_irreversible)
                                .disabled(self.busy)
                                .on_change(cx.listener(|d, v: &bool, _, cx| {
                                    d.confirm_irreversible = *v;
                                    cx.notify();
                                })),
                        )
                        .when(needs_compliance_token, |this| {
                            this.child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().child(
                                        t!("bucket_security.type_compliance_prompt").into_owned(),
                                    ))
                                    .child(
                                        Input::new(&self.compliance_typed)
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .disabled(self.busy),
                                    ),
                            )
                        })
                    })
                    .into_any_element()
            }
        };

        let save_ready = !self.busy
            && self.enable_checked
            && candidate_valid
            && (!needs_irrev || self.confirm_irreversible)
            && (!needs_compliance_token || self.compliance_token_matches(cx))
            && (!needs_relax || self.confirm_relaxation);

        v_flex()
            .w_full()
            .gap_3()
            .child(body)
            .when_some(self.problem.clone(), |this, problem| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(danger)
                        .whitespace_normal()
                        .child(problem),
                )
            })
            .child(render_error_with_reload(
                "lock-err",
                "reload-bucket-lock",
                self.error.clone(),
                self.reloaded_notice,
                self.busy,
                |dialog, _, _, cx| dialog.request_reload(cx),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-bucket-lock")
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
                        let btn = Button::new("save-bucket-lock")
                            .label(t!("action.save").into_owned())
                            .loading(self.busy)
                            .disabled(!save_ready)
                            .on_click(cx.listener(|dialog, _, _, cx| dialog.submit(cx)));
                        this.child(if needs_irrev || needs_relax {
                            btn.danger()
                        } else {
                            btn.primary()
                        })
                    }),
            )
    }
}

// ===========================================================================
// 4. Object-Level Retention & Legal Hold Dialog (`?retention` + `?legal-hold`)
// ===========================================================================

#[derive(Debug, Clone)]
pub struct InitialObjectLockState {
    pub retention: ObjectLockRead<ObjectRetentionDto>,
    pub legal_hold: ObjectLockRead<ObjectLegalHoldDto>,
}

pub enum ObjectLockDialogEvent {
    SaveRetention {
        version_id: String,
        update: ObjectRetentionUpdate,
        expected: ExpectedBucketConfig,
        confirm_compliance_irreversible: bool,
        bypass_governance_retention: bool,
    },
    SaveLegalHold {
        version_id: String,
        enabled: bool,
        expected: ExpectedBucketConfig,
    },
    Reload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetentionActionTab {
    Set,
    Clear,
}

enum SectionState<T> {
    NotEnabled,
    Unavailable(String),
    ReadOnly {
        raw_summary: String,
        raw_content: String,
        reason: String,
    },
    Editable {
        loaded: Option<T>,
        expected: ExpectedBucketConfig,
        version_id: String,
    },
}

pub struct ObjectLockDialog {
    retention: SectionState<ObjectRetentionDto>,
    legal_hold: SectionState<ObjectLegalHoldDto>,
    action_tab: RetentionActionTab,
    mode: ObjectRetentionMode,
    retain_until_input: Entity<InputState>,
    bypass_governance: bool,
    confirm_compliance: bool,
    compliance_typed: Entity<InputState>,
    legal_hold_checked: bool,
    busy_retention: bool,
    busy_legal_hold: bool,
    reloading: bool,
    reloaded_notice: bool,
    retention_problem: Option<String>,
    retention_error: Option<String>,
    legal_hold_error: Option<String>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ObjectLockDialogEvent> for ObjectLockDialog {}

impl ObjectLockDialog {
    pub fn new(
        initial: InitialObjectLockState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let default_future = future_rfc3339_after_days(7);
        let retain_until_input =
            cx.new(|cx| InputState::new(window, cx).default_value(default_future));
        let compliance_typed =
            cx.new(|cx| InputState::new(window, cx).placeholder(COMPLIANCE_CONFIRM_TOKEN));
        // PressEnter is intentionally ignored so pressing Enter in timestamp or
        // COMPLIANCE token input can never submit irreversible retention changes.
        let subs = vec![
            cx.subscribe_in(
                &retain_until_input,
                window,
                |d: &mut Self, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        d.reset_compliance_confirm(window, cx);
                        d.retention_problem = None;
                        d.retention_error = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe(
                &compliance_typed,
                |d: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        d.retention_problem = None;
                        cx.notify();
                    }
                },
            ),
        ];
        let mut dialog = Self {
            retention: SectionState::NotEnabled,
            legal_hold: SectionState::NotEnabled,
            action_tab: RetentionActionTab::Set,
            mode: ObjectRetentionMode::Governance,
            retain_until_input,
            bypass_governance: false,
            confirm_compliance: false,
            compliance_typed,
            legal_hold_checked: false,
            busy_retention: false,
            busy_legal_hold: false,
            reloading: false,
            reloaded_notice: false,
            retention_problem: None,
            retention_error: None,
            legal_hold_error: None,
            _subs: subs,
        };
        dialog.load_state(initial, window, cx);
        dialog
    }

    fn reset_compliance_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_compliance = false;
        if !self.compliance_typed.read(cx).value().is_empty() {
            self.compliance_typed
                .update(cx, |i, cx| i.set_value("", window, cx));
        }
    }

    fn apply_retention_state(
        &mut self,
        read: ObjectLockRead<ObjectRetentionDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bypass_governance = false;
        self.reset_compliance_confirm(window, cx);
        self.action_tab = RetentionActionTab::Set;
        self.retention = match read {
            ObjectLockRead::NotEnabled => SectionState::NotEnabled,
            ObjectLockRead::Unavailable(msg) => SectionState::Unavailable(msg),
            ObjectLockRead::ReadOnly {
                raw_summary,
                raw_content,
                reason,
                ..
            } => SectionState::ReadOnly {
                raw_summary,
                raw_content,
                reason,
            },
            ObjectLockRead::Empty { version_id } => {
                self.mode = ObjectRetentionMode::Governance;
                let default_future = future_rfc3339_after_days(7);
                self.retain_until_input
                    .update(cx, |i, cx| i.set_value(default_future, window, cx));
                SectionState::Editable {
                    loaded: None,
                    expected: ExpectedBucketConfig::Absent,
                    version_id,
                }
            }
            ObjectLockRead::Editable {
                state,
                json,
                version_id,
            } => {
                self.mode = state.mode;
                let ts = state.retain_until_date.clone();
                self.retain_until_input
                    .update(cx, |i, cx| i.set_value(ts, window, cx));
                SectionState::Editable {
                    loaded: Some(state),
                    expected: ExpectedBucketConfig::Present(json),
                    version_id,
                }
            }
        };
    }

    fn apply_legal_hold_state(&mut self, read: ObjectLockRead<ObjectLegalHoldDto>) {
        self.legal_hold = match read {
            ObjectLockRead::NotEnabled => SectionState::NotEnabled,
            ObjectLockRead::Unavailable(msg) => SectionState::Unavailable(msg),
            ObjectLockRead::ReadOnly {
                raw_summary,
                raw_content,
                reason,
                ..
            } => SectionState::ReadOnly {
                raw_summary,
                raw_content,
                reason,
            },
            ObjectLockRead::Empty { version_id } => {
                self.legal_hold_checked = false;
                SectionState::Editable {
                    loaded: None,
                    expected: ExpectedBucketConfig::Absent,
                    version_id,
                }
            }
            ObjectLockRead::Editable {
                state,
                json,
                version_id,
            } => {
                self.legal_hold_checked = state.enabled;
                SectionState::Editable {
                    loaded: Some(state),
                    expected: ExpectedBucketConfig::Present(json),
                    version_id,
                }
            }
        };
    }

    fn load_state(
        &mut self,
        initial: InitialObjectLockState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_retention_state(initial.retention, window, cx);
        self.apply_legal_hold_state(initial.legal_hold);
    }

    pub fn is_busy(&self) -> bool {
        self.busy_retention || self.busy_legal_hold || self.reloading
    }

    pub fn retention_saved(
        &mut self,
        reloaded: InitialObjectLockState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy_retention = false;
        self.reloaded_notice = false;
        self.retention_problem = None;
        self.retention_error = None;
        // Update only the retention section so any unsaved Legal Hold toggle draft is preserved.
        self.apply_retention_state(reloaded.retention, window, cx);
        cx.notify();
    }

    pub fn retention_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy_retention = false;
        self.reloaded_notice = false;
        self.retention_error = Some(error);
        cx.notify();
    }

    pub fn legal_hold_saved(
        &mut self,
        reloaded: InitialObjectLockState,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy_legal_hold = false;
        self.reloaded_notice = false;
        self.legal_hold_error = None;
        // Update only the Legal Hold section so any unsaved Retention input draft is preserved.
        self.apply_legal_hold_state(reloaded.legal_hold);
        cx.notify();
    }

    pub fn legal_hold_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy_legal_hold = false;
        self.reloaded_notice = false;
        self.legal_hold_error = Some(error);
        cx.notify();
    }

    pub fn apply_reloaded(
        &mut self,
        reloaded: InitialObjectLockState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reloading = false;
        self.busy_retention = false;
        self.busy_legal_hold = false;
        self.retention_problem = None;
        self.retention_error = None;
        self.legal_hold_error = None;
        self.load_state(reloaded, window, cx);
        self.reloaded_notice = true;
        cx.notify();
    }

    pub fn reload_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.reloading = false;
        self.retention_error = Some(error);
        cx.notify();
    }

    fn request_reload(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.reloading = true;
        self.retention_problem = None;
        self.retention_error = None;
        self.legal_hold_error = None;
        cx.emit(ObjectLockDialogEvent::Reload);
        cx.notify();
    }

    fn apply_preset_days(&mut self, days: i64, window: &mut Window, cx: &mut Context<Self>) {
        let ts = future_rfc3339_after_days(days);
        self.retain_until_input
            .update(cx, |i, cx| i.set_value(ts, window, cx));
        self.reset_compliance_confirm(window, cx);
        self.retention_problem = None;
        cx.notify();
    }

    fn active_loaded_retention(&self) -> Option<(ObjectRetentionMode, i128)> {
        let SectionState::Editable {
            loaded: Some(state),
            ..
        } = &self.retention
        else {
            return None;
        };
        let (nanos, in_future, _) = parse_rfc3339_instant(&state.retain_until_date).ok()?;
        in_future.then_some((state.mode, nanos))
    }

    fn compliance_token_matches(&self, cx: &App) -> bool {
        self.compliance_typed.read(cx).value() == COMPLIANCE_CONFIRM_TOKEN
    }

    pub fn submit_retention(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let SectionState::Editable {
            loaded,
            expected,
            version_id,
        } = &self.retention
        else {
            return;
        };
        let prev_active = self.active_loaded_retention();

        match self.action_tab {
            RetentionActionTab::Clear => {
                let Some(curr) = loaded.as_ref() else {
                    return;
                };
                if curr.mode == ObjectRetentionMode::Compliance || !self.bypass_governance {
                    return;
                }
                self.busy_retention = true;
                self.retention_problem = None;
                self.retention_error = None;
                cx.emit(ObjectLockDialogEvent::SaveRetention {
                    version_id: version_id.clone(),
                    update: ObjectRetentionUpdate::Clear,
                    expected: expected.clone(),
                    confirm_compliance_irreversible: false,
                    bypass_governance_retention: true,
                });
                cx.notify();
            }
            RetentionActionTab::Set => {
                let raw_ts = self.retain_until_input.read(cx).value().trim().to_string();
                let (target_nanos, canonical) = match parse_rfc3339_instant(&raw_ts) {
                    Ok((nanos, true, canonical)) => (nanos, canonical),
                    Ok((_, false, _)) => {
                        self.retention_problem = Some(
                            "Retain-until timestamp must be strictly in the future.".to_string(),
                        );
                        cx.notify();
                        return;
                    }
                    Err(e) => {
                        self.retention_problem = Some(e.to_string());
                        cx.notify();
                        return;
                    }
                };
                if let Some((prev_mode, prev_nanos)) = prev_active {
                    if prev_mode == ObjectRetentionMode::Compliance {
                        if self.mode != ObjectRetentionMode::Compliance || target_nanos < prev_nanos
                        {
                            self.retention_problem =
                                Some(t!("bucket_security.obj_compliance_locked_note").into_owned());
                            cx.notify();
                            return;
                        }
                    } else if target_nanos < prev_nanos && !self.bypass_governance {
                        return;
                    }
                }
                let needs_compliance = self.mode == ObjectRetentionMode::Compliance
                    && !prev_active.is_some_and(|(pm, pn)| {
                        pm == ObjectRetentionMode::Compliance && pn == target_nanos
                    });
                if needs_compliance
                    && (!self.confirm_compliance || !self.compliance_token_matches(cx))
                {
                    return;
                }
                self.busy_retention = true;
                self.retention_problem = None;
                self.retention_error = None;
                cx.emit(ObjectLockDialogEvent::SaveRetention {
                    version_id: version_id.clone(),
                    update: ObjectRetentionUpdate::Set {
                        mode: self.mode,
                        retain_until_date: canonical,
                    },
                    expected: expected.clone(),
                    confirm_compliance_irreversible: needs_compliance && self.confirm_compliance,
                    bypass_governance_retention: self.bypass_governance,
                });
                cx.notify();
            }
        }
    }

    pub fn submit_legal_hold(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let SectionState::Editable {
            loaded,
            expected,
            version_id,
        } = &self.legal_hold
        else {
            return;
        };
        if loaded.map(|s| s.enabled) == Some(self.legal_hold_checked) {
            return;
        }
        self.busy_legal_hold = true;
        self.legal_hold_error = None;
        cx.emit(ObjectLockDialogEvent::SaveLegalHold {
            version_id: version_id.clone(),
            enabled: self.legal_hold_checked,
            expected: expected.clone(),
        });
        cx.notify();
    }
}

impl Render for ObjectLockDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let border = cx.theme().border;
        let mono = cx.theme().mono_font_family.clone();
        let busy = self.is_busy();

        if matches!(self.retention, SectionState::NotEnabled)
            && matches!(self.legal_hold, SectionState::NotEnabled)
        {
            return v_flex()
                .w_full()
                .gap_3()
                .child(Alert::info(
                    "obj-lock-not-enabled",
                    t!("bucket_security.obj_not_enabled").into_owned(),
                ))
                .child(
                    h_flex().justify_end().child(
                        Button::new("close-obj-lock")
                            .outline()
                            .label(t!("action.close").into_owned())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
                .into_any_element();
        }

        let pinned_vid = match &self.retention {
            SectionState::Editable { version_id, .. } => Some(version_id.clone()),
            _ => match &self.legal_hold {
                SectionState::Editable { version_id, .. } => Some(version_id.clone()),
                _ => None,
            },
        };

        let prev_active = self.active_loaded_retention();
        let active_compliance =
            prev_active.is_some_and(|(m, _)| m == ObjectRetentionMode::Compliance);

        let retention_section: AnyElement = match &self.retention {
            SectionState::NotEnabled => Alert::info(
                "obj-ret-off",
                t!("bucket_security.obj_not_enabled").into_owned(),
            )
            .small()
            .into_any_element(),
            SectionState::Unavailable(msg) => Alert::warning("obj-ret-unavail", msg.clone())
                .small()
                .into_any_element(),
            SectionState::ReadOnly {
                raw_summary,
                raw_content,
                reason,
            } => v_flex()
                .gap_2()
                .child(div().text_sm().font_semibold().child(raw_summary.clone()))
                .child(
                    Alert::warning(
                        "obj-ret-ro",
                        t!("bucket_security.readonly_alert", reason = reason.as_str()).into_owned(),
                    )
                    .small(),
                )
                .child(
                    div()
                        .p_2()
                        .border_1()
                        .border_color(border)
                        .rounded_md()
                        .font_family(mono.clone())
                        .text_xs()
                        .child(raw_content.clone()),
                )
                .into_any_element(),
            SectionState::Editable { loaded, .. } => {
                let raw_ts = self.retain_until_input.read(cx).value().trim().to_string();
                let parsed_target = parse_rfc3339_instant(&raw_ts).ok();
                let dual_preview = format_dual_utc_local(&raw_ts);

                let is_loaded_compliance = loaded
                    .as_ref()
                    .is_some_and(|s| s.mode == ObjectRetentionMode::Compliance);
                let shortening_gov = self.action_tab == RetentionActionTab::Set
                    && prev_active.is_some_and(|(pm, pn)| {
                        pm == ObjectRetentionMode::Governance
                            && parsed_target.as_ref().is_some_and(|(tn, _, _)| *tn < pn)
                    });
                let clearing_gov = self.action_tab == RetentionActionTab::Clear
                    && loaded.is_some()
                    && !is_loaded_compliance;
                let needs_bypass = shortening_gov || clearing_gov;

                let needs_compliance = self.action_tab == RetentionActionTab::Set
                    && self.mode == ObjectRetentionMode::Compliance
                    && !prev_active.is_some_and(|(pm, pn)| {
                        pm == ObjectRetentionMode::Compliance
                            && parsed_target.as_ref().is_some_and(|(tn, _, _)| *tn == pn)
                    });

                let can_submit = match self.action_tab {
                    RetentionActionTab::Clear => {
                        loaded.is_some() && !is_loaded_compliance && self.bypass_governance
                    }
                    RetentionActionTab::Set => {
                        let future_ok = parsed_target
                            .as_ref()
                            .is_some_and(|(_, in_future, _)| *in_future);
                        let comp_guard_ok = !active_compliance
                            || (self.mode == ObjectRetentionMode::Compliance
                                && parsed_target.as_ref().is_some_and(|(tn, _, _)| {
                                    prev_active.is_none_or(|(_, pn)| *tn >= pn)
                                }));
                        future_ok
                            && comp_guard_ok
                            && (!needs_bypass || self.bypass_governance)
                            && (!needs_compliance
                                || (self.confirm_compliance && self.compliance_token_matches(cx)))
                    }
                };

                v_flex()
                    .gap_2()
                    .child(match loaded {
                        None => div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("bucket_security.obj_retention_none").into_owned())
                            .into_any_element(),
                        Some(curr) => {
                            let dual = format_dual_utc_local(&curr.retain_until_date)
                                .map(|(u, l)| {
                                    t!("bucket_security.obj_dual_time", utc = u, local = l)
                                        .into_owned()
                                })
                                .unwrap_or_else(|| curr.retain_until_date.clone());
                            h_flex()
                                .gap_2()
                                .items_center()
                                .flex_wrap()
                                .child(
                                    Tag::new()
                                        .with_variant(match curr.mode {
                                            ObjectRetentionMode::Compliance => TagVariant::Danger,
                                            ObjectRetentionMode::Governance => TagVariant::Warning,
                                        })
                                        .child(curr.mode.as_str().to_string()),
                                )
                                .child(div().text_xs().font_family(mono.clone()).child(dual))
                                .into_any_element()
                        }
                    })
                    .when(active_compliance, |this| {
                        this.child(
                            Alert::info(
                                "obj-comp-locked-note",
                                t!("bucket_security.obj_compliance_locked_note").into_owned(),
                            )
                            .small(),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_1()
                            .child({
                                let b = Button::new("obj-tab-set")
                                    .small()
                                    .label(t!("bucket_security.obj_action_set").into_owned())
                                    .disabled(busy)
                                    .on_click(cx.listener(|d, _, _, cx| {
                                        d.action_tab = RetentionActionTab::Set;
                                        d.retention_problem = None;
                                        cx.notify();
                                    }));
                                if self.action_tab == RetentionActionTab::Set {
                                    b.primary()
                                } else {
                                    b.outline()
                                }
                            })
                            .when(loaded.is_some() && !is_loaded_compliance, |this| {
                                this.child({
                                    let b = Button::new("obj-tab-clear")
                                        .small()
                                        .label(t!("bucket_security.obj_action_clear").into_owned())
                                        .disabled(busy)
                                        .on_click(cx.listener(|d, _, _, cx| {
                                            d.action_tab = RetentionActionTab::Clear;
                                            d.retention_problem = None;
                                            cx.notify();
                                        }));
                                    if self.action_tab == RetentionActionTab::Clear {
                                        b.danger()
                                    } else {
                                        b.outline()
                                    }
                                })
                            }),
                    )
                    .when(self.action_tab == RetentionActionTab::Set, |this| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .child({
                                    let b = Button::new("obj-mode-gov")
                                        .small()
                                        .label(
                                            t!("bucket_security.lock_mode_governance").into_owned(),
                                        )
                                        .disabled(busy || active_compliance)
                                        .on_click(cx.listener(|d, _, window, cx| {
                                            if d.mode != ObjectRetentionMode::Governance {
                                                d.mode = ObjectRetentionMode::Governance;
                                                d.reset_compliance_confirm(window, cx);
                                                d.retention_problem = None;
                                                cx.notify();
                                            }
                                        }));
                                    if self.mode == ObjectRetentionMode::Governance {
                                        b.primary()
                                    } else {
                                        b.outline()
                                    }
                                })
                                .child({
                                    let b = Button::new("obj-mode-comp")
                                        .small()
                                        .label(
                                            t!("bucket_security.lock_mode_compliance").into_owned(),
                                        )
                                        .disabled(busy)
                                        .on_click(cx.listener(|d, _, window, cx| {
                                            if d.mode != ObjectRetentionMode::Compliance {
                                                d.mode = ObjectRetentionMode::Compliance;
                                                d.reset_compliance_confirm(window, cx);
                                                d.retention_problem = None;
                                                cx.notify();
                                            }
                                        }));
                                    if self.mode == ObjectRetentionMode::Compliance {
                                        b.danger()
                                    } else {
                                        b.outline()
                                    }
                                }),
                        )
                        .child(
                            div()
                                .text_sm()
                                .child(t!("bucket_security.obj_retain_until_label").into_owned()),
                        )
                        .child(
                            Input::new(&self.retain_until_input)
                                .font_family(mono.clone())
                                .disabled(busy),
                        )
                        .child(
                            h_flex().gap_1().children(
                                [(1i64, "+1d"), (7, "+7d"), (30, "+30d"), (365, "+1y")]
                                    .into_iter()
                                    .map(|(days, label)| {
                                        Button::new(("obj-preset", days as usize))
                                            .small()
                                            .ghost()
                                            .label(label)
                                            .disabled(busy)
                                            .on_click(cx.listener(move |d, _, window, cx| {
                                                d.apply_preset_days(days, window, cx);
                                            }))
                                    }),
                            ),
                        )
                        .when_some(dual_preview, |this, (utc, local)| {
                            this.child(
                                div()
                                    .text_xs()
                                    .font_family(mono.clone())
                                    .text_color(muted)
                                    .child(
                                        t!(
                                            "bucket_security.obj_dual_time",
                                            utc = utc,
                                            local = local
                                        )
                                        .into_owned(),
                                    ),
                            )
                        })
                    })
                    .when(needs_bypass, |this| {
                        this.child(
                            Checkbox::new("bypass-governance-retention")
                                .label(t!("bucket_security.obj_bypass_governance").into_owned())
                                .checked(self.bypass_governance)
                                .disabled(busy)
                                .on_change(cx.listener(|d, v: &bool, _, cx| {
                                    d.bypass_governance = *v;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(needs_compliance, |this| {
                        this.child(
                            Alert::error(
                                "obj-comp-irrev-warn",
                                t!("bucket_security.lock_irreversible_warn").into_owned(),
                            )
                            .small(),
                        )
                        .child(
                            Checkbox::new("confirm-obj-compliance")
                                .label(t!("bucket_security.lock_confirm_irreversible").into_owned())
                                .checked(self.confirm_compliance)
                                .disabled(busy)
                                .on_change(cx.listener(|d, v: &bool, _, cx| {
                                    d.confirm_compliance = *v;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .text_sm()
                                .child(t!("bucket_security.type_compliance_prompt").into_owned()),
                        )
                        .child(
                            Input::new(&self.compliance_typed)
                                .font_family(mono.clone())
                                .disabled(busy),
                        )
                    })
                    .when_some(self.retention_problem.clone(), |this, p| {
                        this.child(div().text_sm().text_color(danger).child(p))
                    })
                    .child(render_error_with_reload(
                        "obj-ret-err",
                        "reload-object-lock",
                        self.retention_error.clone(),
                        false,
                        busy,
                        |d, _, _, cx| d.request_reload(cx),
                        cx,
                    ))
                    .child(h_flex().justify_end().child({
                        let label = if self.action_tab == RetentionActionTab::Clear {
                            t!("bucket_security.obj_clear_retention_btn").into_owned()
                        } else {
                            t!("bucket_security.obj_save_retention").into_owned()
                        };
                        let btn = Button::new("save-obj-retention")
                            .small()
                            .label(label)
                            .loading(self.busy_retention)
                            .disabled(busy || !can_submit)
                            .on_click(cx.listener(|d, _, _, cx| d.submit_retention(cx)));
                        if self.action_tab == RetentionActionTab::Clear
                            || needs_compliance
                            || needs_bypass
                        {
                            btn.danger()
                        } else {
                            btn.primary()
                        }
                    }))
                    .into_any_element()
            }
        };

        let legal_hold_section: AnyElement = match &self.legal_hold {
            SectionState::NotEnabled => div().into_any_element(),
            SectionState::Unavailable(msg) => Alert::warning("obj-lh-unavail", msg.clone())
                .small()
                .into_any_element(),
            SectionState::ReadOnly {
                raw_summary,
                reason,
                ..
            } => Alert::warning(
                "obj-lh-ro",
                format!(
                    "{raw_summary} — {}",
                    t!("bucket_security.readonly_alert", reason = reason.as_str())
                ),
            )
            .small()
            .into_any_element(),
            SectionState::Editable { loaded, .. } => {
                let lh_changed = loaded.map(|s| s.enabled) != Some(self.legal_hold_checked);
                v_flex()
                    .gap_2()
                    .child(
                        Checkbox::new("obj-legal-hold-checkbox")
                            .label(t!("bucket_security.obj_legal_hold_checkbox").into_owned())
                            .checked(self.legal_hold_checked)
                            .disabled(busy)
                            .on_change(cx.listener(|d, v: &bool, _, cx| {
                                d.legal_hold_checked = *v;
                                d.legal_hold_error = None;
                                cx.notify();
                            })),
                    )
                    .child(render_error_with_reload(
                        "obj-lh-err",
                        "reload-object-lock-lh",
                        self.legal_hold_error.clone(),
                        false,
                        busy,
                        |d, _, _, cx| d.request_reload(cx),
                        cx,
                    ))
                    .child(
                        h_flex().justify_end().child(
                            Button::new("save-obj-legal-hold")
                                .small()
                                .primary()
                                .label(t!("bucket_security.obj_save_legal_hold").into_owned())
                                .loading(self.busy_legal_hold)
                                .disabled(busy || !lh_changed)
                                .on_click(cx.listener(|d, _, _, cx| d.submit_legal_hold(cx))),
                        ),
                    )
                    .into_any_element()
            }
        };

        v_flex()
            .w_full()
            .max_h(rems(34.))
            .overflow_y_scrollbar()
            .gap_3()
            .when_some(pinned_vid, |this, vid| {
                let raw = vid.clone();
                this.child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(muted)
                                .child(
                                    t!("bucket_security.obj_pinned_version", version = vid)
                                        .into_owned(),
                                ),
                        )
                        .child(Clipboard::new("copy-pinned-vid").value(raw)),
                )
            })
            .when(self.reloaded_notice, |this| {
                this.child(
                    Alert::info(
                        "obj-lock-reloaded",
                        t!("bucket_security.reloaded_notice").into_owned(),
                    )
                    .small(),
                )
            })
            .child(
                v_flex()
                    .p_3()
                    .border_1()
                    .border_color(border)
                    .rounded_md()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t!("bucket_security.obj_retention_heading").into_owned()),
                    )
                    .child(retention_section),
            )
            .child(
                v_flex()
                    .p_3()
                    .border_1()
                    .border_color(border)
                    .rounded_md()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t!("bucket_security.obj_legal_hold_heading").into_owned()),
                    )
                    .child(legal_hold_section),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("close-obj-lock")
                        .outline()
                        .label(t!("action.close").into_owned())
                        .disabled(busy)
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BucketObjectLockDialog, BucketObjectLockEvent, DefaultRetentionChoice,
        PublicAccessBlockDialog, PublicAccessBlockEvent,
    };
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, TestAppContext, Window, WindowBounds, WindowOptions,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use supas3_core::commands::bucket_config::{BucketConfigRead, PublicAccessBlockDto};

    #[gpui_kit::test]
    async fn pab_relaxation_and_conflict_reload_self_heal(cx: &mut TestAppContext) {
        struct Host {
            dialog: Entity<PublicAccessBlockDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p_4().child(self.dialog.clone())
            }
        }

        cx.update(gpui_kit::init);
        let initial_dto = PublicAccessBlockDto::block_all();
        let initial_json = serde_json::to_string_pretty(&initial_dto).unwrap();
        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let events_sub = events.clone();

        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(720.), px(640.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog = cx.new(|cx| {
                        PublicAccessBlockDialog::new(
                            BucketConfigRead::Editable {
                                config: initial_dto,
                                json: initial_json.clone(),
                            },
                            window,
                            cx,
                        )
                    });
                    cx.subscribe(
                        &dialog,
                        move |_, _, event: &PublicAccessBlockEvent, _| match event {
                            PublicAccessBlockEvent::Save {
                                expected,
                                confirm_relaxation,
                                ..
                            } => events_sub
                                .borrow_mut()
                                .push(format!("save:relax={confirm_relaxation}:exp={expected:?}")),
                            PublicAccessBlockEvent::Reload => {
                                events_sub.borrow_mut().push("reload".into())
                            }
                        },
                    )
                    .detach();
                    Host { dialog }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            let dialog = host.read(cx).dialog.clone();
            // Uncheck one flag -> requires relaxation confirmation before submit works.
            dialog.update(cx, |d, cx| {
                d.draft.block_public_acls = false;
                cx.notify();
            });
            window.render_frame(cx);
            assert!(dialog.read(cx).needs_relaxation_confirm());
            dialog.update(cx, |d, cx| d.submit(cx));
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            events.borrow().is_empty(),
            "must refuse relaxation without confirmation"
        );

        // Check confirmation -> Save emits, then simulate server conflict -> Reload -> Retry!
        cx.update_window(window, |_, _, cx| {
            let dialog = host.read(cx).dialog.clone();
            dialog.update(cx, |d, cx| {
                d.confirm_relaxation = true;
                d.submit(cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(events.borrow().len(), 1);

        cx.update_window(window, |_, window, cx| {
            let dialog = host.read(cx).dialog.clone();
            dialog.update(cx, |d, cx| {
                d.failed(
                    "The bucket's Public Access Block configuration changed since it was opened. Reload before saving.".into(),
                    cx,
                );
            });
            window.render_frame(cx);
            window.click("reload-pab", cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(window, |_, window, cx| {
            assert!(events.borrow().iter().any(|e| e == "reload"));
            let dialog = host.read(cx).dialog.clone();
            let updated_server = PublicAccessBlockDto {
                restrict_public_buckets: false,
                ..PublicAccessBlockDto::block_all()
            };
            let updated_json = serde_json::to_string_pretty(&updated_server).unwrap();
            dialog.update(cx, |d, cx| {
                d.apply_reloaded(
                    BucketConfigRead::Editable {
                        config: updated_server,
                        json: updated_json.clone(),
                    },
                    window,
                    cx,
                );
                // Tighten restrict_public_buckets back to true -> no relaxation confirm needed!
                d.draft.restrict_public_buckets = true;
                d.submit(cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(events.borrow().len(), 3);
        assert!(events.borrow()[2].starts_with("save:relax=false:"));
    }

    #[gpui_kit::test]
    async fn compliance_token_requires_exact_uppercase_ascii_and_enter_never_submits(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        struct Host {
            dialog: Entity<BucketObjectLockDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().p_4().child(self.dialog.clone())
            }
        }

        cx.update(gpui_kit::init);
        let saved = Rc::new(RefCell::new(0usize));
        let saved_sub = saved.clone();

        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(720.), px(640.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog = cx
                        .new(|cx| BucketObjectLockDialog::new(BucketConfigRead::Empty, window, cx));
                    cx.subscribe(&dialog, move |_, _, event: &BucketObjectLockEvent, _| {
                        if matches!(event, BucketObjectLockEvent::Save { .. }) {
                            *saved_sub.borrow_mut() += 1;
                        }
                    })
                    .detach();
                    Host { dialog }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            let dialog = host.read(cx).dialog.clone();
            dialog.update(cx, |d, cx| {
                d.enable_checked = true;
                d.retention_choice = DefaultRetentionChoice::Compliance;
                d.confirm_irreversible = true;
                cx.notify();
            });
            window.render_frame(cx);

            // Lowercase "compliance" must NOT unlock submit.
            let typed = dialog.read(cx).compliance_typed.clone();
            typed.update(cx, |i, cx| i.set_value("compliance", window, cx));
            dialog.update(cx, |d, cx| d.submit(cx));
            assert_eq!(*saved.borrow(), 0);

            // Exact uppercase "COMPLIANCE" + Enter keystroke must NOT auto-submit!
            typed.update(cx, |i, cx| {
                i.set_value("COMPLIANCE", window, cx);
                i.focus(window, cx);
            });
            window.render_frame(cx);
            window.dispatch_keystroke(gpui_kit::Keystroke::parse("enter").unwrap(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            *saved.borrow(),
            0,
            "Enter key must never submit irreversible COMPLIANCE configuration"
        );

        // Explicit click on save-bucket-lock submits cleanly.
        cx.update_window(window, |_, window, cx| {
            window.click("save-bucket-lock", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(*saved.borrow(), 1);
    }
}
