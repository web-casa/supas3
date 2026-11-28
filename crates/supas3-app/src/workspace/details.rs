// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Workspace, FORM_WIDTH, WIDE_WIDTH};
use crate::app_jobs::{AppJobs, JobLabel};
use crate::app_state::AppBackend;
use crate::backend::Requests;
use crate::connection::Service;
use crate::content_type_view::{ContentTypeDialog, ContentTypeEvent};
use crate::details_view::{ConnectionInfo, DetailsEvent};
use crate::entries_table::DraggedEntries;
use crate::folder_access::FOLDER_ACCESS_LIMIT;
use crate::listing::Entry;
use crate::location::Location;
use crate::metadata_view::{MetadataDialog, MetadataEvent};
use crate::object_actions::{access_of, brief_error, Access, Grant, ObjectRef};
use crate::tasks::TaskKind;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::operations::SeenProperties;

impl Workspace {
    /// Says what this application is, which version, and under what terms.
    /// The connection behind a location, as the details panel shows it.
    fn connection_info(&self, location: &Location, cx: &App) -> Option<ConnectionInfo> {
        let profile = self
            .connections
            .read(cx)
            .get(location.profile_id()?)?
            .clone();
        let endpoint = match &profile.credential_type {
            supas3_core::credentials::CredentialType::CustomEndpoint { endpoint_url, .. } => {
                Some(endpoint_url.clone())
            }
            _ => None,
        };
        Some(ConnectionInfo {
            idrive_e2: profile.compat.provider == supas3_core::credentials::Provider::IdriveE2,
            name: profile.name,
            endpoint,
            region: profile.region,
        })
    }

    /// Shows what the active pane has selected in the details panel, when
    /// the panel is open.
    pub(super) fn refresh_details(&mut self, cx: &mut Context<Self>) {
        if !self.settings.details_open {
            return;
        }
        let (source, subject) = self.pane(self.active).read(cx).details_subject(cx);
        let connection = self.connection_info(&source, cx);
        self.details.update(cx, |details, cx| {
            details.show(source, subject, connection, cx);
        });
    }

    /// Opens the details panel on one row.
    pub(super) fn show_details_of(
        &mut self,
        source: &Location,
        entry: &Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.details_open {
            self.store_settings(|settings| settings.details_open = true, window, cx);
        }
        let subject = crate::details::subject(source, std::slice::from_ref(entry), 0);
        let connection = self.connection_info(source, cx);
        let source = source.clone();
        self.details.update(cx, |details, cx| {
            details.show(source, subject, connection, cx);
        });
    }

