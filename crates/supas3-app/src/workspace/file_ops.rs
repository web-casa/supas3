// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Side, Workspace, FORM_WIDTH, WIDE_WIDTH};
use crate::app_jobs::{AppJobs, JobContext, JobError, JobLabel};
use crate::app_state::AppBackend;
use crate::entries_table::RowAction;
use crate::file_ops::{
    check_local_name, check_object_name, folder_moves, stem_range, unique_name, FOLDER_RENAME_LIMIT,
};
use crate::listing::{Entry, EntryKind};
use crate::location::Location;
use crate::name_dialog::{NameDialog, NameDialogEvent};
use crate::search_view::{SearchView, SearchViewEvent};
use crate::tasks::TaskKind;
use crate::transfer_plan::{plan_deletion, plan_local_deletion, Deletion, LocalDeletion};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::path::PathBuf;

/// Renames a folder in a bucket by moving each object under it with bounded
/// concurrency: each object is copied, then its original deleted. Runs on a
/// job thread.
fn rename_folder(
    requests: &crate::backend::Requests,
    job: &JobContext,
    profile_id: &str,
    bucket: &str,
    from: &str,
    to: &str,
) -> Result<(), JobError> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    const RENAME_CONCURRENCY: usize = 6;

    let keys = requests
        .wait(requests.list_keys(profile_id.into(), bucket.into(), from.into()))
        .map_err(JobError::Failed)?;
    if keys.len() > FOLDER_RENAME_LIMIT {
        return Err(JobError::Failed(
            t!("rename.too_many", limit = FOLDER_RENAME_LIMIT).into_owned(),
        ));
    }
    // A key ending in `/` that holds data is not a folder marker; renaming
    // would turn it into an empty one, so nothing is moved.
    if let Some(odd) = keys.iter().find(|k| k.key.ends_with('/') && k.size > 0) {
        return Err(JobError::Failed(
            t!("rename.folder_object", key = odd.key.as_str()).into_owned(),
        ));
    }
    let etags: std::collections::HashMap<String, String> = keys
        .iter()
        .map(|k| (k.key.clone(), k.etag.clone().unwrap_or_default()))
        .collect();
    let keys: Vec<String> = keys.into_iter().map(|listed| listed.key).collect();
    let moves = folder_moves(&keys, from, to);
    let total = moves.len() as u64;
    job.progress(0, total);
    if moves.is_empty() {
        return Ok(());
    }

    let next_index = AtomicUsize::new(0);
    let moved_count = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let cancelled = AtomicBool::new(false);
    let first_error: Mutex<Option<(String, String)>> = Mutex::new(None);
    let workers = RENAME_CONCURRENCY.min(moves.len());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if job.cancelled() {
                    cancelled.store(true, Ordering::Release);
                    stop.store(true, Ordering::Release);
                    break;
                }
                let idx = next_index.fetch_add(1, Ordering::AcqRel);
                let Some((old_key, new_key)) = moves.get(idx) else {
                    break;
                };
                // Folder markers are empty objects; the backend's move treats a
                // key ending in `/` as a whole folder, so they are recreated
                // instead.
                let moved = if old_key.ends_with('/') {
                    requests.wait(requests.move_folder_marker(
                        profile_id.into(),
                        bucket.into(),
                        old_key.clone(),
                        new_key.clone(),
                        etags.get(old_key).cloned().unwrap_or_default(),
                    ))
                } else {
                    requests.wait(requests.move_object(
                        profile_id.into(),
                        bucket.into(),
                        old_key.clone(),
                        new_key.clone(),
                    ))
                };
                match moved {
                    Ok(()) => {
                        let done = moved_count.fetch_add(1, Ordering::AcqRel) + 1;
                        job.progress(done as u64, total);
                    }
                    Err(error) => {
                        let mut slot = first_error
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        slot.get_or_insert((old_key.clone(), error));
                        stop.store(true, Ordering::Release);
                        break;
                    }
                }
            });
        }
    });

    let done = moved_count.load(Ordering::Acquire);
    if let Some((old_key, error)) = first_error
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        return Err(JobError::Failed(
            t!(
                "rename.stopped",
                key = old_key.as_str(),
                error = crate::error_details::summary(&error),
                moved = done,
                left = moves.len().saturating_sub(done)
            )
            .into_owned(),
        ));
    }
    if cancelled.load(Ordering::Acquire) || job.cancelled() {
        return Err(JobError::Cancelled);
    }
    Ok(())
}

