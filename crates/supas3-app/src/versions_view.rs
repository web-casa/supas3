// SPDX-License-Identifier: AGPL-3.0-or-later
//! The version history of one object, with restoring an older version.
//! Lives inside a dialog the workspace opens.

use crate::app_state::AppBackend;
use crate::error_details::ErrorDetails;
use crate::listing::{format_modified, format_size};
use crate::object_actions::{
    can_delete_version, can_download_version, can_restore, content_kind, short_version_id,
    version_delete_note, versioning_key, ContentKind, ObjectRef,
};
use crate::version_diff_view::DiffVersionMeta;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::s3::versions::{Cursor, Version};

/// What a version is waiting to be confirmed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Restore,
    Delete,
}

pub enum VersionsViewEvent {
    /// User asked to unfreeze an archived version (closes versions dialog and
    /// opens the provider-aware archive restore dialog).
    UnfreezeVersion {
        object: ObjectRef,
        version_id: String,
    },
    /// User asked to inspect or update Object Lock retention / Legal Hold for a version.
    ManageObjectLock {
        object: ObjectRef,
        version_id: String,
    },
    /// Compare two pinned data versions as UTF-8 text (`side_a` = base, `side_b` = target).
    CompareVersions {
        object: ObjectRef,
        side_a: DiffVersionMeta,
        side_b: DiffVersionMeta,
    },
}

pub struct VersionsView {
    object: ObjectRef,
    text_diffable: bool,
    /// The bucket's versioning status as the service reports it.
    versioning: Option<String>,
    versions: Vec<Version>,
    /// Up to 2 selected version IDs for arbitrary pair diffing.
    selected_for_diff: Vec<String>,
    next: Option<Cursor>,
    loading: bool,
    error: Option<String>,
    /// What the user asked to do with a version and has not yet confirmed.
    confirming: Option<(Confirm, String)>,
    /// A restore or delete is running.
    restoring: bool,
    /// Counts reloads, so a late page of an older load is dropped.
    generation: u64,
}

impl EventEmitter<VersionsViewEvent> for VersionsView {}

impl VersionsView {
    pub fn new(object: ObjectRef, cx: &mut Context<Self>) -> Self {
        let text_diffable = matches!(
            content_kind(&object.key),
            ContentKind::Text | ContentKind::Svg
        );
        let mut view = Self {
            object,
            text_diffable,
            versioning: None,
            versions: Vec::new(),
            selected_for_diff: Vec::new(),
            next: None,
            loading: false,
            error: None,
            confirming: None,
            restoring: false,
            generation: 0,
        };
        view.reload(cx);
        view
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.versions.clear();
        self.selected_for_diff.clear();
        self.next = None;
        self.confirming = None;
        self.load(None, cx);
    }

