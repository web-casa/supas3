// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Side, Workspace, WIDE_WIDTH};
use crate::app_state::AppBackend;
use crate::entries_table::{DraggedEntries, RowAction};
use crate::import_view::{ImportDialog, ImportEvent};
use crate::jobs_view::JobFormSeed;
use crate::listing::{Entry, EntryKind};
use crate::location::Location;
use crate::object_actions::{
    address_of, brief_error, file_of, link_may_expire_early, plain_address_is_known, sync_pair,
    FileRef, ObjectRef,
};
use crate::object_view::{ObjectView, ObjectViewEvent};
use crate::share_view::ShareView;
use crate::sync_view::{SyncView, SyncViewEvent};
use crate::versions_view::{VersionsView, VersionsViewEvent};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::WindowExt as _;
use gpui_kit::*;
use rust_i18n::t;

impl Workspace {
    /// Extracts explicitly selected remote files from `rows`, counting any
    /// folders skipped by files-only batch operations.
    pub(super) fn remote_files_from_rows(rows: &DraggedEntries) -> (Vec<ObjectRef>, usize) {
        let Location::Objects {
            profile_id,
            bucket,
            prefix,
        } = &rows.source
        else {
            return (Vec::new(), 0);
        };
        let mut objects = Vec::new();
        let mut skipped_folders = 0usize;
        for entry in rows.entries.iter() {
            match entry.kind {
                EntryKind::File => objects.push(ObjectRef {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                    key: format!("{prefix}{}", entry.name),
                }),
                EntryKind::Folder => skipped_folders += 1,
                EntryKind::Bucket => {}
            }
        }
        (objects, skipped_folders)
    }

    /// Opens the batch presigned-links dialog for multiple selected remote rows.
    pub(super) fn show_share_many_rows(
        &mut self,
        rows: DraggedEntries,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (objects, skipped_folders) = Self::remote_files_from_rows(&rows);
        self.show_share_many(objects, skipped_folders, window, cx);
    }

    /// Opens the presigned-links dialog for `1..=MAX_PRESIGN_BATCH` remote objects.
    pub(super) fn show_share_many(
        &mut self,
        objects: Vec<ObjectRef>,
        skipped_folders: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if objects.is_empty() {
            Self::notify(
                NotificationType::Info,
                t!("batch.no_files_selected").into_owned(),
                window,
                cx,
            );
            return;
        }
        let limit = supas3_core::commands::objects::MAX_PRESIGN_BATCH;
        if objects.len() > limit {
            Self::notify(
                NotificationType::Error,
                t!("share.too_many", count = objects.len(), limit = limit).into_owned(),
                window,
                cx,
            );
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            Self::notify(
                NotificationType::Error,
                t!("error.backend_stopped").into_owned(),
                window,
                cx,
            );
            return;
        };
        let first = objects[0].clone();
        if objects
            .iter()
            .any(|o| o.profile_id != first.profile_id || o.bucket != first.bucket)
        {
            Self::notify(
                NotificationType::Error,
                t!("batch.mixed_bucket").into_owned(),
                window,
                cx,
            );
            return;
        }
        let profile = self.connections.read(cx).get(&first.profile_id).cloned();
        let single = objects.len() == 1 && skipped_folders == 0;
        cx.spawn_in(window, async move |_, cx| {
            let traits = if single {
                requests.write_traits(first.profile_id.clone()).await.ok()
            } else {
                None
            };
            let _ = cx.update(|window, cx| {
                if window.has_active_dialog(cx) {
                    return;
                }
                let early = profile.as_ref().is_none_or(link_may_expire_early);
                let plain = if single {
                    match (&profile, traits) {
                        (Some(profile), Some(traits)) => {
                            plain_address_is_known(profile, traits.custom_endpoint)
                        }
                        _ => false,
                    }
                } else {
                    false
                };
                let title: SharedString = if single {
                    let name = first.key.rsplit('/').next().unwrap_or(first.key.as_str());
                    t!("share.title", name = name).into_owned().into()
                } else {
                    t!("share.batch_title", count = objects.len())
                        .into_owned()
                        .into()
                };
                let view =
                    cx.new(|cx| ShareView::new_many(objects, skipped_folders, early, plain, cx));
                let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
                window.open_dialog(cx, move |dialog, _, _| {
                    dialog.title(title.clone()).width(width).child(view.clone())
                });
            });
        })
        .detach();
    }