impl Workspace {
    /// Searches a location and below, and shows what was found.
    pub(super) fn show_search(
        &mut self,
        side: Side,
        location: Location,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.new(|cx| SearchView::new(location, query, window, cx));
        cx.subscribe_in(
            &view,
            window,
            move |workspace, _, event, window, cx| match event {
                SearchViewEvent::Reveal(folder) => {
                    window.close_dialog(cx);
                    workspace.activate(side, cx);
                    workspace
                        .pane(side)
                        .clone()
                        .update(cx, |pane, cx| pane.open(folder.clone(), cx));
                }
                SearchViewEvent::Open(folder, entry) => {
                    window.close_dialog(cx);
                    workspace.show_file(RowAction::Open, folder, entry, window, cx);
                }
                SearchViewEvent::Download(folder, entry) => {
                    window.close_dialog(cx);
                    workspace.download(folder.clone(), entry.clone(), window, cx);
                }
                SearchViewEvent::CopyKey(key) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(key.clone()));
                    Self::notify(
                        NotificationType::Success,
                        t!("search.key_copied").into_owned(),
                        window,
                        cx,
                    );
                }
                SearchViewEvent::CopyPublicUrl(folder, entry) => {
                    let rows = crate::entries_table::DraggedEntries {
                        source: folder.clone(),
                        entries: std::rc::Rc::new(vec![entry.clone()]),
                    };
                    workspace.copy_addresses(rows, true, window, cx);
                }
                SearchViewEvent::Share(folder, entry) => {
                    window.close_dialog(cx);
                    workspace.show_file(RowAction::Share, folder, entry, window, cx);
                }
                SearchViewEvent::Delete(folder, entry) => {
                    window.close_dialog(cx);
                    workspace.confirm_delete_rows(folder, std::slice::from_ref(entry), window, cx);
                }
            },
        )
        .detach();
        let title: SharedString = t!("search.dialog_title").into_owned().into();
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(title.clone())
                .width(width)
                .on_ok(|_, _, _| false)
                .child(view.clone())
        });
    }

    /// Asks for a name and creates a folder in `location`.
    pub(super) fn show_new_folder(
        &mut self,
        side: Side,
        location: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let taken = self.pane(side).read(cx).loaded_names(cx);
        let initial = unique_name(&t!("folder.default_name"), true, |name| {
            taken.iter().any(|taken| taken == name)
        });
        let check = if matches!(location, Location::Local(_)) {
            check_local_name
        } else {
            check_object_name
        };
        let range = 0..initial.len();
        let dialog = cx.new(|cx| {
            NameDialog::new(
                &initial,
                range,
                None,
                check,
                taken,
                t!("folder.create").into_owned().into(),
                window,
                cx,
            )
        });
        cx.subscribe_in(&dialog, window, move |_, dialog, event, window, cx| {
            let NameDialogEvent::Submitted(name) = event;
            let Some(requests) = AppBackend::requests(cx) else {
                let message = t!("error.backend_stopped").into_owned();
                dialog.update(cx, |dialog, cx| dialog.failed(message, cx));
                return;
            };
            let (dialog, location, name) = (dialog.clone(), location.clone(), name.clone());
            cx.spawn_in(window, async move |workspace, cx| {
                let result = requests.create_folder(location.clone(), name).await;
                let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                    Ok(()) => {
                        window.close_dialog(cx);
                        workspace.pane(side).clone().update(cx, |pane, cx| {
                            pane.location_changed(Some(&location), true, cx);
                        });
                    }
                    Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                });
            })
            .detach();
        })
        .detach();
        let title: SharedString = t!("folder.new_title").into_owned().into();
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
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

    /// Asks for a new name for one file or folder and renames it.
    pub(super) fn show_rename(
        &mut self,
        side: Side,
        source: Location,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(source, Location::Buckets { .. }) {
            return;
        }
        let is_folder = entry.kind == EntryKind::Folder;
        let taken = self.pane(side).read(cx).loaded_names(cx);
        let check = if matches!(source, Location::Local(_)) {
            check_local_name
        } else {
            check_object_name
        };
        let range = stem_range(&entry.name, is_folder);
        let remote_folder = is_folder && matches!(source, Location::Objects { .. });
        let dialog = cx.new(|cx| {
            NameDialog::new(
                &entry.name,
                range,
                Some(entry.name.clone()),
                check,
                taken,
                t!("rename.confirm").into_owned().into(),
                window,
                cx,
            )
        });
        let title: SharedString = t!("rename.title", name = entry.name.as_str())
            .into_owned()
            .into();
        cx.subscribe_in(
            &dialog,
            window,
            move |workspace, dialog, event, window, cx| {
                let NameDialogEvent::Submitted(name) = event;
                workspace.rename(
                    side,
                    &source,
                    &entry,
                    name.clone(),
                    dialog.clone(),
                    window,
                    cx,
                );
            },
        )
        .detach();
        let note: Option<SharedString> =
            remote_folder.then(|| t!("rename.folder_note").into_owned().into());
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, cx| {
            let busy = dialog.read(cx).is_busy();
            let muted = cx.theme().muted_foreground;
            modal
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .when_some(note.clone(), |this, note| {
                    this.child(div().pb_2().text_xs().text_color(muted).child(note))
                })
                .child(dialog.clone())
        });
    }

    /// Carries out a rename the user confirmed.
    #[allow(clippy::too_many_arguments)]
    fn rename(
        &mut self,
        side: Side,
        source: &Location,
        entry: &Entry,
        name: String,
        dialog: Entity<NameDialog>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            dialog.update(cx, |dialog, cx| dialog.failed(message, cx));
            return;
        };
        let is_folder = entry.kind == EntryKind::Folder;
        match source {
            Location::Local(folder) => {
                let (from, to) = (folder.join(&entry.name), folder.join(&name));
                let source = source.clone();
                cx.spawn_in(window, async move |workspace, cx| {
                    let result = requests.rename_local(from.clone(), to.clone()).await;
                    let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                        Ok(()) => {
                            window.close_dialog(cx);
                            if is_folder {
                                workspace.relocate(
                                    &Location::Local(from),
                                    &Location::Local(to),
                                    cx,
                                );
                            }
                            workspace.pane(side).clone().update(cx, |pane, cx| {
                                pane.location_changed(Some(&source), true, cx);
                            });
                        }
                        Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                    });
                })
                .detach();
            }
            Location::Objects {
                profile_id,
                bucket,
                prefix,
            } if !is_folder => {
                let (profile_id, bucket) = (profile_id.clone(), bucket.clone());
                let (from, to) = (format!("{prefix}{}", entry.name), format!("{prefix}{name}"));
                let source = source.clone();
                cx.spawn_in(window, async move |workspace, cx| {
                    let result = requests.move_object(profile_id, bucket, from, to).await;
                    let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                        Ok(()) => {
                            window.close_dialog(cx);
                            workspace.pane(side).clone().update(cx, |pane, cx| {
                                pane.location_changed(Some(&source), true, cx);
                            });
                        }
                        Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                    });
                })
                .detach();
            }
            Location::Objects {
                profile_id,
                bucket,
                prefix,
            } => {
                // A folder in storage: move every object under it, as a job.
                let old_prefix = entry
                    .prefix
                    .clone()
                    .unwrap_or_else(|| format!("{prefix}{}/", entry.name));
                let new_prefix = format!("{prefix}{name}/");
                let from = Location::objects(profile_id, bucket, &old_prefix);
                let to = Location::objects(profile_id, bucket, &new_prefix);
                let label = JobLabel {
                    kind: TaskKind::Rename,
                    name: format!("{} → {name}", entry.name),
                    source: format!("s3://{bucket}/{old_prefix}"),
                    target: format!("s3://{bucket}/{new_prefix}"),
                };
                let (profile_id, bucket) = (profile_id.clone(), bucket.clone());
                let here = source.clone();
                cx.spawn_in(window, async move |workspace, cx| {
                    // The rows shown may not include a folder of the new
                    // name further down; renaming into it would merge the
                    // two, so the bucket itself is asked.
                    let taken = requests
                        .existing(here, vec![(name.clone(), true)])
                        .await
                        .map(|found| !found.is_empty());
                    let _ = workspace.update_in(cx, |workspace, window, cx| match taken {
                        Ok(false) => {
                            let id = cx.global::<AppJobs>().start(label, 0, move |job| {
                                rename_folder(
                                    &requests,
                                    job,
                                    &profile_id,
                                    &bucket,
                                    &old_prefix,
                                    &new_prefix,
                                )
                            });
                            workspace.pending_renames.insert(id, (from, to));
                            window.close_dialog(cx);
                            Self::notify(
                                NotificationType::Info,
                                t!("rename.folder_started").into_owned(),
                                window,
                                cx,
                            );
                        }
                        Ok(true) => dialog.update(cx, |dialog, cx| {
                            dialog.failed(t!("name.exists", name = name.as_str()).into_owned(), cx);
                        }),
                        Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                    });
                })
                .detach();
            }
            // Buckets are not renamed; the dialog is not offered for them.
            Location::Buckets { .. } => window.close_dialog(cx),
        }
    }

    /// Moves open tabs, favorites and recent places into a renamed folder.
    pub(super) fn relocate(&mut self, from: &Location, to: &Location, cx: &mut Context<Self>) {
        for pane in [self.left.clone(), self.right.clone()] {
            pane.update(cx, |pane, cx| pane.relocate(from, to, cx));
        }
        self.places.update(cx, |places, cx| {
            places.relocate(from, to);
            cx.notify();
        });
    }

    pub(super) fn confirm_delete_rows(
        &mut self,
        location: &Location,
        rows: &[Entry],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let location = location.clone();
        if let Some(deletion) = plan_local_deletion(&location, rows) {
            self.confirm_local_deletion(deletion, location, window, cx);
            return;
        }
        let deletion = match plan_deletion(&location, rows) {
            Ok(deletion) => deletion,
            Err(refusal) => {
                let message = t!(refusal.message_key()).into_owned();
                Self::notify(NotificationType::Info, message, window, cx);
                return;
            }
        };
        let title: SharedString = match deletion.names.as_slice() {
            [only] => t!("delete.title_one", name = only).into_owned().into(),
            many => t!("delete.title_many", count = many.len())
                .into_owned()
                .into(),
        };
        let body: SharedString = t!("delete.body", location = self.describe(&location, cx))
            .into_owned()
            .into();
        let workspace = cx.weak_entity();
        let changed = location.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (workspace, deletion) = (workspace.clone(), deletion.clone());
            let changed = changed.clone();
            alert
                .title(title.clone())
                .description(body.clone())
                // Deleting cannot be undone: Enter alone must not do it. The
                // dialog stays open until Delete or Cancel is chosen.
                .on_ok(|_, _, _| false)
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-delete-rows")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-delete-rows")
                                .danger()
                                .label(t!("action.delete").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let (deletion, changed) = (deletion.clone(), changed.clone());
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.run_delete(deletion, changed, window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    /// Asks before moving files on this computer to the recycle bin.
    fn confirm_local_deletion(
        &mut self,
        deletion: LocalDeletion,
        location: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title: SharedString = match deletion.names.as_slice() {
            [only] => t!("delete.trash_title_one", name = only)
                .into_owned()
                .into(),
            many => t!("delete.trash_title_many", count = many.len())
                .into_owned()
                .into(),
        };
        let body: SharedString = t!("delete.local_body").into_owned().into();
        let workspace = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (workspace, deletion, location) =
                (workspace.clone(), deletion.clone(), location.clone());
            alert
                .title(title.clone())
                .description(body.clone())
                .on_ok(|_, _, _| false)
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-trash")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-trash")
                                .danger()
                                .label(t!("delete.move_to_trash").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let (paths, location) =
                                        (deletion.paths.clone(), location.clone());
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.run_trash(paths, location, window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn run_trash(
        &mut self,
        paths: Vec<PathBuf>,
        location: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        cx.spawn_in(window, async move |workspace, cx| {
            let result = requests.trash_local(paths).await;
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                for pane in [workspace.left.clone(), workspace.right.clone()] {
                    pane.update(cx, |pane, cx| {
                        pane.location_changed(Some(&location), true, cx)
                    });
                }
                match result {
                    Ok(count) => Self::notify(
                        NotificationType::Success,
                        t!("delete.trashed", count = count).into_owned(),
                        window,
                        cx,
                    ),
                    Err(error) => Self::notify(
                        NotificationType::Error,
                        t!("delete.trash_failed", detail = error).into_owned(),
                        window,
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    fn run_delete(
        &mut self,
        deletion: Deletion,
        location: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        cx.spawn_in(window, async move |workspace, cx| {
            let result = requests.delete(deletion).await;
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                // Reload either way, at once: a failure may have deleted part
                // of it, and the rows and marks on screen are now out of date.
                for pane in [workspace.left.clone(), workspace.right.clone()] {
                    pane.update(cx, |pane, cx| {
                        pane.location_changed(Some(&location), true, cx)
                    });
                }
                match result {
                    Ok(count) => {
                        let message = t!("delete.done", count = count).into_owned();
                        Self::notify(NotificationType::Success, message, window, cx);
                    }
                    Err(error) => {
                        let message = t!("delete.failed", detail = error).into_owned();
                        Self::notify(NotificationType::Error, message, window, cx);
                    }
                }
            });
        })
        .detach();
    }
}
