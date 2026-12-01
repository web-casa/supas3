// SPDX-License-Identifier: AGPL-3.0-or-later
//! Dialog for initiating or extending an archive restore (`RestoreObject`).
//!
//! All provider- and storage-class-specific limits (retention days range,
//! allowed retrieval tiers, Intelligent-Tiering no-Days rule) come directly
//! from [`supas3_core::commands::operations::restore_constraints`].

use crate::error_details::ErrorDetails;
use crate::object_actions::ObjectRef;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IndexPath, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::operations::{restore_constraints, RestoreConstraints, RestoreTier};
use supas3_core::credentials::Provider;

pub enum RestoreArchiveEvent {
    Submitted {
        days: Option<i32>,
        tier: Option<RestoreTier>,
    },
}

pub struct RestoreArchiveDialog {
    object: ObjectRef,
    version_id: Option<String>,
    storage_class: Option<String>,
    extending: bool,
    constraints: RestoreConstraints,
    days_input: Option<Entity<InputState>>,
    tier_select: Option<Entity<SelectState<Vec<SharedString>>>>,
    selected_tier: Option<RestoreTier>,
    validation_error: Option<String>,
    busy: bool,
    error: Option<String>,
    focus_pending: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RestoreArchiveEvent> for RestoreArchiveDialog {}

fn tier_label(tier: RestoreTier) -> String {
    match tier {
        RestoreTier::Expedited => t!("restore.tier_expedited").into_owned(),
        RestoreTier::Standard => t!("restore.tier_standard").into_owned(),
        RestoreTier::Bulk => t!("restore.tier_bulk").into_owned(),
    }
}

impl RestoreArchiveDialog {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        object: ObjectRef,
        version_id: Option<String>,
        provider: Provider,
        storage_class: Option<String>,
        archive_status: Option<String>,
        extending: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let constraints = restore_constraints(
            provider,
            storage_class.as_deref(),
            archive_status.as_deref(),
        );
        let mut subscriptions = Vec::new();

        let days_input = constraints.days_range.as_ref().map(|range| {
            let default_days = 7.clamp(*range.start(), *range.end());
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(default_days.to_string())
                    .placeholder(format!("{}–{}", range.start(), range.end()))
            });
            subscriptions.push(cx.subscribe(
                &input,
                |dialog: &mut Self, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        dialog.validation_error = None;
                        dialog.error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => dialog.submit(cx),
                    _ => {}
                },
            ));
            input
        });

        let (tier_select, selected_tier) = if constraints.allowed_tiers.is_empty() {
            (None, None)
        } else {
            let default_idx = constraints
                .allowed_tiers
                .iter()
                .position(|t| *t == RestoreTier::Standard)
                .unwrap_or(0);
            let initial_tier = constraints.allowed_tiers[default_idx];
            let labels: Vec<SharedString> = constraints
                .allowed_tiers
                .iter()
                .map(|tier| tier_label(*tier).into())
                .collect();
            let select = cx.new(|cx| {
                SelectState::new(
                    labels,
                    Some(IndexPath::default().row(default_idx)),
                    window,
                    cx,
                )
            });
            let allowed = constraints.allowed_tiers.clone();
            subscriptions.push(cx.subscribe(
                &select,
                move |dialog: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                    let row = select.read(cx).selected_index(cx).map(|i| i.row);
                    if let Some(tier) = row.and_then(|r| allowed.get(r).copied()) {
                        dialog.selected_tier = Some(tier);
                        dialog.error = None;
                        cx.notify();
                    }
                },
            ));
            (Some(select), Some(initial_tier))
        };

        Self {
            object,
            version_id,
            storage_class,
            extending,
            constraints,
            days_input,
            tier_select,
            selected_tier,
            validation_error: None,
            busy: false,
            error: None,
            focus_pending: true,
            _subscriptions: subscriptions,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.error = Some(error);
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let days = match (&self.constraints.days_range, &self.days_input) {
            (Some(range), Some(input)) => {
                let raw = input.read(cx).value().trim().to_string();
                match raw.parse::<i32>() {
                    Ok(value) if range.contains(&value) => Some(value),
                    _ => {
                        self.validation_error = Some(
                            t!(
                                "restore.days_invalid",
                                min = range.start(),
                                max = range.end()
                            )
                            .into_owned(),
                        );
                        cx.notify();
                        return;
                    }
                }
            }
            _ => None,
        };
        let tier = if self.constraints.allowed_tiers.is_empty() {
            None
        } else {
            self.selected_tier
                .or_else(|| self.constraints.allowed_tiers.first().copied())
        };
        self.busy = true;
        self.validation_error = None;
        self.error = None;
        cx.notify();
        cx.emit(RestoreArchiveEvent::Submitted { days, tier });
    }
}

