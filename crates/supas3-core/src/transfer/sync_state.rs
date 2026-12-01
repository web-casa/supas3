// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a sync can know about objects it uploaded itself, on services whose
//! ETags are not content hashes (IDrive e2 encrypts every object with KMS).
//!
//! A sync upload writes the file's SHA-256 as object metadata, and records
//! here the ETag the service gave the object it wrote. A later comparison
//! takes an object as unchanged only if all three agree: the size, the
//! SHA-256 in its metadata, and its ETag with the one recorded. The metadata
//! alone is what a client says about itself; the recorded ETag shows nothing
//! has written the object since.

use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// The metadata key, without the `x-amz-meta-` the SDK adds.
pub const METADATA_KEY: &str = "supas3-sha256";

/// The file the records are kept in, beside the transfer journal.
pub const FILE_NAME: &str = "sync-state.json";

/// At most this many objects are remembered; past it the oldest go, which
/// only means those are "cannot compare" again.
const LIMIT: usize = 50_000;

/// Coalescing window for background sync-state flushes.
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(500);
/// Retry delay when a background flush fails (for example transient I/O error).
const ERROR_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Writes go through one at a time: uploads finish concurrently.
static WRITING: Mutex<()> = Mutex::new(());

/// Persisted integrity record for a file downloaded via Cloud → Local sync.
/// Allows avoiding redundant downloads of external Multipart/KMS objects while
/// their remote ETag and local SHA-256 remain unchanged.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DownloadRecord {
    pub etag: String,
    pub size: u64,
    pub local_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_identity: Option<crate::fsutil::FileIdentity>,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct Records {
    /// By [`record_key`], the ETag and when it was written.
    entries: HashMap<String, (String, i64)>,
    /// By [`download_record_key`], the recorded remote ETag, size, and local
    /// SHA-256 of files committed by Download Sync. Omitted when empty so
    /// upload-only installations remain byte-compatible with `v0.9.0`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    download_entries: HashMap<String, DownloadRecord>,
}

fn trim_oldest(records: &mut Records) {
    if records.entries.len() > LIMIT {
        let mut by_age: Vec<(String, i64)> = records
            .entries
            .iter()
            .map(|(key, (_, at))| (key.clone(), *at))
            .collect();
        by_age.sort_by_key(|(_, at)| *at);
        for (key, _) in by_age.into_iter().take(records.entries.len() - LIMIT) {
            records.entries.remove(&key);
        }
    }
    if records.download_entries.len() > LIMIT {
        let mut by_age: Vec<(String, i64)> = records
            .download_entries
            .iter()
            .map(|(key, rec)| (key.clone(), rec.updated_at))
            .collect();
        by_age.sort_by_key(|(_, at)| *at);
        for (key, _) in by_age
            .into_iter()
            .take(records.download_entries.len() - LIMIT)
        {
            records.download_entries.remove(&key);
        }
    }
}

fn write_records(path: &Path, records: &Records) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(records).map_err(std::io::Error::other)?;
    let _writing = WRITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::credentials::write_private_file(path, &bytes).map_err(std::io::Error::other)
}

#[derive(Default)]
struct StoreInner {
    path: Option<PathBuf>,
    records: Records,
    dirty_gen: u64,
    flushed_gen: u64,
}

