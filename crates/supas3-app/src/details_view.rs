// SPDX-License-Identifier: AGPL-3.0-or-later
//! The details panel beside the panes: what the active pane's selection is,
//! and for an object what the service reports about it.

use crate::app_state::AppBackend;
use crate::details::Subject;
use crate::entries_table::RowAction;
use crate::error_details::ErrorDetails;
use crate::listing::{format_modified, format_size, Entry};
use crate::location::Location;
use crate::object_actions::{access_of, brief_error, Access, Grant, ObjectRef, CONTENT_TYPE_LIMIT};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::time::Duration;
use supas3_core::commands::bucket_admin::Versioning;
use supas3_core::commands::operations::{
    classify_archive_state_now, ArchiveState, ObjectMetadata, ObjectPermissions, ObjectTag,
    ObjectTags, SeenProperties,
};

/// How long the selection must stay on an object before it is asked about,
/// so moving through a list does not send a request per row.
const SETTLE: Duration = Duration::from_millis(300);

/// A connection as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub name: String,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub provider: supas3_core::credentials::Provider,
    /// IDrive e2: its default ACL has an owner without an ID, and it
    /// refuses changes to object ACLs.
    pub idrive_e2: bool,
}

#[derive(Clone)]
pub enum DetailsEvent {
    Close,
    /// Do this with the row, read from the location.
    Row(RowAction, Location, Entry),
    /// Download the row, read from the location.
    Download(Location, Entry),
    /// Put the row's address on the clipboard.
    CopyAddress(Location, Entry),
    /// Change the Content-Type of the object, which has the ETag.
    ChangeContentType {
        object: ObjectRef,
        name: String,
        current: Option<String>,
        etag: String,
    },
    /// Turn a bucket's versioning on, or pause it.
    SetVersioning {
        profile_id: String,
        bucket: String,
        enabled: bool,
    },
    /// Show and edit a bucket's policy.
    EditPolicy {
        profile_id: String,
        bucket: String,
    },
    /// Show and edit a bucket's CORS configuration.
    EditCors {
        profile_id: String,
        bucket: String,
    },
    /// Show and edit a bucket's Lifecycle configuration.
    EditLifecycle {
        profile_id: String,
        bucket: String,
    },
    /// Give every object under a folder this ACL.
    FolderAccess {
        profile_id: String,
        bucket: String,
        prefix: String,
        to: Access,
    },
    /// Edit the object's user metadata, which has the properties `seen`.
    EditMetadata {
        object: ObjectRef,
        seen: SeenProperties,
    },
    /// Change the object's storage class in place.
    ChangeStorageClass {
        object: ObjectRef,
        name: String,
        seen: SeenProperties,
    },
    /// Edit the object's S3 tags, pinning `version_id` when versioned.
    EditTags {
        object: ObjectRef,
        tags: Vec<ObjectTag>,
        version_id: Option<String>,
    },
    /// Generate presigned links for multiple explicitly selected objects.
    ShareMany {
        objects: Vec<ObjectRef>,
        skipped_folders: usize,
    },
    /// Batch edit tags or properties across explicitly selected objects.
    BatchProperties {
        objects: Vec<ObjectRef>,
        skipped_folders: usize,
    },
    /// Give the object this ACL; it now reads as `current`, and has the
    /// ETag, if one was read.
    ChangeAccess {
        object: ObjectRef,
        to: Access,
        current: Access,
        etag: Option<String>,
    },
    /// Initiate or extend an archive restore (`RestoreObject`).
    RestoreArchive {
        object: ObjectRef,
        version_id: Option<String>,
        storage_class: Option<String>,
        archive_status: Option<String>,
        extending: bool,
    },
    /// Open the incomplete multipart uploads manager for `bucket`.
    OpenMultipartUploads {
        profile_id: String,
        bucket: String,
        prefix: Option<String>,
    },
    /// Open storage usage analytics for `bucket` (optionally scoped to `prefix`).
    OpenStorageStats {
        profile_id: String,
        bucket: String,
        prefix: String,
    },
    /// Show and edit a bucket's default server-side encryption.
    EditEncryption {
        profile_id: String,
        bucket: String,
    },
    /// Show and edit a bucket's Public Access Block guardrails.
    EditPublicAccessBlock {
        profile_id: String,
        bucket: String,
    },
    /// Show and edit a bucket's Object Lock configuration.
    EditBucketObjectLock {
        profile_id: String,
        bucket: String,
    },
    /// Inspect and update an object version's WORM Retention & Legal Hold.
    ManageObjectLock {
        object: ObjectRef,
        version_id: String,
        expected_etag: Option<String>,
    },
}

/// An object's ACL as read for the panel.
enum Permissions {
    None,
    Loading,
    Loaded {
        status: String,
        message: Option<String>,
        access: Access,
    },
    Failed(String),
}

impl Permissions {
    fn from(permissions: ObjectPermissions, custom_endpoint: bool) -> Self {
        let grants: Vec<Grant> = permissions
            .grants
            .iter()
            .map(|grant| Grant {
                grantee_type: grant.grantee_type.as_deref(),
                id: grant.id.as_deref(),
                uri: grant.uri.as_deref(),
                permission: grant.permission.as_deref(),
            })
            .collect();
        let access = access_of(permissions.owner_id.as_deref(), &grants, custom_endpoint);
        Self::Loaded {
            status: permissions.status,
            message: permissions.message,
            access,
        }
    }
}

enum Metadata {
    None,
    Loading,
    Loaded(Box<ObjectMetadata>),
    Failed(String),
}

enum Tags {
    None,
    Loading,
    Loaded(ObjectTags),
    Failed(String),
}

pub struct DetailsPanel {
    /// Taken when Tab moves through the window's regions.
    focus: FocusHandle,
    /// Where the subject's rows were read from.
    source: Option<Location>,
    subject: Option<Subject>,
    connection: Option<ConnectionInfo>,
    metadata: Metadata,
    permissions: Permissions,
    tags: Tags,
    /// A bucket's versioning, read for a bucket shown.
    versioning: Option<Result<Versioning, String>>,
    /// Whether S3 Object Lock is enabled on the bucket shown (disables suspending versioning).
    bucket_object_lock_enabled: Option<bool>,
    /// Counts subjects shown; an answer about an earlier one is dropped.
    generation: u64,
}

impl EventEmitter<DetailsEvent> for DetailsPanel {}