    /// Opens the dialog for one file: its content, its links or its history.
    pub(super) fn show_file(
        &mut self,
        action: RowAction,
        source: &Location,
        entry: &Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == RowAction::Properties {
            self.show_details_of(source, entry, window, cx);
            return;
        }
        let Some(file) = file_of(source, entry) else {
            return;
        };
        if action == RowAction::OpenExternal {
            self.open_with_system_app(file, entry.name.clone(), entry.size, window, cx);
            return;
        }
        let name: SharedString = entry.name.clone().into();
        let Some(object) = file.remote().cloned() else {
            // A local file: nothing to ask the backend first.
            if action == RowAction::Open {
                self.open_object_view(file, entry, source, true, window, cx);
            }
            return;
        };
        if action == RowAction::RestoreArchive {
            self.show_restore_archive(object, None, None, None, false, window, cx);
            return;
        }
        if action == RowAction::Versions {
            let view = cx.new(|cx| VersionsView::new(object, cx));
            cx.subscribe_in(
                &view,
                window,
                |workspace, _, event: &VersionsViewEvent, window, cx| match event {
                    VersionsViewEvent::UnfreezeVersion { object, version_id } => {
                        window.close_dialog(cx);
                        let (object, version_id) = (object.clone(), version_id.clone());
                        workspace.show_restore_archive(
                            object,
                            Some(version_id),
                            None,
                            None,
                            false,
                            window,
                            cx,
                        );
                    }
                    VersionsViewEvent::ManageObjectLock { object, version_id } => {
                        window.close_dialog(cx);
                        workspace.show_object_lock(
                            object.clone(),
                            version_id.clone(),
                            None,
                            window,
                            cx,
                        );
                    }
                    VersionsViewEvent::CompareVersions {
                        object,
                        side_a,
                        side_b,
                    } => {
                        window.close_dialog(cx);
                        workspace.show_version_diff(
                            object.clone(),
                            side_a.clone(),
                            side_b.clone(),
                            window,
                            cx,
                        );
                    }
                },
            )
            .detach();
            let clean_name = crate::syntax::sanitize_display_label(&name);
            let title: SharedString = t!("versions.title", name = clean_name.as_str())
                .into_owned()
                .into();
            let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
            window.open_dialog(cx, move |dialog, _, _| {
                dialog.title(title.clone()).width(width).child(view.clone())
            });
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        let profile = self.connections.read(cx).get(&object.profile_id).cloned();
        let (entry, source) = (entry.clone(), source.clone());
        // What is said about saving and addresses depends on the client the
        // backend actually builds, which may have taken an endpoint from the
        // environment. Without an answer, assume the less convenient case.
        cx.spawn_in(window, async move |workspace, cx| {
            let traits = requests.write_traits(object.profile_id.clone()).await.ok();
            let _ = workspace.update_in(cx, |workspace, window, cx| match action {
                RowAction::Open => {
                    let guarded = traits.is_some_and(|traits| traits.refuses_changed_saves);
                    workspace.open_object_view(file, &entry, &source, guarded, window, cx);
                }
                RowAction::Share => {
                    let early = profile.as_ref().is_none_or(link_may_expire_early);
                    let plain = match (&profile, traits) {
                        (Some(profile), Some(traits)) => {
                            plain_address_is_known(profile, traits.custom_endpoint)
                        }
                        _ => false,
                    };
                    let view = cx.new(|cx| ShareView::new(object, early, plain, cx));
                    let title: SharedString = t!("share.title", name = name).into_owned().into();
                    let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
                    window.open_dialog(cx, move |dialog, _, _| {
                        dialog.title(title.clone()).width(width).child(view.clone())
                    });
                }
                _ => {}
            });
        })
        .detach();
    }

    fn open_object_view(
        &mut self,
        file: FileRef,
        entry: &Entry,
        source: &Location,
        guarded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name: SharedString = entry.name.clone().into();
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        // Text and SVG open in a tab of the pane they were opened from; images,
        // media metadata cards and notes open in a dialog.
        let in_tab = matches!(
            crate::object_actions::opening(&entry.name, entry.size),
            crate::object_actions::Opening::Text | crate::object_actions::Opening::Svg
        );
        let view = cx
            .new(|cx| ObjectView::new(file, &entry.name, entry.size, guarded, in_tab, window, cx));
        let changed = source.clone();
        cx.subscribe(&view, move |workspace, view, event, cx| match event {
            ObjectViewEvent::Saved => {
                for pane in [workspace.left.clone(), workspace.right.clone()] {
                    pane.update(cx, |pane, cx| {
                        pane.location_changed(Some(&changed), false, cx)
                    });
                }
                workspace.saved_while_leaving(view.entity_id(), cx);
            }
            ObjectViewEvent::SaveFailed => workspace.save_failed_while_leaving(cx),
            ObjectViewEvent::CloseRequested => {}
        })
        .detach();
        if in_tab {
            let side = if self.left.read(cx).location() == source {
                Side::Left
            } else if self.right.read(cx).location() == source {
                Side::Right
            } else {
                self.active
            };
            self.activate(side, cx);
            self.pane(side).clone().update(cx, |pane, cx| {
                pane.open_editor(entry.name.clone(), view, window, cx);
            });
            return;
        }
        window.open_dialog(cx, move |dialog, _, cx| {
            // Unsaved edits and a save in flight are not lost to a stray
            // Escape, Enter or click; the view's own Close button asks first.
            let held = view.read(cx).holds_work(cx);
            dialog
                .title(name.clone())
                .width(width)
                .keyboard(!held)
                .overlay_closable(!held)
                .close_button(!held)
                .on_ok(|_, _, _| false)
                .child(view.clone())
        });
    }

    /// Opens a local file directly or streams a remote object (up to 64 MiB)
    /// into the app-private read-only preview cache and launches the OS default
    /// application via `cx.open_with_system`.
    pub(super) fn open_with_system_app(
        &mut self,
        file: FileRef,
        name: String,
        size: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::listing::format_size;
        use crate::object_actions::EXTERNAL_OPEN_LIMIT;

        if matches!(file, FileRef::Remote(_)) && size.is_some_and(|s| s > EXTERNAL_OPEN_LIMIT) {
            let message = t!(
                "view.external_too_large",
                limit = format_size(EXTERNAL_OPEN_LIMIT)
            )
            .into_owned();
            Self::notify(NotificationType::Info, message, window, cx);
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        if matches!(file, FileRef::Remote(_)) {
            Self::notify(
                NotificationType::Info,
                t!("view.opening_external").into_owned(),
                window,
                cx,
            );
        }
        cx.spawn_in(window, async move |_, cx| {
            let result = requests.prepare_external_open(file, name).await;
            let _ = cx.update(|window, cx| match result {
                Ok(path) => cx.open_with_system(&path),
                Err(error) => {
                    let message =
                        t!("view.external_failed", detail = brief_error(&error)).into_owned();
                    Self::notify(NotificationType::Error, message, window, cx);
                }
            });
        })
        .detach();
    }

    /// Opens the dialog that syncs a local folder to what the other pane
    /// shows, or says why that cannot be done.
    pub(super) fn show_sync(
        &mut self,
        side: Side,
        source: &Location,
        entry: Option<&crate::listing::Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.pane(Self::other(side)).read(cx).location().clone();
        let pair = match sync_pair(source, entry, &target) {
            Ok(pair) => pair,
            Err(refusal) => {
                let message = t!(refusal.message_key()).into_owned();
                Self::notify(NotificationType::Info, message, window, cx);
                return;
            }
        };
        let is_download = pair.direction.is_download();
        let view = cx.new(|cx| SyncView::new(pair, window, cx));
        cx.subscribe_in(
            &view,
            window,
            |workspace, _, event, window, cx| match event {
                SyncViewEvent::SaveAsJob(pair, filters) => {
                    window.close_dialog(cx);
                    workspace.show_job_form(
                        JobFormSeed::from_sync(pair.clone(), filters.clone()),
                        window,
                        cx,
                    );
                }
                SyncViewEvent::DiscardPlan(plan_id) => {
                    let plan_id = plan_id.clone();
                    if let Some(requests) = AppBackend::requests(cx) {
                        cx.spawn(async move |_, _| {
                            requests.discard_sync_plan(plan_id).await;
                        })
                        .detach();
                    }
                }
            },
        )
        .detach();
        let title: SharedString = if is_download {
            t!("sync.dl_title").into_owned().into()
        } else {
            t!("sync.title").into_owned().into()
        };
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, cx| {
            let enter = view.clone();
            let cancel_view = view.clone();
            // Once a sync is being started it goes ahead; the dialog stays
            // until the answer arrives, so what it shows stays true.
            let starting = view.read(cx).is_starting();
            dialog
                .keyboard(!starting)
                .overlay_closable(!starting)
                .close_button(!starting)
                .title(title.clone())
                .width(width)
                .on_cancel(move |_, _, cx| {
                    cancel_view.update(cx, |view, cx| view.discard_cached_plan(cx));
                    true
                })
                // Enter starts the sync when it may start, and never closes
                // the comparison by itself.
                .on_ok(move |_, window, cx| {
                    enter.update(cx, |view, cx| view.start(window, cx));
                    false
                })
                .child(view.clone())
        });
    }

    /// Puts the rows' addresses on the clipboard, one a line: where they
    /// are, or for files in storage their plain web addresses.
    pub(super) fn copy_addresses(
        &mut self,
        rows: DraggedEntries,
        public: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let done = |lines: Vec<String>, window: &mut Window, cx: &mut App| {
            let count = lines.len();
            cx.write_to_clipboard(ClipboardItem::new_string(lines.join("\n")));
            let message = t!("address.copied", count = count).into_owned();
            Self::notify(NotificationType::Success, message, window, cx);
        };
        if !public {
            let lines: Vec<String> = rows
                .entries
                .iter()
                .filter_map(|entry| address_of(&rows.source, entry))
                .collect();
            if !lines.is_empty() {
                done(lines, window, cx);
            }
            return;
        }
        let Location::Objects {
            profile_id,
            bucket,
            prefix,
        } = rows.source.clone()
        else {
            return;
        };
        let keys: Vec<String> = rows
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .map(|entry| format!("{prefix}{}", entry.name))
            .collect();
        if keys.is_empty() {
            let message = t!("address.files_only").into_owned();
            Self::notify(NotificationType::Info, message, window, cx);
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let profile = self.connections.read(cx).get(&profile_id).cloned();
        cx.spawn_in(window, async move |_, cx| {
            // As in the share dialog: only where the plain address is known,
            // not guessed for an endpoint taken from the environment.
            let traits = requests.write_traits(profile_id.clone()).await.ok();
            let known = match (&profile, traits) {
                (Some(profile), Some(traits)) => {
                    plain_address_is_known(profile, traits.custom_endpoint)
                }
                _ => false,
            };
            let result = if known {
                requests.plain_links(profile_id, bucket, keys).await
            } else {
                Err(t!("address.unknown").into_owned())
            };
            let _ = cx.update(|window, cx| match result {
                Ok(lines) => done(lines, window, cx),
                Err(error) => {
                    let message = t!("address.failed", detail = brief_error(&error)).into_owned();
                    Self::notify(NotificationType::Error, message, window, cx);
                }
            });
        })
        .detach();
    }

    /// Asks for web addresses and queues their import into `location`.
    pub(super) fn show_import(
        &mut self,
        location: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Location::Objects {
            profile_id,
            bucket,
            prefix,
        } = location.clone()
        else {
            return;
        };
        let place = self.describe(&location, cx);
        let dialog = cx.new(|cx| ImportDialog::new(place, window, cx));
        cx.subscribe_in(&dialog, window, move |_, dialog, event, window, cx| {
            let ImportEvent::Submitted(items, max_bytes) = event;
            let Some(requests) = AppBackend::requests(cx) else {
                let message = t!("error.backend_stopped").into_owned();
                dialog.update(cx, |dialog, cx| dialog.failed(message, cx));
                return;
            };
            let (dialog, items, max_bytes) = (dialog.clone(), items.clone(), *max_bytes);
            let (profile_id, bucket, prefix) = (profile_id.clone(), bucket.clone(), prefix.clone());
            cx.spawn_in(window, async move |_, cx| {
                let result = requests
                    .import_urls(profile_id, bucket, prefix, items, max_bytes)
                    .await;
                let _ = cx.update(|window, cx| match result {
                    Ok(count) => {
                        window.close_dialog(cx);
                        let message = t!("import.queued", count = count).into_owned();
                        Self::notify(NotificationType::Info, message, window, cx);
                    }
                    Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                });
            })
            .detach();
        })
        .detach();
        let title: SharedString = t!("import.title").into_owned().into();
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, cx| {
            let busy = dialog.read(cx).is_busy();
            modal
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .child(dialog.clone())
        });
    }

    /// Opens the responsive wide modal dialog comparing two pinned object versions.
    pub(super) fn show_version_diff(
        &mut self,
        object: crate::object_actions::ObjectRef,
        side_a: crate::version_diff_view::DiffVersionMeta,
        side_b: crate::version_diff_view::DiffVersionMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let raw_name = object
            .key
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&object.key);
        let safe_name = crate::syntax::sanitize_display_label(raw_name);
        let title: SharedString = t!("diff.title", name = safe_name.as_str())
            .into_owned()
            .into();
        let view =
            cx.new(|cx| crate::version_diff_view::VersionDiffView::new(object, side_a, side_b, cx));
        let rem = window.rem_size();
        let width = (window.viewport_size().width * 0.9)
            .max(rems(WIDE_WIDTH).to_pixels(rem))
            .min(rems(76.).to_pixels(rem));
        window.open_dialog(cx, move |modal, _, _| {
            modal
                .title(title.clone())
                .width(width)
                .on_ok(|_, _, _| false)
                .child(view.clone())
        });
    }
}
