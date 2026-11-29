// SPDX-License-Identifier: AGPL-3.0-or-later
//! Changes an object's S3 storage class in place with provider-aware presets,
//! custom input, cost/minimum-duration disclosure, and honest concurrency notice.

use crate::connection::Service;
use crate::error_details::ErrorDetails;
use crate::object_actions::storage_class_presets;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::operations::{normalize_storage_class, validate_storage_class};

pub enum StorageClassEvent {
    Submitted(String),
}

pub struct StorageClassDialog {
    service: Service,
    custom_endpoint: bool,
    current: String,
    input: Entity<InputState>,
    problem: Option<String>,
    busy: bool,
    error: Option<String>,
    focus_pending: bool,
    _changes: Subscription,
}

impl EventEmitter<StorageClassEvent> for StorageClassDialog {}

impl StorageClassDialog {
    pub fn new(
        service: Service,
        custom_endpoint: bool,
        current: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let current_normalized = normalize_storage_class(current.as_deref()).to_string();
        let initial = current_normalized.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        let changes =
            cx.subscribe(
                &input,
                |dialog: &mut Self, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        dialog.problem = None;
                        dialog.error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => dialog.submit(cx),
                    _ => {}
                },
            );
        Self {
            service,
            custom_endpoint,
            current: current_normalized,
            input,
            problem: None,
            busy: false,
            error: None,
            focus_pending: true,
            _changes: changes,
        }
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let typed = self.input.read(cx).value().to_string();
        match validate_storage_class(&typed) {
            Ok(value)
                if normalize_storage_class(Some(&value))
                    == normalize_storage_class(Some(&self.current)) =>
            {
                self.problem = Some(t!("storage_class.unchanged").into_owned());
            }
            Ok(value) => {
                self.busy = true;
                self.problem = None;
                self.error = None;
                cx.emit(StorageClassEvent::Submitted(value));
            }
            Err(err) => self.problem = Some(err.to_string()),
        }
        cx.notify();
    }

    pub fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.error = Some(error);
        cx.notify();
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }
}

impl Render for StorageClassDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            let input = self.input.clone();
            window.defer(cx, move |window, cx| {
                input.update(cx, |input, cx| input.focus(window, cx));
            });
        }
        let muted = cx.theme().muted_foreground;
        let warning = cx.theme().warning;
        let danger = cx.theme().danger;
        let typed = self.input.read(cx).value().trim().to_string();
        let unchanged = !typed.is_empty()
            && normalize_storage_class(Some(&typed))
                == normalize_storage_class(Some(&self.current));
        let presets = storage_class_presets(self.service);
        let concurrency_key = if self.custom_endpoint {
            "storage_class.concurrency_custom"
        } else {
            "storage_class.concurrency_aws"
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(muted)
                    .child(t!("storage_class.current").into_owned())
                    .child(
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().foreground)
                            .child(self.current.clone()),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("storage_class.presets").into_owned()),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .children(presets.iter().enumerate().map(|(index, (value, label))| {
                                let input = self.input.clone();
                                let val_str = (*value).to_string();
                                let selected = normalize_storage_class(Some(&typed))
                                    == normalize_storage_class(Some(value));
                                Button::new(("sc-preset", index))
                                    .outline()
                                    .xsmall()
                                    .selected(selected)
                                    .disabled(self.busy)
                                    .label(*label)
                                    .on_click(move |_, window, cx| {
                                        let next = val_str.clone();
                                        input.update(cx, |input, cx| {
                                            input.set_value(next, window, cx);
                                        });
                                    })
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .child(t!("storage_class.custom_label").into_owned()),
                    )
                    .child(
                        Input::new(&self.input)
                            .id("storage-class-input")
                            .disabled(self.busy),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(warning)
                    .whitespace_normal()
                    .child(t!("storage_class.cost_warning").into_owned()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(t!(concurrency_key).into_owned()),
            )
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
                this.child(ErrorDetails::new("storage-class-error", error).danger())
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-storage-class")
                            .outline()
                            .label(t!("action.cancel").into_owned())
                            .disabled(self.busy)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-storage-class")
                            .primary()
                            .label(t!("action.save").into_owned())
                            .loading(self.busy)
                            .disabled(self.busy || unchanged)
                            .on_click(cx.listener(|dialog, _, _, cx| dialog.submit(cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{StorageClassDialog, StorageClassEvent};
    use crate::connection::Service;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, Subscription, TestAppContext, Window, WindowBounds,
        WindowOptions,
    };

    struct Host {
        dialog: Entity<StorageClassDialog>,
        submitted: Vec<String>,
        _events: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.dialog.clone())
        }
    }

    #[gpui_kit::test]
    async fn storage_class_dialog_rejects_unchanged_and_submits_preset(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(560.), px(460.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog =
                        cx.new(|cx| StorageClassDialog::new(Service::Aws, false, None, window, cx));
                    let events = cx.subscribe(&dialog, |host: &mut Host, _, event, _| {
                        let StorageClassEvent::Submitted(class) = event;
                        host.submitted.push(class.clone());
                    });
                    Host {
                        dialog,
                        submitted: Vec::new(),
                        _events: events,
                    }
                })
            })
            .expect("open test window")
        });

        // Initial STANDARD is unchanged; submit refuses.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let dialog = host.read(cx).dialog.clone();
            dialog.update(cx, |d, cx| d.submit(cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(host.read(cx).submitted.is_empty());
            assert!(host.read(cx).dialog.read(cx).problem.is_some());
        });

        // Clicking preset index 1 (STANDARD_IA on AWS) enables save and emits STANDARD_IA.
        cx.update_window(window, |_, window, cx| {
            window.click(("sc-preset", 1usize), cx);
            window.render_frame(cx);
            window.click("save-storage-class", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(host.read(cx).submitted, ["STANDARD_IA"]));
    }
}