impl DetailsPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            source: None,
            subject: None,
            connection: None,
            metadata: Metadata::None,
            permissions: Permissions::None,
            tags: Tags::None,
            versioning: None,
            bucket_object_lock_enabled: None,
            generation: 0,
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Describes `subject`, read from `source`. Showing the same subject
    /// again changes nothing; for an object, its properties are asked for
    /// once the selection has settled.
    pub fn show(
        &mut self,
        source: Location,
        subject: Subject,
        connection: Option<ConnectionInfo>,
        cx: &mut Context<Self>,
    ) {
        if self.subject.as_ref() == Some(&subject)
            && self.source.as_ref() == Some(&source)
            && self.connection == connection
        {
            return;
        }
        self.source = Some(source);
        self.subject = Some(subject);
        self.connection = connection;
        self.load(SETTLE, cx);
    }

    /// Reads the object shown again, after it was changed from here.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load(Duration::ZERO, cx);
    }

    /// An access change is under way: its choices go until the panel is
    /// read again, so it cannot be asked for twice at once.
    pub fn access_changing(&mut self, cx: &mut Context<Self>) {
        self.permissions = Permissions::Loading;
        cx.notify();
    }

    fn load(&mut self, settle: Duration, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.metadata = Metadata::None;
        self.permissions = Permissions::None;
        self.tags = Tags::None;
        self.versioning = None;
        self.bucket_object_lock_enabled = None;
        let bucket_for_versioning = match &self.subject {
            Some(Subject::Bucket { profile_id, bucket }) => {
                Some((profile_id.clone(), bucket.clone()))
            }
            Some(Subject::Location {
                location:
                    Location::Objects {
                        profile_id, bucket, ..
                    },
                ..
            }) => Some((profile_id.clone(), bucket.clone())),
            _ => None,
        };
        if let Some((profile_id, bucket)) = bucket_for_versioning {
            if let Some(requests) = AppBackend::requests(cx) {
                cx.spawn(async move |panel, cx| {
                    cx.background_executor().timer(settle).await;
                    let current = panel
                        .read_with(cx, |panel, _| panel.generation == generation)
                        .unwrap_or(false);
                    if !current {
                        return;
                    }
                    let (req_lock, pid_lock, bkt_lock) =
                        (requests.clone(), profile_id.clone(), bucket.clone());
                    let result = requests.bucket_versioning(profile_id, bucket).await;
                    let lock_res = req_lock.bucket_object_lock(pid_lock, bkt_lock).await;
                    let lock_enabled = matches!(
                        lock_res,
                        Ok(
                            supas3_core::commands::bucket_config::BucketConfigRead::Editable { .. }
                                | supas3_core::commands::bucket_config::BucketConfigRead::ReadOnly { .. }
                        )
                    );
                    let _ = panel.update(cx, |panel, cx| {
                        if panel.generation == generation {
                            panel.versioning = Some(result);
                            panel.bucket_object_lock_enabled = Some(lock_enabled);
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        if let Some(Subject::Object { object, .. }) = &self.subject {
            self.metadata = Metadata::Loading;
            self.permissions = Permissions::Loading;
            self.tags = Tags::Loading;
            let object = object.clone();
            let custom_endpoint = self
                .connection
                .as_ref()
                .is_some_and(|connection| connection.endpoint.is_some());
            if let Some(requests) = AppBackend::requests(cx) {
                // Wait once for selection to settle, then dispatch properties,
                // permissions, and tags concurrently as three independent tasks
                // so a slow endpoint never blocks faster sections from rendering.
                cx.spawn(async move |panel, cx| {
                    cx.background_executor().timer(settle).await;
                    let _ = panel.update(cx, |panel, cx| {
                        if panel.generation != generation {
                            return;
                        }
                        let (req_meta, obj_meta) = (requests.clone(), object.clone());
                        cx.spawn(async move |panel, cx| {
                            let result = req_meta.object_properties(obj_meta).await;
                            let _ = panel.update(cx, |panel, cx| {
                                if panel.generation == generation {
                                    panel.metadata = match result {
                                        Ok(metadata) => Metadata::Loaded(Box::new(metadata)),
                                        Err(error) => Metadata::Failed(error),
                                    };
                                    cx.notify();
                                }
                            });
                        })
                        .detach();

                        let (req_perm, obj_perm) = (requests.clone(), object.clone());
                        cx.spawn(async move |panel, cx| {
                            let result = req_perm.object_permissions(obj_perm).await;
                            let _ = panel.update(cx, |panel, cx| {
                                if panel.generation == generation {
                                    panel.permissions = match result {
                                        Ok(permissions) => {
                                            Permissions::from(permissions, custom_endpoint)
                                        }
                                        Err(error) => Permissions::Failed(error),
                                    };
                                    cx.notify();
                                }
                            });
                        })
                        .detach();

                        let (req_tags, obj_tags) = (requests.clone(), object.clone());
                        cx.spawn(async move |panel, cx| {
                            let result = req_tags.object_tags(obj_tags, None).await;
                            let _ = panel.update(cx, |panel, cx| {
                                if panel.generation == generation {
                                    panel.tags = match result {
                                        Ok(tags) => Tags::Loaded(tags),
                                        Err(error) => Tags::Failed(error),
                                    };
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    /// The Content-Type line's change button, for an object read with an
    /// ETag and small enough to be copied in one request.
    fn content_type_button(
        &self,
        object: &ObjectRef,
        name: &str,
        metadata: &ObjectMetadata,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        let etag = metadata.e_tag.clone()?;
        let size = u64::try_from(metadata.size).ok()?;
        let button = Button::new("details-content-type")
            .small()
            .outline()
            .label(t!("content_type.change").into_owned());
        if let Some(refusal) = copy_refusal(size, metadata) {
            return Some(button.disabled(true).tooltip(refusal));
        }
        let (object, name, current) = (
            object.clone(),
            name.to_string(),
            metadata.content_type.clone(),
        );
        Some(button.on_click(cx.listener(move |_, _, _, cx| {
            cx.emit(DetailsEvent::ChangeContentType {
                object: object.clone(),
                name: name.clone(),
                current: current.clone(),
                etag: etag.clone(),
            });
        })))
    }

    /// The metadata's edit button, on the same terms as the Content-Type.
    fn metadata_button(
        &self,
        object: &ObjectRef,
        metadata: &ObjectMetadata,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        let etag = metadata.e_tag.clone()?;
        let size = u64::try_from(metadata.size).ok()?;
        let button = Button::new("details-metadata")
            .small()
            .outline()
            .label(t!("metadata.edit").into_owned());
        if let Some(refusal) = copy_refusal(size, metadata) {
            return Some(button.disabled(true).tooltip(refusal));
        }
        let seen = SeenProperties {
            etag,
            content_type: metadata.content_type.clone(),
            metadata: metadata.user_metadata.clone(),
            storage_class: metadata.storage_class.clone(),
            last_modified: metadata.last_modified.clone(),
        };
        let object = object.clone();
        Some(button.on_click(cx.listener(move |_, _, _, cx| {
            cx.emit(DetailsEvent::EditMetadata {
                object: object.clone(),
                seen: seen.clone(),
            });
        })))
    }

    /// The storage class's change button, subject to the same copy/archive guards.
    fn storage_class_button(
        &self,
        object: &ObjectRef,
        name: &str,
        metadata: &ObjectMetadata,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        let etag = metadata.e_tag.clone()?;
        let size = u64::try_from(metadata.size).ok()?;
        let button = Button::new("details-storage-class")
            .small()
            .outline()
            .label(t!("storage_class.change").into_owned());
        if let Some(refusal) = copy_refusal(size, metadata) {
            return Some(button.disabled(true).tooltip(refusal));
        }
        let seen = SeenProperties {
            etag,
            content_type: metadata.content_type.clone(),
            metadata: metadata.user_metadata.clone(),
            storage_class: metadata.storage_class.clone(),
            last_modified: metadata.last_modified.clone(),
        };
        let (object, name) = (object.clone(), name.to_string());
        Some(button.on_click(cx.listener(move |_, _, _, cx| {
            cx.emit(DetailsEvent::ChangeStorageClass {
                object: object.clone(),
                name: name.clone(),
                seen: seen.clone(),
            });
        })))
    }

    fn section_card(cx: &App) -> Div {
        let theme = cx.theme();
        v_flex()
            .w_full()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.26))
    }

    /// Renders the object's S3 tags section with edit entry.
    fn render_tags(&self, object: &ObjectRef, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let heading = div()
            .text_sm()
            .font_semibold()
            .child(t!("tags.section_title").into_owned());
        let metadata_version = match &self.metadata {
            Metadata::Loaded(m) => m.version_id.clone(),
            _ => None,
        };
        match &self.tags {
            Tags::None => div().into_any_element(),
            Tags::Loading => Self::section_card(cx)
                .child(heading)
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(t!("view.loading").into_owned()),
                )
                .into_any_element(),
            Tags::Failed(error) => Self::section_card(cx)
                .child(heading)
                .child(ErrorDetails::new("tags-load-error", error.clone()))
                .into_any_element(),
            Tags::Loaded(loaded) => match loaded.status.as_str() {
                "available" => {
                    let metadata_loading = matches!(self.metadata, Metadata::Loading);
                    let version_mismatch = loaded.version_id.is_some()
                        && metadata_version.is_some()
                        && loaded.version_id != metadata_version;
                    let pinned_version = loaded.version_id.clone().or(metadata_version);
                    let tags_vec = loaded.tags.clone();
                    let obj = object.clone();
                    let edit_btn = Button::new("details-edit-tags")
                        .small()
                        .outline()
                        .label(t!("tags.edit_ellipsis").into_owned())
                        .disabled(metadata_loading || version_mismatch)
                        .when(version_mismatch, |b| {
                            b.tooltip(t!("tags.version_mismatch").into_owned())
                        })
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::EditTags {
                                object: obj.clone(),
                                tags: tags_vec.clone(),
                                version_id: pinned_version.clone(),
                            });
                        }));
                    Self::section_card(cx)
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(heading)
                                .child(edit_btn),
                        )
                        .when(loaded.tags.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(t!("tags.empty").into_owned()),
                            )
                        })
                        .when(!loaded.tags.is_empty(), |this| {
                            this.child(h_flex().flex_wrap().gap_1().children(
                                loaded.tags.iter().map(|tag| {
                                    Tag::new()
                                        .with_variant(TagVariant::Secondary)
                                        .child(format!("{} = {}", tag.key, tag.value))
                                }),
                            ))
                        })
                        .into_any_element()
                }
                "unsupported" => Self::section_card(cx)
                    .child(heading)
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .whitespace_normal()
                            .child(t!("tags.unsupported").into_owned()),
                    )
                    .into_any_element(),
                _ => Self::section_card(cx)
                    .child(heading)
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .whitespace_normal()
                            .child(t!("tags.access_denied").into_owned()),
                    )
                    .into_any_element(),
            },
        }
    }

    /// A bucket's configuration and security/compliance controls.
    fn render_bucket(
        &self,
        id_scope: &'static str,
        profile_id: &str,
        bucket: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let worm_locked = self.bucket_object_lock_enabled == Some(true);
        let event = |enabled: bool| DetailsEvent::SetVersioning {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
            enabled,
        };
        let (status, change) = match &self.versioning {
            None => (t!("view.loading").into_owned(), None),
            Some(Err(error)) => (brief_error(error), None),
            Some(Ok(Versioning::Unavailable(_))) => {
                (t!("bucket.versioning_unavailable").into_owned(), None)
            }
            Some(Ok(Versioning::Off)) => (
                t!("bucket.versioning_off").into_owned(),
                Some((
                    "versioning-on",
                    t!("bucket.versioning_enable"),
                    event(true),
                    false,
                )),
            ),
            Some(Ok(Versioning::Suspended)) => (
                t!("bucket.versioning_suspended").into_owned(),
                Some((
                    "versioning-on",
                    t!("bucket.versioning_enable"),
                    event(true),
                    false,
                )),
            ),
            Some(Ok(Versioning::Enabled)) => (
                t!("bucket.versioning_enabled").into_owned(),
                Some((
                    "versioning-off",
                    t!("bucket.versioning_suspend"),
                    event(false),
                    worm_locked,
                )),
            ),
        };
        let policy = DetailsEvent::EditPolicy {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
        };
        let cors = DetailsEvent::EditCors {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
        };
        let lifecycle = DetailsEvent::EditLifecycle {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
        };
        let mpu = DetailsEvent::OpenMultipartUploads {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
            prefix: None,
        };
        let stats = DetailsEvent::OpenStorageStats {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
            prefix: String::new(),
        };
        let encryption = DetailsEvent::EditEncryption {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
        };
        let pab = DetailsEvent::EditPublicAccessBlock {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
        };
        let obj_lock = DetailsEvent::EditBucketObjectLock {
            profile_id: profile_id.to_string(),
            bucket: bucket.to_string(),
        };
        v_flex()
            .gap_3()
            .child(
                Self::section_card(cx)
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t!("bucket_security.group_config").into_owned()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("{}: {status}", t!("bucket.versioning"))),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .when_some(change, |this, (id, label, event, locked)| {
                                this.child(
                                    Button::new((
                                        id,
                                        if id_scope == "loc" { 1usize } else { 0usize },
                                    ))
                                    .small()
                                    .outline()
                                    .label(label.into_owned())
                                    .disabled(locked)
                                    .when(locked, |b| {
                                        b.tooltip(
                                            t!("bucket_security.versioning_locked_by_worm")
                                                .into_owned(),
                                        )
                                    })
                                    .on_click(
                                        cx.listener(move |_, _, _, cx| cx.emit(event.clone())),
                                    ),
                                )
                            })
                            .child(
                                Button::new((id_scope, 1usize))
                                    .small()
                                    .outline()
                                    .label(t!("bucket.policy_ellipsis").into_owned())
                                    .on_click(
                                        cx.listener(move |_, _, _, cx| cx.emit(policy.clone())),
                                    ),
                            )
                            .child(
                                Button::new((id_scope, 2usize))
                                    .small()
                                    .outline()
                                    .label(t!("bucket.cors_ellipsis").into_owned())
                                    .on_click(
                                        cx.listener(move |_, _, _, cx| cx.emit(cors.clone())),
                                    ),
                            )
                            .child(
                                Button::new((id_scope, 3usize))
                                    .small()
                                    .outline()
                                    .label(t!("bucket.lifecycle_ellipsis").into_owned())
                                    .on_click(
                                        cx.listener(move |_, _, _, cx| cx.emit(lifecycle.clone())),
                                    ),
                            )
                            .child(
                                Button::new((id_scope, 4usize))
                                    .small()
                                    .outline()
                                    .label(t!("action.mpu_ellipsis").into_owned())
                                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(mpu.clone()))),
                            )
                            .child(
                                Button::new((id_scope, 5usize))
                                    .small()
                                    .outline()
                                    .label(t!("action.storage_stats_ellipsis").into_owned())
                                    .on_click(
                                        cx.listener(move |_, _, _, cx| cx.emit(stats.clone())),
                                    ),
                            ),
                    ),
            )
            .child(
                Self::section_card(cx)
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t!("bucket_security.group_security").into_owned()),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .child(
                                Button::new((id_scope, 6usize))
                                    .small()
                                    .outline()
                                    .label(t!("bucket_security.encryption_ellipsis").into_owned())
                                    .on_click(
                                        cx.listener(move |_, _, _, cx| cx.emit(encryption.clone())),
                                    ),
                            )
                            .child(
                                Button::new((id_scope, 7usize))
                                    .small()
                                    .outline()
                                    .label(t!("bucket_security.pab_ellipsis").into_owned())
                                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(pab.clone()))),
                            )
                            .child(
                                Button::new((id_scope, 8usize))
                                    .small()
                                    .outline()
                                    .label(t!("bucket_security.object_lock_ellipsis").into_owned())
                                    .on_click(
                                        cx.listener(move |_, _, _, cx| cx.emit(obj_lock.clone())),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// Who may read the object, and the choice to change it.
    fn render_access(&self, object: &ObjectRef, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let heading = div()
            .text_sm()
            .font_semibold()
            .child(t!("access.title").into_owned());
        let body = match &self.permissions {
            Permissions::None => return div().into_any_element(),
            Permissions::Loading => div()
                .text_sm()
                .text_color(muted)
                .child(t!("view.loading").into_owned())
                .into_any_element(),
            Permissions::Failed(error) => {
                ErrorDetails::new("access-error", error.clone()).into_any_element()
            }
            Permissions::Loaded {
                status, message, ..
            } if status != "available" => {
                let key = match status.as_str() {
                    "unsupported" => "access.unsupported",
                    "access_denied" => "access.denied",
                    _ => "access.unknown",
                };
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(t!(key).into_owned()),
                    )
                    .when_some(message.clone(), |this, message| {
                        this.child(div().text_xs().text_color(muted).child(message))
                    })
                    .into_any_element()
            }
            Permissions::Loaded { access, .. } => {
                let current = *access;
                let label = match current {
                    Access::Private => t!("access.private"),
                    Access::PublicRead => t!("access.public_read"),
                    Access::Custom => t!("access.custom"),
                };
                let etag = match &self.metadata {
                    Metadata::Loaded(metadata) => metadata.e_tag.clone(),
                    _ => None,
                };
                let choice = |id: &'static str, to: Access, label: String| {
                    let (object, etag) = (object.clone(), etag.clone());
                    Button::new(id)
                        .small()
                        .outline()
                        .label(label)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::ChangeAccess {
                                object: object.clone(),
                                to,
                                current,
                                etag: etag.clone(),
                            });
                        }))
                };
                let changes = self
                    .connection
                    .as_ref()
                    .is_some_and(|connection| !connection.idrive_e2);
                v_flex()
                    .gap_2()
                    .child(div().text_sm().child(label.into_owned()))
                    .when(!changes, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("access.read_only").into_owned()),
                        )
                    })
                    .when(changes, |this| {
                        this.child(
                            h_flex()
                                .flex_wrap()
                                .gap_1()
                                .when(current != Access::Private, |this| {
                                    this.child(choice(
                                        "access-private",
                                        Access::Private,
                                        t!("access.make_private").into_owned(),
                                    ))
                                })
                                .when(current != Access::PublicRead, |this| {
                                    this.child(choice(
                                        "access-public",
                                        Access::PublicRead,
                                        t!("access.make_public").into_owned(),
                                    ))
                                }),
                        )
                    })
                    .into_any_element()
            }
        };
        Self::section_card(cx)
            .child(heading)
            .child(body)
            .into_any_element()
    }

    /// The object's less frequent commands, in one menu.
    fn more_menu(
        &self,
        source: Option<Location>,
        entry: Entry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let panel = cx.weak_entity();
        // Keyed by the subject, so a menu left open while the panel moves
        // on to another one is built anew rather than acting on the old.
        let subject = {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            source.hash(&mut hasher);
            entry.name.hash(&mut hasher);
            hasher.finish()
        };
        Button::new(("details-more", subject as usize))
            .small()
            .outline()
            .icon(IconName::Ellipsis)
            .tooltip(t!("details.more").into_owned())
            .dropdown_menu(move |menu, _, _| {
                let emit = |event: Option<DetailsEvent>| {
                    let panel = panel.clone();
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        if let Some(event) = event.clone() {
                            let _ = panel.update(cx, |_, cx| cx.emit(event));
                        }
                    }
                };
                let row = |action| {
                    source
                        .clone()
                        .map(|source| DetailsEvent::Row(action, source, entry.clone()))
                };
                menu.item(
                    PopupMenuItem::new(t!("action.open_external").into_owned())
                        .on_click(emit(row(RowAction::OpenExternal))),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t!("action.share_ellipsis").into_owned())
                        .on_click(emit(row(RowAction::Share))),
                )
                .item(
                    PopupMenuItem::new(t!("action.versions_ellipsis").into_owned())
                        .on_click(emit(row(RowAction::Versions))),
                )
                .item(
                    PopupMenuItem::new(t!("action.unfreeze_archive_ellipsis").into_owned())
                        .on_click(emit(row(RowAction::RestoreArchive))),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t!("action.copy_address").into_owned()).on_click(emit(
                        source
                            .clone()
                            .map(|source| DetailsEvent::CopyAddress(source, entry.clone())),
                    )),
                )
            })
    }

    fn row_button(
        &self,
        id: &'static str,
        label: String,
        action: RowAction,
        entry: &Entry,
        cx: &mut Context<Self>,
    ) -> Button {
        let (source, entry) = (self.source.clone(), entry.clone());
        Button::new(id)
            .small()
            .outline()
            .label(label)
            .on_click(cx.listener(move |_, _, _, cx| {
                if let Some(source) = source.clone() {
                    cx.emit(DetailsEvent::Row(action, source, entry.clone()));
                }
            }))
    }
}

