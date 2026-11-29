// SPDX-License-Identifier: AGPL-3.0-or-later
//! Batch property & tag update dialog for 1..=1,000 explicitly selected objects.

use crate::connection::Service;
use crate::object_actions::storage_class_presets;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _,
    StyledExt as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::collections::HashMap;
use supas3_core::commands::operations::{
    validate_object_tags, validate_storage_class, BatchPropertyEdit, MetadataBatchEdit, ObjectTag,
    TagBatchMode, MAX_OBJECT_TAGS,
};
use supas3_core::s3::{check_content_type, ContentTypeError};

const MAX_META_ROWS: usize = 32;

const CONTENT_TYPE_SUGGESTIONS: &[&str] = &[
    "application/octet-stream",
    "text/plain; charset=utf-8",
    "application/json",
    "image/png",
    "application/pdf",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchTab {
    Tags,
    ContentType,
    StorageClass,
    Metadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapEditMode {
    Merge,
    Remove,
    Replace,
}

pub enum BatchPropertiesEvent {
    Submitted(BatchPropertyEdit),
}

struct KvRow {
    key: Entity<InputState>,
    value: Entity<InputState>,
}

pub struct BatchPropertiesDialog {
    object_count: usize,
    skipped_folders: usize,
    service: Service,
    is_aws_native: bool,
    tab: BatchTab,
    tag_mode: MapEditMode,
    tag_rows: Vec<KvRow>,
    tag_remove_keys: Entity<InputState>,
    content_type_input: Entity<InputState>,
    storage_class_input: Entity<InputState>,
    meta_mode: MapEditMode,
    meta_rows: Vec<KvRow>,
    meta_remove_keys: Entity<InputState>,
    problem: Option<String>,
    submitted: bool,
    _changes: Vec<Subscription>,
}

impl EventEmitter<BatchPropertiesEvent> for BatchPropertiesDialog {}

impl BatchPropertiesDialog {
    pub fn new(
        object_count: usize,
        skipped_folders: usize,
        service: Service,
        is_aws_native: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tag_remove_keys = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("batch_props.remove_keys_placeholder").into_owned())
        });
        let content_type_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("application/octet-stream".to_string())
        });
        let storage_class_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("STANDARD_IA".to_string()));
        let meta_remove_keys = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("batch_props.remove_keys_placeholder").into_owned())
        });

        let mut dialog = Self {
            object_count,
            skipped_folders,
            service,
            is_aws_native,
            tab: BatchTab::Tags,
            tag_mode: MapEditMode::Merge,
            tag_rows: Vec::new(),
            tag_remove_keys,
            content_type_input,
            storage_class_input,
            meta_mode: MapEditMode::Merge,
            meta_rows: Vec::new(),
            meta_remove_keys,
            problem: None,
            submitted: false,
            _changes: Vec::new(),
        };

        for field in [
            dialog.tag_remove_keys.clone(),
            dialog.content_type_input.clone(),
            dialog.storage_class_input.clone(),
            dialog.meta_remove_keys.clone(),
        ] {
            dialog._changes.push(cx.subscribe(
                &field,
                |dialog: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        dialog.problem = None;
                        cx.notify();
                    }
                },
            ));
        }

        dialog.add_tag_row(window, cx);
        dialog.add_meta_row(window, cx);
        dialog
    }

    fn add_tag_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tag_rows.len() >= MAX_OBJECT_TAGS {
            return;
        }
        let key = cx.new(|cx| InputState::new(window, cx).placeholder(t!("tags.key").into_owned()));
        let value =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("tags.value").into_owned()));
        for field in [&key, &value] {
            self._changes.push(cx.subscribe(
                field,
                |dialog: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        dialog.problem = None;
                        cx.notify();
                    }
                },
            ));
        }
        self.tag_rows.push(KvRow { key, value });
    }

    fn add_meta_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.meta_rows.len() >= MAX_META_ROWS {
            return;
        }
        let key =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("metadata.key").into_owned()));
        let value =
            cx.new(|cx| InputState::new(window, cx).placeholder(t!("metadata.value").into_owned()));
        for field in [&key, &value] {
            self._changes.push(cx.subscribe(
                field,
                |dialog: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        dialog.problem = None;
                        cx.notify();
                    }
                },
            ));
        }
        self.meta_rows.push(KvRow { key, value });
    }

    pub fn set_tab(&mut self, tab: BatchTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.problem = None;
        cx.notify();
    }

    pub fn build_edit(&self, cx: &App) -> Result<BatchPropertyEdit, String> {
        match self.tab {
            BatchTab::Tags => match self.tag_mode {
                MapEditMode::Merge | MapEditMode::Replace => {
                    let mut tags = Vec::new();
                    for row in &self.tag_rows {
                        let key = row.key.read(cx).value().to_string();
                        let value = row.value.read(cx).value().to_string();
                        if key.is_empty() && value.is_empty() {
                            continue;
                        }
                        if key.is_empty() {
                            return Err(t!("tags.empty_key").into_owned());
                        }
                        tags.push(ObjectTag { key, value });
                    }
                    if self.tag_mode == MapEditMode::Merge && tags.is_empty() {
                        return Err(t!("batch_props.tags_required").into_owned());
                    }
                    validate_object_tags(&tags, self.is_aws_native).map_err(|e| e.to_string())?;
                    let mode = if self.tag_mode == MapEditMode::Merge {
                        TagBatchMode::Merge(tags)
                    } else {
                        TagBatchMode::Replace(tags)
                    };
                    Ok(BatchPropertyEdit::Tags { mode })
                }
                MapEditMode::Remove => {
                    let keys: Vec<String> = self
                        .tag_remove_keys
                        .read(cx)
                        .value()
                        .split([',', '\n'])
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if keys.is_empty() {
                        return Err(t!("batch_props.remove_keys_required").into_owned());
                    }
                    for key in &keys {
                        if key.chars().any(char::is_control) {
                            return Err(t!("batch_props.tags_invalid_key").into_owned());
                        }
                    }
                    Ok(BatchPropertyEdit::Tags {
                        mode: TagBatchMode::Remove(keys),
                    })
                }
            },
            BatchTab::ContentType => {
                let raw = self.content_type_input.read(cx).value().to_string();
                let checked = check_content_type(&raw).map_err(|err| match err {
                    ContentTypeError::Empty => t!("content_type.empty").into_owned(),
                    ContentTypeError::TooLong => t!("content_type.too_long").into_owned(),
                    ContentTypeError::Invalid => {
                        t!("content_type.invalid", value = raw.trim()).into_owned()
                    }
                    ContentTypeError::Wildcard => t!("content_type.wildcard").into_owned(),
                })?;
                Ok(BatchPropertyEdit::ObjectProperties {
                    content_type: Some(checked),
                    storage_class: None,
                    metadata: None,
                })
            }
            BatchTab::StorageClass => {
                let raw = self.storage_class_input.read(cx).value().to_string();
                let checked = validate_storage_class(&raw).map_err(|e| e.to_string())?;
                Ok(BatchPropertyEdit::ObjectProperties {
                    content_type: None,
                    storage_class: Some(checked),
                    metadata: None,
                })
            }
            BatchTab::Metadata => match self.meta_mode {
                MapEditMode::Merge | MapEditMode::Replace => {
                    let mut map = HashMap::new();
                    for row in &self.meta_rows {
                        let key = row.key.read(cx).value().trim().to_ascii_lowercase();
                        let value = row.value.read(cx).value().to_string();
                        if key.is_empty() && value.is_empty() {
                            continue;
                        }
                        if key.is_empty() {
                            return Err(t!("batch_props.meta_empty_key").into_owned());
                        }
                        if matches!(key.as_str(), "supas3-sha256" | "e2iid" | "erid") {
                            return Err(
                                t!("batch_props.meta_protected_key", key = key).into_owned()
                            );
                        }
                        if !key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                        {
                            return Err(t!("batch_props.meta_invalid_key", key = key).into_owned());
                        }
                        if !value.chars().all(|c| (' '..='~').contains(&c)) {
                            return Err(
                                t!("batch_props.meta_invalid_value", key = key).into_owned()
                            );
                        }
                        if map.insert(key, value).is_some() {
                            return Err(t!("metadata.key_duplicate").into_owned());
                        }
                    }
                    if self.meta_mode == MapEditMode::Merge && map.is_empty() {
                        return Err(t!("batch_props.meta_required").into_owned());
                    }
                    let total_bytes: usize = map.iter().map(|(k, v)| k.len() + v.len()).sum();
                    if total_bytes > 2048 {
                        return Err(
                            t!("batch_props.meta_too_large", bytes = total_bytes).into_owned()
                        );
                    }
                    let edit = if self.meta_mode == MapEditMode::Merge {
                        MetadataBatchEdit::Merge(map)
                    } else {
                        MetadataBatchEdit::Replace(map)
                    };
                    Ok(BatchPropertyEdit::ObjectProperties {
                        content_type: None,
                        storage_class: None,
                        metadata: Some(edit),
                    })
                }
                MapEditMode::Remove => {
                    let keys: Vec<String> = self
                        .meta_remove_keys
                        .read(cx)
                        .value()
                        .split([',', '\n'])
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if keys.is_empty() {
                        return Err(t!("batch_props.remove_keys_required").into_owned());
                    }
                    for key in &keys {
                        if matches!(key.as_str(), "supas3-sha256" | "e2iid" | "erid") {
                            return Err(t!("batch_props.meta_protected_key", key = key.as_str())
                                .into_owned());
                        }
                        if !key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                        {
                            return Err(
                                t!("batch_props.meta_invalid_key", key = key.as_str()).into_owned()
                            );
                        }
                    }
                    Ok(BatchPropertyEdit::ObjectProperties {
                        content_type: None,
                        storage_class: None,
                        metadata: Some(MetadataBatchEdit::Remove(keys)),
                    })
                }
            },
        }
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        match self.build_edit(cx) {
            Ok(edit) => {
                self.problem = None;
                self.submitted = true;
                cx.emit(BatchPropertiesEvent::Submitted(edit));
                cx.notify();
            }
            Err(problem) => {
                self.problem = Some(problem);
                cx.notify();
            }
        }
    }

    fn render_mode_picker(
        id_prefix: &'static str,
        current: MapEditMode,
        on_select: impl Fn(&mut Self, MapEditMode, &mut Context<Self>) + Copy + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let modes = [
            (MapEditMode::Merge, "batch_props.mode_merge"),
            (MapEditMode::Remove, "batch_props.mode_remove"),
            (MapEditMode::Replace, "batch_props.mode_replace"),
        ];
        h_flex().gap_1().children(
            modes
                .into_iter()
                .enumerate()
                .map(|(idx, (mode, label_key))| {
                    Button::new((id_prefix, idx))
                        .outline()
                        .xsmall()
                        .selected(mode == current)
                        .label(t!(label_key).into_owned())
                        .on_click(cx.listener(move |dialog, _, _, cx| {
                            on_select(dialog, mode, cx);
                        }))
                }),
        )
    }
}

