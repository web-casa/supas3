// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Side, Workspace, FORM_WIDTH, WIDE_WIDTH};
use crate::app_state::AppBackend;
use crate::bucket_config_view::{
    BucketConfigDialog, BucketConfigEvent, BucketConfigKind, InitialBucketConfig,
};
use crate::bucket_views::{BucketEvent, CreateBucketDialog, DeleteBucketDialog, PolicyDialog};
use crate::connection::Service;
use crate::location::Location;
use crate::object_actions::{brief_error, FileRef};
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
                let BucketEvent::Create(name, region) = event else {
                    return;
                };
                let Some(requests) = AppBackend::requests(cx) else {
                    return;
                };
                let (dialog, name, region, profile_id) = (
                    dialog.clone(),
                    name.clone(),
                    region.clone(),
                    profile_id.clone(),
                );
                let _ = workspace;
                cx.spawn_in(window, async move |workspace, cx| {
                    let result = requests
                        .create_bucket(profile_id.clone(), name.clone(), region)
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
                let (profile_id, bucket2) = (profile_id.clone(), bucket.clone());
                window
                    .subscribe(
                        &subscription_dialog,
                        cx,
                        move |dialog, event: &BucketEvent, window, cx| {
                            let BucketEvent::SavePolicy(policy) = event else {
                                return;
                            };
                            let expected = dialog.read(cx).original();
                            let (requests, policy, profile_id, bucket) = (
                                requests.clone(),
                                policy.clone(),
                                profile_id.clone(),
                                bucket2.clone(),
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
                let (profile_id, bucket2) = (profile_id.clone(), bucket.clone());
                window
                    .subscribe(
                        &subscription_dialog,
                        cx,
                        move |dialog, event: &BucketConfigEvent, window, cx| {
                            let BucketConfigEvent::Save {
                                kind,
                                config_json,
                                expected,
                            } = event;
                            let removing = config_json.is_none();
                            let (requests, kind, config_json, expected, profile_id, bucket) = (
                                requests.clone(),
                                *kind,
                                config_json.clone(),
                                expected.clone(),
                                profile_id.clone(),
                                bucket2.clone(),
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
                                        Err(error) => {
                                            dialog.update(cx, |dialog, cx| dialog.failed(error, cx))
                                        }
                                    });
                                })
                                .detach();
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