/// Why an object cannot be copied onto itself to change its properties
/// here, if it cannot. Uses the shared `supas3-core` archive classifier.
fn copy_refusal(size: u64, metadata: &ObjectMetadata) -> Option<String> {
    if size > CONTENT_TYPE_LIMIT {
        return Some(t!("properties.too_large").into_owned());
    }
    let state = classify_archive_state_now(
        metadata.storage_class.as_deref(),
        metadata.archive_status.as_deref(),
        metadata.restore_status.as_deref(),
    );
    match state {
        ArchiveState::NotArchived | ArchiveState::Restored { .. } => None,
        ArchiveState::Archived => Some(t!("properties.archived").into_owned()),
        ArchiveState::Restoring => Some(t!("properties.restoring").into_owned()),
        ArchiveState::RestoreExpired { .. } => Some(t!("properties.restore_expired").into_owned()),
        ArchiveState::Unknown(_) => Some(t!("properties.archive_unknown").into_owned()),
    }
}

fn archive_status_label(metadata: &ObjectMetadata) -> Option<String> {
    let state = classify_archive_state_now(
        metadata.storage_class.as_deref(),
        metadata.archive_status.as_deref(),
        metadata.restore_status.as_deref(),
    );
    match state {
        ArchiveState::NotArchived => None,
        ArchiveState::Archived => Some(t!("properties.archive_state_archived").into_owned()),
        ArchiveState::Restoring => Some(t!("properties.archive_state_restoring").into_owned()),
        ArchiveState::Restored {
            expires_at: Some(exp),
        } => Some(t!("properties.archive_state_restored_until", date = exp).into_owned()),
        ArchiveState::Restored { expires_at: None } => {
            Some(t!("properties.archive_state_restored").into_owned())
        }
        ArchiveState::RestoreExpired { expired_at } => {
            Some(t!("properties.archive_state_expired", date = expired_at).into_owned())
        }
        ArchiveState::Unknown(detail) => Some(detail),
    }
}

