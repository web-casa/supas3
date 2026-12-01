// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{bucket_region, Requests, CLOSING};
use crate::object_actions::{
    Access, FileRef, ObjectRef, EXTERNAL_OPEN_LIMIT, IMAGE_LIMIT, TEXT_LIMIT,
};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use supas3_core::commands::objects::BatchPresignedResult;
use supas3_core::commands::operations::{
    BatchPropertyEdit, BatchPropertyOutcome, ObjectMetadata, ObjectPermissions, ObjectTag,
    ObjectTags, RestoreObjectOutcome, RestoreTier, SeenProperties,
};
use supas3_core::commands::preview::{ObjectSlice, MAX_HEAD_TAIL_WINDOW};
use supas3_core::commands::{objects, operations, preview, urls, versions};
use supas3_core::credentials::with_profile;
use supas3_core::s3::versions::{Cursor, History};

/// Text read for viewing or editing.
#[derive(Debug, Clone)]
pub struct TextContent {
    pub content: String,
    /// What the object must still have for an edit to be saved. `None` for
    /// local files and for services that report no ETag.
    pub etag: Option<String>,
}

/// Reads a local file of at most `limit` bytes.
fn read_local(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    // One byte over the limit is enough to know the file is too large,
    // however large it has become since it was listed.
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > limit {
        return Err(format!("The file is larger than {limit} bytes."));
    }
    Ok(bytes)
}

/// Reads at most `window` bytes from the start and at most `window` bytes from
/// the end of a local regular file, checking file length consistency.
fn read_local_head_tail(path: &Path, window: u64) -> Result<ObjectSlice, String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let meta = file.metadata().map_err(|error| error.to_string())?;
    let size = meta.len();
    let window = window.clamp(1, MAX_HEAD_TAIL_WINDOW);
    if size == 0 {
        return Ok(ObjectSlice {
            size: 0,
            content_type: None,
            etag: None,
            head: Vec::new(),
            tail: Vec::new(),
            tail_offset: 0,
            partial_unavailable: false,
        });
    }
    let head_len = window.min(size) as usize;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head)
        .map_err(|error| error.to_string())?;
    let (tail, tail_offset) = if size > window {
        let tail_start = size.saturating_sub(window).max(head.len() as u64);
        let tail_len = (size - tail_start) as usize;
        file.seek(SeekFrom::Start(tail_start))
            .map_err(|error| error.to_string())?;
        let mut tail = vec![0u8; tail_len];
        file.read_exact(&mut tail)
            .map_err(|error| error.to_string())?;
        (tail, tail_start)
    } else {
        (Vec::new(), size)
    };
    let end_size = file.metadata().map(|m| m.len()).unwrap_or(size);
    if end_size != size {
        return Ok(ObjectSlice {
            size: end_size,
            content_type: None,
            etag: None,
            head: Vec::new(),
            tail: Vec::new(),
            tail_offset: 0,
            partial_unavailable: true,
        });
    }
    Ok(ObjectSlice {
        size,
        content_type: None,
        etag: None,
        head,
        tail,
        tail_offset,
        partial_unavailable: false,
    })
}