impl Render for BatchPropertiesDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let warning = cx.theme().warning;
        let danger = cx.theme().danger;
        let tabs = [
            BatchTab::Tags,
            BatchTab::ContentType,
            BatchTab::StorageClass,
            BatchTab::Metadata,
        ];
        let selected_tab = tabs.iter().position(|t| *t == self.tab).unwrap_or(0);

        let body: AnyElement = match self.tab {
            BatchTab::Tags => {
                let mode = self.tag_mode;
                v_flex()
                    .gap_2()
                    .child(Self::render_mode_picker(
                        "batch-tag-mode",
                        mode,
                        |d, m, cx| {
                            d.tag_mode = m;
                            d.problem = None;
                            cx.notify();
                        },
                        cx,
                    ))
                    .when(mode == MapEditMode::Remove, |this| {
                        this.child(Input::new(&self.tag_remove_keys))
                    })
                    .when(mode != MapEditMode::Remove, |this| {
                        this.children(self.tag_rows.iter().enumerate().map(|(index, row)| {
                            h_flex()
                                .gap_2()
                                .child(div().w(rems(10.)).child(Input::new(&row.key)))
                                .child(div().flex_1().child(Input::new(&row.value)))
                                .child(
                                    Button::new(("batch-rm-tag", index))
                                        .ghost()
                                        .small()
                                        .icon(IconName::Close)
                                        .on_click(cx.listener(move |d, _, _, cx| {
                                            if index < d.tag_rows.len() {
                                                d.tag_rows.remove(index);
                                                cx.notify();
                                            }
                                        })),
                                )
                        }))
                        .child(
                            h_flex().gap_2().child(
                                Button::new("batch-add-tag")
                                    .outline()
                                    .small()
                                    .label(t!("tags.add").into_owned())
                                    .disabled(self.tag_rows.len() >= MAX_OBJECT_TAGS)
                                    .on_click(cx.listener(|d, _, window, cx| {
                                        d.add_tag_row(window, cx);
                                        cx.notify();
                                    })),
                            ),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .whitespace_normal()
                            .child(t!("batch_props.tags_note").into_owned()),
                    )
                    .into_any_element()
            }
            BatchTab::ContentType => {
                let ct_input = self.content_type_input.clone();
                v_flex()
                    .gap_2()
                    .child(Input::new(&self.content_type_input))
                    .child(
                        h_flex().flex_wrap().gap_1().children(
                            CONTENT_TYPE_SUGGESTIONS
                                .iter()
                                .enumerate()
                                .map(|(idx, mime)| {
                                    let input = ct_input.clone();
                                    let val = (*mime).to_string();
                                    Button::new(("batch-ct-preset", idx))
                                        .outline()
                                        .xsmall()
                                        .label(*mime)
                                        .on_click(move |_, window, cx| {
                                            let next = val.clone();
                                            input.update(cx, |s, cx| s.set_value(next, window, cx));
                                        })
                                }),
                        ),
                    )
                    .into_any_element()
            }
            BatchTab::StorageClass => {
                let presets = storage_class_presets(self.service);
                let sc_input = self.storage_class_input.clone();
                let current_val = sc_input.read(cx).value().trim().to_string();
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .children(presets.iter().enumerate().map(|(idx, (value, label))| {
                                let input = sc_input.clone();
                                let val = (*value).to_string();
                                Button::new(("batch-sc-preset", idx))
                                    .outline()
                                    .xsmall()
                                    .selected(current_val == *value)
                                    .label(*label)
                                    .on_click(move |_, window, cx| {
                                        let next = val.clone();
                                        input.update(cx, |s, cx| s.set_value(next, window, cx));
                                    })
                            })),
                    )
                    .child(Input::new(&self.storage_class_input))
                    .child(
                        div()
                            .text_xs()
                            .text_color(warning)
                            .whitespace_normal()
                            .child(t!("storage_class.cost_warning").into_owned()),
                    )
                    .into_any_element()
            }
            BatchTab::Metadata => {
                let mode = self.meta_mode;
                v_flex()
                    .gap_2()
                    .child(Self::render_mode_picker(
                        "batch-meta-mode",
                        mode,
                        |d, m, cx| {
                            d.meta_mode = m;
                            d.problem = None;
                            cx.notify();
                        },
                        cx,
                    ))
                    .when(mode == MapEditMode::Remove, |this| {
                        this.child(Input::new(&self.meta_remove_keys))
                    })
                    .when(mode != MapEditMode::Remove, |this| {
                        this.children(self.meta_rows.iter().enumerate().map(|(index, row)| {
                            h_flex()
                                .gap_2()
                                .child(div().w(rems(10.)).child(Input::new(&row.key)))
                                .child(div().flex_1().child(Input::new(&row.value)))
                                .child(
                                    Button::new(("batch-rm-meta", index))
                                        .ghost()
                                        .small()
                                        .icon(IconName::Close)
                                        .on_click(cx.listener(move |d, _, _, cx| {
                                            if index < d.meta_rows.len() {
                                                d.meta_rows.remove(index);
                                                cx.notify();
                                            }
                                        })),
                                )
                        }))
                        .child(
                            h_flex().gap_2().child(
                                Button::new("batch-add-meta")
                                    .outline()
                                    .small()
                                    .label(t!("metadata.add").into_owned())
                                    .disabled(self.meta_rows.len() >= MAX_META_ROWS)
                                    .on_click(cx.listener(|d, _, window, cx| {
                                        d.add_meta_row(window, cx);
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
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .child(div().font_semibold().child(
                        t!("batch_props.target_count", count = self.object_count).into_owned(),
                    ))
                    .when(self.skipped_folders > 0, |this| {
                        this.child(
                            div().text_color(warning).child(
                                t!("batch_props.skipped_folders", count = self.skipped_folders)
                                    .into_owned(),
                            ),
                        )
                    }),
            )
            .child(
                TabBar::new("batch-props-tabs")
                    .segmented()
                    .small()
                    .selected_index(selected_tab)
                    .on_click(cx.listener(move |dialog, index: &usize, _, cx| {
                        let chosen = tabs[(*index).min(tabs.len() - 1)];
                        dialog.set_tab(chosen, cx);
                    }))
                    .child(Tab::new().label(t!("batch_props.tab_tags").into_owned()))
                    .child(Tab::new().label(t!("batch_props.tab_content_type").into_owned()))
                    .child(Tab::new().label(t!("batch_props.tab_storage_class").into_owned()))
                    .child(Tab::new().label(t!("batch_props.tab_metadata").into_owned())),
            )
            .child(body)
            .when(self.tab != BatchTab::Tags, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .whitespace_normal()
                        .child(t!("batch_props.safety_note").into_owned()),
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
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-batch-props")
                            .outline()
                            .label(t!("action.cancel").into_owned())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("apply-batch-props")
                            .primary()
                            .disabled(self.submitted)
                            .label(t!("batch_props.apply", count = self.object_count).into_owned())
                            .on_click(cx.listener(|dialog, _, _, cx| {
                                dialog.submit(cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{BatchPropertiesDialog, BatchPropertiesEvent, BatchTab};
    use crate::connection::Service;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, Subscription, TestAppContext, Window, WindowBounds,
        WindowOptions,
    };
    use supas3_core::commands::operations::{BatchPropertyEdit, TagBatchMode};

    struct Host {
        dialog: Entity<BatchPropertiesDialog>,
        submitted: Vec<BatchPropertyEdit>,
        _events: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.dialog.clone())
        }
    }

    #[gpui_kit::test]
    async fn batch_properties_dialog_validates_tags_metadata_and_content_type(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(680.), px(560.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog = cx
                        .new(|cx| BatchPropertiesDialog::new(5, 2, Service::Aws, true, window, cx));
                    let events = cx.subscribe(&dialog, |host: &mut Host, _, event, _| {
                        let BatchPropertiesEvent::Submitted(edit) = event;
                        host.submitted.push(edit.clone());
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

        // Empty tag merge fails validation.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("apply-batch-props", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(host.read(cx).submitted.is_empty());
            assert!(host.read(cx).dialog.read(cx).problem.is_some());
        });

        // Fill a tag and submit -> emits Tags Merge, and a second submit is ignored.
        cx.update_window(window, |_, window, cx| {
            let dialog = host.read(cx).dialog.clone();
            let k = dialog.read(cx).tag_rows[0].key.clone();
            let v = dialog.read(cx).tag_rows[0].value.clone();
            k.update(cx, |s, cx| s.set_value("team", window, cx));
            v.update(cx, |s, cx| s.set_value("core", window, cx));
            window.render_frame(cx);
            window.click("apply-batch-props", cx);
            dialog.update(cx, |d, cx| d.submit(cx));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(host.read(cx).submitted.len(), 1);
            assert!(matches!(
                &host.read(cx).submitted[0],
                BatchPropertyEdit::Tags {
                    mode: TagBatchMode::Merge(tags)
                } if tags.len() == 1 && tags[0].key == "team" && tags[0].value == "core"
            ));
        });

        // Fresh dialog: verify Metadata validation (protected key, duplicate key, non-ASCII)
        // and Content-Type localized validation + valid submission.
        let (window2, host2) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(680.), px(560.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let dialog = cx
                        .new(|cx| BatchPropertiesDialog::new(5, 0, Service::Aws, true, window, cx));
                    let events = cx.subscribe(&dialog, |host: &mut Host, _, event, _| {
                        let BatchPropertiesEvent::Submitted(edit) = event;
                        host.submitted.push(edit.clone());
                    });
                    Host {
                        dialog,
                        submitted: Vec::new(),
                        _events: events,
                    }
                })
            })
            .expect("open second test window")
        });

        cx.update_window(window2, |_, window, cx| {
            let dialog = host2.read(cx).dialog.clone();
            dialog.update(cx, |d, cx| d.set_tab(BatchTab::Metadata, cx));
            let k = dialog.read(cx).meta_rows[0].key.clone();
            let v = dialog.read(cx).meta_rows[0].value.clone();
            k.update(cx, |s, cx| s.set_value("supas3-sha256", window, cx));
            v.update(cx, |s, cx| s.set_value("abc", window, cx));
            window.render_frame(cx);
            window.click("apply-batch-props", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(host2.read(cx).submitted.is_empty());
            assert!(host2.read(cx).dialog.read(cx).problem.is_some());
        });

        // Non-ASCII metadata value must also be refused before submit.
        cx.update_window(window2, |_, window, cx| {
            let dialog = host2.read(cx).dialog.clone();
            let k = dialog.read(cx).meta_rows[0].key.clone();
            let v = dialog.read(cx).meta_rows[0].value.clone();
            k.update(cx, |s, cx| s.set_value("owner", window, cx));
            v.update(cx, |s, cx| s.set_value("café", window, cx));
            window.render_frame(cx);
            window.click("apply-batch-props", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(host2.read(cx).submitted.is_empty());
            assert!(host2.read(cx).dialog.read(cx).problem.is_some());
        });

        // Invalid Content-Type shows localized message, not raw Rust Debug enum name.
        cx.update_window(window2, |_, window, cx| {
            let dialog = host2.read(cx).dialog.clone();
            dialog.update(cx, |d, cx| d.set_tab(BatchTab::ContentType, cx));
            let ct = dialog.read(cx).content_type_input.clone();
            ct.update(cx, |s, cx| s.set_value("", window, cx));
            window.render_frame(cx);
            window.click("apply-batch-props", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let problem = host2.read(cx).dialog.read(cx).problem.clone().unwrap();
            assert_ne!(problem, "Empty");
            assert!(host2.read(cx).submitted.is_empty());
        });

        // Valid MIME type submits cleanly.
        cx.update_window(window2, |_, window, cx| {
            let dialog = host2.read(cx).dialog.clone();
            let ct = dialog.read(cx).content_type_input.clone();
            ct.update(cx, |s, cx| s.set_value("application/json", window, cx));
            window.render_frame(cx);
            window.click("apply-batch-props", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(host2.read(cx).submitted.len(), 1);
            assert!(matches!(
                &host2.read(cx).submitted[0],
                BatchPropertyEdit::ObjectProperties {
                    content_type: Some(ct),
                    storage_class: None,
                    metadata: None,
                } if ct == "application/json"
            ));
        });
    }
}
