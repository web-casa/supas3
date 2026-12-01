// SPDX-License-Identifier: AGPL-3.0-or-later
//! S3-to-Local (Download) one-way synchronization primitives.
//!
//! Strictly additive / conditional-replace: never deletes local files that do
//! not exist remotely. Every remote key is validated against cross-platform
//! path-traversal, control-character, Windows device-name, Unicode NFC/NFD,
//! case-folding, and file-vs-directory collisions before any file is queued.

use crate::commands::operations::{classify_archive_state_now, storage_class_may_be_archived};
use crate::error::{AppError, Result};
use crate::fsutil::{FileIdentity, FolderIdentity};
use crate::transfer::controls::{Filters, SyncOptions};
use crate::transfer::sync::MAX_FILES;
use crate::transfer::sync_state::{self, DownloadRecord};
use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use aws_sdk_s3::Client;
use cap_std::fs::Dir;
use futures::stream::{self, StreamExt};
use icu_normalizer::ComposingNormalizerBorrowed;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_RELATIVE_PATH_BYTES: usize = 4096;
const MAX_SEGMENT_UTF8_BYTES: usize = 255;
const MAX_SEGMENT_UTF16_UNITS: usize = 255;
const MAX_DEPTH: usize = 256;
const HEAD_CONCURRENCY: usize = 8;
const SCAN_TIMEOUT: Duration = Duration::from_secs(300);

/// Pinned source & destination metadata attached to a [`crate::transfer::TransferJob`]
/// created by Cloud → Local Download Sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadSyncSource {
    pub profile_identity: String,
    #[serde(skip)]
    pub current_session: bool,
    pub root: PathBuf,
    pub folder_identity: FolderIdentity,
    pub relative: PathBuf,
    pub expected_etag: String,
    pub expected_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_local_identity: Option<FileIdentity>,
}

/// Classification of one remote object in a Download Sync preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAction {
    New,
    Changed,
    Unverified,
    Unchanged,
    Skipped,
    Filtered,
    Archived,
    Blocked,
}

impl DownloadAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::New => "New",
            Self::Changed => "Changed",
            Self::Unverified => "Unverified",
            Self::Unchanged => "Unchanged",
            Self::Skipped => "Skipped",
            Self::Filtered => "Filtered",
            Self::Archived => "Archived",
            Self::Blocked => "Blocked",
        }
    }
}

/// One queued item produced by [`compare_download_options`].
#[derive(Debug, Clone)]
pub struct DownloadPlanItem {
    pub key: String,
    pub size: u64,
    pub action: DownloadAction,
    pub source: DownloadSyncSource,
}

/// Summary of one preview entry for UI display.
#[derive(Debug, Clone)]
pub struct DownloadPreviewEntry {
    pub key: String,
    pub size: u64,
    pub action: DownloadAction,
    pub detail: Option<String>,
}

/// Full outcome of [`compare_download_options`].
#[derive(Debug, Clone)]
pub struct DownloadComparison {
    pub target_canonical_path: PathBuf,
    pub target_folder_identity: FolderIdentity,
    pub target_existing_files: usize,
    pub target_has_prior_sync_records: bool,
    pub entries: Vec<DownloadPreviewEntry>,
    pub new_files: usize,
    pub changed_files: usize,
    pub unverified_files: usize,
    pub unchanged_files: usize,
    pub other_side_only_files: usize,
    pub transfer_bytes: u64,
    pub filtered_files: usize,
    pub skipped_files: usize,
    pub archived_files: usize,
    pub blocked_entries: usize,
    pub items: Vec<DownloadPlanItem>,
}

/// Outcome of validating a remote S3 key for local relative path mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelativePathOutcome {
    /// Zero-byte directory placeholder (`foo/`) or empty relative key.
    SkipDirectoryMarker,
    /// Validated cross-platform relative path and its normal segments.
    Valid(PathBuf, Vec<String>),
    /// Unsafe or unmappable key; must be blocked fail-closed.
    Blocked(String),
}