    fn load(&mut self, cursor: Option<Cursor>, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        let generation = self.generation;
        self.loading = true;
        self.error = None;
        cx.notify();
        let object = self.object.clone();
        cx.spawn(async move |view, cx| {
            let result = requests.versions(object, cursor).await;
            let _ = view.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                view.loading = false;
                match result {
                    Ok(history) => {
                        view.versioning = Some(history.versioning);
                        view.versions.extend(history.versions);
                        view.next = history.next;
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The id of the version that is current now. Restoring names it, so a
    /// restore is refused if the object changed after the list was loaded.
    fn current_version(&self) -> Option<&str> {
        self.versions
            .iter()
            .find(|version| version.is_latest)
            .map(|version| version.version_id.as_str())
    }

    fn current_data_version(&self) -> Option<&Version> {
        self.versions
            .iter()
            .find(|version| version.is_latest && !version.is_delete_marker)
    }

    fn toggle_diff_selection(&mut self, version_id: String, checked: bool, cx: &mut Context<Self>) {
        if checked {
            if self.selected_for_diff.len() < 2
                && !self.selected_for_diff.iter().any(|v| v == &version_id)
            {
                self.selected_for_diff.push(version_id);
                cx.notify();
            }
        } else {
            self.selected_for_diff.retain(|v| v != &version_id);
            cx.notify();
        }
    }

    fn compare_selected_pair(&mut self, cx: &mut Context<Self>) {
        if self.selected_for_diff.len() != 2 {
            return;
        }
        let v0 = &self.selected_for_diff[0];
        let v1 = &self.selected_for_diff[1];
        if v0 == v1 {
            return;
        }
        let pos0 = self
            .versions
            .iter()
            .position(|v| &v.version_id == v0 && !v.is_delete_marker);
        let pos1 = self
            .versions
            .iter()
            .position(|v| &v.version_id == v1 && !v.is_delete_marker);
        let (Some(i0), Some(i1)) = (pos0, pos1) else {
            return;
        };
        // `self.versions` is ordered newest-first, so the larger index is the older base version!
        let (older, newer) = if i0 > i1 {
            (&self.versions[i0], &self.versions[i1])
        } else {
            (&self.versions[i1], &self.versions[i0])
        };
        cx.emit(VersionsViewEvent::CompareVersions {
            object: self.object.clone(),
            side_a: DiffVersionMeta {
                version_id: older.version_id.clone(),
                modified: older.modified.clone(),
                size: older.size,
            },
            side_b: DiffVersionMeta {
                version_id: newer.version_id.clone(),
                modified: newer.modified.clone(),
                size: newer.size,
            },
        });
    }

    fn restore(&mut self, version_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(current), Some(requests)) = (
            self.current_version().map(str::to_string),
            AppBackend::requests(cx),
        ) else {
            return;
        };
        self.restoring = true;
        self.error = None;
        cx.notify();
        let object = self.object.clone();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.restore_version(object, version_id, current).await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.restoring = false;
                view.confirming = None;
                match result {
                    Ok(_) => window.push_notification(
                        (
                            NotificationType::Success,
                            SharedString::from(t!("versions.restore_queued").into_owned()),
                        ),
                        cx,
                    ),
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete(&mut self, version: Version, window: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .versions
            .iter()
            .find(|version| version.is_latest)
            .map(|current| supas3_core::commands::version_ops::SeenCurrent {
                version_id: current.version_id.clone(),
                etag: current.etag.clone(),
                is_delete_marker: current.is_delete_marker,
            });
        let (Some(current), Some(requests)) = (current, AppBackend::requests(cx)) else {
            return;
        };
        self.restoring = true;
        self.error = None;
        cx.notify();
        let object = self.object.clone();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests
                .delete_version(
                    object,
                    version.version_id.clone(),
                    current,
                    version.is_delete_marker,
                )
                .await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.restoring = false;
                view.confirming = None;
                match result {
                    Ok(()) => {
                        window.push_notification(
                            (
                                NotificationType::Success,
                                SharedString::from(t!("versions.deleted").into_owned()),
                            ),
                            cx,
                        );
                        view.reload(cx);
                    }
                    Err(error) => {
                        // The history may have changed; show it as it is.
                        view.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Downloads a version into a folder the user picks, under a name not
    /// taken there.
    fn download(&mut self, version: Version, window: &mut Window, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("details.download_here").into_owned().into()),
        });
        let object = self.object.clone();
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let name = object
                .key
                .rsplit('/')
                .next()
                .unwrap_or(&object.key)
                .to_string();
            // The name must be a plain name on this computer, or the file
            // could land outside the folder picked.
            if !crate::transfer_plan::is_safe_local_name(&name) {
                let _ = view.update(cx, |view, cx| {
                    view.error =
                        Some(t!("versions.unsafe_name", name = name.as_str()).into_owned());
                    cx.notify();
                });
                return;
            }
            // The version goes into the name, so two versions downloaded
            // into one folder do not race for the same name.
            let range = crate::file_ops::stem_range(&name, false);
            let tag: String = version
                .version_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(8)
                .collect();
            let name = format!("{} ({tag}){}", &name[range.clone()], &name[range.end..]);
            let folder_for_check = folder.clone();
            let name = cx
                .background_executor()
                .spawn(async move {
                    crate::file_ops::unique_name(&name, false, |candidate| {
                        std::fs::symlink_metadata(folder_for_check.join(candidate)).is_ok()
                    })
                })
                .await;
            let result = requests
                .download_version(
                    object,
                    version.version_id.clone(),
                    folder.join(&name),
                    version.size.unwrap_or(0),
                )
                .await;
            let _ = view.update_in(cx, |view, window, cx| {
                match result {
                    Ok(_) => window.push_notification(
                        (
                            NotificationType::Success,
                            SharedString::from(
                                t!("versions.download_queued", name = name.as_str()).into_owned(),
                            ),
                        ),
                        cx,
                    ),
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_version(
        &self,
        index: usize,
        version: &Version,
        has_current: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let id = version.version_id.clone();
        let confirming = self
            .confirming
            .as_ref()
            .filter(|(_, confirming)| *confirming == id)
            .map(|(what, _)| *what);
        let deletable =
            can_delete_version(version.is_latest, version.is_delete_marker) && has_current;
        let downloadable = can_download_version(version.is_delete_marker);
        let status = self.versioning.as_deref().unwrap_or_default();
        let restorable =
            can_restore(version.is_latest, version.is_delete_marker, status) && has_current;
        let modified = version
            .modified
            .as_deref()
            .map(format_modified)
            .unwrap_or_default();
        let mono = cx.theme().mono_font_family.clone();
        let max_diff = supas3_core::commands::versions::MAX_VERSION_DIFF_BYTES;
        let fits_diff_limit = version.size.is_none_or(|sz| sz <= max_diff);
        let diff_selectable = self.text_diffable && !version.is_delete_marker;
        let is_selected_for_diff = diff_selectable
            && fits_diff_limit
            && self
                .selected_for_diff
                .iter()
                .any(|selected| selected == &id);
        let disable_diff_check =
            !fits_diff_limit || (!is_selected_for_diff && self.selected_for_diff.len() >= 2);
        let current_data = self.current_data_version().cloned();
        let can_quick_compare_current = diff_selectable
            && fits_diff_limit
            && !version.is_latest
            && current_data.as_ref().is_some_and(|curr| {
                curr.version_id != id && curr.size.is_none_or(|sz| sz <= max_diff)
            });
        v_flex()
            .w_full()
            .px_2()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_center()
                    .text_sm()
                    .when(diff_selectable, |this| {
                        let vid = id.clone();
                        this.child(
                            Checkbox::new(("diff-check", index))
                                .checked(is_selected_for_diff)
                                .disabled(self.restoring || disable_diff_check)
                                .on_change(cx.listener(move |view, checked: &bool, _, cx| {
                                    view.toggle_diff_selection(vid.clone(), *checked, cx);
                                })),
                        )
                    })
                    .child(
                        div()
                            .w(rems(11.))
                            .flex_shrink_0()
                            .font_family(mono.clone())
                            .child(modified),
                    )
                    .child(
                        div()
                            .w(rems(5.5))
                            .flex_shrink_0()
                            .text_right()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .child(version.size.map(format_size).unwrap_or_default()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(mono)
                            .text_color(muted)
                            .child(short_version_id(&id)),
                    )
                    .when(version.is_latest, |this| {
                        this.child(
                            Tag::primary()
                                .small()
                                .child(t!("versions.current").into_owned()),
                        )
                    })
                    .when(version.is_delete_marker, |this| {
                        this.child(
                            Tag::secondary()
                                .small()
                                .child(t!("versions.delete_marker").into_owned()),
                        )
                    })
                    .when(can_quick_compare_current && confirming.is_none(), |this| {
                        let obj = self.object.clone();
                        let older = DiffVersionMeta {
                            version_id: version.version_id.clone(),
                            modified: version.modified.clone(),
                            size: version.size,
                        };
                        let curr = current_data.unwrap();
                        let newer = DiffVersionMeta {
                            version_id: curr.version_id,
                            modified: curr.modified,
                            size: curr.size,
                        };
                        this.child(
                            Button::new(("diff-with-current", index))
                                .ghost()
                                .xsmall()
                                .label(t!("versions.compare_with_current").into_owned())
                                .disabled(self.restoring)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(VersionsViewEvent::CompareVersions {
                                        object: obj.clone(),
                                        side_a: older.clone(),
                                        side_b: newer.clone(),
                                    });
                                })),
                        )
                    })
                    .when(downloadable && confirming.is_none(), |this| {
                        let version = version.clone();
                        this.child(
                            Button::new(("download-version", index))
                                .ghost()
                                .xsmall()
                                .label(t!("details.download").into_owned())
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.download(version.clone(), window, cx);
                                })),
                        )
                    })
                    .when(!version.is_delete_marker && confirming.is_none(), |this| {
                        let obj = self.object.clone();
                        let vid = id.clone();
                        this.child(
                            Button::new(("unfreeze-version", index))
                                .ghost()
                                .xsmall()
                                .label(t!("versions.unfreeze_ellipsis").into_owned())
                                .disabled(self.restoring)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(VersionsViewEvent::UnfreezeVersion {
                                        object: obj.clone(),
                                        version_id: vid.clone(),
                                    });
                                })),
                        )
                    })
                    .when(
                        !version.is_delete_marker && id != "null" && confirming.is_none(),
                        |this| {
                            let obj = self.object.clone();
                            let vid = id.clone();
                            this.child(
                                Button::new(("lock-version", index))
                                    .ghost()
                                    .xsmall()
                                    .label(t!("versions.lock").into_owned())
                                    .disabled(self.restoring)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(VersionsViewEvent::ManageObjectLock {
                                            object: obj.clone(),
                                            version_id: vid.clone(),
                                        });
                                    })),
                            )
                        },
                    )
                    .when(restorable && confirming.is_none(), |this| {
                        let id = id.clone();
                        this.child(
                            Button::new(("restore", index))
                                .outline()
                                .xsmall()
                                .label(t!("versions.restore_ellipsis").into_owned())
                                .disabled(self.restoring)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.confirming = Some((Confirm::Restore, id.clone()));
                                    cx.notify();
                                })),
                        )
                    })
                    .when(deletable && confirming.is_none(), |this| {
                        let id = id.clone();
                        this.child(
                            Button::new(("delete-version", index))
                                .ghost()
                                .xsmall()
                                .label(t!("action.delete_ellipsis").into_owned())
                                .disabled(self.restoring)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.confirming = Some((Confirm::Delete, id.clone()));
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(confirming == Some(Confirm::Delete), |this| {
                let note = version_delete_note(&self.versions, index);
                let version = version.clone();
                this.child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            v_flex()
                                .flex_1()
                                .text_sm()
                                .child(t!("versions.delete_question").into_owned())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .whitespace_normal()
                                        .child(t!(note).into_owned()),
                                ),
                        )
                        .child(
                            Button::new(("cancel-delete", index))
                                .outline()
                                .small()
                                .label(t!("action.cancel").into_owned())
                                .disabled(self.restoring)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.confirming = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(("confirm-delete", index))
                                .danger()
                                .small()
                                .label(t!("versions.delete").into_owned())
                                .loading(self.restoring)
                                .disabled(self.restoring)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.delete(version.clone(), window, cx);
                                })),
                        ),
                )
            })
            .when(confirming == Some(Confirm::Restore), |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .child(t!("versions.restore_question").into_owned()),
                        )
                        .child(
                            Button::new(("cancel-restore", index))
                                .outline()
                                .small()
                                .label(t!("action.cancel").into_owned())
                                .disabled(self.restoring)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.confirming = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(("confirm-restore", index))
                                .primary()
                                .small()
                                .label(t!("versions.restore").into_owned())
                                .loading(self.restoring)
                                .disabled(self.restoring)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.restore(id.clone(), window, cx);
                                })),
                        ),
                )
            })
    }
}