impl Requests {
    /// What the service reports about an object: size, type, ETag and the
    /// user metadata.
    pub async fn object_properties(&self, object: ObjectRef) -> Result<ObjectMetadata, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::get_object_metadata(
                    bucket,
                    None,
                    key,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Changes an object's Content-Type by copying it onto itself, only if
    /// it still has `etag`. Metadata, tags, storage class, encryption and
    /// grants are kept.
    pub async fn set_content_type(
        &self,
        object: ObjectRef,
        content_type: String,
        etag: String,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::set_object_content_type(
                    bucket,
                    None,
                    key,
                    content_type,
                    Some(etag),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Replaces an object's user metadata, only if it still has the
    /// properties `seen`.
    pub async fn set_metadata(
        &self,
        object: ObjectRef,
        metadata: std::collections::HashMap<String, String>,
        seen: SeenProperties,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::set_object_metadata(
                    bucket,
                    None,
                    key,
                    metadata,
                    seen,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Changes an object's storage class in place, only if it still matches `seen`.
    pub async fn set_storage_class(
        &self,
        object: ObjectRef,
        storage_class: String,
        seen: SeenProperties,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::set_object_storage_class(
                    bucket,
                    None,
                    key,
                    storage_class,
                    seen,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads an object's tags (and pinned version_id when versioned).
    pub async fn object_tags(
        &self,
        object: ObjectRef,
        version_id: Option<String>,
    ) -> Result<ObjectTags, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::get_object_tags(
                    bucket,
                    None,
                    key,
                    version_id,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Replaces (or clears when empty) an object's tags, pinning `version_id` when known.
    pub async fn put_object_tags(
        &self,
        object: ObjectRef,
        version_id: Option<String>,
        tags: Vec<ObjectTag>,
        expected_tags: Option<Vec<ObjectTag>>,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::put_object_tags(
                    bucket,
                    None,
                    key,
                    version_id,
                    tags,
                    expected_tags,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Updates properties or tags across `1..=1,000` explicitly selected objects.
    pub async fn batch_update_object_properties<F>(
        &self,
        profile_id: String,
        bucket: String,
        keys: Vec<String>,
        edit: BatchPropertyEdit,
        cancel: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<BatchPropertyOutcome, String>
    where
        F: Fn(usize, usize) + Send + Sync + 'static,
    {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                operations::batch_update_object_properties(
                    bucket,
                    None,
                    keys,
                    edit,
                    profile_id,
                    cancel,
                    core.profiles(),
                    core.s3(),
                    on_progress,
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Queues imports of web addresses into a folder of a bucket, each as
    /// `(address, object name)`, never over an existing object, each at
    /// most `max_bytes`. Returns how many were queued.
    pub async fn import_urls(
        &self,
        profile_id: String,
        bucket: String,
        prefix: String,
        items: Vec<(String, String)>,
        max_bytes: u64,
    ) -> Result<usize, String> {
        use supas3_core::transfer::url_import::ImportEntry;
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            let entries = items
                .into_iter()
                .map(|(url, path)| ImportEntry {
                    max_attempts: 3,
                    url,
                    path,
                    headers: Default::default(),
                    replace: false,
                    sha256: None,
                    max_bytes,
                })
                .collect();
            with_profile(
                profile_id.clone(),
                urls::queue_url_imports(
                    bucket,
                    Some(region),
                    prefix,
                    entries,
                    profile_id,
                    core.app(),
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Who may read and change one object, as its ACL says. A service
    /// without object ACLs, or a refusal to show them, is reported in the
    /// result's status rather than as an error.
    pub async fn object_permissions(&self, object: ObjectRef) -> Result<ObjectPermissions, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::get_object_permissions(
                    bucket,
                    None,
                    key,
                    false,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Replaces one object's ACL with a canned one.
    pub async fn set_object_access(&self, object: ObjectRef, access: Access) -> Result<(), String> {
        let canned = match access {
            Access::Private => "private",
            Access::PublicRead => "public-read",
            Access::Custom => return Err("Choose private or public read.".to_string()),
        };
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                operations::set_object_permissions(
                    bucket,
                    None,
                    key,
                    false,
                    canned.to_string(),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads a text file or object, refusing one over `TEXT_LIMIT` or one
    /// that is not UTF-8 text.
    pub async fn read_text(&self, file: FileRef) -> Result<TextContent, String> {
        match file {
            FileRef::Local(_) if self.closing.load(Ordering::Acquire) => Err(CLOSING.to_string()),
            FileRef::Local(path) => self
                .runtime
                .spawn_blocking(move || {
                    let bytes = read_local(&path, TEXT_LIMIT)?;
                    let content = String::from_utf8(bytes)
                        .map_err(|_| "This file is not readable as UTF-8 text.".to_string())?;
                    Ok(TextContent {
                        content,
                        etag: None,
                    })
                })
                .await
                .map_err(|error| format!("The request was interrupted: {error}"))?,
            FileRef::Remote(object) => {
                self.run(move |core| async move {
                    let ObjectRef {
                        profile_id,
                        bucket,
                        key,
                    } = object;
                    let text = with_profile(
                        profile_id.clone(),
                        objects::get_object_content(
                            bucket,
                            None,
                            key,
                            Some(TEXT_LIMIT),
                            profile_id,
                            core.profiles(),
                            core.s3(),
                        ),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                    Ok(TextContent {
                        content: text.content,
                        etag: text.e_tag,
                    })
                })
                .await
            }
        }
    }

    /// Saves edited text over an object, only if the object still has the
    /// ETag it was read with. Returns the new ETag.
    pub async fn save_text(
        &self,
        object: ObjectRef,
        content: String,
        etag: String,
    ) -> Result<Option<String>, String> {
        // What is saved must open again: the same limit as for reading.
        if content.len() as u64 > TEXT_LIMIT {
            return Err(format!(
                "The text is larger than {} bytes and was not saved.",
                TEXT_LIMIT
            ));
        }
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                objects::put_object_content(
                    bucket,
                    None,
                    key,
                    content,
                    etag,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads the bytes of an image no larger than `IMAGE_LIMIT`.
    pub async fn read_image(&self, file: FileRef) -> Result<Vec<u8>, String> {
        match file {
            FileRef::Local(_) if self.closing.load(Ordering::Acquire) => Err(CLOSING.to_string()),
            FileRef::Local(path) => self
                .runtime
                .spawn_blocking(move || read_local(&path, IMAGE_LIMIT))
                .await
                .map_err(|error| format!("The request was interrupted: {error}"))?,
            FileRef::Remote(object) => {
                self.run(move |core| async move {
                    let ObjectRef {
                        profile_id,
                        bucket,
                        key,
                    } = object;
                    with_profile(
                        profile_id.clone(),
                        preview::get_object_bytes(
                            bucket,
                            None,
                            key,
                            IMAGE_LIMIT,
                            profile_id,
                            core.profiles(),
                            core.s3(),
                        ),
                    )
                    .await
                    .map_err(|error| error.to_string())
                })
                .await
            }
        }
    }

    /// Reads at most 64 KiB from the head and 64 KiB from the tail of a file or
    /// object for lightweight best-effort metadata inspection.
    pub async fn read_head_tail(&self, file: FileRef) -> Result<ObjectSlice, String> {
        match file {
            FileRef::Local(_) if self.closing.load(Ordering::Acquire) => Err(CLOSING.to_string()),
            FileRef::Local(path) => self
                .runtime
                .spawn_blocking(move || read_local_head_tail(&path, MAX_HEAD_TAIL_WINDOW))
                .await
                .map_err(|error| format!("The request was interrupted: {error}"))?,
            FileRef::Remote(object) => {
                self.run(move |core| async move {
                    let ObjectRef {
                        profile_id,
                        bucket,
                        key,
                    } = object;
                    with_profile(
                        profile_id.clone(),
                        preview::get_object_head_tail(
                            bucket,
                            None,
                            key,
                            MAX_HEAD_TAIL_WINDOW,
                            profile_id,
                            core.profiles(),
                            core.s3(),
                        ),
                    )
                    .await
                    .map_err(|error| error.to_string())
                })
                .await
            }
        }
    }

    /// Prepares a file to open in the system's default application. Local files
    /// are returned directly after verifying they exist; remote objects are
    /// streamed into the app-private read-only preview cache (up to 64 MiB).
    pub async fn prepare_external_open(
        &self,
        file: FileRef,
        name_hint: String,
    ) -> Result<PathBuf, String> {
        match file {
            FileRef::Local(_) if self.closing.load(Ordering::Acquire) => Err(CLOSING.to_string()),
            FileRef::Local(path) => self
                .runtime
                .spawn_blocking(move || {
                    let meta =
                        std::fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(
                            "Only regular local files (not symlinks) can be opened directly."
                                .to_string(),
                        );
                    }
                    Ok(path)
                })
                .await
                .map_err(|error| format!("The request was interrupted: {error}"))?,
            FileRef::Remote(object) => {
                let cache_dir =
                    preview::default_preview_cache_dir().map_err(|error| error.to_string())?;
                self.run(move |core| async move {
                    let ObjectRef {
                        profile_id,
                        bucket,
                        key,
                    } = object;
                    with_profile(
                        profile_id.clone(),
                        preview::download_object_to_preview_cache(
                            bucket,
                            None,
                            key,
                            name_hint,
                            cache_dir,
                            EXTERNAL_OPEN_LIMIT,
                            profile_id,
                            core.profiles(),
                            core.s3(),
                        ),
                    )
                    .await
                    .map_err(|error| error.to_string())
                })
                .await
            }
        }
    }

    /// Generates deterministic presigned download links for `1..=1,000` objects
    /// in one bucket using a single credential snapshot, cancellable via `cancel`.
    pub async fn signed_links_batch(
        &self,
        profile_id: String,
        bucket: String,
        keys: Vec<String>,
        seconds: u64,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<BatchPresignedResult, String> {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                objects::get_presigned_urls_batch(
                    bucket,
                    None,
                    keys,
                    seconds,
                    profile_id,
                    cancel,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// A link that lets anyone holding it download the object until it
    /// expires. Never log the result: it carries a signature.
    #[cfg(test)]
    pub async fn signed_link(&self, object: ObjectRef, seconds: u64) -> Result<String, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                objects::get_presigned_url(
                    bucket,
                    None,
                    key,
                    seconds,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// The object's plain address, which works only if the object can be
    /// read without credentials.
    pub async fn plain_link(&self, object: ObjectRef) -> Result<String, String> {
        let ObjectRef {
            profile_id,
            bucket,
            key,
        } = object;
        self.plain_links(profile_id, bucket, vec![key])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| "The service returned no link.".to_string())
    }

    /// The plain addresses of several objects of one bucket, in order.
    pub async fn plain_links(
        &self,
        profile_id: String,
        bucket: String,
        keys: Vec<String>,
    ) -> Result<Vec<String>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                urls::get_public_urls(
                    bucket,
                    Some(region),
                    keys,
                    None,
                    profile_id,
                    core.profiles(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// One page of an object's version history.
    pub async fn versions(
        &self,
        object: ObjectRef,
        cursor: Option<Cursor>,
    ) -> Result<History, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                versions::list_object_versions(
                    bucket,
                    region,
                    key,
                    cursor,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Queues a download of one version of an object to `path`, never over
    /// an existing file.
    pub async fn download_version(
        &self,
        object: ObjectRef,
        version_id: String,
        path: PathBuf,
        size: u64,
    ) -> Result<String, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                supas3_core::commands::version_ops::queue_version_download(
                    bucket,
                    region,
                    key,
                    version_id,
                    path,
                    size,
                    profile_id,
                    core.app(),
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Deletes one version of an object for good, if the current version is
    /// still `current_version` and the version is not the current data.
    pub async fn delete_version(
        &self,
        object: ObjectRef,
        version_id: String,
        seen: supas3_core::commands::version_ops::SeenCurrent,
        is_delete_marker: bool,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                supas3_core::commands::version_ops::delete_object_version(
                    bucket,
                    region,
                    key,
                    version_id,
                    seen,
                    is_delete_marker,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Queues a transfer that makes an older version the current one, as
    /// long as `current_version` is still the latest. Returns the job's id.
    pub async fn restore_version(
        &self,
        object: ObjectRef,
        version_id: String,
        current_version: String,
    ) -> Result<String, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                versions::restore_object_version(
                    bucket,
                    region,
                    key,
                    version_id,
                    current_version,
                    true,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                    core.app(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads one pinned object version as bounded UTF-8 text (`<= 2 MiB`) for
    /// version diffing.
    pub async fn object_version_text(
        &self,
        object: ObjectRef,
        version_id: String,
    ) -> Result<supas3_core::commands::versions::ObjectVersionText, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            with_profile(
                profile_id.clone(),
                versions::get_object_version_content(
                    bucket,
                    None,
                    key,
                    version_id,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Initiates or extends an archive restore (`RestoreObject`) for an archived
    /// object (or one of its specific versions).
    pub async fn restore_archived_object(
        &self,
        object: ObjectRef,
        version_id: Option<String>,
        days: Option<i32>,
        tier: Option<RestoreTier>,
        storage_class_hint: Option<String>,
        archive_status_hint: Option<String>,
    ) -> Result<RestoreObjectOutcome, String> {
        self.run(move |core| async move {
            let ObjectRef {
                profile_id,
                bucket,
                key,
            } = object;
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                operations::restore_archived_object(
                    bucket,
                    Some(region),
                    key,
                    version_id,
                    days,
                    tier,
                    storage_class_hint,
                    archive_status_hint,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }
}