fn normalize_windows_device_stem(segment: &str) -> String {
    let base = segment.split('.').next().unwrap_or("").trim_end();
    base.chars()
        .map(|ch| match ch {
            '\u{00B9}' => '1', // superscript 1 (COM¹ / LPT¹)
            '\u{00B2}' => '2', // superscript 2 (COM² / LPT²)
            '\u{00B3}' => '3', // superscript 3 (COM³ / LPT³)
            other => other.to_ascii_uppercase(),
        })
        .collect()
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = normalize_windows_device_stem(segment);
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Validates and maps an S3 object key (under `prefix`) to a safe, portable
/// relative path. Rejects traversal, backslashes, control characters on all
/// platforms, Windows reserved names (including `¹²³` superscript variants) and
/// forbidden characters, trailing dots/spaces, oversized segments, and non-zero
/// trailing-slash keys.
pub fn validate_download_relative_path(prefix: &str, key: &str, size: u64) -> RelativePathOutcome {
    let Some(rel) = key.strip_prefix(prefix) else {
        return RelativePathOutcome::Blocked(format!(
            "Object key '{key}' lies outside the sync prefix '{prefix}'."
        ));
    };
    if rel.is_empty() {
        return RelativePathOutcome::SkipDirectoryMarker;
    }
    if rel.ends_with('/') {
        return if size == 0 {
            RelativePathOutcome::SkipDirectoryMarker
        } else {
            RelativePathOutcome::Blocked(format!(
                "Object key '{key}' ends with '/' but has {size} bytes of data and cannot be mapped to a local file."
            ))
        };
    }
    if rel.starts_with('/') {
        return RelativePathOutcome::Blocked(format!(
            "Object key '{key}' produces a leading '/' relative path."
        ));
    }
    if rel.len() > MAX_RELATIVE_PATH_BYTES {
        return RelativePathOutcome::Blocked(format!(
            "Relative path for '{key}' exceeds {MAX_RELATIVE_PATH_BYTES} bytes."
        ));
    }
    if rel.contains('\\') || rel.contains('\0') {
        return RelativePathOutcome::Blocked(format!(
            "Object key '{key}' contains a forbidden backslash or NUL character."
        ));
    }
    if rel.chars().any(char::is_control) {
        return RelativePathOutcome::Blocked(format!(
            "Object key '{key}' contains a control character."
        ));
    }

    let mut segments = Vec::new();
    let mut path = PathBuf::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return RelativePathOutcome::Blocked(format!(
                "Object key '{key}' contains an invalid or empty path segment."
            ));
        }
        if seg.len() > MAX_SEGMENT_UTF8_BYTES
            || seg.encode_utf16().count() > MAX_SEGMENT_UTF16_UNITS
        {
            return RelativePathOutcome::Blocked(format!(
                "Path segment '{seg}' in '{key}' exceeds filesystem length limits."
            ));
        }
        if seg
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return RelativePathOutcome::Blocked(format!(
                "Path segment '{seg}' in '{key}' contains a character forbidden on Windows."
            ));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return RelativePathOutcome::Blocked(format!(
                "Path segment '{seg}' in '{key}' ends with a trailing dot or space."
            ));
        }
        if is_windows_reserved_device_name(seg) {
            return RelativePathOutcome::Blocked(format!(
                "Path segment '{seg}' in '{key}' is a reserved Windows device name."
            ));
        }
        segments.push(seg.to_string());
        path.push(seg);
    }

    if segments.len() > MAX_DEPTH {
        return RelativePathOutcome::Blocked(format!(
            "Object key '{key}' exceeds maximum nesting depth of {MAX_DEPTH}."
        ));
    }

    RelativePathOutcome::Valid(path, segments)
}

#[derive(Debug, Clone)]
pub struct LocalExistingFile {
    pub size: u64,
    pub identity: FileIdentity,
}

/// Snapshot of a verified local target folder collected without hashing files
/// up front.
pub struct LocalTargetInventory {
    pub canonical_root: PathBuf,
    pub folder_identity: FolderIdentity,
    pub root_dir: Arc<Dir>,
    pub case_insensitive: bool,
    pub existing_files: HashMap<PathBuf, LocalExistingFile>,
    pub existing_dirs: HashSet<PathBuf>,
    pub unsafe_local_paths: HashMap<PathBuf, String>,
    pub orphan_temp_files: Vec<PathBuf>,
}

fn io_error(err: impl std::fmt::Display) -> AppError {
    AppError::IoError(err.to_string())
}

/// Opens and verifies `root`, checks `expected_identity` if supplied, probes
/// case sensitivity, and enumerates existing local files/directories without
/// hashing file contents up front. Ignores `.supas3-*.part` temporary files.
pub fn scan_local_target_folder(
    root: &Path,
    expected_identity: Option<FolderIdentity>,
) -> Result<LocalTargetInventory> {
    let (canonical_root, dir_file, folder_identity) =
        crate::fsutil::open_verified_folder(root).map_err(io_error)?;
    if let Some(expected) = expected_identity {
        if folder_identity != expected {
            return Err(AppError::ConfigError(
                "The local folder was replaced or moved since this job was approved. Edit the job to review and re-approve it."
                    .into(),
            ));
        }
    }
    let root_dir = Arc::new(Dir::from_std_file(dir_file));
    let case_insensitive = crate::fsutil::is_dir_case_insensitive(&root_dir);
    let deadline = Instant::now() + SCAN_TIMEOUT;

    let mut existing_files = HashMap::new();
    let mut existing_dirs = HashSet::new();
    let mut unsafe_local_paths = HashMap::new();
    let mut orphan_temp_files = Vec::new();
    let mut pending_dirs = vec![PathBuf::new()];

    while let Some(rel_dir) = pending_dirs.pop() {
        if Instant::now() > deadline {
            return Err(io_error("Local target folder scan timed out."));
        }
        if rel_dir.components().count() > MAX_DEPTH {
            return Err(io_error("Local folder nesting exceeds maximum depth."));
        }
        let dir_handle =
            crate::fsutil::open_subdir_nofollow(&root_dir, &rel_dir).map_err(io_error)?;
        let entries = dir_handle.entries().map_err(io_error)?;
        for entry in entries {
            if Instant::now() > deadline {
                return Err(io_error("Local target folder scan timed out."));
            }
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            let relative = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel_dir.join(&name)
            };
            let is_temp = name
                .to_str()
                .is_some_and(crate::transfer::download::is_temp_name);
            let meta = match dir_handle.symlink_metadata(&name) {
                Ok(m) => m,
                Err(err) if is_temp && err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_error(err)),
            };
            let is_reparse = {
                #[cfg(windows)]
                {
                    use cap_std::fs::MetadataExt as _;
                    (meta.file_attributes()
                        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT)
                        != 0
                }
                #[cfg(not(windows))]
                {
                    false
                }
            };
            if meta.is_symlink() || is_reparse {
                unsafe_local_paths.insert(
                    relative,
                    "Local destination path is a symbolic link or reparse point.".into(),
                );
                continue;
            }
            if meta.is_dir() {
                existing_dirs.insert(relative.clone());
                pending_dirs.push(relative);
                continue;
            }
            if !meta.is_file() {
                unsafe_local_paths.insert(
                    relative,
                    "Local destination path is not a regular file.".into(),
                );
                continue;
            }
            if is_temp {
                orphan_temp_files.push(relative);
                continue;
            }
            let identity = FileIdentity::in_dir_nofollow(&dir_handle, &name).map_err(io_error)?;
            existing_files.insert(
                relative,
                LocalExistingFile {
                    size: identity.size,
                    identity,
                },
            );
        }
    }

    Ok(LocalTargetInventory {
        canonical_root,
        folder_identity,
        root_dir,
        case_insensitive,
        existing_files,
        existing_dirs,
        unsafe_local_paths,
        orphan_temp_files,
    })
}