    /// Shows or hides the details panel.
    pub fn toggle_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.details_open {
            self.close_details(window, cx);
            return;
        }
        self.store_settings(|settings| settings.details_open = true, window, cx);
        self.refresh_details(cx);
    }

    /// Closes the details panel. The keyboard, if it was there, goes back to
    /// the active pane rather than stay with a panel no longer shown.
    fn close_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self
            .details
            .read(cx)
            .focus_handle()
            .contains_focused(window, cx);
        self.store_settings(|settings| settings.details_open = false, window, cx);
        if had_focus {
            let side = self.active;
            self.pane(side)
                .clone()
                .update(cx, |pane, cx| pane.focus(window, cx));
        }
    }

    pub(super) fn on_details_event(
        &mut self,
        event: &DetailsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            DetailsEvent::Close => self.close_details(window, cx),
            DetailsEvent::Row(action, source, entry) => {
                self.show_file(*action, source, entry, window, cx);
            }
            DetailsEvent::Download(source, entry) => {
                self.download(source.clone(), entry.clone(), window, cx);
            }
            DetailsEvent::FolderAccess {
                profile_id,
                bucket,
                prefix,
                to,
            } => {
                let (profile_id, bucket, prefix) =
                    (profile_id.clone(), bucket.clone(), prefix.clone());
                self.confirm_folder_access(profile_id, bucket, prefix, *to, window, cx);
            }
            DetailsEvent::SetVersioning {
                profile_id,
                bucket,
                enabled,
            } => {
                let (profile_id, bucket) = (profile_id.clone(), bucket.clone());
                self.confirm_versioning(profile_id, bucket, *enabled, window, cx);
            }
            DetailsEvent::EditPolicy { profile_id, bucket } => {
                self.show_policy(profile_id.clone(), bucket.clone(), window, cx);
            }
            DetailsEvent::EditMetadata { object, seen } => {
                self.show_metadata(object.clone(), seen.clone(), window, cx);
            }
            DetailsEvent::CopyAddress(source, entry) => {
                let rows = DraggedEntries {
                    source: source.clone(),
                    entries: std::rc::Rc::new(vec![entry.clone()]),
                };
                self.copy_addresses(rows, false, window, cx);
            }
            DetailsEvent::ChangeContentType {
                object,
                name,
                current,
                etag,
            } => {
                let (object, etag) = (object.clone(), etag.clone());
                self.show_content_type(object, name, current.clone(), etag, window, cx);
            }
            DetailsEvent::ChangeAccess {
                object,
                to,
                current,
                etag,
            } => {
                let (object, etag) = (object.clone(), etag.clone());
                self.confirm_access(object, *to, *current, etag, window, cx);
            }
        }
    }

    /// An object was changed from the details panel: shows it anew, and
    /// the listings of its folder.
    fn object_changed(&mut self, object: &ObjectRef, cx: &mut Context<Self>) {
        self.details.update(cx, |details, cx| details.reload(cx));
        let prefix = object.key.rfind('/').map_or("", |end| &object.key[..=end]);
        let folder = Location::objects(&object.profile_id, &object.bucket, prefix);
        for pane in [self.left.clone(), self.right.clone()] {
            pane.update(cx, |pane, cx| {
                pane.location_changed(Some(&folder), false, cx)
            });
        }
    }

    /// Asks for a new Content-Type and changes it, only on the content
    /// the panel showed.
    fn show_content_type(
        &mut self,
        object: ObjectRef,
        name: &str,
        current: Option<String>,
        etag: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dialog = cx.new(|cx| ContentTypeDialog::new(name, current, window, cx));
        cx.subscribe_in(&dialog, window, move |_, dialog, event, window, cx| {
            let ContentTypeEvent::Submitted(content_type) = event;
            let Some(requests) = AppBackend::requests(cx) else {
                let message = t!("error.backend_stopped").into_owned();
                dialog.update(cx, |dialog, cx| dialog.failed(message, cx));
                return;
            };
            let (dialog, object, content_type, etag) = (
                dialog.clone(),
                object.clone(),
                content_type.clone(),
                etag.clone(),
            );
            cx.spawn_in(window, async move |workspace, cx| {
                let result = requests
                    .set_content_type(object.clone(), content_type, etag)
                    .await
                    .map_err(|error| {
                        // The two refusals made before anything is written.
                        if error.contains("changed since it was shown") {
                            t!("content_type.changed").into_owned()
                        } else if error.contains("only for objects up to 5 GiB") {
                            t!("properties.too_large").into_owned()
                        } else {
                            error
                        }
                    });
                let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                    Ok(()) => {
                        window.close_dialog(cx);
                        workspace.object_changed(&object, cx);
                    }
                    Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                });
            })
            .detach();
        })
        .detach();
        let title: SharedString = t!("content_type.title", name = name).into_owned().into();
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

    /// Lists the objects under a folder, then asks whether to give each the
    /// ACL `to`, saying how many there are and what it means.
    fn confirm_folder_access(
        &mut self,
        profile_id: String,
        bucket: String,
        prefix: String,
        to: Access,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let Some(identity) = self
            .connections
            .read(cx)
            .get(&profile_id)
            .map(|profile| profile.cache_identity())
        else {
            return;
        };
        let on_oss = self
            .connections
            .read(cx)
            .get(&profile_id)
            .is_some_and(|profile| Service::of(profile) == Service::Oss);
        cx.spawn_in(window, async move |workspace, cx| {
            let mut listed = requests
                .list_keys(profile_id.clone(), bucket.clone(), prefix.clone())
                .await;
            // The first object tells whether the service lets ACLs be read
            // and changed here at all.
            if let Some(first) = listed.as_ref().ok().and_then(|keys| keys.first()) {
                let object = ObjectRef {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                    key: first.key.clone(),
                };
                match requests.object_permissions(object).await {
                    Ok(permissions) if permissions.status == "available" => {}
                    Ok(permissions) => {
                        let key = match permissions.status.as_str() {
                            "unsupported" => "access.unsupported",
                            "access_denied" => "access.denied",
                            _ => "access.unknown",
                        };
                        listed = Err(t!(key).into_owned());
                    }
                    Err(error) => listed = Err(error),
                }
            }
            let _ = workspace.update_in(cx, |_, window, cx| {
                let keys: Vec<String> = match listed {
                    Ok(keys) => keys.into_iter().map(|listed| listed.key).collect(),
                    Err(error) => {
                        let message =
                            t!("access.failed", detail = brief_error(&error)).into_owned();
                        Self::notify(NotificationType::Error, message, window, cx);
                        return;
                    }
                };
                if keys.is_empty() || keys.len() > FOLDER_ACCESS_LIMIT {
                    let message = if keys.is_empty() {
                        t!("folder_access.empty").into_owned()
                    } else {
                        t!(
                            "folder_access.too_many",
                            count = keys.len(),
                            limit = FOLDER_ACCESS_LIMIT
                        )
                        .into_owned()
                    };
                    Self::notify(NotificationType::Info, message, window, cx);
                    return;
                }
                let address = format!("s3://{bucket}/{prefix}");
                let mut lines = vec![
                    t!("folder_access.count", count = keys.len()).into_owned(),
                    t!(if to == Access::PublicRead {
                        "access.public_body"
                    } else {
                        "access.private_body"
                    })
                    .into_owned(),
                    t!("folder_access.replaced").into_owned(),
                ];
                if on_oss {
                    lines.push(t!("access.inherit_note").into_owned());
                }
                lines.dedup();
                let (title, confirm): (SharedString, SharedString) = match to {
                    Access::PublicRead => (
                        t!("folder_access.public_title").into_owned().into(),
                        t!("access.make_public").into_owned().into(),
                    ),
                    _ => (
                        t!("folder_access.private_title").into_owned().into(),
                        t!("access.make_private").into_owned().into(),
                    ),
                };
                let this = cx.weak_entity();
                window.open_alert_dialog(cx, move |alert, _, cx| {
                    let muted = cx.theme().muted_foreground;
                    let (this, keys, identity) = (this.clone(), keys.clone(), identity.clone());
                    let (profile_id, bucket, prefix) =
                        (profile_id.clone(), bucket.clone(), prefix.clone());
                    alert
                        .title(title.clone())
                        // Enter does not change who may read data.
                        .on_ok(|_, _, _| false)
                        .child(
                            v_flex()
                                .gap_2()
                                .child(div().text_xs().text_color(muted).child(address.clone()))
                                .children(
                                    lines.iter().map(|line| div().text_sm().child(line.clone())),
                                ),
                        )
                        .footer(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(
                                    Button::new("cancel-folder-access")
                                        .outline()
                                        .label(t!("action.cancel").into_owned())
                                        .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    Button::new("confirm-folder-access")
                                        .when(to == Access::PublicRead, |this| this.danger())
                                        .label(confirm.clone())
                                        .on_click(move |_, window, cx| {
                                            window.close_dialog(cx);
                                            let job = (
                                                profile_id.clone(),
                                                bucket.clone(),
                                                prefix.clone(),
                                                keys.clone(),
                                                identity.clone(),
                                            );
                                            let _ = this.update(cx, |workspace, cx| {
                                                workspace.start_folder_access(job, to, window, cx);
                                            });
                                        }),
                                ),
                        )
                });
            });
        })
        .detach();
    }

    /// Gives each listed object the ACL `to`, as a job of the task center.
    fn start_folder_access(
        &mut self,
        (profile_id, bucket, prefix, keys, identity): (String, String, String, Vec<String>, String),
        to: Access,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let label = JobLabel {
            kind: TaskKind::Access,
            name: prefix
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string(),
            source: format!("s3://{bucket}/{prefix}"),
            target: match to {
                Access::PublicRead => t!("access.make_public").into_owned(),
                _ => t!("access.make_private").into_owned(),
            },
        };
        let total = keys.len() as u64;
        cx.global::<AppJobs>().start(label, total, move |job| {
            struct Storage<'a> {
                requests: &'a Requests,
                profile_id: String,
                bucket: String,
                to: Access,
            }
            impl crate::folder_access::AccessBackend for Storage<'_> {
                fn set(&self, key: &str) -> Result<(), String> {
                    let object = ObjectRef {
                        profile_id: self.profile_id.clone(),
                        bucket: self.bucket.clone(),
                        key: key.to_string(),
                    };
                    self.requests
                        .wait(self.requests.set_object_access(object, self.to))
                }
                fn identity(&self) -> Option<String> {
                    self.requests
                        .wait(
                            self.requests
                                .profile_cache_identity(self.profile_id.clone()),
                        )
                        .ok()
                        .flatten()
                }
            }
            let storage = Storage {
                requests: &requests,
                profile_id,
                bucket,
                to,
            };
            let report = crate::folder_access::run(&keys, &identity, &storage, job);
            crate::folder_access::outcome(&report, job.cancelled(), |report| {
                t!(
                    if report.connection_changed {
                        "folder_access.stopped"
                    } else {
                        "folder_access.summary"
                    },
                    changed = report.changed,
                    failed = report.failed,
                    left = report.left,
                    error = report
                        .first_error
                        .as_deref()
                        .map(brief_error)
                        .unwrap_or_default()
                )
                .into_owned()
            })
        });
        Self::notify(
            NotificationType::Info,
            t!("folder_access.started").into_owned(),
            window,
            cx,
        );
    }

    /// Edits an object's user metadata, only on the properties the panel
    /// showed.
    fn show_metadata(
        &mut self,
        object: ObjectRef,
        seen: SeenProperties,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idrive_e2 = self
            .connections
            .read(cx)
            .get(&object.profile_id)
            .is_some_and(|profile| {
                profile.compat.provider == supas3_core::credentials::Provider::IdriveE2
            });
        let original = seen.metadata.clone();
        let dialog = cx.new(|cx| MetadataDialog::new(original, idrive_e2, window, cx));
        let name = object
            .key
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        cx.subscribe_in(&dialog, window, move |_, dialog, event, window, cx| {
            let MetadataEvent::Submitted(metadata) = event;
            let Some(requests) = AppBackend::requests(cx) else {
                let message = t!("error.backend_stopped").into_owned();
                dialog.update(cx, |dialog, cx| dialog.failed(message, cx));
                return;
            };
            let (dialog, object, metadata, seen) = (
                dialog.clone(),
                object.clone(),
                metadata.clone(),
                seen.clone(),
            );
            cx.spawn_in(window, async move |workspace, cx| {
                let result = requests
                    .set_metadata(object.clone(), metadata, seen)
                    .await
                    .map_err(|error| {
                        // The refusals made before anything is written.
                        if error.contains("changed since") {
                            t!("metadata.changed").into_owned()
                        } else if error.contains("only for objects up to 5 GiB") {
                            t!("properties.too_large").into_owned()
                        } else {
                            error
                        }
                    });
                let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                    Ok(()) => {
                        window.close_dialog(cx);
                        workspace.object_changed(&object, cx);
                    }
                    Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                });
            })
            .detach();
        })
        .detach();
        let title: SharedString = t!("metadata.title", name = name).into_owned().into();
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

    /// Confirms giving an object a new ACL, saying what it means, then
    /// makes the change.
    fn confirm_access(
        &mut self,
        object: ObjectRef,
        to: Access,
        current: Access,
        etag: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = cx.weak_entity();
        let name = object
            .key
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();
        let (title, confirm) = match to {
            Access::PublicRead => (
                t!("access.public_title", name = name),
                t!("access.make_public"),
            ),
            _ => (
                t!("access.private_title", name = name),
                t!("access.make_private"),
            ),
        };
        // Only Alibaba Cloud OSS has objects follow their bucket's ACL.
        let on_oss = self
            .connections
            .read(cx)
            .get(&object.profile_id)
            .is_some_and(|profile| Service::of(profile) == Service::Oss);
        let mut lines = vec![t!(if to == Access::PublicRead {
            "access.public_body"
        } else {
            "access.private_body"
        })
        .into_owned()];
        if current == Access::Custom {
            lines.push(t!("access.custom_replaced").into_owned());
        }
        if on_oss {
            lines.push(t!("access.inherit_note").into_owned());
        }
        let (title, confirm): (SharedString, SharedString) =
            (title.into_owned().into(), confirm.into_owned().into());
        let address = object.display();
        window.open_alert_dialog(cx, move |alert, _, cx| {
            let (workspace, object, etag) = (workspace.clone(), object.clone(), etag.clone());
            let muted = cx.theme().muted_foreground;
            alert
                .title(title.clone())
                // Enter does not change who may read data.
                .on_ok(|_, _, _| false)
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_xs().text_color(muted).child(address.clone()))
                        .children(lines.iter().map(|line| div().text_sm().child(line.clone()))),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-access")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-access")
                                .when(to == Access::PublicRead, |this| this.danger())
                                .label(confirm.clone())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let (object, etag) = (object.clone(), etag.clone());
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.set_access(object, to, current, etag, window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    /// Gives an object a new ACL, if it still has the ACL and the content
    /// the panel showed. The check and the change are separate requests.
    fn set_access(
        &mut self,
        object: ObjectRef,
        to: Access,
        current: Access,
        etag: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        let custom_endpoint = self
            .connections
            .read(cx)
            .get(&object.profile_id)
            .is_some_and(|profile| Service::of(profile) != Service::Aws);
        self.details
            .update(cx, |details, cx| details.access_changing(cx));
        cx.spawn_in(window, async move |workspace, cx| {
            let result = async {
                let now = requests.object_permissions(object.clone()).await?;
                let grants: Vec<Grant> = now
                    .grants
                    .iter()
                    .map(|grant| Grant {
                        grantee_type: grant.grantee_type.as_deref(),
                        id: grant.id.as_deref(),
                        uri: grant.uri.as_deref(),
                        permission: grant.permission.as_deref(),
                    })
                    .collect();
                if access_of(now.owner_id.as_deref(), &grants, custom_endpoint) != current {
                    return Err(t!("access.changed_meanwhile").into_owned());
                }
                if let Some(etag) = etag {
                    let shown = requests.object_properties(object.clone()).await?.e_tag;
                    if shown.as_deref() != Some(etag.as_str()) {
                        return Err(t!("access.object_changed").into_owned());
                    }
                }
                requests.set_object_access(object.clone(), to).await
            }
            .await;
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                if let Err(error) = result {
                    let message = t!("access.failed", detail = brief_error(&error)).into_owned();
                    Self::notify(NotificationType::Error, message, window, cx);
                }
                workspace.object_changed(&object, cx);
            });
        })
        .detach();
    }
}