/// A size with the exact byte count where the short form rounds.
fn exact_size(size: u64) -> String {
    let short = format_size(size);
    if short == format!("{size} B") {
        short
    } else {
        format!("{short} ({size} B)")
    }
}

/// Renders a technical value in monospace font with a one-click copy button.
fn copyable_mono(id: impl Into<ElementId>, value: String, mono: SharedString) -> AnyElement {
    let raw = value.clone();
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap_1()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(mono)
                .child(value),
        )
        .child(
            Clipboard::new(id)
                .value(raw)
                .tooltip(t!("details.copy_value").into_owned()),
        )
        .into_any_element()
}

/// Renders a size, timestamp, or technical value in monospace font.
fn mono_text(value: String, mono: SharedString) -> AnyElement {
    div().font_family(mono).child(value).into_any_element()
}

impl Render for DetailsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let label_width = rems(8.).to_pixels(window.rem_size());
        // What the panel describes, named in its title.
        let (heading, heading_icon, heading_color) = match &self.subject {
            Some(Subject::Object { entry, .. }) | Some(Subject::LocalFile { entry, .. }) => (
                entry.name.clone(),
                gpui_kit::component::IconName::File,
                cx.theme().muted_foreground,
            ),
            Some(Subject::Folder { entry, .. }) => (
                entry.name.clone(),
                gpui_kit::component::IconName::Folder,
                cx.theme().primary,
            ),
            Some(Subject::Bucket { bucket, .. }) => (
                bucket.clone(),
                gpui_kit::component::IconName::HardDrive,
                cx.theme().info,
            ),
            _ => (
                t!("details.title").into_owned(),
                gpui_kit::component::IconName::Info,
                cx.theme().muted_foreground,
            ),
        };
        let unknown = || t!("properties.unknown").into_owned();
        let list = || DescriptionList::new().columns(1).label_width(label_width);
        let note = |text: String| div().text_sm().text_color(muted).child(text);

        let body = match self.subject.clone() {
            None => Self::section_card(cx)
                .items_center()
                .py_6()
                .child(
                    h_flex()
                        .size_10()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .child(
                            gpui_kit::component::Icon::new(gpui_kit::component::IconName::Info)
                                .small()
                                .text_color(muted),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_center()
                        .text_color(muted)
                        .child(t!("details.nothing").into_owned()),
                )
                .into_any_element(),
            Some(Subject::Location { location, loaded }) => {
                let place = match &location {
                    Location::Local(path) => path.display().to_string(),
                    Location::Buckets { .. } => self
                        .connection
                        .as_ref()
                        .map(|connection| connection.name.clone())
                        .unwrap_or_default(),
                    Location::Objects { bucket, prefix, .. } => format!("{bucket}/{prefix}"),
                };
                let mut items = list().item(
                    t!("details.location").into_owned(),
                    copyable_mono("copy-loc-place", place, mono.clone()),
                    1,
                );
                if let (Location::Buckets { .. } | Location::Objects { .. }, Some(connection)) =
                    (&location, &self.connection)
                {
                    let endpoint_el = match &connection.endpoint {
                        Some(ep) => copyable_mono("copy-loc-endpoint", ep.clone(), mono.clone()),
                        None => div().child(unknown()).into_any_element(),
                    };
                    items = items
                        .item(t!("details.endpoint").into_owned(), endpoint_el, 1)
                        .item(
                            t!("details.region").into_owned(),
                            mono_text(
                                connection.region.clone().unwrap_or_else(unknown),
                                mono.clone(),
                            ),
                            1,
                        );
                }
                items = items.item(
                    t!("details.loaded").into_owned(),
                    mono_text(loaded.to_string(), mono.clone()),
                    1,
                );
                match &location {
                    Location::Objects {
                        profile_id,
                        bucket,
                        prefix,
                    } => {
                        let (pid, bkt, pfx) = (profile_id.clone(), bucket.clone(), prefix.clone());
                        let (pid_mpu, bkt_mpu, pfx_mpu) =
                            (profile_id.clone(), bucket.clone(), prefix.clone());
                        v_flex()
                            .gap_3()
                            .child(items)
                            .when(!prefix.is_empty(), |this| {
                                this.child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .child(
                                            Button::new("loc-prefix-stats")
                                                .small()
                                                .outline()
                                                .label(
                                                    t!("action.folder_storage_stats_ellipsis")
                                                        .into_owned(),
                                                )
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(DetailsEvent::OpenStorageStats {
                                                        profile_id: pid.clone(),
                                                        bucket: bkt.clone(),
                                                        prefix: pfx.clone(),
                                                    });
                                                })),
                                        )
                                        .child(
                                            Button::new("loc-prefix-mpu")
                                                .small()
                                                .outline()
                                                .label(t!("action.mpu_ellipsis").into_owned())
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(DetailsEvent::OpenMultipartUploads {
                                                        profile_id: pid_mpu.clone(),
                                                        bucket: bkt_mpu.clone(),
                                                        prefix: Some(pfx_mpu.clone()),
                                                    });
                                                })),
                                        ),
                                )
                            })
                            .child(self.render_bucket("loc", profile_id, bucket, cx))
                            .into_any_element()
                    }
                    _ => items.into_any_element(),
                }
            }
            Some(Subject::Many {
                count,
                size,
                unsized_rows,
                objects,
                skipped_folders,
            }) => {
                let mut items = list()
                    .item(
                        t!("details.selected").into_owned(),
                        mono_text(count.to_string(), mono.clone()),
                        1,
                    )
                    .item(
                        t!("properties.size").into_owned(),
                        mono_text(exact_size(size), mono.clone()),
                        1,
                    );
                if unsized_rows > 0 {
                    items = items.item(
                        t!("details.unsized").into_owned(),
                        mono_text(unsized_rows.to_string(), mono.clone()),
                        1,
                    );
                }
                let share_objects = objects.clone();
                let batch_objects = objects.clone();
                v_flex()
                    .gap_3()
                    .child(items)
                    .when(!objects.is_empty(), |this| {
                        this.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .child(
                                            Button::new("details-batch-share")
                                                .small()
                                                .outline()
                                                .label(
                                                    t!("action.share_links_ellipsis").into_owned(),
                                                )
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(DetailsEvent::ShareMany {
                                                        objects: share_objects.clone(),
                                                        skipped_folders,
                                                    });
                                                })),
                                        )
                                        .child(
                                            Button::new("details-batch-props")
                                                .small()
                                                .outline()
                                                .label(
                                                    t!("action.batch_properties_ellipsis")
                                                        .into_owned(),
                                                )
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(DetailsEvent::BatchProperties {
                                                        objects: batch_objects.clone(),
                                                        skipped_folders,
                                                    });
                                                })),
                                        ),
                                )
                                .when(skipped_folders > 0, |this| {
                                    this.child(
                                        div().text_xs().text_color(muted).child(
                                            t!(
                                                "batch_props.skipped_folders",
                                                count = skipped_folders
                                            )
                                            .into_owned(),
                                        ),
                                    )
                                }),
                        )
                    })
                    .into_any_element()
            }
            Some(Subject::Bucket { profile_id, bucket }) => {
                let mut items = list().item(
                    t!("details.bucket").into_owned(),
                    copyable_mono("copy-bucket-name", bucket.clone(), mono.clone()),
                    1,
                );
                if let Some(connection) = &self.connection {
                    let endpoint_el = match &connection.endpoint {
                        Some(ep) => copyable_mono("copy-bucket-endpoint", ep.clone(), mono.clone()),
                        None => div().child(unknown()).into_any_element(),
                    };
                    items = items
                        .item(
                            t!("details.connection").into_owned(),
                            connection.name.clone(),
                            1,
                        )
                        .item(t!("details.endpoint").into_owned(), endpoint_el, 1)
                        .item(
                            t!("details.region").into_owned(),
                            mono_text(
                                connection.region.clone().unwrap_or_else(unknown),
                                mono.clone(),
                            ),
                            1,
                        );
                }
                v_flex()
                    .gap_3()
                    .child(items)
                    .child(self.render_bucket("bkt", &profile_id, &bucket, cx))
                    .into_any_element()
            }
            Some(Subject::Folder { location, entry }) => {
                let place = match &location {
                    Location::Local(path) => path.display().to_string(),
                    Location::Objects { bucket, prefix, .. } => format!("{bucket}/{prefix}"),
                    Location::Buckets { .. } => entry.name.clone(),
                };
                let items = list()
                    .item(t!("details.name").into_owned(), entry.name.clone(), 1)
                    .item(
                        t!("details.location").into_owned(),
                        copyable_mono("copy-folder-location", place, mono.clone()),
                        1,
                    );
                let changes = self
                    .connection
                    .as_ref()
                    .is_some_and(|connection| !connection.idrive_e2);
                match (&location, &entry.prefix) {
                    (
                        Location::Objects {
                            profile_id, bucket, ..
                        },
                        Some(prefix),
                    ) => {
                        let (stats_pid, stats_bkt, stats_pfx) =
                            (profile_id.clone(), bucket.clone(), prefix.clone());
                        let choice =
                            |id: &'static str, to: Access, label: String| {
                                let (profile_id, bucket, prefix) =
                                    (profile_id.clone(), bucket.clone(), prefix.clone());
                                Button::new(id).small().outline().label(label).on_click(
                                    cx.listener(move |_, _, _, cx| {
                                        cx.emit(DetailsEvent::FolderAccess {
                                            profile_id: profile_id.clone(),
                                            bucket: bucket.clone(),
                                            prefix: prefix.clone(),
                                            to,
                                        });
                                    }),
                                )
                            };
                        v_flex()
                            .gap_3()
                            .child(items)
                            .child(
                                h_flex().flex_wrap().gap_1().child(
                                    Button::new("folder-storage-stats")
                                        .small()
                                        .outline()
                                        .label(t!("action.storage_stats_ellipsis").into_owned())
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(DetailsEvent::OpenStorageStats {
                                                profile_id: stats_pid.clone(),
                                                bucket: stats_bkt.clone(),
                                                prefix: stats_pfx.clone(),
                                            });
                                        })),
                                ),
                            )
                            .when(changes, |this| {
                                this.child(
                                    Self::section_card(cx)
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .child(t!("access.title").into_owned()),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_wrap()
                                                .gap_1()
                                                .child(choice(
                                                    "folder-private",
                                                    Access::Private,
                                                    t!("folder_access.make_private").into_owned(),
                                                ))
                                                .child(choice(
                                                    "folder-public",
                                                    Access::PublicRead,
                                                    t!("folder_access.make_public").into_owned(),
                                                )),
                                        ),
                                )
                            })
                            .into_any_element()
                    }
                    _ => items.into_any_element(),
                }
            }
            Some(Subject::LocalFile { path, entry }) => list()
                .item(t!("details.name").into_owned(), entry.name.clone(), 1)
                .item(
                    t!("properties.size").into_owned(),
                    mono_text(
                        entry.size.map(exact_size).unwrap_or_else(unknown),
                        mono.clone(),
                    ),
                    1,
                )
                .item(
                    t!("properties.modified").into_owned(),
                    mono_text(
                        entry
                            .modified
                            .as_deref()
                            .map(format_modified)
                            .unwrap_or_else(unknown),
                        mono.clone(),
                    ),
                    1,
                )
                .item(
                    t!("details.path").into_owned(),
                    copyable_mono("copy-local-path", path.display().to_string(), mono.clone()),
                    1,
                )
                .into_any_element(),
            Some(Subject::Object { object, entry }) => {
                let reported = match &self.metadata {
                    Metadata::Loaded(metadata) => {
                        let etag_el = match &metadata.e_tag {
                            Some(etag) => {
                                copyable_mono("copy-obj-etag", etag.clone(), mono.clone())
                            }
                            None => div().child(unknown()).into_any_element(),
                        };
                        let mut items = list()
                            .item(
                                t!("properties.key").into_owned(),
                                copyable_mono("copy-obj-key", object.key.clone(), mono.clone()),
                                1,
                            )
                            .item(
                                t!("properties.size").into_owned(),
                                mono_text(
                                    u64::try_from(metadata.size)
                                        .map(exact_size)
                                        .unwrap_or_else(|_| unknown()),
                                    mono.clone(),
                                ),
                                1,
                            )
                            .item(
                                t!("properties.modified").into_owned(),
                                mono_text(
                                    metadata
                                        .last_modified
                                        .as_deref()
                                        .map(format_modified)
                                        .unwrap_or_else(unknown),
                                    mono.clone(),
                                ),
                                1,
                            )
                            .item(
                                t!("properties.content_type").into_owned(),
                                mono_text(
                                    metadata.content_type.clone().unwrap_or_else(unknown),
                                    mono.clone(),
                                ),
                                1,
                            )
                            .item(
                                t!("properties.storage_class").into_owned(),
                                metadata.storage_class.clone().unwrap_or_else(unknown),
                                1,
                            )
                            .item("ETag", etag_el, 1);
                        if let Some(sse) = &metadata.server_side_encryption {
                            items = items.item(
                                t!("properties.encryption").into_owned(),
                                mono_text(sse.clone(), mono.clone()),
                                1,
                            );
                        }
                        if let Some(version_id) = &metadata.version_id {
                            items = items.item(
                                t!("properties.version_id").into_owned(),
                                copyable_mono("copy-obj-version", version_id.clone(), mono.clone()),
                                1,
                            );
                        }
                        if let Some(restore_label) = archive_status_label(metadata) {
                            items = items.item(
                                t!("properties.restore_status").into_owned(),
                                restore_label,
                                1,
                            );
                        }
                        if let Some(lock_mode) = &metadata.object_lock_mode {
                            items = items.item(
                                t!("properties.lock_mode").into_owned(),
                                mono_text(lock_mode.clone(), mono.clone()),
                                1,
                            );
                        }
                        if let Some(until) = &metadata.object_lock_retain_until_date {
                            let shown = crate::bucket_security_views::format_dual_utc_local(until)
                                .map(|(u, l)| format!("{u} ({l})"))
                                .unwrap_or_else(|| until.clone());
                            items = items.item(
                                t!("properties.retain_until").into_owned(),
                                mono_text(shown, mono.clone()),
                                1,
                            );
                        }
                        if let Some(lh) = &metadata.object_lock_legal_hold_status {
                            items = items.item(
                                t!("properties.legal_hold").into_owned(),
                                mono_text(lh.clone(), mono.clone()),
                                1,
                            );
                        }
                        let mut user: Vec<_> = metadata.user_metadata.iter().collect();
                        user.sort();
                        for (idx, (name, value)) in user.into_iter().enumerate() {
                            items = items.item(
                                format!("x-amz-meta-{name}"),
                                copyable_mono(("copy-meta", idx), value.clone(), mono.clone()),
                                1,
                            );
                        }
                        let archive_state = classify_archive_state_now(
                            metadata.storage_class.as_deref(),
                            metadata.archive_status.as_deref(),
                            metadata.restore_status.as_deref(),
                        );
                        let archive_action: Option<AnyElement> = match archive_state {
                            ArchiveState::Archived
                            | ArchiveState::RestoreExpired { .. }
                            | ArchiveState::Unknown(_) => {
                                let obj = object.clone();
                                let vid = metadata.version_id.clone();
                                let sc = metadata.storage_class.clone();
                                let arch = metadata.archive_status.clone();
                                Some(
                                    Button::new("details-unfreeze-archive")
                                        .small()
                                        .primary()
                                        .label(t!("restore.unfreeze_ellipsis").into_owned())
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(DetailsEvent::RestoreArchive {
                                                object: obj.clone(),
                                                version_id: vid.clone(),
                                                storage_class: sc.clone(),
                                                archive_status: arch.clone(),
                                                extending: false,
                                            });
                                        }))
                                        .into_any_element(),
                                )
                            }
                            ArchiveState::Restoring => Some(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Tag::new()
                                            .with_variant(TagVariant::Warning)
                                            .small()
                                            .child(t!("restore.in_progress_badge").into_owned()),
                                    )
                                    .child(
                                        Button::new("details-refresh-restore")
                                            .small()
                                            .outline()
                                            .label(t!("restore.refresh_status").into_owned())
                                            .on_click(cx.listener(|panel, _, _, cx| {
                                                panel.reload(cx);
                                            })),
                                    )
                                    .into_any_element(),
                            ),
                            ArchiveState::Restored {
                                expires_at: Some(_),
                            } => {
                                let obj = object.clone();
                                let vid = metadata.version_id.clone();
                                let sc = metadata.storage_class.clone();
                                let arch = metadata.archive_status.clone();
                                Some(
                                    Button::new("details-extend-restore")
                                        .small()
                                        .outline()
                                        .label(t!("restore.extend_ellipsis").into_owned())
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(DetailsEvent::RestoreArchive {
                                                object: obj.clone(),
                                                version_id: vid.clone(),
                                                storage_class: sc.clone(),
                                                archive_status: arch.clone(),
                                                extending: true,
                                            });
                                        }))
                                        .into_any_element(),
                                )
                            }
                            ArchiveState::NotArchived
                            | ArchiveState::Restored { expires_at: None } => None,
                        };
                        let change = self.content_type_button(&object, &entry.name, metadata, cx);
                        let storage_class_btn =
                            self.storage_class_button(&object, &entry.name, metadata, cx);
                        let edit = self.metadata_button(&object, metadata, cx);
                        let lock_btn = metadata
                            .version_id
                            .as_deref()
                            .filter(|v| !v.is_empty() && *v != "null")
                            .map(|vid| {
                                let obj = object.clone();
                                let vid = vid.to_string();
                                let etag = metadata.e_tag.clone();
                                Button::new("details-object-lock")
                                    .small()
                                    .outline()
                                    .label(t!("bucket_security.object_lock_ellipsis").into_owned())
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(DetailsEvent::ManageObjectLock {
                                            object: obj.clone(),
                                            version_id: vid.clone(),
                                            expected_etag: etag.clone(),
                                        });
                                    }))
                            });
                        v_flex()
                            .gap_2()
                            .child(items)
                            .when_some(archive_action, |this, el| this.child(el))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(change)
                                    .children(storage_class_btn)
                                    .children(edit)
                                    .children(lock_btn),
                            )
                            .into_any_element()
                    }
                    Metadata::Failed(error) => {
                        ErrorDetails::new("details-error", error.clone()).into_any_element()
                    }
                    Metadata::Loading | Metadata::None => list()
                        .item(
                            t!("properties.key").into_owned(),
                            copyable_mono("copy-obj-key-loading", object.key.clone(), mono.clone()),
                            1,
                        )
                        .item(
                            t!("properties.size").into_owned(),
                            mono_text(
                                entry.size.map(exact_size).unwrap_or_else(unknown),
                                mono.clone(),
                            ),
                            1,
                        )
                        .into_any_element(),
                };
                let (download_source, download_entry) = (self.source.clone(), entry.clone());
                let (address_source, address_entry) = (self.source.clone(), entry.clone());
                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .child(self.row_button(
                                "details-open",
                                t!("action.open").into_owned(),
                                RowAction::Open,
                                &entry,
                                cx,
                            ))
                            .child(
                                Button::new("details-download")
                                    .small()
                                    .outline()
                                    .label(t!("details.download").into_owned())
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        if let Some(source) = download_source.clone() {
                                            cx.emit(DetailsEvent::Download(
                                                source,
                                                download_entry.clone(),
                                            ));
                                        }
                                    })),
                            )
                            .child(self.more_menu(address_source, address_entry, cx)),
                    )
                    .child(reported)
                    .when(matches!(self.metadata, Metadata::Loading), |this| {
                        this.child(note(t!("view.loading").into_owned()))
                    })
                    .child(self.render_tags(&object, cx))
                    .child(self.render_access(&object, cx))
                    .into_any_element()
            }
        };

        v_flex()
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .border_l_1()
            .border_color(if self.focus.is_focused(window) {
                cx.theme().ring
            } else {
                cx.theme().border
            })
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h_9()
                    .justify_between()
                    .px_3()
                    .gap_2()
                    .bg(cx.theme().title_bar)
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                gpui_kit::component::Icon::new(heading_icon)
                                    .small()
                                    .flex_shrink_0()
                                    .text_color(heading_color),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_semibold()
                                    .child(heading),
                            ),
                    )
                    .child(
                        Button::new("details-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(t!("details.hide").into_owned())
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DetailsEvent::Close))),
                    ),
            )
            .child(
                div()
                    .id("details-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{archive_status_label, copy_refusal, DetailsEvent, DetailsPanel};
    use crate::details::Subject;
    use crate::location::Location;
    use crate::object_actions::ObjectRef;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, Subscription, TestAppContext, Window, WindowBounds,
        WindowOptions,
    };
    use std::collections::HashMap;
    use supas3_core::commands::operations::ObjectMetadata;

    fn sample_meta(
        storage_class: Option<&str>,
        archive_status: Option<&str>,
        restore_status: Option<&str>,
    ) -> ObjectMetadata {
        ObjectMetadata {
            key: "a.bin".into(),
            size: 100,
            last_modified: None,
            content_type: Some("application/octet-stream".into()),
            e_tag: Some("\"abc\"".into()),
            storage_class: storage_class.map(str::to_string),
            user_metadata: HashMap::new(),
            server_side_encryption: None,
            version_id: None,
            restore_status: restore_status.map(str::to_string),
            archive_status: archive_status.map(str::to_string),
            object_lock_mode: None,
            object_lock_retain_until_date: None,
            object_lock_legal_hold_status: None,
        }
    }

    #[test]
    fn copy_refusal_and_archive_label_follow_unified_classifier() {
        let std = sample_meta(Some("STANDARD"), None, None);
        assert!(copy_refusal(100, &std).is_none());
        assert!(archive_status_label(&std).is_none());

        let archived = sample_meta(Some("GLACIER"), None, None);
        assert!(copy_refusal(100, &archived).is_some());
        assert!(archive_status_label(&archived).is_some());

        let int_archived = sample_meta(Some("INTELLIGENT_TIERING"), Some("ARCHIVE_ACCESS"), None);
        assert!(copy_refusal(100, &int_archived).is_some());
        assert!(archive_status_label(&int_archived).is_some());

        let restoring = sample_meta(Some("GLACIER"), None, Some(r#"ongoing-request="true""#));
        assert!(copy_refusal(100, &restoring).is_some());
        assert!(archive_status_label(&restoring).is_some());

        let restored = sample_meta(
            Some("GLACIER"),
            None,
            Some(r#"ongoing-request="false", expiry-date="Thu, 31 Dec 2099 00:00:00 GMT""#),
        );
        assert!(copy_refusal(100, &restored).is_none());
        assert!(archive_status_label(&restored)
            .unwrap()
            .contains("31 Dec 2099"));

        let expired = sample_meta(
            Some("GLACIER"),
            None,
            Some(r#"ongoing-request="false", expiry-date="Wed, 01 Jan 2020 00:00:00 GMT""#),
        );
        assert!(copy_refusal(100, &expired).is_some());
        assert!(archive_status_label(&expired).is_some());
    }

    struct Host {
        panel: Entity<DetailsPanel>,
        events: Vec<&'static str>,
        _sub: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.panel.clone())
        }
    }

    #[gpui_kit::test]
    async fn details_panel_many_selection_triggers_batch_events(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(360.), px(640.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |_, cx| {
                cx.new(|cx| {
                    let panel = cx.new(DetailsPanel::new);
                    let sub = cx.subscribe(&panel, |host: &mut Host, _, event, _| match event {
                        DetailsEvent::ShareMany {
                            objects,
                            skipped_folders,
                        } => {
                            assert_eq!(objects.len(), 2);
                            assert_eq!(*skipped_folders, 1);
                            host.events.push("share_many");
                        }
                        DetailsEvent::BatchProperties {
                            objects,
                            skipped_folders,
                        } => {
                            assert_eq!(objects.len(), 2);
                            assert_eq!(*skipped_folders, 1);
                            host.events.push("batch_props");
                        }
                        _ => {}
                    });
                    Host {
                        panel,
                        events: Vec::new(),
                        _sub: sub,
                    }
                })
            })
            .expect("open test window")
        });

        let objs = vec![
            ObjectRef {
                profile_id: "p1".into(),
                bucket: "b1".into(),
                key: "dir/a.txt".into(),
            },
            ObjectRef {
                profile_id: "p1".into(),
                bucket: "b1".into(),
                key: "dir/b.txt".into(),
            },
        ];
        cx.update_window(window, |_, window, cx| {
            let panel = host.read(cx).panel.clone();
            panel.update(cx, |panel, cx| {
                panel.show(
                    Location::objects("p1", "b1", "dir/"),
                    Subject::Many {
                        count: 3,
                        size: 42,
                        unsized_rows: 1,
                        objects: objs,
                        skipped_folders: 1,
                    },
                    None,
                    cx,
                );
            });
            window.render_frame(cx);
            window.click("details-batch-share", cx);
            window.click("details-batch-props", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(host.read(cx).events, ["share_many", "batch_props"]);
        });
    }

    #[gpui_kit::test]
    async fn bucket_and_location_security_groups_render_uniquely_and_worm_disables_versioning_off(
        cx: &mut TestAppContext,
    ) {
        use supas3_core::commands::bucket_admin::Versioning;
        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(400.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |_, cx| {
                cx.new(|cx| {
                    let panel = cx.new(DetailsPanel::new);
                    let sub = cx.subscribe(&panel, |host: &mut Host, _, event, _| match event {
                        DetailsEvent::SetVersioning { enabled: false, .. } => {
                            host.events.push("versioning_off");
                        }
                        DetailsEvent::EditEncryption { .. } => host.events.push("encryption"),
                        DetailsEvent::EditPublicAccessBlock { .. } => host.events.push("pab"),
                        DetailsEvent::EditBucketObjectLock { .. } => {
                            host.events.push("object_lock")
                        }
                        _ => {}
                    });
                    Host {
                        panel,
                        events: Vec::new(),
                        _sub: sub,
                    }
                })
            })
            .expect("open test window")
        });

        // 1. Subject::Bucket with Object Lock enabled -> versioning-off MUST be disabled.
        cx.update_window(window, |_, window, cx| {
            let panel = host.read(cx).panel.clone();
            panel.update(cx, |p, cx| {
                p.show(
                    Location::Buckets {
                        profile_id: "p1".into(),
                    },
                    Subject::Bucket {
                        profile_id: "p1".into(),
                        bucket: "worm-bucket".into(),
                    },
                    None,
                    cx,
                );
                p.versioning = Some(Ok(Versioning::Enabled));
                p.bucket_object_lock_enabled = Some(true);
                cx.notify();
            });
            window.render_frame(cx);
            window.click(("versioning-off", 0usize), cx);
            window.click(("bkt", 6usize), cx);
            window.click(("bkt", 7usize), cx);
            window.click(("bkt", 8usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                host.read(cx).events,
                ["encryption", "pab", "object_lock"],
                "versioning-off must not fire when Object Lock is enabled"
            );
        });

        // 2. Subject::Location renders cleanly with distinct ElementIds and allows versioning-off when unlocked.
        cx.update_window(window, |_, window, cx| {
            let panel = host.read(cx).panel.clone();
            panel.update(cx, |p, cx| {
                p.show(
                    Location::objects("p1", "plain-bucket", "docs/"),
                    Subject::Location {
                        location: Location::objects("p1", "plain-bucket", "docs/"),
                        loaded: 10,
                    },
                    None,
                    cx,
                );
                p.versioning = Some(Ok(Versioning::Enabled));
                p.bucket_object_lock_enabled = Some(false);
                cx.notify();
            });
            window.render_frame(cx);
            window.click(("versioning-off", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                host.read(cx).events,
                ["encryption", "pab", "object_lock", "versioning_off"]
            );
        });
    }
}
