// SPDX-License-Identifier: AGPL-3.0-or-later
//! Reads a whole small object into memory, for showing it.

use super::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::S3State;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio::io::AsyncWriteExt as _;

/// The most a caller may ask for, whatever limit it passes.
pub const MAX_PREVIEW_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum bytes read from the start and from the end of an object for
/// lightweight metadata inspection (64 KiB each).
pub const MAX_HEAD_TAIL_WINDOW: u64 = 64 * 1024;

/// Maximum age of cached remote files opened in an external system app before
/// startup cleanup removes them (24 hours).
pub const PREVIEW_CACHE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Bounded head and tail slices of an object for best-effort metadata parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectSlice {
    pub size: u64,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
    /// Byte offset where `tail` begins in the object.
    pub tail_offset: u64,
    /// True when the service ignored `Range` (returned `200 OK` on a larger
    /// object) or the object changed mid-read; callers must stop and report
    /// unknown fields without downloading the full object.
    pub partial_unavailable: bool,
}

fn is_strong_etag(etag: &str) -> bool {
    let trimmed = etag.trim();
    !trimmed.is_empty() && !trimmed.starts_with("W/") && !trimmed.starts_with("w/")
}

async fn resolve_preview_client(
    bucket_name: &str,
    bucket_region: Option<String>,
    expected_profile_id: &str,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<aws_sdk_s3::Client> {
    let profile = profile_state
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| AppError::ProfileNotFound("No active profile".into()))?;
    super::operations::validate_operation_profile(Some(expected_profile_id), &profile.id)?;
    crate::s3::client::ensure_bucket_allowed(&profile, bucket_name)?;

    let region = {
        let manager = s3_state.read().await;
        manager.get_bucket_region(&profile, bucket_name)
    }
    .or(bucket_region);
    let manager = s3_state.read().await;
    let client = match &region {
        Some(region) => manager
            .get_client_for_region(&profile, region)
            .await?
            .clone(),
        None => manager.get_client(&profile).await?.clone(),
    };
    Ok(client)
}