impl Render for VersionsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let status = self
            .versioning
            .as_deref()
            .map(|status| t!(versioning_key(status)).into_owned());
        let has_current = self.current_version().is_some();
        let rows: Vec<AnyElement> = self
            .versions
            .iter()
            .enumerate()
            .map(|(index, version)| {
                self.render_version(index, version, has_current, cx)
                    .into_any_element()
            })
            .collect();
        let empty = rows.is_empty() && !self.loading && self.error.is_none();
        let next = self.next.clone();
        v_flex()
            .w_full()
            .gap_3()
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(muted)
                    .truncate()
                    .child(crate::syntax::sanitize_display_label(
                        &self.object.display(),
                    )),
            )
            .when_some(status, |this, status| {
                this.child(div().text_sm().child(status))
            })
            .child(
                v_flex()
                    .w_full()
                    .max_h(rems(22.).to_pixels(window.rem_size()))
                    .overflow_y_scrollbar()
                    .children(rows)
                    .when(empty, |this| {
                        this.child(
                            div()
                                .py_4()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("versions.none").into_owned()),
                        )
                    })
                    .when(self.loading, |this| {
                        this.child(
                            div()
                                .py_4()
                                .text_sm()
                                .text_color(muted)
                                .child(t!("versions.loading").into_owned()),
                        )
                    })
                    .when_some(next, |this, next| {
                        this.child(
                            h_flex().py_2().child(
                                Button::new("more-versions")
                                    .ghost()
                                    .small()
                                    .label(t!("action.load_more").into_owned())
                                    .disabled(self.loading)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        if !view.loading {
                                            view.load(Some(next.clone()), cx);
                                        }
                                    })),
                            ),
                        )
                    }),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(ErrorDetails::new("versions-error", error).danger())
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .when(self.text_diffable, |this| {
                        let sel_count = self.selected_for_diff.len();
                        this.child(
                            Button::new("compare-selected-versions")
                                .primary()
                                .small()
                                .label(
                                    t!("versions.compare_selected", count = sel_count).into_owned(),
                                )
                                .disabled(sel_count != 2 || self.loading || self.restoring)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.compare_selected_pair(cx);
                                })),
                        )
                        .when(sel_count > 0, |this| {
                            this.child(
                                Button::new("clear-diff-selection")
                                    .ghost()
                                    .small()
                                    .label(t!("versions.clear_selection").into_owned())
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.selected_for_diff.clear();
                                        cx.notify();
                                    })),
                            )
                        })
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("reload-versions")
                            .ghost()
                            .label(t!("action.refresh").into_owned())
                            .disabled(self.loading || self.restoring)
                            .on_click(cx.listener(|view, _, _, cx| view.reload(cx))),
                    )
                    .child(
                        Button::new("close-versions")
                            .outline()
                            .label(t!("action.close").into_owned())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{VersionsView, VersionsViewEvent};
    use crate::object_actions::ObjectRef;
    use gpui_kit::{open_window, AppContext as _, TestAppContext, WindowOptions};
    use std::cell::RefCell;
    use std::rc::Rc;
    use supas3_core::s3::versions::Version;

    fn sample_version(version_id: &str, is_latest: bool, is_delete_marker: bool) -> Version {
        Version {
            version_id: version_id.to_string(),
            is_latest,
            is_delete_marker,
            modified: Some(format!("t-{version_id}")),
            size: if is_delete_marker { None } else { Some(42) },
            etag: Some(format!("\"etag-{version_id}\"")),
        }
    }

    #[gpui_kit::test]
    fn diff_selection_caps_at_two_orders_older_to_newer_and_resets_on_reload(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let obj = ObjectRef {
            profile_id: "p1".to_string(),
            bucket: "bucket".to_string(),
            key: "config/app.json".to_string(),
        };
        let events = Rc::new(RefCell::new(Vec::new()));
        let (_, view) = cx.update(|cx| {
            open_window(WindowOptions::default(), cx, |_, cx| {
                let view = cx.new(|cx| VersionsView::new(obj.clone(), cx));
                let events_sub = events.clone();
                cx.subscribe(&view, move |_, event: &VersionsViewEvent, _| {
                    if let VersionsViewEvent::CompareVersions { side_a, side_b, .. } = event {
                        events_sub
                            .borrow_mut()
                            .push((side_a.version_id.clone(), side_b.version_id.clone()));
                    }
                })
                .detach();
                view
            })
            .unwrap()
        });

        view.update(cx, |v, cx| {
            // Ordered newest-first: v3 (latest), dm2 (delete marker), v1 (older), v0 (oldest)
            v.versions = vec![
                sample_version("v3", true, false),
                sample_version("dm2", false, true),
                sample_version("v1", false, false),
                sample_version("v0", false, false),
            ];

            // Select newest first ("v3"), then oldest ("v0"), then try selecting third ("v1")
            v.toggle_diff_selection("v3".to_string(), true, cx);
            v.toggle_diff_selection("v3".to_string(), true, cx); // duplicate ignored
            v.toggle_diff_selection("v0".to_string(), true, cx);
            v.toggle_diff_selection("v1".to_string(), true, cx); // capped at 2
            assert_eq!(v.selected_for_diff, vec!["v3", "v0"]);

            // Compare Selected must order older ("v0") -> newer ("v3") even though v3 was clicked first
            v.compare_selected_pair(cx);

            // Delete markers cannot be compared even if injected into selection
            v.selected_for_diff = vec!["v3".to_string(), "dm2".to_string()];
            v.compare_selected_pair(cx);

            // Reload clears stale selection
            v.reload(cx);
            assert!(v.selected_for_diff.is_empty());
        });
        cx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[("v0".to_string(), "v3".to_string())]
        );
    }
}
