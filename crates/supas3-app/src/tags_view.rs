// SPDX-License-Identifier: AGPL-3.0-or-later
//! Edits an object's S3 tags (up to 10 key-value pairs), preserving the pinned
//! version ID when the bucket is versioned and disclosing non-atomic semantics.

use crate::error_details::ErrorDetails;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::operations::{validate_object_tags, ObjectTag, MAX_OBJECT_TAGS};

pub enum TagsEvent {
    /// User confirmed a validated tag set (empty means clear all tags via DeleteObjectTagging).
    Submitted {
        tags: Vec<ObjectTag>,
        version_id: Option<String>,
        expected: Vec<ObjectTag>,
    },
}

struct TagRow {
    key: Entity<InputState>,
    value: Entity<InputState>,
}

pub struct TagsDialog {
    original: Vec<ObjectTag>,
    version_id: Option<String>,
    is_aws_native: bool,
    rows: Vec<TagRow>,
    problem: Option<(Option<usize>, String)>,
    busy: bool,
    error: Option<String>,
    _changes: Vec<Subscription>,
}

impl EventEmitter<TagsEvent> for TagsDialog {}

impl TagsDialog {
    pub fn new(
        original: Vec<ObjectTag>,
        version_id: Option<String>,
        is_aws_native: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut sorted = original;
        sorted.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.value.cmp(&b.value)));
        let mut dialog = Self {
            original: sorted.clone(),
            version_id,
            is_aws_native,
            rows: Vec::new(),
            problem: None,
            busy: false,
            error: None,
            _changes: Vec::new(),
        };
        for tag in &sorted {
            dialog.add_row(&tag.key, &tag.value, window, cx);
        }
        if dialog.rows.is_empty() {
            dialog.add_row("", "", window, cx);
        }
        dialog
    }

    fn add_row(&mut self, key: &str, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut input = |text: &str, placeholder: String, cx: &mut Context<Self>| {
            let text = text.to_string();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(text)
            })
        };
        let key = input(key, t!("tags.key").into_owned(), cx);
        let value = input(value, t!("tags.value").into_owned(), cx);
        for field in [&key, &value] {
            self._changes.push(cx.subscribe(
                field,
                |dialog: &mut Self, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        dialog.problem = None;
                        dialog.error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => dialog.submit(cx),
                    _ => {}
                },
            ));
        }
        self.rows.push(TagRow { key, value });
    }

    fn collect_tags(&self, cx: &App) -> Result<Vec<ObjectTag>, (Option<usize>, String)> {
        let mut out = Vec::new();
        for (idx, row) in self.rows.iter().enumerate() {
            let key = row.key.read(cx).value().to_string();
            let value = row.value.read(cx).value().to_string();
            if key.is_empty() && value.is_empty() {
                continue;
            }
            if key.is_empty() {
                return Err((Some(idx), t!("tags.empty_key").into_owned()));
            }
            out.push(ObjectTag { key, value });
        }
        validate_object_tags(&out, self.is_aws_native).map_err(|err| (None, err.to_string()))?;
        out.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.value.cmp(&b.value)));
        Ok(out)
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        match self.collect_tags(cx) {
            Ok(tags) if tags == self.original => {
                self.problem = Some((None, t!("tags.unchanged").into_owned()));
            }
            Ok(tags) => {
                self.busy = true;
                self.error = None;
                self.problem = None;
                cx.emit(TagsEvent::Submitted {
                    tags,
                    version_id: self.version_id.clone(),
                    expected: self.original.clone(),
                });
            }
            Err(problem) => self.problem = Some(problem),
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

impl Render for TagsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let active_count = self
            .rows
            .iter()
            .filter(|r| !r.key.read(cx).value().is_empty() || !r.value.read(cx).value().is_empty())
            .count();
        let problem_row = self.problem.as_ref().and_then(|(row, _)| *row);
        let note_key = if self.version_id.is_some() {
            "tags.concurrency_note_versioned"
        } else {
            "tags.concurrency_note"
        };

        v_flex()
            .w_full()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xs().text_color(muted).child(
                        t!("tags.count", used = active_count, max = MAX_OBJECT_TAGS).into_owned(),
                    ))
                    .when_some(self.version_id.as_ref(), |this, ver| {
                        this.child(
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(muted)
                                .truncate()
                                .child(
                                    t!("tags.pinned_version", version = ver.as_str()).into_owned(),
                                ),
                        )
                    }),
            )
            .when(!self.rows.is_empty(), |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(div().w(rems(11.)).child(t!("tags.key").into_owned()))
                        .child(div().flex_1().child(t!("tags.value").into_owned())),
                )
            })
            .children(self.rows.iter().enumerate().map(|(index, row)| {
                h_flex()
                    .gap_2()
                    .when(problem_row == Some(index), |this| {
                        this.border_1().border_color(danger).rounded_md()
                    })
                    .child(
                        div()
                            .w(rems(11.))
                            .child(Input::new(&row.key).disabled(self.busy)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&row.value).disabled(self.busy)),
                    )
                    .child(
                        Button::new(("remove-tag", index))
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .tooltip(t!("tags.remove").into_owned())
                            .disabled(self.busy)
                            .on_click(cx.listener(move |dialog, _, _, cx| {
                                if index < dialog.rows.len() {
                                    dialog.rows.remove(index);
                                    dialog.problem = None;
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("add-tag")
                            .outline()
                            .small()
                            .label(t!("tags.add").into_owned())
                            .disabled(self.busy || self.rows.len() >= MAX_OBJECT_TAGS)
                            .on_click(cx.listener(|dialog, _, window, cx| {
                                if dialog.rows.len() < MAX_OBJECT_TAGS {
                                    dialog.add_row("", "", window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .when(!self.rows.is_empty(), |this| {
                        this.child(
                            Button::new("clear-tags")
                                .ghost()
                                .small()
                                .label(t!("tags.clear_all").into_owned())
                                .disabled(self.busy)
                                .on_click(cx.listener(|dialog, _, _, cx| {
                                    dialog.rows.clear();
                                    dialog.problem = None;
                                    dialog.error = None;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(t!(note_key).into_owned()),
            )
            .when_some(
                self.problem.as_ref().map(|(_, msg)| msg.clone()),
                |this, msg| {
                    this.child(
                        div()
                            .text_sm()
                            .text_color(danger)
                            .whitespace_normal()
                            .child(msg),
                    )
                },
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(ErrorDetails::new("tags-error", error).danger())
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-tags")
                            .outline()
                            .label(t!("action.cancel").into_owned())
                            .disabled(self.busy)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-tags")
                            .primary()
                            .label(t!("action.save").into_owned())
                            .loading(self.busy)
                            .disabled(self.busy)
                            .on_click(cx.listener(|dialog, _, _, cx| dialog.submit(cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{TagsDialog, TagsEvent};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, Subscription, TestAppContext, Window, WindowBounds,
        WindowOptions,
    };
    use supas3_core::commands::operations::ObjectTag;

    struct Host {
        dialog: Entity<TagsDialog>,
        submitted: Vec<(Vec<ObjectTag>, Option<String>, Vec<ObjectTag>)>,
        _events: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.dialog.clone())
        }
    }

    #[gpui_kit::test]
    async fn tags_dialog_validates_aws_prefix_unchanged_and_clear(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let initial = vec![ObjectTag {
            key: "env".into(),
            value: "prod".into(),
        }];
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(520.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog = cx.new(|cx| {
                        TagsDialog::new(initial.clone(), Some("v42".into()), true, window, cx)
                    });
                    let events = cx.subscribe(&dialog, |host: &mut Host, _, event, _| {
                        let TagsEvent::Submitted {
                            tags,
                            version_id,
                            expected,
                        } = event;
                        host.submitted
                            .push((tags.clone(), version_id.clone(), expected.clone()));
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

        // Unchanged submit does not emit.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("save-tags", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(host.read(cx).submitted.is_empty());
            assert!(host.read(cx).dialog.read(cx).problem.is_some());
        });

        // AWS reserved prefix is rejected before emit.
        cx.update_window(window, |_, window, cx| {
            let dialog = host.read(cx).dialog.clone();
            let key_input = dialog.read(cx).rows[0].key.clone();
            key_input.update(cx, |state, cx| {
                state.set_value("aws:createdBy".to_string(), window, cx);
            });
            window.render_frame(cx);
            window.click("save-tags", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(host.read(cx).submitted.is_empty());
            assert!(host.read(cx).dialog.read(cx).problem.is_some());
        });

        // Clearing all rows emits empty tag list with pinned version_id and expected snapshot.
        cx.update_window(window, |_, window, cx| {
            window.click("clear-tags", cx);
            window.render_frame(cx);
            window.click("save-tags", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let submitted = &host.read(cx).submitted;
            assert_eq!(submitted.len(), 1);
            assert!(submitted[0].0.is_empty());
            assert_eq!(submitted[0].1.as_deref(), Some("v42"));
            assert_eq!(submitted[0].2, initial);
        });
    }
}