/// Safely removes stale `.supas3-*.part` regular files inside a verified
/// Download Sync root (called under folder synchronization so no active
/// download's temp file is disturbed).
pub fn cleanup_orphan_temp_files(root: &Path, expected_identity: FolderIdentity) -> Result<usize> {
    cleanup_orphan_temp_files_except(root, expected_identity, &HashSet::new())
}

/// Removes stale `.supas3-*.part` regular files inside `root` while preserving
/// any `temporary_name` in `protected_temp_names` and opening every nested
/// directory via strict `O_NOFOLLOW` handles.
pub fn cleanup_orphan_temp_files_except(
    root: &Path,
    expected_identity: FolderIdentity,
    protected_temp_names: &HashSet<String>,
) -> Result<usize> {
    let (_canonical, dir_file, actual_identity) =
        crate::fsutil::open_verified_folder(root).map_err(io_error)?;
    if actual_identity != expected_identity {
        return Err(AppError::ConfigError(
            "Local folder changed before cleaning stale temporary files.".into(),
        ));
    }
    let root_dir = Dir::from_std_file(dir_file);
    let mut removed = 0usize;
    let mut pending = vec![PathBuf::new()];
    while let Some(rel_dir) = pending.pop() {
        if rel_dir.components().count() > MAX_DEPTH {
            continue;
        }
        let Ok(dir_handle) = crate::fsutil::open_subdir_nofollow(&root_dir, &rel_dir) else {
            continue;
        };
        let Ok(entries) = dir_handle.entries() else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok(meta) = dir_handle.symlink_metadata(&name) else {
                continue;
            };
            if meta.is_symlink() {
                continue;
            }
            if meta.is_dir() {
                let child = if rel_dir.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    rel_dir.join(&name)
                };
                pending.push(child);
            } else if meta.is_file()
                && name.to_str().is_some_and(|s| {
                    crate::transfer::download::is_temp_name(s) && !protected_temp_names.contains(s)
                })
                && dir_handle.remove_file(&name).is_ok()
            {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Opens an existing local file inside `root_dir` without following symlinks
/// (or blocking on FIFOs) and computes `(size, sha256_hex, md5_hex, FileIdentity)`
/// from that same open handle.
fn hash_local_file_in_root(
    root_dir: &Dir,
    relative: &Path,
    deadline: Instant,
) -> Result<(u64, String, String, FileIdentity)> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(io_error("Invalid relative local path"));
    }
    let parent_dir = match relative.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            crate::fsutil::open_subdir_nofollow(root_dir, p).map_err(io_error)?
        }
        _ => root_dir.try_clone().map_err(io_error)?,
    };
    let leaf = relative
        .file_name()
        .ok_or_else(|| io_error("Invalid local leaf name"))?;
    let mut std_file =
        crate::fsutil::open_regular_file_in_dir_nofollow(&parent_dir, leaf, false, true)
            .map_err(io_error)?;
    let identity = FileIdentity::of_file(&std_file).map_err(io_error)?;
    let mut sha = Sha256::new();
    let mut md5 = md5::Md5::new();
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        if Instant::now() > deadline {
            return Err(io_error("Local file hashing timed out."));
        }
        let n = std_file.read(&mut buffer).map_err(io_error)?;
        if n == 0 {
            break;
        }
        sha.update(&buffer[..n]);
        md5.update(&buffer[..n]);
        bytes += n as u64;
    }
    Ok((
        bytes,
        format!("{:x}", sha.finalize()),
        format!("{:x}", md5.finalize()),
        identity,
    ))
}

fn is_strong_md5_etag(head: &HeadObjectOutput) -> Option<&str> {
    let encryption = head.server_side_encryption().map(|s| s.as_str());
    if !matches!(encryption, None | Some("AES256")) || head.sse_customer_algorithm().is_some() {
        return None;
    }
    let raw = head.e_tag()?.trim().trim_matches('"');
    if raw.len() == 32 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(raw)
    } else {
        None
    }
}