impl Render for RestoreArchiveDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            if let Some(input) = self.days_input.clone() {
                window.defer(cx, move |window, cx| {
                    input.update(cx, |input, cx| input.focus(window, cx));
                });
            } else if let Some(select) = self.tier_select.clone() {
                window.defer(cx, move |window, cx| {
                    let handle = select.focus_handle(cx);
                    window.focus(&handle, cx);
                });
            }
        }
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let border = cx.theme().border;
        let secondary_bg = cx.theme().secondary;
        let radius = cx.theme().radius;

        let mut form = Form::new();
        if let (Some(range), Some(input)) = (&self.constraints.days_range, &self.days_input) {
            let field = Field::new()
                .label(t!("restore.days_label").into_owned())
                .description(
                    t!("restore.days_help", min = range.start(), max = range.end()).into_owned(),
                )
                .child(Input::new(input).disabled(self.busy));
            form = form.child(field);
        }
        if let Some(select) = &self.tier_select {
            form = form.child(
                Field::new()
                    .label(t!("restore.tier_label").into_owned())
                    .description(t!("restore.tier_help").into_owned())
                    .child(Select::new(select).disabled(self.busy)),
            );
        }

        let commit_label = if self.extending {
            t!("restore.extend_button")
        } else {
            t!("restore.start_button")
        }
        .into_owned();

        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .truncate()
                            .child(self.object.display()),
                    )
                    .when_some(self.version_id.clone(), |this, vid| {
                        this.child(
                            div()
                                .text_xs()
                                .font_family(mono.clone())
                                .text_color(muted)
                                .truncate()
                                .child(
                                    t!("restore.version_line", version = vid.as_str()).into_owned(),
                                ),
                        )
                    })
                    .when_some(self.storage_class.clone(), |this, sc| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("restore.class_line", class = sc.as_str()).into_owned()),
                        )
                    }),
            )
            .when(self.constraints.is_intelligent_tiering, |this| {
                this.child(
                    div()
                        .p_2()
                        .rounded(radius)
                        .border_1()
                        .border_color(border)
                        .bg(secondary_bg)
                        .text_xs()
                        .text_color(muted)
                        .whitespace_normal()
                        .child(t!("restore.it_note").into_owned()),
                )
            })
            .when(self.constraints.provider_adapter_unverified, |this| {
                this.child(
                    div()
                        .p_2()
                        .rounded(radius)
                        .border_1()
                        .border_color(border)
                        .bg(secondary_bg)
                        .text_xs()
                        .text_color(muted)
                        .whitespace_normal()
                        .child(t!("restore.provider_docs_note").into_owned()),
                )
            })
            .child(form)
            .when_some(self.validation_error.clone(), |this, err| {
                this.child(div().text_xs().text_color(cx.theme().danger).child(err))
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(ErrorDetails::new("restore-archive-error", error).danger())
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-restore-archive")
                            .outline()
                            .label(t!("action.cancel").into_owned())
                            .disabled(self.busy)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("submit-restore-archive")
                            .primary()
                            .label(commit_label)
                            .loading(self.busy)
                            .disabled(self.busy)
                            .on_click(cx.listener(|dialog, _, _, cx| dialog.submit(cx))),
                    ),
            )
    }
}
