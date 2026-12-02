// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{is_not_found, Requests, CLOSING};
use crate::conflicts::Existing;
use crate::location::Location;
use crate::transfer_plan::Deletion;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use supas3_core::commands::{objects, operations, preview, replace};
use supas3_core::credentials::with_profile;

impl Requests {
    /// Deletes objects and whole folders from storage. Returns how many
    /// objects were removed.
    pub async fn delete(&self, deletion: Deletion) -> Result<usize, String> {
        self.run(move |core| async move {
            let Deletion {
                profile_id,
                bucket,
                keys,
                prefixes,
                ..
            } = deletion;
            let mut removed = keys.len();
            with_profile(profile_id.clone(), async {
                if !keys.is_empty() {
                    operations::delete_objects(
                        bucket.clone(),
                        None,
                        keys,
                        profile_id.clone(),
                        core.profiles(),
                        core.s3(),
                    )
                    .await?;
                }
                for prefix in prefixes {
                    removed += operations::delete_prefix(
                        bucket.clone(),
                        None,
                        prefix,
                        profile_id.clone(),
                        core.profiles(),
                        core.s3(),
                    )
                    .await?;
                }
                Ok::<_, supas3_core::error::AppError>(removed)
            })
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }
    /// Creates an empty folder: a directory on this computer, or a folder
    /// marker object in a bucket. Fails if something of that name exists.
    pub async fn create_folder(&self, location: Location, name: String) -> Result<(), String> {
        match location {
            Location::Local(_) if self.closing.load(Ordering::Acquire) => Err(CLOSING.to_string()),
            Location::Local(folder) => self
                .runtime
                .spawn_blocking(move || {
                    std::fs::create_dir(folder.join(&name)).map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| format!("The request was interrupted: {error}"))?,
            Location::Objects {
                profile_id,
                bucket,
                prefix,
            } => {
                self.run(move |core| async move {
                    with_profile(
                        profile_id.clone(),
                        operations::put_object(
                            bucket,
                            None,
                            format!("{prefix}{name}/"),
                            None,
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
            Location::Buckets { .. } => Err("Folders are created inside a bucket.".into()),
        }
    }

    /// Moves files and folders on this computer to the system's recycle
    /// bin. Fails, deleting nothing for good, where there is no recycle bin.
    pub async fn trash_local(&self, paths: Vec<PathBuf>) -> Result<usize, String> {
        if self.closing.load(Ordering::Acquire) {
            return Err(CLOSING.to_string());
        }
        let count = paths.len();
        self.runtime
            .spawn_blocking(move || move_paths_to_trash(&paths).map_err(|error| error.to_string()))
            .await
            .map_err(|error| format!("The request was interrupted: {error}"))??;
        Ok(count)
    }

    /// Renames a file or folder on this computer, never over an existing one.
    pub async fn rename_local(&self, from: PathBuf, to: PathBuf) -> Result<(), String> {
        if self.closing.load(Ordering::Acquire) {
            return Err(CLOSING.to_string());
        }
        self.runtime
            .spawn_blocking(move || {
                supas3_core::fsutil::rename_no_clobber(&from, &to).map_err(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        format!("{} already exists.", to.display())
                    } else {
                        error.to_string()
                    }
                })
            })
            .await
            .map_err(|error| format!("The request was interrupted: {error}"))?
    }

    /// Moves one object within a bucket: copies it, then deletes the source
    /// only if it is still what was copied. The target is never overwritten.
    pub async fn move_object(
        &self,
        profile_id: String,
        bucket: String,
        from: String,
        to: String,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                operations::move_object(
                    bucket.clone(),
                    None,
                    from,
                    bucket,
                    None,
                    to,
                    Some(profile_id),
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Moves a folder marker (an empty object whose key ends in `/`): writes
    /// the new marker, never over an existing one, then deletes the old one
    /// only while it still has `etag`.
    pub async fn move_folder_marker(
        &self,
        profile_id: String,
        bucket: String,
        from: String,
        to: String,
        etag: String,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            with_profile(profile_id.clone(), async {
                operations::put_object(
                    bucket.clone(),
                    None,
                    to,
                    None,
                    profile_id.clone(),
                    core.profiles(),
                    core.s3(),
                )
                .await?;
                replace::delete_object_if_unchanged(
                    bucket,
                    from,
                    etag,
                    profile_id.clone(),
                    core.profiles(),
                    core.s3(),
                )
                .await
            })
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Searches a location and everything below it for names containing
    /// `query`, up to the backend's limits on what it scans and returns.
    /// Checking `cancel` stops pagination between pages, and dropping the
    /// returned future aborts the in-flight backend task.
    pub async fn search_cancellable(
        &self,
        location: Location,
        query: String,
        cancel: Arc<AtomicBool>,
    ) -> Result<objects::SearchObjectsResult, String> {
        let Location::Objects {
            profile_id,
            bucket,
            prefix,
        } = location
        else {
            return Err("Search works inside a bucket.".into());
        };
        if self.closing.load(Ordering::Acquire) {
            return Err(CLOSING.to_string());
        }
        struct AbortOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let core = self.core.clone();
        let handle = self.runtime.spawn(async move {
            with_profile(
                profile_id.clone(),
                objects::search_objects_cancellable(
                    bucket,
                    None,
                    Some(prefix),
                    query,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                    cancel,
                ),
            )
            .await
            .map_err(|error| error.to_string())
        });
        let _abort = AbortOnDrop(handle.abort_handle());
        handle
            .await
            .map_err(|error| format!("The request was interrupted: {error}"))?
    }

    /// What is already at `target` under any of `names` (each with whether
    /// the copy's item is a folder): for files on this computer their
    /// identity, for objects their ETag.
    pub async fn existing(
        &self,
        target: Location,
        names: Vec<(String, bool)>,
    ) -> Result<Vec<Existing>, String> {
        match target {
            Location::Local(_) if self.closing.load(Ordering::Acquire) => Err(CLOSING.to_string()),
            Location::Local(folder) => self
                .runtime
                .spawn_blocking(move || {
                    let mut found = Vec::new();
                    for (name, _) in names {
                        let path = folder.join(&name);
                        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                            continue;
                        };
                        let is_folder = metadata.is_dir();
                        found.push(Existing {
                            name,
                            is_folder,
                            etag: None,
                            identity: (!is_folder)
                                .then(|| supas3_core::fsutil::FileIdentity::of(&path).ok())
                                .flatten(),
                        });
                    }
                    Ok(found)
                })
                .await
                .map_err(|error| format!("The request was interrupted: {error}"))?,
            Location::Objects {
                profile_id,
                bucket,
                prefix,
            } => {
                self.run(move |core| async move {
                    const EXISTING_CONCURRENCY: usize = 8;
                    if names.is_empty() {
                        return Ok(Vec::new());
                    }
                    let semaphore = Arc::new(tokio::sync::Semaphore::new(EXISTING_CONCURRENCY));
                    let mut set: tokio::task::JoinSet<Result<(usize, Option<Existing>), String>> =
                        tokio::task::JoinSet::new();
                    for (index, (name, is_folder)) in names.into_iter().enumerate() {
                        let permit = semaphore
                            .clone()
                            .acquire_owned()
                            .await
                            .map_err(|e| format!("Conflict check interrupted: {e}"))?;
                        let core = core.clone();
                        let profile_id = profile_id.clone();
                        let bucket = bucket.clone();
                        let prefix = prefix.clone();
                        set.spawn(async move {
                            let _permit = permit;
                            if is_folder {
                                // A folder exists if anything is under it.
                                let listed = with_profile(
                                    profile_id.clone(),
                                    objects::list_objects(
                                        bucket,
                                        None,
                                        Some(format!("{prefix}{name}/")),
                                        Some("/".into()),
                                        None,
                                        Some(1),
                                        Some(true),
                                        None,
                                        None,
                                        profile_id,
                                        core.profiles(),
                                        core.s3(),
                                    ),
                                )
                                .await
                                .map_err(|error| error.to_string())?;
                                let hit = (!listed.objects.is_empty()
                                    || !listed.common_prefixes.is_empty())
                                .then_some(Existing {
                                    name,
                                    is_folder: true,
                                    etag: None,
                                    identity: None,
                                });
                                return Ok((index, hit));
                            }
                            let head = with_profile(
                                profile_id.clone(),
                                operations::get_object_metadata(
                                    bucket,
                                    None,
                                    format!("{prefix}{name}"),
                                    profile_id,
                                    core.profiles(),
                                    core.s3(),
                                ),
                            )
                            .await;
                            match head {
                                Ok(metadata) => Ok((
                                    index,
                                    Some(Existing {
                                        name,
                                        is_folder: false,
                                        etag: metadata.e_tag,
                                        identity: None,
                                    }),
                                )),
                                Err(error) if is_not_found(&error.to_string()) => Ok((index, None)),
                                Err(error) => Err(error.to_string()),
                            }
                        });
                    }
                    let mut indexed: Vec<(usize, Existing)> = Vec::new();
                    while let Some(joined) = set.join_next().await {
                        match joined {
                            Ok(Ok((index, Some(hit)))) => indexed.push((index, hit)),
                            Ok(Ok((_, None))) => {}
                            Ok(Err(error)) => {
                                set.abort_all();
                                return Err(error);
                            }
                            Err(error) => {
                                set.abort_all();
                                return Err(format!("The request was interrupted: {error}"));
                            }
                        }
                    }
                    indexed.sort_by_key(|(index, _)| *index);
                    Ok(indexed.into_iter().map(|(_, hit)| hit).collect())
                })
                .await
            }
            Location::Buckets { .. } => Ok(Vec::new()),
        }
    }

    /// Every object under a prefix, at any depth.
    pub async fn list_keys(
        &self,
        profile_id: String,
        bucket: String,
        prefix: String,
    ) -> Result<Vec<preview::ListedKey>, String> {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                preview::list_keys(bucket, prefix, profile_id, core.profiles(), core.s3()),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }
}

/// Moves local paths to the OS recycle bin / Trash.
///
/// On macOS this selects `NSFileManager::trashItemAtURL` rather than the
/// default Finder AppleScript backend, avoiding Automation TCC prompts and
/// Finder AppleEvent timeouts.
fn move_paths_to_trash(paths: &[PathBuf]) -> Result<(), trash::Error> {
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        let mut ctx = trash::TrashContext::default();
        ctx.set_delete_method(DeleteMethod::NsFileManager);
        ctx.delete_all(paths)
    }
    #[cfg(not(target_os = "macos"))]
    {
        trash::delete_all(paths)
    }
}