/// Normalizes a path segment sequence into a canonical collision key:
/// NFC normalization always (catches macOS NFC/NFD collisions), plus
/// lowercase folding when `case_insensitive` is true.
fn collision_key(segments: &[String], case_insensitive: bool) -> String {
    let nfc = ComposingNormalizerBorrowed::new_nfc();
    segments
        .iter()
        .map(|s| {
            let norm = nfc.normalize(s);
            if case_insensitive {
                norm.to_lowercase()
            } else {
                norm.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

struct RemoteCandidate {
    key: String,
    size: u64,
    list_etag: Option<String>,
    list_storage_class: Option<String>,
    relative: PathBuf,
    segments: Vec<String>,
}

/// Compares a remote bucket/prefix against a verified local target folder for
/// Cloud → Local Download Sync.
#[allow(clippy::too_many_arguments)]
pub async fn compare_download_options(
    client: &Client,
    bucket_name: &str,
    prefix: &str,
    inventory: LocalTargetInventory,
    options: &SyncOptions,
    profile_identity: &str,
    upload_records: &HashMap<String, String>,
    download_records: &HashMap<String, DownloadRecord>,
    has_prior_sync_records: bool,
) -> Result<DownloadComparison> {
    let filters = Filters::new(options)?;
    let deadline = Instant::now() + SCAN_TIMEOUT;

    let remote_objects = tokio::time::timeout(
        SCAN_TIMEOUT,
        crate::s3::listing::list_recursive(client, bucket_name, prefix),
    )
    .await
    .map_err(|_| AppError::S3Error("Listing remote folder timed out.".into()))??;

    let mut entries = Vec::new();
    let mut filtered_files = 0usize;
    let mut blocked_entries = 0usize;
    let mut candidates = Vec::new();

    for obj in remote_objects {
        let Some(key) = obj.key().map(str::to_string) else {
            continue;
        };
        let size = obj.size().unwrap_or(0).max(0) as u64;
        match validate_download_relative_path(prefix, &key, size) {
            RelativePathOutcome::SkipDirectoryMarker => continue,
            RelativePathOutcome::Blocked(reason) => {
                // Only block if the raw relative suffix wasn't explicitly excluded by filters?
                // Even unsafe keys under prefix must be filtered if they match an exclude pattern,
                // otherwise blocked fail-closed so the user can either exclude them or fix them.
                let rel_raw = key.strip_prefix(prefix).unwrap_or(&key);
                if !filters.accepts(rel_raw) {
                    filtered_files += 1;
                    entries.push(DownloadPreviewEntry {
                        key,
                        size,
                        action: DownloadAction::Filtered,
                        detail: None,
                    });
                } else {
                    blocked_entries += 1;
                    entries.push(DownloadPreviewEntry {
                        key,
                        size,
                        action: DownloadAction::Blocked,
                        detail: Some(reason),
                    });
                }
                continue;
            }
            RelativePathOutcome::Valid(relative, segments) => {
                let rel_slash = segments.join("/");
                if !filters.accepts(&rel_slash) {
                    filtered_files += 1;
                    entries.push(DownloadPreviewEntry {
                        key,
                        size,
                        action: DownloadAction::Filtered,
                        detail: None,
                    });
                    continue;
                }
                if candidates.len() >= MAX_FILES {
                    return Err(AppError::ConfigError(format!(
                        "Download sync is limited to {MAX_FILES} files. Choose a smaller prefix or add filters."
                    )));
                }
                candidates.push(RemoteCandidate {
                    key,
                    size,
                    list_etag: obj.e_tag().map(str::to_string),
                    list_storage_class: obj.storage_class().map(|s| s.as_str().to_string()),
                    relative,
                    segments,
                });
            }
        }
    }

    // Detect all 4 collision classes across accepted candidates:
    // 1. Unicode NFC/NFD collisions (all platforms)
    // 2. Case-folding collisions (when target volume is case-insensitive)
    // 3. Remote file-vs-dir collisions (`a` and `a/b`)
    // 4. Remote-vs-local type/symlink collisions
    let mut blocked_reasons: HashMap<usize, String> = HashMap::new();

    // Map canonical file paths and canonical ancestor directories.
    let mut file_keys_seen: HashMap<String, Vec<usize>> = HashMap::new();
    let mut dir_keys_seen: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, cand) in candidates.iter().enumerate() {
        let fkey = collision_key(&cand.segments, inventory.case_insensitive);
        file_keys_seen.entry(fkey).or_default().push(idx);
        for depth in 1..cand.segments.len() {
            let dkey = collision_key(&cand.segments[..depth], inventory.case_insensitive);
            dir_keys_seen.entry(dkey).or_default().push(idx);
        }
    }
    for indices in file_keys_seen.values() {
        if indices.len() > 1 {
            let sample = indices
                .iter()
                .take(2)
                .map(|&i| candidates[i].key.as_str())
                .collect::<Vec<_>>()
                .join("' and '");
            let reason = format!(
                "Path collision on this filesystem between '{sample}' (Unicode normalization or case conflict)."
            );
            for &i in indices {
                blocked_reasons.entry(i).or_insert_with(|| reason.clone());
            }
        }
    }
    for (fkey, file_idxs) in &file_keys_seen {
        if let Some(dir_idxs) = dir_keys_seen.get(fkey) {
            let reason =
                "Remote path collision: a file key shares the same path as a directory prefix."
                    .to_string();
            for &i in file_idxs.iter().chain(dir_idxs.iter()) {
                blocked_reasons.entry(i).or_insert_with(|| reason.clone());
            }
        }
    }

    // Build canonical lookup maps for local existing files/dirs/unsafe paths
    // so case-insensitive / NFC-normalized local collisions are caught too.
    let local_norm_key = |path: &Path| -> Option<String> {
        let segs: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?;
        Some(collision_key(&segs, inventory.case_insensitive))
    };
    let mut local_unsafe_by_norm: HashMap<String, String> = HashMap::new();
    for (path, reason) in &inventory.unsafe_local_paths {
        if let Some(norm) = local_norm_key(path) {
            local_unsafe_by_norm.insert(norm, reason.clone());
        }
    }
    let mut local_files_by_norm: HashMap<String, PathBuf> = HashMap::new();
    for path in inventory.existing_files.keys() {
        if let Some(norm) = local_norm_key(path) {
            if let Some(prev) = local_files_by_norm.get(&norm) {
                if prev != path {
                    local_unsafe_by_norm.insert(
                        norm,
                        "Multiple local files collide under case or Unicode normalization.".into(),
                    );
                }
            } else {
                local_files_by_norm.insert(norm, path.clone());
            }
        }
    }
    let mut local_dirs_by_norm: HashSet<String> = HashSet::new();
    for path in &inventory.existing_dirs {
        if let Some(norm) = local_norm_key(path) {
            if local_files_by_norm.contains_key(&norm) {
                local_unsafe_by_norm.insert(
                    norm,
                    "Local file and directory collide under case or Unicode normalization.".into(),
                );
            } else {
                local_dirs_by_norm.insert(norm);
            }
        }
    }

    for (idx, cand) in candidates.iter().enumerate() {
        if blocked_reasons.contains_key(&idx) {
            continue;
        }
        // Check every ancestor segment against local files / symlinks.
        for depth in 1..cand.segments.len() {
            let anc = collision_key(&cand.segments[..depth], inventory.case_insensitive);
            if let Some(reason) = local_unsafe_by_norm.get(&anc) {
                blocked_reasons.insert(idx, format!("Ancestor path blocked: {reason}"));
                break;
            }
            if local_files_by_norm.contains_key(&anc) {
                blocked_reasons.insert(
                    idx,
                    "Local type conflict: an ancestor directory path is already a local file."
                        .into(),
                );
                break;
            }
        }
        if blocked_reasons.contains_key(&idx) {
            continue;
        }
        let target_norm = collision_key(&cand.segments, inventory.case_insensitive);
        if let Some(reason) = local_unsafe_by_norm.get(&target_norm) {
            blocked_reasons.insert(idx, reason.clone());
        } else if local_dirs_by_norm.contains(&target_norm) {
            blocked_reasons.insert(
                idx,
                "Local type conflict: destination path is already a local directory.".into(),
            );
        }
    }

    // Track which local files are matched by remote candidates so we can count
    // `other_side_only_files` (existing local files untouched by this sync).
    let mut matched_local_paths: HashSet<PathBuf> = HashSet::new();
    let mut to_head: Vec<(usize, Option<PathBuf>)> = Vec::new();
    let mut ready_new: Vec<usize> = Vec::new();
    let mut skipped_files = 0usize;

    for (idx, cand) in candidates.iter().enumerate() {
        if let Some(reason) = blocked_reasons.remove(&idx) {
            blocked_entries += 1;
            entries.push(DownloadPreviewEntry {
                key: cand.key.clone(),
                size: cand.size,
                action: DownloadAction::Blocked,
                detail: Some(reason),
            });
            continue;
        }
        let target_norm = collision_key(&cand.segments, inventory.case_insensitive);
        let existing_local_path = local_files_by_norm.get(&target_norm).cloned();
        if let Some(ref lp) = existing_local_path {
            if !inventory.case_insensitive && lp != &cand.relative {
                blocked_entries += 1;
                entries.push(DownloadPreviewEntry {
                    key: cand.key.clone(),
                    size: cand.size,
                    action: DownloadAction::Blocked,
                    detail: Some(
                        "Local filename differs in Unicode normalization (NFC vs NFD) on a byte-exact filesystem."
                            .into(),
                    ),
                });
                continue;
            }
            matched_local_paths.insert(lp.clone());
        }

        if existing_local_path.is_some() && options.skip_existing {
            skipped_files += 1;
            entries.push(DownloadPreviewEntry {
                key: cand.key.clone(),
                size: cand.size,
                action: DownloadAction::Skipped,
                detail: None,
            });
            continue;
        }

        let needs_head = existing_local_path.is_some()
            || storage_class_may_be_archived(cand.list_storage_class.as_deref())
            || cand
                .list_etag
                .as_deref()
                .is_none_or(|e| !crate::s3::guard::same_etag(e, e));

        if needs_head {
            to_head.push((idx, existing_local_path));
        } else {
            ready_new.push(idx);
        }
    }

    // Execute bounded concurrent HeadObject calls.
    let head_results: Vec<(usize, Option<PathBuf>, Result<HeadObjectOutput>)> =
        stream::iter(to_head.into_iter().map(|(idx, local_path)| {
            let client = client.clone();
            let bucket = bucket_name.to_string();
            let key = candidates[idx].key.clone();
            async move {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return (
                        idx,
                        local_path,
                        Err(AppError::S3Error("Comparison timed out.".into())),
                    );
                }
                let res = tokio::time::timeout(
                    remaining.min(Duration::from_secs(60)),
                    client.head_object().bucket(&bucket).key(&key).send(),
                )
                .await
                .map_err(|_| AppError::S3Error(format!("HEAD timed out for {key}")))
                .and_then(|r| {
                    r.map_err(|e| AppError::S3Error(format!("Cannot inspect {key}: {e}")))
                });
                (idx, local_path, res)
            }
        }))
        .buffer_unordered(HEAD_CONCURRENCY)
        .collect()
        .await;

    let mut new_files = 0usize;
    let mut changed_files = 0usize;
    let mut unverified_files = 0usize;
    let mut unchanged_files = 0usize;
    let mut archived_files = 0usize;
    let mut transfer_bytes = 0u64;
    let mut items = Vec::new();

    // Queue fast-path New items (no local file, non-archived storage class, list ETag present).
    for idx in ready_new {
        let cand = &candidates[idx];
        let etag = cand.list_etag.clone().unwrap_or_default();
        new_files += 1;
        transfer_bytes = transfer_bytes.saturating_add(cand.size);
        entries.push(DownloadPreviewEntry {
            key: cand.key.clone(),
            size: cand.size,
            action: DownloadAction::New,
            detail: None,
        });
        items.push(DownloadPlanItem {
            key: cand.key.clone(),
            size: cand.size,
            action: DownloadAction::New,
            source: DownloadSyncSource {
                profile_identity: profile_identity.to_string(),
                current_session: true,
                root: inventory.canonical_root.clone(),
                folder_identity: inventory.folder_identity,
                relative: cand.relative.clone(),
                expected_etag: etag,
                expected_size: cand.size,
                expected_version_id: None,
                replace_local_identity: None,
            },
        });
    }

    // Process HEAD-inspected items.
    for (idx, existing_local_path, head_res) in head_results {
        let head = head_res?;
        let cand = &candidates[idx];

        if head.sse_customer_algorithm().is_some() {
            blocked_entries += 1;
            entries.push(DownloadPreviewEntry {
                key: cand.key.clone(),
                size: cand.size,
                action: DownloadAction::Blocked,
                detail: Some(
                    "Object uses SSE-C customer-provided encryption and cannot be synced.".into(),
                ),
            });
            continue;
        }

        let archive_state = classify_archive_state_now(
            head.storage_class()
                .map(|s| s.as_str())
                .or(cand.list_storage_class.as_deref()),
            head.archive_status().map(|s| s.as_str()),
            head.restore(),
        );
        if !archive_state.is_readable() {
            archived_files += 1;
            entries.push(DownloadPreviewEntry {
                key: cand.key.clone(),
                size: cand.size,
                action: DownloadAction::Archived,
                detail: archive_state.refusal_reason(),
            });
            continue;
        }

        let remote_size = head
            .content_length()
            .filter(|n| *n >= 0)
            .map(|n| n as u64)
            .unwrap_or(cand.size);
        let Some(etag) = head
            .e_tag()
            .filter(|e| crate::s3::guard::same_etag(e, e))
            .map(str::to_string)
        else {
            blocked_entries += 1;
            entries.push(DownloadPreviewEntry {
                key: cand.key.clone(),
                size: remote_size,
                action: DownloadAction::Blocked,
                detail: Some(
                    "Remote object does not expose a strong ETag required for safe download sync."
                        .into(),
                ),
            });
            continue;
        };
        let version_id = head
            .version_id()
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        let Some(local_rel) = existing_local_path else {
            new_files += 1;
            transfer_bytes = transfer_bytes.saturating_add(remote_size);
            entries.push(DownloadPreviewEntry {
                key: cand.key.clone(),
                size: remote_size,
                action: DownloadAction::New,
                detail: None,
            });
            items.push(DownloadPlanItem {
                key: cand.key.clone(),
                size: remote_size,
                action: DownloadAction::New,
                source: DownloadSyncSource {
                    profile_identity: profile_identity.to_string(),
                    current_session: true,
                    root: inventory.canonical_root.clone(),
                    folder_identity: inventory.folder_identity,
                    relative: cand.relative.clone(),
                    expected_etag: etag,
                    expected_size: remote_size,
                    expected_version_id: version_id,
                    replace_local_identity: None,
                },
            });
            continue;
        };

        let existing_meta = inventory
            .existing_files
            .get(&local_rel)
            .cloned()
            .ok_or_else(|| io_error("Local file vanished during preview."))?;

        let rel_norm_slash = sync_state::normalized_relative_key(&local_rel);
        let dl_rec_key = sync_state::download_record_key(
            profile_identity,
            inventory.folder_identity,
            bucket_name,
            &rel_norm_slash,
            &cand.key,
        );
        let dl_rec = download_records.get(&dl_rec_key);

        // Fast-path 1: if file sizes differ, we know it is Changed without reading disk!
        // Fast-path 2: if `DownloadRecord.local_identity` (including ctime/mtime/inode/size)
        // and remote `(size, ETag, version_id)` all match, it is Unchanged in O(1) with zero I/O!
        let (action, pinned_identity) = if existing_meta.size != remote_size {
            (DownloadAction::Changed, existing_meta.identity)
        } else if sync_state::downloaded_unchanged_by_identity(
            &head,
            existing_meta.identity,
            dl_rec,
        ) {
            (DownloadAction::Unchanged, existing_meta.identity)
        } else {
            let root_for_hash = inventory.root_dir.clone();
            let rel_for_hash = local_rel.clone();
            let (local_size, local_sha256, local_md5, fresh_id) =
                tokio::task::spawn_blocking(move || {
                    hash_local_file_in_root(&root_for_hash, &rel_for_hash, deadline)
                })
                .await
                .map_err(|e| io_error(e.to_string()))??;

            if local_size != remote_size {
                (DownloadAction::Changed, fresh_id)
            } else {
                let upload_rec_key =
                    sync_state::record_key(profile_identity, bucket_name, &cand.key);
                let is_strong_md5 = is_strong_md5_etag(&head);
                let unchanged_by_md5 =
                    is_strong_md5.is_some_and(|m| m.eq_ignore_ascii_case(&local_md5));
                let unchanged_by_upload = sync_state::uploaded_unchanged(
                    &head,
                    local_size,
                    &local_sha256,
                    upload_records.get(&upload_rec_key),
                );
                let unchanged_by_download =
                    sync_state::downloaded_unchanged(&head, local_size, &local_sha256, dl_rec);

                if unchanged_by_md5 || unchanged_by_upload || unchanged_by_download {
                    (DownloadAction::Unchanged, fresh_id)
                } else if is_strong_md5.is_some()
                    || sync_state::downloaded_remote_etag_unchanged(&head, dl_rec)
                    || sync_state::downloaded_local_unchanged(local_size, &local_sha256, dl_rec)
                {
                    (DownloadAction::Changed, fresh_id)
                } else {
                    (DownloadAction::Unverified, fresh_id)
                }
            }
        };

        entries.push(DownloadPreviewEntry {
            key: cand.key.clone(),
            size: remote_size,
            action,
            detail: None,
        });
        match action {
            DownloadAction::Unchanged => unchanged_files += 1,
            DownloadAction::Changed => {
                changed_files += 1;
                transfer_bytes = transfer_bytes.saturating_add(remote_size);
                items.push(DownloadPlanItem {
                    key: cand.key.clone(),
                    size: remote_size,
                    action,
                    source: DownloadSyncSource {
                        profile_identity: profile_identity.to_string(),
                        current_session: true,
                        root: inventory.canonical_root.clone(),
                        folder_identity: inventory.folder_identity,
                        relative: local_rel,
                        expected_etag: etag,
                        expected_size: remote_size,
                        expected_version_id: version_id,
                        replace_local_identity: Some(pinned_identity),
                    },
                });
            }
            DownloadAction::Unverified => {
                unverified_files += 1;
                transfer_bytes = transfer_bytes.saturating_add(remote_size);
                items.push(DownloadPlanItem {
                    key: cand.key.clone(),
                    size: remote_size,
                    action,
                    source: DownloadSyncSource {
                        profile_identity: profile_identity.to_string(),
                        current_session: true,
                        root: inventory.canonical_root.clone(),
                        folder_identity: inventory.folder_identity,
                        relative: local_rel,
                        expected_etag: etag,
                        expected_size: remote_size,
                        expected_version_id: version_id,
                        replace_local_identity: Some(pinned_identity),
                    },
                });
            }
            _ => {}
        }
    }

    entries.sort_by(|a, b| a.key.cmp(&b.key));
    items.sort_by(|a, b| a.key.cmp(&b.key));

    let other_side_only_files = inventory
        .existing_files
        .keys()
        .filter(|path| !matched_local_paths.contains(*path))
        .count();

    Ok(DownloadComparison {
        target_canonical_path: inventory.canonical_root,
        target_folder_identity: inventory.folder_identity,
        target_existing_files: inventory.existing_files.len(),
        target_has_prior_sync_records: has_prior_sync_records,
        entries,
        new_files,
        changed_files,
        unverified_files,
        unchanged_files,
        other_side_only_files,
        transfer_bytes,
        filtered_files,
        skipped_files,
        archived_files,
        blocked_entries,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_validation_rejects_traversal_controls_reserved_superscripts_and_nonzero_dir_keys() {
        assert_eq!(
            validate_download_relative_path("p/", "p/sub/", 0),
            RelativePathOutcome::SkipDirectoryMarker
        );
        assert!(matches!(
            validate_download_relative_path("p/", "p/sub/", 12),
            RelativePathOutcome::Blocked(_)
        ));
        for bad in [
            "other/a.txt",
            "p//a.txt",
            "p/a//b.txt",
            "p/./a.txt",
            "p/../escape.txt",
            "p/a\\b.txt",
            "p/a\0b.txt",
            "p/a\nb.txt",
            "p/a\x1fb.txt",
            "p/bad:stream.txt",
            "p/bad?.txt",
            "p/trailing.",
            "p/trailing ",
            "p/CON",
            "p/con.txt",
            "p/CON .txt",
            "p/COM1.log",
            "p/COM\u{00B9}.log", // COM¹
            "p/LPT\u{00B2}",     // LPT²
            "p/LPT\u{00B3}.txt", // LPT³
            "p/CONIN$",
            "p/NUL.tar.gz",
        ] {
            assert!(
                matches!(
                    validate_download_relative_path("p/", bad, 5),
                    RelativePathOutcome::Blocked(_)
                ),
                "expected Blocked for {bad:?}"
            );
        }
        assert_eq!(
            validate_download_relative_path("p/", "p/docs/report-2026.txt", 5),
            RelativePathOutcome::Valid(
                PathBuf::from("docs").join("report-2026.txt"),
                vec!["docs".into(), "report-2026.txt".into()]
            )
        );
    }

    #[test]
    fn nfc_nfd_and_case_collision_keys_match() {
        let nfc = vec!["caf\u{00E9}.txt".to_string()];
        let nfd = vec!["cafe\u{0301}.txt".to_string()];
        assert_eq!(collision_key(&nfc, false), collision_key(&nfd, false));
        assert_eq!(
            collision_key(&["Report.TXT".into()], true),
            collision_key(&["report.txt".into()], true)
        );
        assert_ne!(
            collision_key(&["Report.TXT".into()], false),
            collision_key(&["report.txt".into()], false)
        );
    }

    #[tokio::test]
    async fn download_compare_detects_collisions_archives_local_only_and_download_records() {
        use crate::commands::test_s3::{response, scripted_client};
        use crate::transfer::sync_state::DownloadRecord;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("local_only.txt"), b"keep-me").unwrap();
        std::fs::write(root.join("same_md5.txt"), b"hello").unwrap();
        std::fs::write(root.join("changed_size.txt"), b"old").unwrap();
        std::fs::write(root.join("multipart_same.bin"), b"12345").unwrap();
        std::fs::write(root.join("unverified.bin"), b"12345").unwrap();
        std::fs::create_dir(root.join("dir_conflict")).unwrap();
        // Orphan temp file must be ignored and NOT counted as local_only.
        std::fs::write(
            root.join(format!(".supas3-{}.part", uuid::Uuid::new_v4())),
            b"stale",
        )
        .unwrap();

        let inv = scan_local_target_folder(root, None).unwrap();
        let fid = inv.folder_identity;

        let mut sha = Sha256::new();
        sha.update(b"12345");
        let mp_sha = format!("{:x}", sha.finalize());

        let mut download_records = HashMap::new();
        download_records.insert(
            sync_state::download_record_key(
                "prof",
                fid,
                "bucket",
                "multipart_same.bin",
                "p/multipart_same.bin",
            ),
            DownloadRecord {
                etag: "\"mp-etag-2\"".into(),
                size: 5,
                local_sha256: mp_sha,
                version_id: None,
                local_identity: None,
                updated_at: 100,
            },
        );

        let list_xml = r#"<ListBucketResult><IsTruncated>false</IsTruncated>
          <Contents><Key>p/fresh.txt</Key><Size>4</Size><ETag>"abc"</ETag></Contents>
          <Contents><Key>p/same_md5.txt</Key><Size>5</Size><ETag>"5d41402abc4b2a76b9719d911017c592"</ETag></Contents>
          <Contents><Key>p/changed_size.txt</Key><Size>9</Size><ETag>"deadbeef"</ETag></Contents>
          <Contents><Key>p/multipart_same.bin</Key><Size>5</Size><ETag>"mp-etag-2"</ETag></Contents>
          <Contents><Key>p/unverified.bin</Key><Size>5</Size><ETag>"mp-unknown-2"</ETag></Contents>
          <Contents><Key>p/frozen.dat</Key><Size>10</Size><StorageClass>GLACIER</StorageClass><ETag>"f00"</ETag></Contents>
          <Contents><Key>p/dir_conflict</Key><Size>2</Size><ETag>"dir"</ETag></Contents>
          <Contents><Key>p/café.txt</Key><Size>1</Size><ETag>"1"</ETag></Contents>
          <Contents><Key>p/café.txt</Key><Size>1</Size><ETag>"2"</ETag></Contents>
        </ListBucketResult>"#;

        let head = |len: usize, etag: &str, extra: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nETag: {etag}\r\n{extra}Connection: close\r\n\r\n"
            )
        };
        // Heads issued in candidate order: same_md5, changed_size, multipart_same, unverified, frozen
        let (client, server) = scripted_client(vec![
            response(200, "", list_xml),
            head(5, "\"5d41402abc4b2a76b9719d911017c592\"", ""),
            head(9, "\"deadbeef\"", ""),
            head(5, "\"mp-etag-2\"", ""),
            head(5, "\"mp-unknown-2\"", ""),
            head(10, "\"f00\"", "x-amz-storage-class: GLACIER\r\n"),
        ])
        .await;

        let cmp = compare_download_options(
            &client,
            "bucket",
            "p/",
            inv,
            &SyncOptions::default(),
            "prof",
            &HashMap::new(),
            &download_records,
            true,
        )
        .await
        .unwrap();

        assert_eq!(cmp.new_files, 1); // fresh.txt
        assert_eq!(cmp.unchanged_files, 2); // same_md5 + multipart_same
        assert_eq!(cmp.changed_files, 1); // changed_size
        assert_eq!(cmp.unverified_files, 1); // unverified
        assert_eq!(cmp.archived_files, 1); // frozen.dat
        assert_eq!(cmp.blocked_entries, 3); // dir_conflict + NFC + NFD
        assert_eq!(cmp.other_side_only_files, 1); // local_only.txt (orphan .part ignored)
        assert_eq!(cmp.items.len(), 3); // fresh + changed_size + unverified
        assert_eq!(server.await.unwrap().len(), 6);

        // Cleanup removes the orphan temp file without touching local_only.txt.
        let removed = cleanup_orphan_temp_files(root, fid).unwrap();
        assert_eq!(removed, 1);
        assert!(root.join("local_only.txt").exists());

        // Regression: a DownloadRecord for `multipart_same.bin` under prefix `p/`
        // must NOT match a different relative path (`p/multipart_same.bin`) when
        // syncing parent prefix `""`!
        std::fs::create_dir(root.join("p")).unwrap();
        std::fs::write(root.join("p").join("multipart_same.bin"), b"other").unwrap();
        let inv2 = scan_local_target_folder(root, Some(fid)).unwrap();
        let (client2, _srv2) = scripted_client(vec![
            response(
                200,
                "",
                r#"<ListBucketResult><IsTruncated>false</IsTruncated>
                  <Contents><Key>p/multipart_same.bin</Key><Size>5</Size><ETag>"mp-etag-2"</ETag></Contents>
                </ListBucketResult>"#,
            ),
            head(5, "\"mp-etag-2\"", ""),
        ])
        .await;
        let cmp2 = compare_download_options(
            &client2,
            "bucket",
            "",
            inv2,
            &SyncOptions::default(),
            "prof",
            &HashMap::new(),
            &download_records,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            cmp2.unverified_files, 1,
            "untouched local file at a different relative path must stay Unverified, not Changed"
        );
        assert_eq!(cmp2.changed_files, 0);
    }

    #[cfg(unix)]
    #[test]
    fn nofollow_helpers_reject_internal_symlinks_and_allow_concurrent_dir_writes() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path();

        // open_verified_folder succeeds even when a file is written inside root.
        let (canonical, file, id1) = crate::fsutil::open_verified_folder(root).unwrap();
        std::fs::write(root.join("concurrent.txt"), b"x").unwrap();
        let (_canonical2, _file2, id2) = crate::fsutil::open_verified_folder(&canonical).unwrap();
        assert_eq!(id1, id2);

        // open_or_create_subdir_nofollow rejects an internal symlink component.
        symlink(outside.path(), root.join("escape")).unwrap();
        let root_dir = Dir::from_std_file(file);
        assert!(
            crate::fsutil::open_or_create_subdir_nofollow(&root_dir, Path::new("escape/sub"))
                .is_err()
        );
        // Normal nested creation succeeds.
        assert!(
            crate::fsutil::open_or_create_subdir_nofollow(&root_dir, Path::new("ok/nested"))
                .is_ok()
        );

        // FileIdentity::in_dir_nofollow rejects a file symlink.
        std::fs::write(outside.path().join("target.txt"), b"secret").unwrap();
        symlink(outside.path().join("target.txt"), root.join("link.txt")).unwrap();
        assert!(FileIdentity::in_dir_nofollow(&root_dir, "link.txt".as_ref()).is_err());
    }
}
