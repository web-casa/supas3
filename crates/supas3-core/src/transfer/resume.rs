// SPDX-License-Identifier: AGPL-3.0-or-later
//! supaS3: going on with a transfer from where it stopped. An upload in
//! parts keeps its unfinished multipart upload and the parts it sent; a
//! download keeps its temporary file. Only what is still exactly as it was
//! is reused: the local file must be unchanged, the parts the service lists
//! must match the ones sent, and the object must have the ETag it had.

use super::TransferJob;
use crate::fsutil::FileIdentity;
use aws_sdk_s3::error::ProvideErrorMetadata as _;
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// Not internally tagged: serde cannot read the u128 times of a
// `FileIdentity` back through an internally tagged enum, and the whole
// journal would then be set aside as unreadable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeState {
    Upload(UploadResume),
    Download(DownloadResume),
    ChunkedDownload(ChunkedDownloadResume),
}

/// An unfinished multipart upload and the parts it holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadResume {
    pub upload_id: String,
    pub part_size: u64,
    /// The local file as it was when the parts were read from it.
    pub file: FileIdentity,
    pub parts: Vec<DonePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DonePart {
    pub number: i32,
    pub etag: String,
    pub length: u64,
}

/// The temporary file of a download and what it holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadResume {
    /// The folder holding the temporary file, which is the folder of the
    /// file being downloaded.
    pub folder: PathBuf,
    pub temporary_name: String,
    pub bytes: u64,
    pub total: u64,
    /// The object's ETag; the rest is fetched only while it still has it.
    pub etag: String,
    /// The temporary file as it was kept.
    pub file: FileIdentity,
}

/// The preallocated temporary file of a multi-range concurrent download and the
/// exact set of chunks that have been synced to disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkedDownloadResume {
    pub folder: PathBuf,
    pub temporary_name: String,
    pub total: u64,
    pub chunk_size: u64,
    pub etag: String,
    #[serde(default)]
    pub version_id: Option<String>,
    pub completed_chunks: Vec<u32>,
    /// The temporary file identity recorded strictly after `sync_data()`.
    pub file: FileIdentity,
    /// True when persisted after a clean stop (`sync_and_close`), where no
    /// further writes touched the `.part` file and `file` matches mtime/ctime
    /// exactly. False for periodic in-flight barrier checkpoints where later
    /// chunk writes may advance mtime/ctime before a crash; recovery then
    /// verifies stable file identity `(volume, index, size)` plus every
    /// completed chunk's SHA-256 digest.
    #[serde(default = "default_true")]
    pub clean_shutdown: bool,
    /// Lowercase hex SHA-256 of each completed chunk, verified on crash
    /// recovery from periodic barrier checkpoints (`clean_shutdown == false`).
    #[serde(default)]
    pub chunk_hashes: std::collections::BTreeMap<u32, String>,
}