/// Reads at most `window_bytes` from the head and at most `window_bytes` from
/// the tail of an object using strictly bounded HTTP Range requests.
///
/// Fails closed (returns `partial_unavailable = true` without downloading the
/// body) if the server ignores `Range` (`200 OK` on an object larger than
/// `window_bytes`) or if the object changes mid-read (`412` / ETag mismatch).
pub async fn get_object_head_tail(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    window_bytes: u64,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectSlice> {
    let client = resolve_preview_client(
        &bucket_name,
        bucket_region,
        &expected_profile_id,
        profile_state,
        s3_state,
    )
    .await?;
    get_object_head_tail_with_client(&client, &bucket_name, &key, window_bytes).await
}

pub(crate) async fn get_object_head_tail_with_client(
    client: &aws_sdk_s3::Client,
    bucket_name: &str,
    key: &str,
    window_bytes: u64,
) -> Result<ObjectSlice> {
    let window = window_bytes.clamp(1, MAX_HEAD_TAIL_WINDOW);
    let head_resp = client
        .head_object()
        .bucket(bucket_name)
        .key(key)
        .send()
        .await
        .map_err(|error| {
            AppError::S3Error(aws_sdk_s3::error::DisplayErrorContext(&error).to_string())
        })?;
    super::operations::ensure_head_object_readable_for_read(
        head_resp.storage_class().map(|s| s.as_str()),
        head_resp.archive_status().map(|s| s.as_str()),
        head_resp.restore(),
        "preview this object",
    )?;
    let size = head_resp
        .content_length()
        .and_then(|len| u64::try_from(len).ok())
        .unwrap_or(0);
    let content_type = head_resp.content_type().map(str::to_string);
    let etag = head_resp.e_tag().map(str::to_string);
    let strong_etag = etag.as_deref().filter(|tag| is_strong_etag(tag));

    if size == 0 {
        return Ok(ObjectSlice {
            size: 0,
            content_type,
            etag,
            head: Vec::new(),
            tail: Vec::new(),
            tail_offset: 0,
            partial_unavailable: false,
        });
    }

    let head_end = window.min(size) - 1;
    let require_strong_etag_match = size > window && strong_etag.is_some();
    let head = match read_bounded_range(
        client,
        bucket_name,
        key,
        0,
        head_end,
        size,
        etag.as_deref(),
        strong_etag,
        require_strong_etag_match,
        window,
    )
    .await?
    {
        RangeOutcome::Bytes(bytes) => bytes,
        RangeOutcome::Unavailable => {
            return Ok(ObjectSlice {
                size,
                content_type,
                etag,
                head: Vec::new(),
                tail: Vec::new(),
                tail_offset: 0,
                partial_unavailable: true,
            });
        }
    };

    if size <= window {
        return Ok(ObjectSlice {
            size,
            content_type,
            etag,
            head,
            tail: Vec::new(),
            tail_offset: size,
            partial_unavailable: false,
        });
    }

    // Without a strong ETag validator we must never splice a second Range
    // request (tail) with the first (head), because an equal-length object
    // replacement between requests could silently mix two versions. Return the
    // single atomic head slice alone so head-only formats still inspect safely.
    if strong_etag.is_none() {
        return Ok(ObjectSlice {
            size,
            content_type,
            etag,
            head,
            tail: Vec::new(),
            tail_offset: size,
            partial_unavailable: false,
        });
    }

    let tail_start = size.saturating_sub(window).max(head.len() as u64);
    let tail_end = size - 1;
    let tail = if tail_start <= tail_end {
        match read_bounded_range(
            client,
            bucket_name,
            key,
            tail_start,
            tail_end,
            size,
            etag.as_deref(),
            strong_etag,
            true,
            window,
        )
        .await?
        {
            RangeOutcome::Bytes(bytes) => bytes,
            RangeOutcome::Unavailable => {
                return Ok(ObjectSlice {
                    size,
                    content_type,
                    etag,
                    head: Vec::new(),
                    tail: Vec::new(),
                    tail_offset: 0,
                    partial_unavailable: true,
                });
            }
        }
    } else {
        Vec::new()
    };

    Ok(ObjectSlice {
        size,
        content_type,
        etag,
        head,
        tail,
        tail_offset: tail_start,
        partial_unavailable: false,
    })
}

enum RangeOutcome {
    Bytes(Vec<u8>),
    Unavailable,
}

#[allow(clippy::too_many_arguments)]
async fn read_bounded_range(
    client: &aws_sdk_s3::Client,
    bucket_name: &str,
    key: &str,
    start: u64,
    end: u64,
    expected_total: u64,
    expected_etag: Option<&str>,
    strong_etag: Option<&str>,
    require_etag_on_response: bool,
    max_bytes: u64,
) -> Result<RangeOutcome> {
    let mut req = client
        .get_object()
        .bucket(bucket_name)
        .key(key)
        .range(format!("bytes={start}-{end}"));
    if let Some(tag) = strong_etag {
        req = req.if_match(tag);
    }
    let response = match req.send().await {
        Ok(resp) => resp,
        Err(error) => {
            if let Some(archive_err) = super::operations::classify_archive_read_error(&error) {
                return Err(archive_err);
            }
            if error
                .raw_response()
                .is_some_and(|raw| raw.status().as_u16() == 412 || raw.status().as_u16() == 416)
            {
                return Ok(RangeOutcome::Unavailable);
            }
            return Err(AppError::S3Error(
                aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
            ));
        }
    };

    match (expected_etag, response.e_tag()) {
        (Some(expected), Some(actual)) if !crate::s3::same_etag(expected, actual) => {
            return Ok(RangeOutcome::Unavailable);
        }
        (Some(_), None) if require_etag_on_response => {
            return Ok(RangeOutcome::Unavailable);
        }
        _ => {}
    }

    let expected_len = end - start + 1;
    let range_required = expected_total > max_bytes || start > 0;
    match response
        .content_range()
        .and_then(crate::transfer::resume::parse_content_range_full)
    {
        Some((r_start, r_end, r_total)) => {
            if r_start != start || r_end != end || r_total != expected_total {
                return Ok(RangeOutcome::Unavailable);
            }
        }
        None if range_required => {
            // Server ignored Range (e.g. 200 OK full body): stop immediately without reading body.
            return Ok(RangeOutcome::Unavailable);
        }
        None => {
            // Tiny object <= window_bytes returned without Content-Range: still require bounded length.
            if response
                .content_length()
                .and_then(|len| u64::try_from(len).ok())
                .is_some_and(|len| len > max_bytes || len != expected_total)
            {
                return Ok(RangeOutcome::Unavailable);
            }
        }
    }

    let cap = expected_len.min(max_bytes);
    let mut bytes = Vec::with_capacity(cap as usize);
    let mut body = response.body;
    while let Some(chunk) = body
        .try_next()
        .await
        .map_err(|error| AppError::S3Error(error.to_string()))?
    {
        if within_limit(bytes.len(), chunk.len(), cap) {
            bytes.extend_from_slice(&chunk);
        } else {
            // Body exceeded expected bounded slice: fail closed without reading further.
            return Ok(RangeOutcome::Unavailable);
        }
    }
    if bytes.len() as u64 != expected_len {
        return Ok(RangeOutcome::Unavailable);
    }
    Ok(RangeOutcome::Bytes(bytes))
}

/// Default app-private directory used to cache remote objects opened in an
/// external system application.
pub fn default_preview_cache_dir() -> Result<PathBuf> {
    let base = dirs::cache_dir()
        .or_else(dirs::config_dir)
        .ok_or_else(|| AppError::IoError("Could not determine cache directory.".into()))?;
    Ok(base.join("supas3").join("preview-cache"))
}

/// Extracts a safe ASCII alphanumeric file extension (1..=12 chars, lowercased)
/// so the OS selects the right default application without trusting raw object
/// names.
pub fn sanitized_preview_extension(name: &str) -> Option<String> {
    let file_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (_, ext) = file_name.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 12 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Ensures the preview cache directory exists, is not a symlink, and on Unix
/// has owner-only `0700` permissions.
pub fn ensure_preview_cache_dir(dir: &Path) -> Result<PathBuf> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            AppError::IoError(format!("creating preview cache parent: {error}"))
        })?;
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(AppError::IoError(
                    "Preview cache directory must be a real directory, not a symlink.".into(),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(dir).map_err(|error| {
                AppError::IoError(format!("creating preview cache dir: {error}"))
            })?;
        }
        Err(error) => {
            return Err(AppError::IoError(format!(
                "inspecting preview cache dir: {error}"
            )));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::symlink_metadata(dir)
            .map_err(|error| AppError::IoError(format!("reading preview cache mode: {error}")))?
            .permissions();
        if perms.mode() & 0o777 != 0o700 {
            perms.set_mode(0o700);
            std::fs::set_permissions(dir, perms).map_err(|error| {
                AppError::IoError(format!("setting preview cache permissions: {error}"))
            })?;
        }
    }
    Ok(dir.to_path_buf())
}

