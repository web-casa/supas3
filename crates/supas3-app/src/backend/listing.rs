// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{BackendError, Requests, CLOSING};
use crate::listing::{sort_entries, Entry, EntryKind, Page, Sort};
use crate::location::Location;
use std::path::Path;
use std::sync::atomic::Ordering;
use supas3_core::commands::{buckets, objects};
use supas3_core::credentials::with_profile;

/// How many objects one request asks a storage service for.
const PAGE_SIZE: i32 = 500;

/// Turns one backend listing page into rows relative to `prefix`.
pub(super) fn object_page(prefix: &str, listed: objects::ListObjectsResult) -> Page {
    let folders = listed.common_prefixes.into_iter().filter_map(|folder| {
        let rest = folder.strip_prefix(prefix)?;
        // The name is what follows the current prefix, less the slash that
        // ends it. An empty segment (`a//`) has no name; show the slash. The
        // exact prefix is kept for opening the folder.
        let name = rest.strip_suffix('/').unwrap_or(rest);
        (!rest.is_empty()).then(|| Entry {
            name: if name.is_empty() { "/" } else { name }.to_string(),
            kind: EntryKind::Folder,
            size: None,
            modified: None,
            prefix: Some(folder.clone()),
        })
    });
    let files = listed.objects.into_iter().filter_map(|object| {
        // The zero-byte object that stands for the folder itself is not a row.
        let name = object.key.strip_prefix(prefix)?;
        (!name.is_empty()).then(|| Entry {
            name: name.to_string(),
            kind: EntryKind::File,
            size: u64::try_from(object.size).ok(),
            modified: object.last_modified,
            prefix: None,
        })
    });
    Page {
        entries: folders.chain(files).collect(),
        next_token: listed
            .is_truncated
            .then_some(listed.next_continuation_token)
            .flatten(),
    }
}

/// Lists a folder on this computer, sorted once in the requested order.
fn list_local_sorted(path: &Path, sort: Sort) -> Result<Page, String> {
    let read = std::fs::read_dir(path).map_err(|error| error.to_string())?;
    let mut entries = Vec::new();
    for item in read {
        let item = item.map_err(|error| error.to_string())?;
        // Follow links so a linked folder opens like a folder; a broken link
        // is still listed, as a file.
        let metadata = std::fs::metadata(item.path()).or_else(|_| item.metadata());
        let is_dir = metadata.as_ref().is_ok_and(|metadata| metadata.is_dir());
        entries.push(Entry {
            name: item.file_name().to_string_lossy().into_owned(),
            kind: if is_dir {
                EntryKind::Folder
            } else {
                EntryKind::File
            },
            size: metadata
                .as_ref()
                .ok()
                .filter(|_| !is_dir)
                .map(|metadata| metadata.len()),
            modified: metadata
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .map(format_system_time),
            prefix: None,
        });
    }
    sort_entries(&mut entries, sort);
    Ok(Page {
        entries,
        next_token: None,
    })
}

/// Lists a folder on this computer, folders first in default name order.
#[cfg(test)]
pub(super) fn list_local(path: &Path) -> Result<Page, String> {
    list_local_sorted(path, Sort::default())
}

/// Formats a file time in UTC in the same shape storage services use.
pub(super) fn format_system_time(time: std::time::SystemTime) -> String {
    let seconds = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

impl Requests {
    /// Loads one page of a location, preserving structured [`BackendError`] so
    /// panes can distinguish missing credentials from transport/S3 errors.
    pub async fn list_typed(
        &self,
        location: Location,
        token: Option<String>,
        fresh: bool,
        sort: Sort,
    ) -> Result<Page, BackendError> {
        match location {
            Location::Local(_) if self.closing.load(Ordering::Acquire) => {
                Err(BackendError::other(CLOSING))
            }
            Location::Local(path) => self
                .runtime
                .spawn_blocking(move || list_local_sorted(&path, sort))
                .await
                .map_err(|error| {
                    BackendError::other(format!("The request was interrupted: {error}"))
                })?
                .map_err(BackendError::other),
            Location::Buckets { profile_id } => {
                self.run_typed(move |core| async move {
                    let buckets = with_profile(
                        profile_id,
                        buckets::list_buckets_typed(core.profiles(), core.s3()),
                    )
                    .await
                    .map_err(BackendError::from_core)?;
                    let mut entries: Vec<Entry> = buckets
                        .into_iter()
                        .map(|bucket| Entry {
                            name: bucket.name,
                            kind: EntryKind::Bucket,
                            size: None,
                            modified: bucket.creation_date,
                            prefix: None,
                        })
                        .collect();
                    // Every bucket arrives at once, so the order the user
                    // chose can be applied in one pass.
                    sort_entries(&mut entries, sort);
                    Ok(Page {
                        entries,
                        next_token: None,
                    })
                })
                .await
            }
            Location::Objects {
                profile_id,
                bucket,
                prefix,
            } => {
                self.run_typed(move |core| async move {
                    let listed = with_profile(
                        profile_id.clone(),
                        objects::list_objects(
                            bucket,
                            None,
                            Some(prefix.clone()),
                            Some("/".into()),
                            token,
                            Some(PAGE_SIZE),
                            Some(fresh),
                            sort.backend().map(|(field, _)| field.to_string()),
                            sort.backend().map(|(_, direction)| direction.to_string()),
                            profile_id,
                            core.profiles(),
                            core.s3(),
                        ),
                    )
                    .await
                    .map_err(BackendError::from_core)?;
                    Ok(object_page(&prefix, listed))
                })
                .await
            }
        }
    }

    /// Loads one page of a location. `token` continues an earlier page;
    /// `fresh` bypasses the backend's listing cache.
    #[cfg(test)]
    pub async fn list(
        &self,
        location: Location,
        token: Option<String>,
        fresh: bool,
        sort: Sort,
    ) -> Result<Page, String> {
        self.list_typed(location, token, fresh, sort)
            .await
            .map_err(|error| error.message)
    }
}