fn default_true() -> bool {
    true
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `etag` is a non-empty strong ETag (weak `W/...` ETags cannot guard
/// byte-range splicing).
pub fn is_strong_etag(etag: &str) -> bool {
    let trimmed = etag.trim();
    !trimmed.is_empty() && !trimmed.starts_with("W/") && !trimmed.starts_with("w/")
}

/// Number of chunks covering `total` bytes with `chunk_size` bytes per chunk.
pub fn chunk_count(total: u64, chunk_size: u64) -> Option<u32> {
    if total == 0 || chunk_size == 0 {
        return None;
    }
    u32::try_from(total.div_ceil(chunk_size)).ok()
}

/// Returns `(offset, length)` for chunk `index`, or `None` if out of bounds.
pub fn chunk_bounds(index: u32, total: u64, chunk_size: u64) -> Option<(u64, u64)> {
    let count = chunk_count(total, chunk_size)?;
    if index >= count {
        return None;
    }
    let offset = u64::from(index).checked_mul(chunk_size)?;
    let length = chunk_size.min(total.saturating_sub(offset));
    if length == 0 {
        return None;
    }
    Some((offset, length))
}

impl ChunkedDownloadResume {
    /// Validates structural invariants: positive sizes, strong ETag, matching
    /// preallocated file size, and unique in-range chunk indices.
    pub fn is_valid(&self) -> bool {
        let Some(count) = chunk_count(self.total, self.chunk_size) else {
            return false;
        };
        if !is_strong_etag(&self.etag) || self.file.size != self.total {
            return false;
        }
        let mut seen = std::collections::HashSet::with_capacity(self.completed_chunks.len());
        for &index in &self.completed_chunks {
            if index >= count || !seen.insert(index) {
                return false;
            }
            if !self.clean_shutdown
                && !self
                    .chunk_hashes
                    .get(&index)
                    .is_some_and(|hash| is_valid_sha256_hex(hash))
            {
                return false;
            }
        }
        true
    }

    pub fn done_bytes(&self) -> u64 {
        let Some(count) = chunk_count(self.total, self.chunk_size) else {
            return 0;
        };
        let mut seen = std::collections::HashSet::with_capacity(self.completed_chunks.len());
        let mut sum = 0u64;
        for &index in &self.completed_chunks {
            if index < count && seen.insert(index) {
                if let Some((_, len)) = chunk_bounds(index, self.total, self.chunk_size) {
                    sum = sum.saturating_add(len);
                }
            }
        }
        sum.min(self.total)
    }
}

impl UploadResume {
    pub fn done_bytes(&self) -> u64 {
        self.parts.iter().map(|part| part.length).sum()
    }
}

impl ResumeState {
    /// How many bytes are already there.
    pub fn done_bytes(&self) -> u64 {
        match self {
            Self::Upload(upload) => upload.done_bytes(),
            Self::Download(download) => download.bytes,
            Self::ChunkedDownload(download) => download.done_bytes(),
        }
    }

    /// Whether this resume state belongs to a download (single-stream or chunked).
    pub fn is_download(&self) -> bool {
        matches!(self, Self::Download(_) | Self::ChunkedDownload(_))
    }
}

/// Whether a transfer may keep what it sent when it stops. Only plain
/// uploads and downloads the user started: syncs, imports, copies between
/// connections and restores read from temporary files of their own or are
/// awaited by something else, and a move waits on its transfers itself.
pub fn may_keep(job: &TransferJob) -> bool {
    job.resumable
        && job.sync_source.is_none()
        && job.download_sync.is_none()
        && job.url_import.is_none()
        && job.remote_source.is_none()
        && job.restore_guard.is_none()
}

/// The parts of a file of `size` in pieces of `part_size`. A resumed upload
/// uses the part size it started with, so a later change of the planning
/// rules cannot shift the parts.
pub fn plan_of(size: u64, part_size: u64) -> crate::s3::MultipartPlan {
    let parts = if part_size == 0 {
        Vec::new()
    } else {
        (0..size.div_ceil(part_size))
            .map(|index| {
                let offset = index * part_size;
                crate::s3::MultipartPart {
                    number: index as i32 + 1,
                    offset,
                    length: part_size.min(size - offset),
                }
            })
            .collect()
    };
    crate::s3::MultipartPlan { part_size, parts }
}

/// What the service holds of an unfinished upload.
#[derive(Debug, PartialEq, Eq)]
pub enum Listed {
    Parts(Vec<DonePart>),
    /// The upload was aborted or has expired.
    Gone,
}

/// Why the parts of an unfinished upload could not be listed.
#[derive(Debug, PartialEq, Eq)]
pub enum ListError {
    /// The service answered with a refusal.
    Refused(String),
    /// No answer: the network, most likely; worth trying again later.
    Unreachable(String),
}

/// Lists the parts of an unfinished upload, page by page. Services end the
/// listing differently (COS adds an empty page, e2 gives 0 as the next
/// marker), so an empty page or a marker that does not move on ends it too.
pub async fn list_parts(
    client: &Client,
    bucket: &str,
    key: &str,
    upload_id: &str,
) -> Result<Listed, ListError> {
    let mut parts = Vec::new();
    let mut marker: Option<String> = None;
    // 10,000 parts at most, 1,000 a page.
    for _ in 0..12 {
        let page = client
            .list_parts()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .set_part_number_marker(marker.clone())
            .send()
            .await;
        let page = match page {
            Ok(page) => page,
            Err(error) => {
                let status = error.raw_response().map(|raw| raw.status().as_u16());
                if error.code() == Some("NoSuchUpload") || status == Some(404) {
                    return Ok(Listed::Gone);
                }
                let message = aws_sdk_s3::error::DisplayErrorContext(&error).to_string();
                return Err(match status {
                    Some(status) if status < 500 && status != 408 && status != 429 => {
                        ListError::Refused(message)
                    }
                    _ => ListError::Unreachable(message),
                });
            }
        };
        let listed = page.parts();
        for part in listed {
            if let (Some(number), Some(etag), Some(size)) =
                (part.part_number(), part.e_tag(), part.size())
            {
                parts.push(DonePart {
                    number,
                    etag: etag.to_string(),
                    length: size.max(0) as u64,
                });
            }
        }
        let next = page.next_part_number_marker().map(str::to_string);
        let moves_on = next
            .as_deref()
            .and_then(|next| next.parse::<i64>().ok())
            .is_some_and(|next| {
                next > marker
                    .as_deref()
                    .and_then(|marker| marker.parse::<i64>().ok())
                    .unwrap_or(0)
            });
        if page.is_truncated() != Some(true) || listed.is_empty() || !moves_on {
            break;
        }
        marker = next;
    }
    Ok(Listed::Parts(parts))
}

/// The parts recorded as sent that the service still lists unchanged.
pub fn usable(recorded: &[DonePart], listed: &[DonePart]) -> Vec<DonePart> {
    recorded
        .iter()
        .filter(|part| {
            listed.iter().any(|found| {
                found.number == part.number
                    && found.length == part.length
                    && crate::s3::same_etag(&found.etag, &part.etag)
            })
        })
        .cloned()
        .collect()
}

/// Whether a ranged answer continues the kept download: it must start where
/// the kept part ends, describe an object of the same size, and come from
/// an object with the same ETag.
pub fn continues(content_range: Option<&str>, etag: Option<&str>, kept: &DownloadResume) -> bool {
    let Some((start, total)) = content_range.and_then(parse_content_range) else {
        return false;
    };
    start == kept.bytes
        && total == kept.total
        && etag.is_some_and(|etag| crate::s3::same_etag(etag, &kept.etag))
}

/// "bytes 1000-6291455/6291456" → (1000, 6291455, 6291456).
pub fn parse_content_range_full(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    let total: u64 = total.trim().parse().ok()?;
    if start > end || end >= total {
        return None;
    }
    Some((start, end, total))
}

/// "bytes 1000-6291455/6291456" → (1000, 6291456).
fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let (start, _, total) = parse_content_range_full(value)?;
    Some((start, total))
}

/// Whether a ranged response exactly covers `expected_start..=expected_end` of
/// an object with `expected_total` bytes and matching strong `expected_etag`.
pub fn matches_range(
    content_range: Option<&str>,
    etag: Option<&str>,
    expected_etag: &str,
    expected_start: u64,
    expected_end: u64,
    expected_total: u64,
) -> bool {
    let Some((start, end, total)) = content_range.and_then(parse_content_range_full) else {
        return false;
    };
    start == expected_start
        && end == expected_end
        && total == expected_total
        && etag.is_some_and(|e| crate::s3::same_etag(e, expected_etag))
}

/// Removes the temporary file a download kept, from wherever it was kept,
/// if it is still the one that was kept.
pub fn discard_download(kept: &DownloadResume) -> std::io::Result<()> {
    let folder = cap_std::fs::Dir::open_ambient_dir(&kept.folder, cap_std::ambient_authority())?;
    super::download::remove_kept(&folder, &kept.temporary_name, kept.file)
}

/// Removes the preallocated temporary file a chunked download kept, if it is
/// still the exact regular file that was kept (or, for a non-clean crash
/// barrier checkpoint, the same regular file by `(volume, index)`).
pub fn discard_chunked_download(kept: &ChunkedDownloadResume) -> std::io::Result<()> {
    let folder = cap_std::fs::Dir::open_ambient_dir(&kept.folder, cap_std::ambient_authority())?;
    if kept.clean_shutdown {
        super::download::remove_kept(&folder, &kept.temporary_name, kept.file)
    } else {
        super::download::remove_kept_matching_inode(&folder, &kept.temporary_name, kept.file)
    }
}

/// A download gone on with: the answer for the rest, the kept file opened
/// at its end, and where it starts.
pub struct ResumedDownload {
    pub output: aws_sdk_s3::operation::get_object::GetObjectOutput,
    pub download: super::download::PendingDownload,
    pub from: u64,
    pub total: u64,
}

/// The next piece of a download's body. Gives up after `stall` without
/// data, and wakes immediately on `cancel_notify` when stopped.
pub async fn next_chunk_cancellable(
    body: &mut aws_sdk_s3::primitives::ByteStream,
    progress: &std::sync::Mutex<super::speed::Progress>,
    cancel_notify: &tokio::sync::Notify,
    stall: std::time::Duration,
) -> crate::error::Result<Option<bytes::Bytes>> {
    let started = tokio::time::Instant::now();
    loop {
        let notified = cancel_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if progress.lock().unwrap().cancelled {
            return Err(crate::error::AppError::ConfigError(
                "The download was stopped".into(),
            ));
        }
        let remaining = stall.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(crate::error::AppError::S3Error(
                "Download stalled for 60 seconds. Check the connection and retry.".into(),
            ));
        }
        let wait = remaining.min(std::time::Duration::from_secs(1));
        tokio::select! {
            biased;
            _ = notified => {
                if progress.lock().unwrap().cancelled {
                    return Err(crate::error::AppError::ConfigError(
                        "The download was stopped".into(),
                    ));
                }
            }
            step = tokio::time::timeout(wait, body.try_next()) => match step {
                Ok(Ok(chunk)) => return Ok(chunk),
                Ok(Err(error)) => {
                    return Err(crate::error::AppError::S3Error(
                        aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
                    ))
                }
                Err(_) => {
                    if progress.lock().unwrap().cancelled {
                        return Err(crate::error::AppError::ConfigError(
                            "The download was stopped".into(),
                        ));
                    }
                    if started.elapsed() >= stall {
                        return Err(crate::error::AppError::S3Error(
                            "Download stalled for 60 seconds. Check the connection and retry.".into(),
                        ));
                    }
                }
            }
        }
    }
}

