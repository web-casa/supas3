// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Side, Workspace, FORM_WIDTH, WIDE_WIDTH};
use crate::app_state::AppBackend;
use crate::bucket_config_view::{
    BucketConfigDialog, BucketConfigEvent, BucketConfigKind, InitialBucketConfig,
};
use crate::bucket_security_views::{
    BucketEncryptionDialog, BucketEncryptionEvent, BucketObjectLockDialog, BucketObjectLockEvent,
    InitialObjectLockState, ObjectLockDialog, ObjectLockDialogEvent, PublicAccessBlockDialog,
    PublicAccessBlockEvent,
};
use crate::bucket_views::{BucketEvent, CreateBucketDialog, DeleteBucketDialog, PolicyDialog};
use crate::connection::Service;
use crate::location::Location;
use crate::mpu_view::MultipartUploadsView;
use crate::object_actions::{brief_error, FileRef, ObjectRef};
use crate::storage_stats_view::{StorageStatsEvent, StorageStatsView};
use gpui_kit::component::button::Button;
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, WindowExt as _};
use gpui_kit::*;
use rust_i18n::t;

impl Workspace {
    /// Asks for a new bucket's name and makes it.
    pub(super) fn show_create_bucket(
        &mut self,
        side: Side,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.connections.read(cx).get(&profile_id).cloned() else {
            return;
        };
        if profile.compat.addressing == supas3_core::credentials::Addressing::BucketDomain {
            return;
        }
        let service = Service::of(&profile);
        let region = profile.region.clone().unwrap_or_default();
        let dialog = cx.new(|cx| CreateBucketDialog::new(service, &region, window, cx));
        cx.subscribe_in(
            &dialog,
            window,
            move |workspace, dialog, event, window, cx| {
                let BucketEvent::Create(name, region, object_lock_enabled) = event else {
                    return;
                };
                let Some(requests) = AppBackend::requests(cx) else {
                    return;
                };
                let (dialog, name, region, object_lock_enabled, profile_id) = (
                    dialog.clone(),
                    name.clone(),
                    region.clone(),
                    *object_lock_enabled,
                    profile_id.clone(),
                );
                let _ = workspace;
                cx.spawn_in(window, async move |workspace, cx| {
                    let result = requests
                        .create_bucket_with_options(
                            profile_id.clone(),
                            name.clone(),
                            region,
                            object_lock_enabled,
                        )
                        .await;
                    let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                        Ok(()) => {
                            window.close_dialog(cx);
                            let buckets = Location::Buckets { profile_id };
                            workspace.pane(side).clone().update(cx, |pane, cx| {
                                pane.location_changed(Some(&buckets), true, cx)
                            });
                            let message = t!("bucket.created", name = name).into_owned();
                            Self::notify(NotificationType::Success, message, window, cx);
                        }
                        Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                    });
                })
                .detach();
            },
        )
        .detach();
        let title: SharedString = t!("bucket.new_title").into_owned().into();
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

    /// Asks for a bucket's name to be typed, then deletes the bucket, if
    /// nothing in supaS3 is still working in it.
    pub(super) fn confirm_delete_bucket(
        &mut self,
        profile_id: String,
        bucket: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.connections.read(cx).get(&profile_id).is_some_and(|p| {
            p.compat.addressing == supas3_core::credentials::Addressing::BucketDomain
        }) {
            return;
        }
        let unsaved = self.unsaved_editors(cx).into_iter().any(|(_, view)| {
            matches!(view.read(cx).file(), FileRef::Remote(object)
                if object.profile_id == profile_id && object.bucket == bucket)
        });
        let busy = self.task_center.read(cx).active_in_bucket(&bucket);
        if unsaved || busy {
            let key = if unsaved {
                "bucket.delete_unsaved"
            } else {
                "bucket.delete_busy"
            };
            Self::notify(NotificationType::Info, t!(key).into_owned(), window, cx);
            return;
        }
        let dialog = cx.new(|cx| DeleteBucketDialog::new(bucket.clone(), window, cx));
        let title: SharedString = t!("bucket.delete_title", name = bucket.as_str())
            .into_owned()
            .into();
        cx.subscribe_in(&dialog, window, move |_, dialog, event, window, cx| {
            let BucketEvent::Delete(typed) = event else {
                return;
            };
            let Some(requests) = AppBackend::requests(cx) else {
                return;
            };
            let (dialog, typed, profile_id, bucket) = (
                dialog.clone(),
                typed.clone(),
                profile_id.clone(),
                bucket.clone(),
            );
            cx.spawn_in(window, async move |workspace, cx| {
                let result = requests
                    .delete_bucket(profile_id.clone(), bucket.clone(), typed)
                    .await
                    .map_err(|error| {
                        if error.contains("BucketNotEmpty") {
                            t!("bucket.not_empty").into_owned()
                        } else {
                            error
                        }
                    });
                let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                    Ok(()) => {
                        window.close_dialog(cx);
                        workspace.bucket_deleted(&profile_id, &bucket, window, cx);
                    }
                    Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                });
            })
            .detach();
        })
        .detach();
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

    /// A bucket is gone: no tab, history, favorite or recent place leads
    /// there any more, and editors of its objects close.
    fn bucket_deleted(
        &mut self,
        profile_id: &str,
        bucket: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let gone = |location: &Location| location.is_in_bucket(profile_id, bucket);
        let buckets = Location::Buckets {
            profile_id: profile_id.to_string(),
        };
        self.places.update(cx, |places, cx| {
            places.forget_where(gone);
            cx.notify();
        });
        for pane in [self.left.clone(), self.right.clone()] {
            pane.update(cx, |pane, cx| {
                pane.drop_editors(
                    |view, _| {
                        matches!(view.file(), FileRef::Remote(object)
                            if object.profile_id == profile_id && object.bucket == bucket)
                    },
                    cx,
                );
                pane.leave_where(gone, &buckets, cx);
                pane.location_changed(Some(&buckets), true, cx);
            });
        }
        let default = self
            .connections
            .read(cx)
            .get(profile_id)
            .and_then(|profile| profile.compat.default_bucket.clone());
        let message = if default.as_deref() == Some(bucket) {
            t!("bucket.deleted_default", name = bucket).into_owned()
        } else {
            t!("bucket.deleted", name = bucket).into_owned()
        };
        Self::notify(NotificationType::Success, message, window, cx);
        self.refresh_details(cx);
    }

    /// Says what turning versioning on or pausing it means, then does it.
    pub(super) fn confirm_versioning(
        &mut self,
        profile_id: String,
        bucket: String,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = cx.weak_entity();
        let (title, body, confirm): (SharedString, SharedString, SharedString) = if enabled {
            (
                t!("bucket.versioning_enable_title", name = bucket.as_str())
                    .into_owned()
                    .into(),
                t!("bucket.versioning_enable_body").into_owned().into(),
                t!("bucket.versioning_enable").into_owned().into(),
            )
        } else {
            (
                t!("bucket.versioning_suspend_title", name = bucket.as_str())
                    .into_owned()
                    .into(),
                t!("bucket.versioning_suspend_body").into_owned().into(),
                t!("bucket.versioning_suspend").into_owned().into(),
            )
        };
        window.open_dialog(cx, move |dialog, _, _| {
            let (workspace, profile_id, bucket) =
                (workspace.clone(), profile_id.clone(), bucket.clone());
            dialog
                .title(title.clone())
                // Enter does not change how the bucket keeps versions.
                .on_ok(|_, _, _| false)
                .child(div().text_sm().whitespace_normal().child(body.clone()))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-versioning")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-versioning")
                                .label(confirm.clone())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let (profile_id, bucket) = (profile_id.clone(), bucket.clone());
                                    let _ = workspace.update(cx, |_, cx| {
                                        let Some(requests) = AppBackend::requests(cx) else {
                                            return;
                                        };
                                        cx.spawn_in(window, async move |workspace, cx| {
                                            let result = requests
                                                .set_bucket_versioning(profile_id, bucket, enabled)
                                                .await;
                                            let _ =
                                                workspace.update_in(cx, |workspace, window, cx| {
                                                    if let Err(error) = result {
                                                        let message = t!(
                                                            "bucket.versioning_failed",
                                                            detail = brief_error(&error)
                                                        )
                                                        .into_owned();
                                                        Self::notify(
                                                            NotificationType::Error,
                                                            message,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                    workspace.details.update(cx, |details, cx| {
                                                        details.reload(cx)
                                                    });
                                                });
                                        })
                                        .detach();
                                    });
                                }),
                        ),
                )
        });
    }

    /// Reads a bucket's policy and opens it for editing.
    pub(super) fn show_policy(
        &mut self,
        profile_id: String,
        bucket: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let details = self.details.clone();
        cx.spawn_in(window, async move |_, cx| {
            let read = requests
                .bucket_policy(profile_id.clone(), bucket.clone())
                .await;
            let _ = cx.update(|window, cx| {
                let original = match read {
                    Ok(policy) => policy,
                    Err(error) => {
                        let message =
                            t!("policy.unreadable", detail = brief_error(&error)).into_owned();
                        Self::notify(NotificationType::Error, message, window, cx);
                        return;
                    }
                };
                let dialog = cx.new(|cx| PolicyDialog::new(original, window, cx));
                let requests = requests.clone();
                let subscription_dialog = dialog.clone();
                let (profile_id, bucket2, details) =
                    (profile_id.clone(), bucket.clone(), details.clone());
                window
                    .subscribe(
                        &subscription_dialog,
                        cx,
                        move |dialog, event: &BucketEvent, window, cx| {
                            let BucketEvent::SavePolicy(policy) = event else {
                                return;
                            };
                            let expected = dialog.read(cx).original();
                            let (requests, policy, profile_id, bucket, details) = (
                                requests.clone(),
                                policy.clone(),
                                profile_id.clone(),
                                bucket2.clone(),
                                details.clone(),
                            );
                            let dialog = dialog.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    let result = requests
                                        .put_bucket_policy(profile_id, bucket, policy, expected)
                                        .await;
                                    let _ = cx.update(|window, cx| match result {
                                        Ok(()) => {
                                            window.close_dialog(cx);
                                            details.update(cx, |d, cx| d.reload(cx));
                                            let message = t!("policy.saved").into_owned();
                                            Self::notify(
                                                NotificationType::Success,
                                                message,
                                                window,
                                                cx,
                                            );
                                        }
                                        Err(error) => {
                                            dialog.update(cx, |dialog, cx| dialog.failed(error, cx))
                                        }
                                    });
                                })
                                .detach();
                        },
                    )
                    .detach();
                let title: SharedString = t!("policy.title", name = bucket.as_str())
                    .into_owned()
                    .into();
                let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
                window.open_dialog(cx, move |modal, _, cx| {
                    let d = dialog.read(cx);
                    let busy = d.is_busy();
                    let dirty = d.is_dirty(cx);
                    modal
                        .title(title.clone())
                        .width(width)
                        .keyboard(!busy && !dirty)
                        .overlay_closable(!busy && !dirty)
                        .close_button(!busy)
                        .on_ok(|_, _, _| false)
                        .child(dialog.clone())
                });
            });
        })
        .detach();
    }

    /// Reads a bucket's CORS or Lifecycle configuration and opens it in the
    /// lossless editor (or read-only inspector when unknown fields/XML exist).
    pub(super) fn show_bucket_config(
        &mut self,
        profile_id: String,
        bucket: String,
        kind: BucketConfigKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        let details = self.details.clone();
        cx.spawn_in(window, async move |_, cx| {
            let initial = match kind {
                BucketConfigKind::Cors => requests
                    .bucket_cors(profile_id.clone(), bucket.clone())
                    .await
                    .map(InitialBucketConfig::Cors),
                BucketConfigKind::Lifecycle => requests
                    .bucket_lifecycle(profile_id.clone(), bucket.clone())
                    .await
                    .map(InitialBucketConfig::Lifecycle),
            };
            let _ = cx.update(|window, cx| {
                let initial = match initial {
                    Ok(config) => config,
                    Err(error) => {
                        let key = match kind {
                            BucketConfigKind::Cors => "bucket_config.cors_unreadable",
                            BucketConfigKind::Lifecycle => "bucket_config.lifecycle_unreadable",
                        };
                        let message = t!(key, detail = brief_error(&error)).into_owned();
                        Self::notify(NotificationType::Error, message, window, cx);
                        return;
                    }
                };
                if window.has_active_dialog(cx) {
                    return;
                }
                let dialog = cx.new(|cx| BucketConfigDialog::new(initial, window, cx));
                let requests = requests.clone();
                let subscription_dialog = dialog.clone();
                let (profile_id, bucket2, details) =
                    (profile_id.clone(), bucket.clone(), details.clone());
                window
                    .subscribe(
                        &subscription_dialog,
                        cx,
                        move |dialog, event: &BucketConfigEvent, window, cx| match event {
                            BucketConfigEvent::Reload { kind } => {
                                let (requests, kind, profile_id, bucket, dialog) = (
                                    requests.clone(),
                                    *kind,
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res = match kind {
                                            BucketConfigKind::Cors => requests
                                                .bucket_cors(profile_id, bucket)
                                                .await
                                                .map(InitialBucketConfig::Cors),
                                            BucketConfigKind::Lifecycle => requests
                                                .bucket_lifecycle(profile_id, bucket)
                                                .await
                                                .map(InitialBucketConfig::Lifecycle),
                                        };
                                        let _ = cx.update(|window, cx| match res {
                                            Ok(reloaded) => dialog.update(cx, |d, cx| {
                                                d.apply_reloaded(reloaded, window, cx);
                                            }),
                                            Err(err) => {
                                                dialog.update(cx, |d, cx| d.failed(err, cx))
                                            }
                                        });
                                    })
                                    .detach();
                            }
                            BucketConfigEvent::Save {
                                kind,
                                config_json,
                                expected,
                            } => {
                                let removing = config_json.is_none();
                                let (
                                    requests,
                                    kind,
                                    config_json,
                                    expected,
                                    profile_id,
                                    bucket,
                                    details,
                                ) = (
                                    requests.clone(),
                                    *kind,
                                    config_json.clone(),
                                    expected.clone(),
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    details.clone(),
                                );
                                let dialog = dialog.clone();
                                window
                                    .spawn(cx, async move |cx| {
                                        let result = match kind {
                                            BucketConfigKind::Cors => {
                                                requests
                                                    .put_bucket_cors(
                                                        profile_id,
                                                        bucket,
                                                        config_json,
                                                        expected,
                                                    )
                                                    .await
                                            }
                                            BucketConfigKind::Lifecycle => {
                                                requests
                                                    .put_bucket_lifecycle(
                                                        profile_id,
                                                        bucket,
                                                        config_json,
                                                        expected,
                                                    )
                                                    .await
                                            }
                                        };
                                        let _ = cx.update(|window, cx| match result {
                                            Ok(()) => {
                                                window.close_dialog(cx);
                                                details.update(cx, |d, cx| d.reload(cx));
                                                let key = match (kind, removing) {
                                                    (BucketConfigKind::Cors, false) => {
                                                        "bucket_config.cors_saved"
                                                    }
                                                    (BucketConfigKind::Cors, true) => {
                                                        "bucket_config.cors_removed"
                                                    }
                                                    (BucketConfigKind::Lifecycle, false) => {
                                                        "bucket_config.lifecycle_saved"
                                                    }
                                                    (BucketConfigKind::Lifecycle, true) => {
                                                        "bucket_config.lifecycle_removed"
                                                    }
                                                };
                                                Self::notify(
                                                    NotificationType::Success,
                                                    t!(key).into_owned(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                            Err(error) => dialog
                                                .update(cx, |dialog, cx| dialog.failed(error, cx)),
                                        });
                                    })
                                    .detach();
                            }
                        },
                    )
                    .detach();
                let title_key = match kind {
                    BucketConfigKind::Cors => "bucket_config.cors_title",
                    BucketConfigKind::Lifecycle => "bucket_config.lifecycle_title",
                };
                let title: SharedString = t!(title_key, name = bucket.as_str()).into_owned().into();
                let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
                window.open_dialog(cx, move |modal, _, cx| {
                    let d = dialog.read(cx);
                    let busy = d.is_busy();
                    let dirty = d.is_dirty(cx);
                    modal
                        .title(title.clone())
                        .width(width)
                        .keyboard(!busy && !dirty)
                        .overlay_closable(!busy && !dirty)
                        .close_button(!busy)
                        .on_ok(|_, _, _| false)
                        .child(dialog.clone())
                });
            });
        })
        .detach();
    }

    /// Opens the incomplete multipart uploads manager dialog for `bucket`.
    pub(super) fn show_multipart_uploads(
        &mut self,
        profile_id: String,
        bucket: String,
        initial_prefix: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let view = cx.new(|cx| {
            MultipartUploadsView::new(profile_id, bucket.clone(), initial_prefix, window, cx)
        });
        let title: SharedString = t!("mpu.title", name = bucket.as_str()).into_owned().into();
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, _| {
            modal
                .title(title.clone())
                .width(width)
                .on_ok(|_, _, _| false)
                .child(view.clone())
        });
    }

    /// Opens the cancellable storage usage analytics dialog for `bucket` / `prefix`.
    pub(super) fn show_storage_stats(
        &mut self,
        profile_id: String,
        bucket: String,
        prefix: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let view = cx.new(|cx| {
            StorageStatsView::new(profile_id, bucket.clone(), prefix.clone(), window, cx)
        });
        cx.subscribe_in(
            &view,
            window,
            |workspace, _, event: &StorageStatsEvent, window, cx| match event {
                StorageStatsEvent::RevealObject {
                    profile_id,
                    bucket,
                    key,
                } => {
                    window.close_dialog(cx);
                    let parent = key.rfind('/').map_or("", |end| &key[..=end]);
                    let loc = Location::objects(profile_id, bucket, parent);
                    let side = workspace.active;
                    workspace
                        .pane(side)
                        .clone()
                        .update(cx, |pane, cx| pane.open(loc, cx));
                }
            },
        )
        .detach();
        let scope = if prefix.is_empty() {
            bucket.clone()
        } else {
            format!("{bucket}/{prefix}")
        };
        let title: SharedString = t!("stats.title", scope = scope.as_str())
            .into_owned()
            .into();
        let width = rems(WIDE_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, _| {
            modal
                .title(title.clone())
                .width(width)
                .on_ok(|_, _, _| false)
                .child(view.clone())
        });
    }

    /// Reads and opens the bucket default server-side encryption dialog.
    pub(super) fn show_bucket_encryption(
        &mut self,
        profile_id: String,
        bucket: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            Self::notify(
                NotificationType::Error,
                t!("error.backend_stopped").into_owned(),
                window,
                cx,
            );
            return;
        };
        let details = self.details.clone();
        cx.spawn_in(window, async move |_, cx| {
            let initial = requests
                .bucket_encryption(profile_id.clone(), bucket.clone())
                .await;
            let _ = cx.update(|window, cx| {
                let initial = match initial {
                    Ok(read) => read,
                    Err(error) => {
                        let msg = t!(
                            "bucket_security.encryption_unreadable",
                            detail = brief_error(&error)
                        )
                        .into_owned();
                        Self::notify(NotificationType::Error, msg, window, cx);
                        return;
                    }
                };
                if window.has_active_dialog(cx) {
                    return;
                }
                let dialog = cx.new(|cx| BucketEncryptionDialog::new(initial, window, cx));
                let sub_dialog = dialog.clone();
                let (requests, profile_id, bucket2, details) = (
                    requests.clone(),
                    profile_id.clone(),
                    bucket.clone(),
                    details.clone(),
                );
                window
                    .subscribe(
                        &sub_dialog,
                        cx,
                        move |dialog, event: &BucketEncryptionEvent, window, cx| match event {
                            BucketEncryptionEvent::Reload => {
                                let (requests, profile_id, bucket, dialog) = (
                                    requests.clone(),
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res =
                                            requests.bucket_encryption(profile_id, bucket).await;
                                        let _ = cx.update(|window, cx| match res {
                                            Ok(read) => dialog.update(cx, |d, cx| {
                                                d.apply_reloaded(read, window, cx);
                                            }),
                                            Err(e) => dialog.update(cx, |d, cx| d.failed(e, cx)),
                                        });
                                    })
                                    .detach();
                            }
                            BucketEncryptionEvent::Save { config, expected } => {
                                let removing = config.is_none();
                                let (
                                    requests,
                                    config,
                                    expected,
                                    profile_id,
                                    bucket,
                                    details,
                                    dialog,
                                ) = (
                                    requests.clone(),
                                    config.clone(),
                                    expected.clone(),
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    details.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res = requests
                                            .put_bucket_encryption(
                                                profile_id, bucket, config, expected,
                                            )
                                            .await;
                                        let _ = cx.update(|window, cx| match res {
                                            Ok(()) => {
                                                window.close_dialog(cx);
                                                details.update(cx, |d, cx| d.reload(cx));
                                                let key = if removing {
                                                    "bucket_security.encryption_removed"
                                                } else {
                                                    "bucket_security.encryption_saved"
                                                };
                                                Self::notify(
                                                    NotificationType::Success,
                                                    t!(key).into_owned(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                            Err(e) => dialog.update(cx, |d, cx| d.failed(e, cx)),
                                        });
                                    })
                                    .detach();
                            }
                        },
                    )
                    .detach();
                let title: SharedString =
                    t!("bucket_security.encryption_title", name = bucket.as_str())
                        .into_owned()
                        .into();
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
            });
        })
        .detach();
    }

    /// Reads and opens the bucket Public Access Block dialog.
    pub(super) fn show_public_access_block(
        &mut self,
        profile_id: String,
        bucket: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            Self::notify(
                NotificationType::Error,
                t!("error.backend_stopped").into_owned(),
                window,
                cx,
            );
            return;
        };
        let details = self.details.clone();
        cx.spawn_in(window, async move |_, cx| {
            let initial = requests
                .public_access_block(profile_id.clone(), bucket.clone())
                .await;
            let _ = cx.update(|window, cx| {
                let initial = match initial {
                    Ok(read) => read,
                    Err(error) => {
                        let msg = t!(
                            "bucket_security.pab_unreadable",
                            detail = brief_error(&error)
                        )
                        .into_owned();
                        Self::notify(NotificationType::Error, msg, window, cx);
                        return;
                    }
                };
                if window.has_active_dialog(cx) {
                    return;
                }
                let dialog = cx.new(|cx| PublicAccessBlockDialog::new(initial, window, cx));
                let sub_dialog = dialog.clone();
                let (requests, profile_id, bucket2, details) = (
                    requests.clone(),
                    profile_id.clone(),
                    bucket.clone(),
                    details.clone(),
                );
                window
                    .subscribe(
                        &sub_dialog,
                        cx,
                        move |dialog, event: &PublicAccessBlockEvent, window, cx| match event {
                            PublicAccessBlockEvent::Reload => {
                                let (requests, profile_id, bucket, dialog) = (
                                    requests.clone(),
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res =
                                            requests.public_access_block(profile_id, bucket).await;
                                        let _ = cx.update(|window, cx| match res {
                                            Ok(read) => dialog.update(cx, |d, cx| {
                                                d.apply_reloaded(read, window, cx);
                                            }),
                                            Err(e) => dialog.update(cx, |d, cx| d.failed(e, cx)),
                                        });
                                    })
                                    .detach();
                            }
                            PublicAccessBlockEvent::Save {
                                config,
                                expected,
                                confirm_relaxation,
                            } => {
                                let removing = config.is_none();
                                let (
                                    requests,
                                    config,
                                    expected,
                                    confirm_relaxation,
                                    profile_id,
                                    bucket,
                                    details,
                                    dialog,
                                ) = (
                                    requests.clone(),
                                    *config,
                                    expected.clone(),
                                    *confirm_relaxation,
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    details.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res = requests
                                            .put_public_access_block(
                                                profile_id,
                                                bucket,
                                                config,
                                                expected,
                                                confirm_relaxation,
                                            )
                                            .await;
                                        let _ = cx.update(|window, cx| match res {
                                            Ok(()) => {
                                                window.close_dialog(cx);
                                                details.update(cx, |d, cx| d.reload(cx));
                                                let key = if removing {
                                                    "bucket_security.pab_removed"
                                                } else {
                                                    "bucket_security.pab_saved"
                                                };
                                                Self::notify(
                                                    NotificationType::Success,
                                                    t!(key).into_owned(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                            Err(e) => dialog.update(cx, |d, cx| d.failed(e, cx)),
                                        });
                                    })
                                    .detach();
                            }
                        },
                    )
                    .detach();
                let title: SharedString = t!("bucket_security.pab_title", name = bucket.as_str())
                    .into_owned()
                    .into();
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
            });
        })
        .detach();
    }

    /// Reads and opens the bucket Object Lock configuration dialog.
    pub(super) fn show_bucket_object_lock(
        &mut self,
        profile_id: String,
        bucket: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            Self::notify(
                NotificationType::Error,
                t!("error.backend_stopped").into_owned(),
                window,
                cx,
            );
            return;
        };
        let details = self.details.clone();
        cx.spawn_in(window, async move |_, cx| {
            let initial = requests
                .bucket_object_lock(profile_id.clone(), bucket.clone())
                .await;
            let _ = cx.update(|window, cx| {
                let initial = match initial {
                    Ok(read) => read,
                    Err(error) => {
                        let msg = t!(
                            "bucket_security.lock_unreadable",
                            detail = brief_error(&error)
                        )
                        .into_owned();
                        Self::notify(NotificationType::Error, msg, window, cx);
                        return;
                    }
                };
                if window.has_active_dialog(cx) {
                    return;
                }
                let dialog = cx.new(|cx| BucketObjectLockDialog::new(initial, window, cx));
                let sub_dialog = dialog.clone();
                let (requests, profile_id, bucket2, details) = (
                    requests.clone(),
                    profile_id.clone(),
                    bucket.clone(),
                    details.clone(),
                );
                window
                    .subscribe(
                        &sub_dialog,
                        cx,
                        move |dialog, event: &BucketObjectLockEvent, window, cx| match event {
                            BucketObjectLockEvent::Reload => {
                                let (requests, profile_id, bucket, dialog) = (
                                    requests.clone(),
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res =
                                            requests.bucket_object_lock(profile_id, bucket).await;
                                        let _ = cx.update(|window, cx| match res {
                                            Ok(read) => dialog.update(cx, |d, cx| {
                                                d.apply_reloaded(read, window, cx);
                                            }),
                                            Err(e) => dialog.update(cx, |d, cx| d.failed(e, cx)),
                                        });
                                    })
                                    .detach();
                            }
                            BucketObjectLockEvent::Save {
                                config,
                                expected,
                                confirm_irreversible,
                                confirm_relaxation,
                            } => {
                                let (
                                    requests,
                                    config,
                                    expected,
                                    irrev,
                                    relax,
                                    profile_id,
                                    bucket,
                                    details,
                                    dialog,
                                ) = (
                                    requests.clone(),
                                    config.clone(),
                                    expected.clone(),
                                    *confirm_irreversible,
                                    *confirm_relaxation,
                                    profile_id.clone(),
                                    bucket2.clone(),
                                    details.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res = requests
                                            .put_bucket_object_lock(
                                                profile_id, bucket, config, expected, irrev, relax,
                                            )
                                            .await;
                                        let _ = cx.update(|window, cx| match res {
                                            Ok(()) => {
                                                window.close_dialog(cx);
                                                details.update(cx, |d, cx| d.reload(cx));
                                                Self::notify(
                                                    NotificationType::Success,
                                                    t!("bucket_security.lock_saved").into_owned(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                            Err(e) => dialog.update(cx, |d, cx| d.failed(e, cx)),
                                        });
                                    })
                                    .detach();
                            }
                        },
                    )
                    .detach();
                let title: SharedString = t!("bucket_security.lock_title", name = bucket.as_str())
                    .into_owned()
                    .into();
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
            });
        })
        .detach();
    }

    /// Reads an object version's Retention & Legal Hold and opens [`ObjectLockDialog`].
    pub(super) fn show_object_lock(
        &mut self,
        object: ObjectRef,
        version_id: String,
        expected_etag: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            Self::notify(
                NotificationType::Error,
                t!("error.backend_stopped").into_owned(),
                window,
                cx,
            );
            return;
        };
        let details = self.details.clone();
        cx.spawn_in(window, async move |_, cx| {
            let ret_res = requests
                .object_retention(
                    object.clone(),
                    Some(version_id.clone()),
                    expected_etag.clone(),
                )
                .await;
            let lh_res = requests
                .object_legal_hold(
                    object.clone(),
                    Some(version_id.clone()),
                    expected_etag.clone(),
                )
                .await;
            let _ = cx.update(|window, cx| {
                let initial = match (ret_res, lh_res) {
                    (Ok(retention), Ok(legal_hold)) => InitialObjectLockState {
                        retention,
                        legal_hold,
                    },
                    (Err(e), _) | (_, Err(e)) => {
                        let msg = t!(
                            "bucket_security.obj_lock_unreadable",
                            detail = brief_error(&e)
                        )
                        .into_owned();
                        Self::notify(NotificationType::Error, msg, window, cx);
                        return;
                    }
                };
                if window.has_active_dialog(cx) {
                    return;
                }
                let dialog = cx.new(|cx| ObjectLockDialog::new(initial, window, cx));
                let sub_dialog = dialog.clone();
                let display_name = object
                    .key
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&object.key)
                    .to_string();
                let (requests, obj_sub, vid_sub, details) = (
                    requests.clone(),
                    object.clone(),
                    version_id.clone(),
                    details.clone(),
                );
                window
                    .subscribe(
                        &sub_dialog,
                        cx,
                        move |dialog, event: &ObjectLockDialogEvent, window, cx| match event {
                            ObjectLockDialogEvent::Reload => {
                                let (requests, obj, vid, dialog) = (
                                    requests.clone(),
                                    obj_sub.clone(),
                                    vid_sub.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let r1 = requests
                                            .object_retention(
                                                obj.clone(),
                                                Some(vid.clone()),
                                                None,
                                            )
                                            .await;
                                        let r2 = requests
                                            .object_legal_hold(obj, Some(vid), None)
                                            .await;
                                        let _ = cx.update(|window, cx| match (r1, r2) {
                                            (Ok(retention), Ok(legal_hold)) => {
                                                dialog.update(cx, |d, cx| {
                                                    d.apply_reloaded(
                                                        InitialObjectLockState {
                                                            retention,
                                                            legal_hold,
                                                        },
                                                        window,
                                                        cx,
                                                    );
                                                })
                                            }
                                            (Err(e), _) | (_, Err(e)) => {
                                                dialog.update(cx, |d, cx| d.reload_failed(e, cx))
                                            }
                                        });
                                    })
                                    .detach();
                            }
                            ObjectLockDialogEvent::SaveRetention {
                                version_id,
                                update,
                                expected,
                                confirm_compliance_irreversible,
                                bypass_governance_retention,
                            } => {
                                let clearing = matches!(
                                    update,
                                    supas3_core::commands::bucket_config::ObjectRetentionUpdate::Clear
                                );
                                let (requests, obj, vid, update, expected, comp, bypass, details, dialog) = (
                                    requests.clone(),
                                    obj_sub.clone(),
                                    version_id.clone(),
                                    update.clone(),
                                    expected.clone(),
                                    *confirm_compliance_irreversible,
                                    *bypass_governance_retention,
                                    details.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res = requests
                                            .put_object_retention(
                                                obj.clone(),
                                                Some(vid.clone()),
                                                None,
                                                update,
                                                expected,
                                                comp,
                                                bypass,
                                            )
                                            .await;
                                        match res {
                                            Ok(()) => {
                                                let r1 = requests
                                                    .object_retention(
                                                        obj.clone(),
                                                        Some(vid.clone()),
                                                        None,
                                                    )
                                                    .await;
                                                let r2 = requests
                                                    .object_legal_hold(
                                                        obj,
                                                        Some(vid),
                                                        None,
                                                    )
                                                    .await;
                                                let _ = cx.update(|window, cx| {
                                                    details.update(cx, |d, cx| d.reload(cx));
                                                    if let (Ok(retention), Ok(legal_hold)) =
                                                        (r1, r2)
                                                    {
                                                        dialog.update(cx, |d, cx| {
                                                            d.retention_saved(
                                                                InitialObjectLockState {
                                                                    retention,
                                                                    legal_hold,
                                                                },
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    } else {
                                                        window.close_dialog(cx);
                                                    }
                                                    let key = if clearing {
                                                        "bucket_security.obj_retention_cleared"
                                                    } else {
                                                        "bucket_security.obj_retention_saved"
                                                    };
                                                    Self::notify(
                                                        NotificationType::Success,
                                                        t!(key).into_owned(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }
                                            Err(e) => {
                                                let _ = cx.update(|_, cx| {
                                                    dialog.update(cx, |d, cx| {
                                                        d.retention_failed(e, cx)
                                                    });
                                                });
                                            }
                                        }
                                    })
                                    .detach();
                            }
                            ObjectLockDialogEvent::SaveLegalHold {
                                version_id,
                                enabled,
                                expected,
                            } => {
                                let (requests, obj, vid, enabled, expected, details, dialog) = (
                                    requests.clone(),
                                    obj_sub.clone(),
                                    version_id.clone(),
                                    *enabled,
                                    expected.clone(),
                                    details.clone(),
                                    dialog.clone(),
                                );
                                window
                                    .spawn(cx, async move |cx| {
                                        let res = requests
                                            .put_object_legal_hold(
                                                obj.clone(),
                                                Some(vid.clone()),
                                                None,
                                                enabled,
                                                expected,
                                            )
                                            .await;
                                        match res {
                                            Ok(()) => {
                                                let r1 = requests
                                                    .object_retention(
                                                        obj.clone(),
                                                        Some(vid.clone()),
                                                        None,
                                                    )
                                                    .await;
                                                let r2 = requests
                                                    .object_legal_hold(
                                                        obj,
                                                        Some(vid),
                                                        None,
                                                    )
                                                    .await;
                                                let _ = cx.update(|window, cx| {
                                                    details.update(cx, |d, cx| d.reload(cx));
                                                    if let (Ok(retention), Ok(legal_hold)) =
                                                        (r1, r2)
                                                    {
                                                        dialog.update(cx, |d, cx| {
                                                            d.legal_hold_saved(
                                                                InitialObjectLockState {
                                                                    retention,
                                                                    legal_hold,
                                                                },
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    } else {
                                                        window.close_dialog(cx);
                                                    }
                                                    Self::notify(
                                                        NotificationType::Success,
                                                        t!("bucket_security.obj_legal_hold_saved")
                                                            .into_owned(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }
                                            Err(e) => {
                                                let _ = cx.update(|_, cx| {
                                                    dialog.update(cx, |d, cx| {
                                                        d.legal_hold_failed(e, cx)
                                                    });
                                                });
                                            }
                                        }
                                    })
                                    .detach();
                            }
                        },
                    )
                    .detach();
                let title: SharedString =
                    t!("bucket_security.obj_lock_title", name = display_name.as_str())
                        .into_owned()
                        .into();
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
            });
        })
        .detach();
    }
}