/// Core/TransferManager-scoped in-memory cache and linearized debounced writer
/// for `sync-state.json`. Keeps reads instant and batches writes across large
/// syncs while preserving strict monotonic generation ordering.
pub struct SyncStateStore {
    inner: Arc<Mutex<StoreInner>>,
    flush_lock: Arc<tokio::sync::Mutex<()>>,
    notify: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Default for SyncStateStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncStateStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(StoreInner::default())),
            flush_lock: Arc::new(tokio::sync::Mutex::new(())),
            notify: Arc::new(Notify::new()),
            stopped: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        }
    }

    /// Binds this store to `path`, loads any persisted records, and starts its
    /// background debounced flusher when a Tokio runtime is available.
    pub fn configure(&self, path: PathBuf) {
        {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.path.as_deref() == Some(path.as_path()) {
                return;
            }
        }
        self.stop_worker_handle();
        let loaded = read(&path);
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.path.as_deref() == Some(path.as_path()) {
                return;
            }
            inner.path = Some(path);
            inner.records = loaded;
            inner.dirty_gen = 0;
            inner.flushed_gen = 0;
        }
        self.stopped.store(false, Ordering::Release);
        self.spawn_worker();
    }

    /// Starts the background debouncer if bound to a path and not yet running
    /// (useful when `configure` ran on a blocking thread).
    pub fn ensure_worker(&self) {
        let configured = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .path
            .is_some();
        if !configured {
            return;
        }
        let has_worker = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());
        if !has_worker && !self.stopped.load(Ordering::Acquire) {
            self.spawn_worker();
        }
    }

    pub fn is_configured(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .path
            .is_some()
    }

    fn spawn_worker(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let inner = self.inner.clone();
        let flush_lock = self.flush_lock.clone();
        let notify = self.notify.clone();
        let stopped = self.stopped.clone();
        let task = handle.spawn(async move {
            loop {
                // Register waiter BEFORE checking `pending` / `stopped` so a
                // concurrent `notify_waiters()` during shutdown cannot be lost.
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let pending = {
                    let guard = inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.dirty_gen > guard.flushed_gen
                };
                if !pending {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    notified.await;
                    if stopped.load(Ordering::Acquire) {
                        let target = inner
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .dirty_gen;
                        let _ = flush_to(&inner, &flush_lock, target).await;
                        break;
                    }
                    continue;
                }
                let stop_notified = notify.notified();
                tokio::pin!(stop_notified);
                stop_notified.as_mut().enable();
                if !stopped.load(Ordering::Acquire) {
                    tokio::select! {
                        _ = tokio::time::sleep(DEBOUNCE_WINDOW) => {}
                        _ = stop_notified => {}
                    }
                }
                if stopped.load(Ordering::Acquire) {
                    let target = inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .dirty_gen;
                    let _ = flush_to(&inner, &flush_lock, target).await;
                    break;
                }
                let target = inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .dirty_gen;
                if let Err(error) = flush_to(&inner, &flush_lock, target).await {
                    log::warn!("Could not save sync state (will retry): {error}");
                    let retry_notified = notify.notified();
                    tokio::pin!(retry_notified);
                    retry_notified.as_mut().enable();
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(ERROR_RETRY_DELAY) => {}
                        _ = retry_notified => {}
                    }
                }
            }
        });
        let mut slot = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(old) = slot.replace(task) {
            old.abort();
        }
    }

    /// Records a synced ETag in memory and schedules a debounced flush.
    /// Returns the generation assigned to this update.
    pub fn record(&self, key: String, etag: &str) -> u64 {
        let now = chrono::Utc::now().timestamp();
        let generation = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.records.entries.insert(key, (etag.to_string(), now));
            trim_oldest(&mut inner.records);
            inner.dirty_gen += 1;
            inner.dirty_gen
        };
        self.notify.notify_one();
        generation
    }

    /// Records a downloaded sync file's remote ETag, size, and local SHA-256 in
    /// memory and schedules a debounced flush.
    pub fn record_download(&self, key: String, mut record: DownloadRecord) -> u64 {
        if record.updated_at == 0 {
            record.updated_at = chrono::Utc::now().timestamp();
        }
        let generation = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.records.download_entries.insert(key, record);
            trim_oldest(&mut inner.records);
            inner.dirty_gen += 1;
            inner.dirty_gen
        };
        self.notify.notify_one();
        generation
    }

    /// Returns every recorded Download Sync entry currently known.
    pub fn download_snapshot(
        &self,
        fallback_path: Option<&Path>,
    ) -> HashMap<String, DownloadRecord> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.path.is_some() {
            return inner.records.download_entries.clone();
        }
        drop(inner);
        fallback_path
            .map(|p| read(p).download_entries)
            .unwrap_or_default()
    }

    /// Whether any prior Download Sync record exists for this `(profile, folder, bucket)`
    /// pair, used to warn when targeting an existing non-empty local directory for
    /// the first time.
    pub fn has_download_records_for_folder(
        &self,
        fallback_path: Option<&Path>,
        identity: &str,
        folder: crate::fsutil::FolderIdentity,
        bucket: &str,
    ) -> bool {
        let prefix = download_record_folder_prefix(identity, folder, bucket);
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.path.is_some() {
            return inner
                .records
                .download_entries
                .keys()
                .any(|k| k.starts_with(&prefix));
        }
        drop(inner);
        fallback_path
            .map(|p| {
                read(p)
                    .download_entries
                    .keys()
                    .any(|k| k.starts_with(&prefix))
            })
            .unwrap_or(false)
    }

    /// Returns every recorded ETag currently known (including unflushed writes).
    /// When `fallback_path` is provided and this store has not been configured
    /// yet (e.g. a test writing the journal path directly), reads from disk.
    pub fn snapshot(&self, fallback_path: Option<&Path>) -> HashMap<String, String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.path.is_some() {
            return inner
                .records
                .entries
                .iter()
                .map(|(key, (etag, _))| (key.clone(), etag.clone()))
                .collect();
        }
        drop(inner);
        fallback_path.map(load).unwrap_or_default()
    }

    /// Linearizably flushes all updates recorded up to the moment of the call.
    pub async fn flush(&self) -> std::io::Result<()> {
        let target = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .dirty_gen;
        flush_to(&self.inner, &self.flush_lock, target).await
    }

    /// Stops the background flusher after draining any pending write.
    pub async fn stop(&self) {
        let _ = self.flush().await;
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    fn stop_worker_handle(&self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

impl Drop for SyncStateStore {
    fn drop(&mut self) {
        self.stop_worker_handle();
    }
}

async fn flush_to(
    inner: &Arc<Mutex<StoreInner>>,
    flush_lock: &Arc<tokio::sync::Mutex<()>>,
    target_gen: u64,
) -> std::io::Result<()> {
    let _writing = flush_lock.lock().await;
    loop {
        let (path, snap_gen, snapshot) = {
            let guard = inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.flushed_gen >= target_gen {
                return Ok(());
            }
            let Some(path) = guard.path.clone() else {
                return Ok(());
            };
            (path, guard.dirty_gen, guard.records.clone())
        };
        let write_path = path.clone();
        tokio::task::spawn_blocking(move || write_records(&write_path, &snapshot))
            .await
            .map_err(std::io::Error::other)??;
        let mut guard = inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Only acknowledge if still bound to the same file path.
        if guard.path.as_ref() == Some(&path) {
            guard.flushed_gen = guard.flushed_gen.max(snap_gen);
        }
        if guard.flushed_gen >= target_gen {
            return Ok(());
        }
    }
}

/// Records are per connection settings (`Profile::cache_identity`), so a
/// connection pointed elsewhere starts with none.
pub fn record_key(identity: &str, bucket: &str, key: &str) -> String {
    format!("{identity}\u{1f}{bucket}\u{1f}{key}")
}

fn download_record_folder_prefix(
    identity: &str,
    folder: crate::fsutil::FolderIdentity,
    bucket: &str,
) -> String {
    format!(
        "{identity}\u{1f}{}:{}\u{1f}{bucket}\u{1f}",
        folder.volume, folder.index
    )
}

/// Formats a relative [`Path`] into canonical `/` segments for [`download_record_key`].
pub fn normalized_relative_key(relative: &Path) -> String {
    relative
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

/// Composite key for Download Sync integrity records: scoped by connection
/// identity, verified local target [`FolderIdentity`], bucket, normalized local
/// relative path, and remote object key.
pub fn download_record_key(
    identity: &str,
    folder: crate::fsutil::FolderIdentity,
    bucket: &str,
    relative: &str,
    key: &str,
) -> String {
    format!(
        "{}{relative}\u{1f}{key}",
        download_record_folder_prefix(identity, folder, bucket)
    )
}

pub fn path_beside(journal: &Path) -> Option<PathBuf> {
    journal.parent().map(|dir| dir.join(FILE_NAME))
}

fn read(path: &Path) -> Records {
    const MAX_SYNC_STATE_BYTES: usize = 32 * 1024 * 1024;
    crate::fsutil::read_bounded_file(path, MAX_SYNC_STATE_BYTES)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Every recorded ETag by [`record_key`].
pub fn load(path: &Path) -> HashMap<String, String> {
    read(path)
        .entries
        .into_iter()
        .map(|(key, (etag, _))| (key, etag))
        .collect()
}

/// Records the ETag a sync upload wrote. A failure to save is reported to
/// the caller and costs only a "cannot compare" later.
pub fn record(path: &Path, key: String, etag: &str) -> std::io::Result<()> {
    let _writing = WRITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut records = read(path);
    let now = chrono::Utc::now().timestamp();
    records.entries.insert(key, (etag.to_string(), now));
    trim_oldest(&mut records);
    let bytes = serde_json::to_vec(&records).map_err(std::io::Error::other)?;
    let temporary = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// The metadata a sync upload writes: what the object had, if it replaces
/// one, with the new file's SHA-256 in place of any old one.
pub fn with_hash(base: Option<&HashMap<String, String>>, sha256: &str) -> HashMap<String, String> {
    let mut metadata = base.cloned().unwrap_or_default();
    metadata.insert(METADATA_KEY.to_string(), sha256.to_string());
    metadata
}

/// Metadata to write back over changed content: without a hash that would
/// no longer be true.
pub fn without_hash(metadata: Option<HashMap<String, String>>) -> Option<HashMap<String, String>> {
    metadata.map(|mut metadata| {
        metadata.remove(METADATA_KEY);
        metadata
    })
}

/// Whether an object is, by the three agreeing facts, the file a sync
/// uploaded earlier.
pub fn uploaded_unchanged(
    head: &HeadObjectOutput,
    size: u64,
    sha256: &str,
    recorded: Option<&String>,
) -> bool {
    let size_matches = head.content_length() == Some(size as i64);
    let hash_matches = head
        .metadata()
        .and_then(|metadata| metadata.get(METADATA_KEY))
        .is_some_and(|hash| hash.eq_ignore_ascii_case(sha256));
    let etag_matches = matches!((recorded, head.e_tag()), (Some(then), Some(now))
        if crate::s3::guard::same_etag(then, now));
    size_matches && hash_matches && etag_matches
}

/// Whether a local file and remote object match a previous Download Sync commit:
/// remote size, remote ETag, and local SHA-256 must all agree with the recorded
/// download entry.
pub fn downloaded_unchanged(
    head: &HeadObjectOutput,
    local_size: u64,
    local_sha256: &str,
    recorded: Option<&DownloadRecord>,
) -> bool {
    let Some(record) = recorded else {
        return false;
    };
    let size_matches =
        record.size == local_size && head.content_length() == Some(local_size as i64);
    let hash_matches = record.local_sha256.eq_ignore_ascii_case(local_sha256);
    let etag_matches = head
        .e_tag()
        .is_some_and(|now| crate::s3::guard::same_etag(&record.etag, now));
    size_matches && hash_matches && etag_matches
}

/// Whether a remote object's ETag has NOT changed since the recorded download,
/// meaning a mismatch in `local_sha256` proves the local file was edited
/// (so the pair is provably `Changed` rather than `Unverified`).
pub fn downloaded_remote_etag_unchanged(
    head: &HeadObjectOutput,
    recorded: Option<&DownloadRecord>,
) -> bool {
    let Some(record) = recorded else {
        return false;
    };
    head.e_tag()
        .is_some_and(|now| crate::s3::guard::same_etag(&record.etag, now))
}

/// Whether the local file still matches the exact `(size, local_sha256)` written
/// by Download Sync, proving the user has NOT edited the local file even when
/// the remote Multipart/SSE-KMS object was updated to a new same-size version.
pub fn downloaded_local_unchanged(
    local_size: u64,
    local_sha256: &str,
    recorded: Option<&DownloadRecord>,
) -> bool {
    let Some(record) = recorded else {
        return false;
    };
    record.size == local_size && record.local_sha256.eq_ignore_ascii_case(local_sha256)
}

/// Fast-path O(1) check whether a local file's non-following [`FileIdentity`]
/// (including `ctime`/`mtime`/inode/size) and the remote object's `(size, ETag,
/// version_id)` are completely unchanged since Download Sync committed it.
pub fn downloaded_unchanged_by_identity(
    head: &HeadObjectOutput,
    local_identity: crate::fsutil::FileIdentity,
    recorded: Option<&DownloadRecord>,
) -> bool {
    let Some(record) = recorded else {
        return false;
    };
    let Some(saved_id) = record.local_identity else {
        return false;
    };
    if saved_id != local_identity || record.size != local_identity.size {
        return false;
    }
    if head.content_length() != Some(local_identity.size as i64) {
        return false;
    }
    let remote_vid = head.version_id().filter(|v| !v.is_empty());
    if record.version_id.as_deref() != remote_vid {
        return false;
    }
    head.e_tag()
        .is_some_and(|now| crate::s3::guard::same_etag(&record.etag, now))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(size: i64, etag: &str, hash: Option<&str>) -> HeadObjectOutput {
        let mut builder = HeadObjectOutput::builder().content_length(size).e_tag(etag);
        if let Some(hash) = hash {
            builder = builder.metadata(METADATA_KEY, hash);
        }
        builder.build()
    }

    #[test]
    fn only_size_hash_and_recorded_etag_together_mean_unchanged() {
        let recorded = "\"written\"".to_string();
        assert!(uploaded_unchanged(
            &head(5, "\"written\"", Some("abc")),
            5,
            "abc",
            Some(&recorded)
        ));
        // An object without the hash, as written by another client.
        assert!(!uploaded_unchanged(
            &head(5, "\"written\"", None),
            5,
            "abc",
            Some(&recorded)
        ));
        // Written again by someone else, keeping the old hash.
        assert!(!uploaded_unchanged(
            &head(5, "\"other\"", Some("abc")),
            5,
            "abc",
            Some(&recorded)
        ));
        // Nothing recorded for this connection.
        assert!(!uploaded_unchanged(
            &head(5, "\"written\"", Some("abc")),
            5,
            "abc",
            None
        ));
        // The local file changed.
        assert!(!uploaded_unchanged(
            &head(5, "\"written\"", Some("abc")),
            5,
            "def",
            Some(&recorded)
        ));
    }

    #[test]
    fn records_survive_a_reload_and_concurrent_writers_do_not_lose_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let handles: Vec<_> = (0..8)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || {
                    record(&path, record_key("id", "b", &format!("k{n}")), "\"e\"").unwrap()
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let loaded = load(&path);
        assert_eq!(loaded.len(), 8);
        assert_eq!(loaded[&record_key("id", "b", "k3")], "\"e\"");
    }

    #[test]
    fn rewritten_content_loses_the_hash() {
        let mut metadata = HashMap::new();
        metadata.insert(METADATA_KEY.to_string(), "abc".to_string());
        metadata.insert("owner".to_string(), "me".to_string());
        let kept = without_hash(Some(metadata)).unwrap();
        assert_eq!(kept.len(), 1);
        assert!(with_hash(Some(&kept), "def")[METADATA_KEY] == "def");
    }

    #[tokio::test]
    async fn store_reads_unflushed_writes_batches_to_disk_and_retries_after_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let store = SyncStateStore::new();
        store.configure(path.clone());

        let k1 = record_key("id", "b", "k1");
        let k2 = record_key("id", "b", "k2");
        store.record(k1.clone(), "\"e1\"");
        store.record(k2.clone(), "\"e2\"");
        // Immediately visible in memory before disk flush.
        let mem = store.snapshot(None);
        assert_eq!(mem.get(&k1).map(String::as_str), Some("\"e1\""));
        assert_eq!(mem.get(&k2).map(String::as_str), Some("\"e2\""));

        // Explicit flush persists atomically and survives a fresh reload.
        store.flush().await.unwrap();
        let disk = load(&path);
        assert_eq!(disk.get(&k1).map(String::as_str), Some("\"e1\""));
        assert_eq!(disk.get(&k2).map(String::as_str), Some("\"e2\""));

        // A failing write keeps dirty state intact so a subsequent flush succeeds.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("blocker"), b"x").unwrap();
        let k3 = record_key("id", "b", "k3");
        store.record(k3.clone(), "\"e3\"");
        assert!(store.flush().await.is_err());

        std::fs::remove_dir_all(&path).unwrap();
        store.flush().await.unwrap();
        let reloaded = load(&path);
        assert_eq!(reloaded.get(&k3).map(String::as_str), Some("\"e3\""));
        store.stop().await;
    }
}