/// The next piece of a download's body. Gives up after `stall` without
/// data, and checks every second whether the transfer was stopped, so a
/// pause on a quiet connection does not wait for the next byte.
pub async fn next_chunk(
    body: &mut aws_sdk_s3::primitives::ByteStream,
    progress: &std::sync::Mutex<super::speed::Progress>,
    stall: std::time::Duration,
) -> crate::error::Result<Option<bytes::Bytes>> {
    let never = tokio::sync::Notify::new();
    next_chunk_cancellable(body, progress, &never, stall).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(bytes: u64, total: u64) -> DownloadResume {
        DownloadResume {
            folder: PathBuf::from("/tmp"),
            temporary_name: ".supas3-x.part".into(),
            bytes,
            total,
            etag: "\"abc\"".into(),
            file: FileIdentity {
                size: bytes,
                modified_nanos: 0,
                changed_nanos: 0,
                volume: 0,
                index: 0,
            },
        }
    }

    #[test]
    fn what_was_kept_survives_the_journal() {
        let mut job = TransferJob::new(
            super::super::TransferType::Download,
            "p".into(),
            "b".into(),
            None,
            "k".into(),
            PathBuf::from("/tmp/f"),
            1,
        );
        let mut kept = kept(1000, 6291456);
        kept.file.modified_nanos = 1_761_000_000_123_456_789;
        kept.file.changed_nanos = u64::MAX as u128 + 7;
        job.resume = Some(ResumeState::Download(kept));
        let text = serde_json::to_string(&vec![job.clone()]).unwrap();
        let back: Vec<TransferJob> = serde_json::from_str(&text).unwrap();
        assert_eq!(back[0].resume, job.resume);
    }

    #[test]
    fn parts_follow_the_recorded_size() {
        let parts = |size, part_size| {
            plan_of(size, part_size)
                .parts
                .iter()
                .map(|part| (part.number, part.offset, part.length))
                .collect::<Vec<_>>()
        };
        assert_eq!(parts(10, 4), vec![(1, 0, 4), (2, 4, 4), (3, 8, 2)]);
        assert_eq!(parts(8, 4), vec![(1, 0, 4), (2, 4, 4)]);
        assert!(parts(8, 0).is_empty());
    }

    #[test]
    fn only_parts_listed_unchanged_are_reused() {
        let part = |number, etag: &str, length| DonePart {
            number,
            etag: etag.into(),
            length,
        };
        let a = "\"0cc175b9c0f1b6a831c399e269772661\"";
        let b = "\"92eb5ffee6ae2fec3ad71c777531578f\"";
        let c = "\"4a8a08f09d37b73795649038408b5f33\"";
        let recorded = [part(1, a, 4), part(2, b, 4), part(3, c, 4)];
        let listed = [part(1, &a.to_uppercase(), 4), part(2, c, 4), part(3, c, 3)];
        // A digest in another case counts; another ETag or size does not.
        assert_eq!(usable(&recorded, &listed), vec![part(1, a, 4)]);
        assert!(usable(&recorded, &[]).is_empty());
    }

    #[test]
    fn a_ranged_answer_must_continue_the_same_object() {
        let kept = kept(1000, 6291456);
        assert!(continues(
            Some("bytes 1000-6291455/6291456"),
            Some("\"abc\""),
            &kept
        ));
        // Starting elsewhere, another size, another ETag, or no range.
        assert!(!continues(
            Some("bytes 0-6291455/6291456"),
            Some("\"abc\""),
            &kept
        ));
        assert!(!continues(
            Some("bytes 1000-6291455/7000000"),
            Some("\"abc\""),
            &kept
        ));
        assert!(!continues(
            Some("bytes 1000-6291455/6291456"),
            Some("\"abd\""),
            &kept
        ));
        assert!(!continues(None, Some("\"abc\""), &kept));
        assert!(!continues(Some("bytes 1000-6291455/6291456"), None, &kept));
    }

    #[test]
    fn only_direct_plain_transfers_keep_what_they_sent() {
        let mut job = TransferJob::new(
            super::super::TransferType::Upload,
            "p".into(),
            "b".into(),
            None,
            "k".into(),
            PathBuf::from("/tmp/f"),
            1,
        );
        assert!(!may_keep(&job), "not marked by the app");
        job.resumable = true;
        assert!(may_keep(&job));
        job.restore_guard = Some(crate::s3::versions::RestoreGuard {
            current_version: "v".into(),
            current_etag: None,
            deleted: false,
        });
        assert!(!may_keep(&job));
    }

    #[test]
    fn chunked_download_resume_roundtrips_and_validates_strictly() {
        // Legacy single-stream journal JSON without ChunkedDownload still parses.
        let legacy_json = r#"{"download":{"folder":"/tmp","temporary_name":".supas3-a.part","bytes":128,"total":1024,"etag":"\"e1\"","file":{"size":128,"modified_nanos":1,"changed_nanos":2,"volume":3,"index":4}}}"#;
        let legacy: ResumeState = serde_json::from_str(legacy_json).unwrap();
        assert!(legacy.is_download());
        assert_eq!(legacy.done_bytes(), 128);

        let mut chunked = ChunkedDownloadResume {
            folder: PathBuf::from("/tmp"),
            temporary_name: ".supas3-c.part".into(),
            total: 100,
            chunk_size: 40,
            etag: "\"strong-etag\"".into(),
            version_id: Some("v1".into()),
            completed_chunks: vec![0, 2],
            file: FileIdentity {
                size: 100,
                modified_nanos: 1_761_000_000_000_000_001,
                changed_nanos: u64::MAX as u128 + 9,
                volume: 7,
                index: 11,
            },
            clean_shutdown: true,
            chunk_hashes: std::collections::BTreeMap::new(),
        };
        assert!(chunked.is_valid());

        // Non-clean periodic checkpoint requires valid SHA-256 for every completed chunk.
        let mut crash_cp = chunked.clone();
        crash_cp.clean_shutdown = false;
        assert!(!crash_cp.is_valid());
        crash_cp.chunk_hashes.insert(0, "a".repeat(64));
        crash_cp.chunk_hashes.insert(2, "b".repeat(64));
        assert!(crash_cp.is_valid());
        // Chunk 0 = 40 bytes, chunk 2 (tail) = 20 bytes -> 60 bytes.
        assert_eq!(chunked.done_bytes(), 60);
        let state = ResumeState::ChunkedDownload(chunked.clone());
        assert!(state.is_download());
        assert_eq!(state.done_bytes(), 60);
        let back: ResumeState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(back, state);

        // Duplicate chunk index, out-of-bounds index, weak ETag, and wrong file size are rejected.
        let mut dup = chunked.clone();
        dup.completed_chunks = vec![0, 0];
        assert!(!dup.is_valid());

        let mut oob = chunked.clone();
        oob.completed_chunks = vec![3];
        assert!(!oob.is_valid());

        let mut weak = chunked.clone();
        weak.etag = "W/\"weak\"".into();
        assert!(!weak.is_valid());

        chunked.file.size = 99;
        assert!(!chunked.is_valid());

        assert!(matches_range(
            Some("bytes 40-79/100"),
            Some("\"strong-etag\""),
            "\"strong-etag\"",
            40,
            79,
            100,
        ));
        assert!(!matches_range(
            Some("bytes 40-78/100"),
            Some("\"strong-etag\""),
            "\"strong-etag\"",
            40,
            79,
            100,
        ));
    }
}