/// Creates a brand-new, unpredictably named regular file inside the validated
/// preview cache directory (refusing symlinks and special files).
pub fn create_preview_cache_file(
    dir: &Path,
    file_name_hint: &str,
) -> Result<(PathBuf, std::fs::File)> {
    let dir = ensure_preview_cache_dir(dir)?;
    let ext = sanitized_preview_extension(file_name_hint);
    let filename = match ext {
        Some(ext) => format!("preview-{}.{}", uuid::Uuid::new_v4().simple(), ext),
        None => format!("preview-{}", uuid::Uuid::new_v4().simple()),
    };
    let path = dir.join(&filename);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc_o_nofollow());
    }
    let file = opts
        .open(&path)
        .map_err(|error| AppError::IoError(format!("creating preview cache file: {error}")))?;
    let meta = file
        .metadata()
        .map_err(|error| AppError::IoError(format!("inspecting preview cache file: {error}")))?;
    if !meta.is_file() {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(AppError::IoError(
            "Preview cache target is not a regular file.".into(),
        ));
    }
    Ok((path, file))
}

#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits() as i32
}

/// Marks a completed preview cache file read-only (`0444` on Unix, readonly
/// attribute on Windows) so external apps treat it as a read-only snapshot.
pub fn mark_preview_file_readonly(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| AppError::IoError(format!("stat preview cache file: {error}")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AppError::IoError(
            "Refusing to change permissions on non-regular preview cache entry.".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = meta.permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(path, perms).map_err(|error| {
            AppError::IoError(format!("setting read-only preview mode: {error}"))
        })?;
    }
    #[cfg(not(unix))]
    {
        let mut perms = meta.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(path, perms).map_err(|error| {
            AppError::IoError(format!("setting read-only preview mode: {error}"))
        })?;
    }
    Ok(())
}

fn remove_cached_regular_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    // Windows (and some Unix setups) require clearing readonly before unlink.
    #[cfg(windows)]
    {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
    std::fs::remove_file(path).is_ok()
}

/// Deletes regular files older than `max_age` inside `dir` (never follows
/// symlinks, never recurses outside `dir`). Returns how many files were removed.
pub fn sweep_stale_preview_cache(dir: &Path, max_age: Duration) -> usize {
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else {
        return 0;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let stale = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if stale && remove_cached_regular_file(&path) {
            removed += 1;
        }
    }
    removed
}

/// Removes every regular file inside the preview cache directory. Never follows
/// symlinks or removes subdirectories. Returns how many files were deleted.
pub fn clear_preview_cache(dir: &Path) -> Result<usize> {
    match std::fs::symlink_metadata(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(AppError::IoError(format!(
                "inspecting preview cache dir: {error}"
            )));
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(AppError::IoError(
                    "Preview cache path is not a regular directory.".into(),
                ));
            }
        }
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|error| AppError::IoError(format!("reading preview cache dir: {error}")))?;
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if remove_cached_regular_file(&path) {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Streams a remote object up to `max_bytes` (capped at `MAX_PREVIEW_BYTES` =
/// 64 MiB) directly into a newly created read-only file inside `cache_dir` so
/// it can be opened safely with the system default application.
#[allow(clippy::too_many_arguments)]
pub async fn download_object_to_preview_cache(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    file_name_hint: String,
    cache_dir: PathBuf,
    max_bytes: u64,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<PathBuf> {
    let max_bytes = max_bytes.clamp(1, MAX_PREVIEW_BYTES);
    let client = resolve_preview_client(
        &bucket_name,
        bucket_region,
        &expected_profile_id,
        profile_state,
        s3_state,
    )
    .await?;
    let response = client
        .get_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await
        .map_err(|error| {
            super::operations::classify_archive_read_error(&error).unwrap_or_else(|| {
                AppError::S3Error(aws_sdk_s3::error::DisplayErrorContext(&error).to_string())
            })
        })?;
    let too_large =
        || AppError::InvalidContent(format!("The object is larger than {max_bytes} bytes."));
    let reported = response
        .content_length()
        .and_then(|length| u64::try_from(length).ok());
    if reported.is_some_and(|length| length > max_bytes) {
        return Err(too_large());
    }

    let (path, std_file) = create_preview_cache_file(&cache_dir, &file_name_hint)?;
    let mut file = tokio::fs::File::from_std(std_file);
    let mut written: u64 = 0;
    let mut body = response.body;
    let write_result: Result<()> = async {
        while let Some(chunk) = body
            .try_next()
            .await
            .map_err(|error| AppError::S3Error(error.to_string()))?
        {
            let next = written
                .checked_add(chunk.len() as u64)
                .ok_or_else(too_large)?;
            if next > max_bytes {
                return Err(too_large());
            }
            file.write_all(&chunk).await.map_err(|error| {
                AppError::IoError(format!("writing preview cache file: {error}"))
            })?;
            written = next;
        }
        file.flush()
            .await
            .map_err(|error| AppError::IoError(format!("flushing preview cache file: {error}")))?;
        Ok(())
    }
    .await;
    drop(file);

    if let Err(err) = write_result {
        let _ = remove_cached_regular_file(&path);
        return Err(err);
    }
    if let Err(err) = mark_preview_file_readonly(&path) {
        let _ = remove_cached_regular_file(&path);
        return Err(err);
    }
    Ok(path)
}

/// Returns the bytes of an object no larger than `max_bytes`. The limit is
/// checked against the size the service reports and again while reading, so
/// an object that grows or misreports its size is still cut off.
pub async fn get_object_bytes(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    max_bytes: u64,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<Vec<u8>> {
    let max_bytes = max_bytes.clamp(1, MAX_PREVIEW_BYTES);
    let profile = profile_state
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| AppError::ProfileNotFound("No active profile".into()))?;
    super::operations::validate_operation_profile(Some(&expected_profile_id), &profile.id)?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket_name)?;

    let region = {
        let manager = s3_state.read().await;
        manager.get_bucket_region(&profile, &bucket_name)
    }
    .or(bucket_region);
    let client = {
        let manager = s3_state.read().await;
        match &region {
            Some(region) => manager
                .get_client_for_region(&profile, region)
                .await?
                .clone(),
            None => manager.get_client(&profile).await?.clone(),
        }
    };
    let response = client
        .get_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await
        .map_err(|error| {
            super::operations::classify_archive_read_error(&error).unwrap_or_else(|| {
                AppError::S3Error(aws_sdk_s3::error::DisplayErrorContext(&error).to_string())
            })
        })?;
    let too_large =
        || AppError::InvalidContent(format!("The object is larger than {max_bytes} bytes."));
    let reported = response
        .content_length()
        .and_then(|length| u64::try_from(length).ok());
    if reported.is_some_and(|length| length > max_bytes) {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(reported.unwrap_or(0).min(max_bytes) as usize);
    let mut body = response.body;
    while let Some(chunk) = body
        .try_next()
        .await
        .map_err(|error| AppError::S3Error(error.to_string()))?
    {
        if within_limit(bytes.len(), chunk.len(), max_bytes) {
            bytes.extend_from_slice(&chunk);
        } else {
            return Err(too_large());
        }
    }
    Ok(bytes)
}

/// How the connection's client writes, read from the client itself so that
/// endpoints taken from the environment are accounted for.
pub async fn connection_write_traits(
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<crate::s3::guard::WriteTraits> {
    let profile = profile_state
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| AppError::ProfileNotFound("No active profile".into()))?;
    super::operations::validate_operation_profile(Some(&expected_profile_id), &profile.id)?;
    let manager = s3_state.read().await;
    let client = manager.get_client(&profile).await?;
    Ok(crate::s3::guard::write_traits(&client))
}

/// One object found under a prefix.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ListedKey {
    pub key: String,
    pub size: u64,
    pub etag: Option<String>,
}

/// Every object under `prefix`, at any depth, up to the backend's limit for
/// a complete listing (100 pages of 1,000). Fails rather than return part.
pub async fn list_keys(
    bucket_name: String,
    prefix: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<Vec<ListedKey>> {
    let profile = profile_state
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| AppError::ProfileNotFound("No active profile".into()))?;
    super::operations::validate_operation_profile(Some(&expected_profile_id), &profile.id)?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket_name)?;
    let region = {
        let manager = s3_state.read().await;
        manager.get_bucket_region(&profile, &bucket_name)
    };
    let client = {
        let manager = s3_state.read().await;
        match &region {
            Some(region) => manager
                .get_client_for_region(&profile, region)
                .await?
                .clone(),
            None => manager.get_client(&profile).await?.clone(),
        }
    };
    let objects = crate::s3::listing::list_recursive(&client, &bucket_name, &prefix).await?;
    Ok(objects
        .into_iter()
        .filter_map(|object| {
            Some(ListedKey {
                key: object.key?,
                size: object
                    .size
                    .and_then(|size| u64::try_from(size).ok())
                    .unwrap_or(0),
                etag: object.e_tag,
            })
        })
        .collect())
}

fn within_limit(have: usize, more: usize, max_bytes: u64) -> bool {
    have.checked_add(more)
        .and_then(|total| u64::try_from(total).ok())
        .is_some_and(|total| total <= max_bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        clear_preview_cache, create_preview_cache_file, ensure_preview_cache_dir,
        get_object_head_tail_with_client, mark_preview_file_readonly, sanitized_preview_extension,
        sweep_stale_preview_cache, within_limit,
    };
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[test]
    fn reading_stops_at_the_limit_and_survives_overflow() {
        assert!(within_limit(6, 4, 10));
        assert!(!within_limit(6, 5, 10));
        assert!(!within_limit(usize::MAX, 1, 10));
    }

    #[test]
    fn sanitized_extension_accepts_safe_alphanumeric_and_rejects_traversal() {
        assert_eq!(
            sanitized_preview_extension("report.PDF").as_deref(),
            Some("pdf")
        );
        assert_eq!(
            sanitized_preview_extension("dir/video.mp4").as_deref(),
            Some("mp4")
        );
        assert_eq!(sanitized_preview_extension("noext"), None);
        assert_eq!(sanitized_preview_extension("bad.tar.gz ").as_deref(), None);
        assert_eq!(sanitized_preview_extension("evil.sh;rm"), None);
        assert_eq!(sanitized_preview_extension("too.abcdefghijklm"), None);
    }

    #[test]
    fn preview_cache_permissions_sweep_and_clear_are_enforced() {
        let root = std::env::temp_dir().join(format!(
            "supas3-preview-cache-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let cache = root.join("preview-cache");
        ensure_preview_cache_dir(&cache).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::symlink_metadata(&cache)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }

        let (path, mut file) = create_preview_cache_file(&cache, "../secret/report.PDF").unwrap();
        assert_eq!(path.parent(), Some(cache.as_path()));
        let fname = path.file_name().unwrap().to_string_lossy();
        assert!(fname.starts_with("preview-"));
        assert!(fname.ends_with(".pdf"));
        file.write_all(b"%PDF-1.7\n").unwrap();
        drop(file);
        mark_preview_file_readonly(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::symlink_metadata(&path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o444);
        }

        // Fresh file is NOT swept with a 24h max_age.
        assert_eq!(
            sweep_stale_preview_cache(&cache, Duration::from_secs(86_400)),
            0
        );
        assert!(path.exists());

        // Sweeping with zero age removes stale read-only files cleanly.
        assert_eq!(sweep_stale_preview_cache(&cache, Duration::ZERO), 1);
        assert!(!path.exists());

        // Manual clear removes all regular files.
        let (p2, _) = create_preview_cache_file(&cache, "clip.mp4").unwrap();
        mark_preview_file_readonly(&p2).unwrap();
        assert_eq!(clear_preview_cache(&cache).unwrap(), 1);
        assert!(!p2.exists());

        // Refuses a symlink directory.
        #[cfg(unix)]
        {
            let target_dir = root.join("real-target");
            std::fs::create_dir_all(&target_dir).unwrap();
            let link_dir = root.join("symlink-cache");
            std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
            assert!(ensure_preview_cache_dir(&link_dir).is_err());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    async fn mock_s3_client(endpoint: &str) -> aws_sdk_s3::Client {
        let creds = aws_sdk_s3::config::Credentials::new("test", "test", None, None, "test");
        let cfg = aws_sdk_s3::Config::builder()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(creds)
            .force_path_style(true)
            .build();
        aws_sdk_s3::Client::from_conf(cfg)
    }

    #[derive(Clone, Copy)]
    enum MockMode {
        Normal206,
        IgnoreRange200,
        ChangedMidRead412,
        NoEtagOnHead,
        OmitEtagOnGet,
    }

    async fn start_mock_range_server(
        body: Vec<u8>,
        mode: MockMode,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let reqs_log = requests.clone();
        let handle = tokio::spawn(async move {
            let mut get_count = 0usize;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = match stream.read(&mut buf).await {
                    Ok(n) if n > 0 => n,
                    _ => continue,
                };
                let text = String::from_utf8_lossy(&buf[..n]);
                let first_line = text.lines().next().unwrap_or_default().to_string();
                let mut range_hdr = None;
                for line in text.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("range") {
                            range_hdr = Some(v.trim().to_string());
                        }
                    }
                }
                reqs_log
                    .lock()
                    .unwrap()
                    .push(format!("{first_line} range={range_hdr:?}"));

                let total = body.len();
                if first_line.starts_with("HEAD ") {
                    let etag_hdr = match mode {
                        MockMode::NoEtagOnHead => "",
                        _ => "ETag: \"v1\"\r\n",
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nContent-Type: application/pdf\r\n{etag_hdr}Connection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    continue;
                }
                get_count += 1;
                match mode {
                    MockMode::IgnoreRange200 => {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                    }
                    MockMode::ChangedMidRead412 if get_count == 2 => {
                        let resp = "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    _ => {
                        let (start, end) = range_hdr
                            .as_deref()
                            .and_then(|r| r.strip_prefix("bytes="))
                            .and_then(|r| r.split_once('-'))
                            .map(|(a, b)| {
                                (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap())
                            })
                            .unwrap_or((0, total.saturating_sub(1)));
                        let slice = &body[start..=end];
                        let etag_hdr = match mode {
                            MockMode::NoEtagOnHead | MockMode::OmitEtagOnGet => "",
                            _ => "ETag: \"v1\"\r\n",
                        };
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\n{etag_hdr}Connection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(slice).await;
                    }
                }
            }
        });
        (format!("http://{addr}"), requests, handle)
    }

    #[tokio::test]
    async fn head_tail_reads_bounded_ranges_and_fails_closed_on_200_or_412() {
        let mut payload = vec![b'X'; 4096];
        payload[..8].copy_from_slice(b"%PDF-1.7");
        payload[4088..].copy_from_slice(b"%%EOF\r\n!");

        // 1. Normal 206 Partial Content returns head + tail slices cleanly.
        let (ep, reqs, srv) = start_mock_range_server(payload.clone(), MockMode::Normal206).await;
        let client = mock_s3_client(&ep).await;
        let slice = get_object_head_tail_with_client(&client, "b", "doc.pdf", 64)
            .await
            .unwrap();
        assert!(!slice.partial_unavailable);
        assert_eq!(slice.size, 4096);
        assert_eq!(slice.head.len(), 64);
        assert_eq!(slice.tail.len(), 64);
        assert_eq!(slice.tail_offset, 4096 - 64);
        assert!(slice.head.starts_with(b"%PDF-1.7"));
        assert!(slice.tail.ends_with(b"%%EOF\r\n!"));
        assert_eq!(reqs.lock().unwrap().len(), 3); // HEAD + head Range + tail Range
        srv.abort();

        // 2. Server ignores Range (returns 200 OK): fails closed without reading tail!
        let (ep, reqs, srv) =
            start_mock_range_server(payload.clone(), MockMode::IgnoreRange200).await;
        let client = mock_s3_client(&ep).await;
        let slice = get_object_head_tail_with_client(&client, "b", "doc.pdf", 64)
            .await
            .unwrap();
        assert!(slice.partial_unavailable);
        assert!(slice.head.is_empty());
        assert!(slice.tail.is_empty());
        assert_eq!(reqs.lock().unwrap().len(), 2); // HEAD + first GET stopped immediately
        srv.abort();

        // 3. Object changes between head and tail (412 Precondition Failed): fails closed!
        let (ep, _, srv) =
            start_mock_range_server(payload.clone(), MockMode::ChangedMidRead412).await;
        let client = mock_s3_client(&ep).await;
        let slice = get_object_head_tail_with_client(&client, "b", "doc.pdf", 64)
            .await
            .unwrap();
        assert!(slice.partial_unavailable);
        assert!(slice.head.is_empty());
        assert!(slice.tail.is_empty());
        srv.abort();

        // 4. HEAD returns no ETag: returns atomic head only without splicing an unverified tail.
        let (ep, reqs, srv) =
            start_mock_range_server(payload.clone(), MockMode::NoEtagOnHead).await;
        let client = mock_s3_client(&ep).await;
        let slice = get_object_head_tail_with_client(&client, "b", "doc.pdf", 64)
            .await
            .unwrap();
        assert!(!slice.partial_unavailable);
        assert_eq!(slice.head.len(), 64);
        assert!(slice.tail.is_empty());
        assert_eq!(reqs.lock().unwrap().len(), 2); // HEAD + head GET only (no tail splice)
        srv.abort();

        // 5. GET omits ETag when HEAD had a strong ETag: fails closed rather than splicing.
        let (ep, _, srv) = start_mock_range_server(payload, MockMode::OmitEtagOnGet).await;
        let client = mock_s3_client(&ep).await;
        let slice = get_object_head_tail_with_client(&client, "b", "doc.pdf", 64)
            .await
            .unwrap();
        assert!(slice.partial_unavailable);
        assert!(slice.head.is_empty());
        assert!(slice.tail.is_empty());
        srv.abort();
    }
}
