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

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct Records {
    /// By [`record_key`], the ETag and when it was written.
    entries: HashMap<String, (String, i64)>,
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
}

fn write_records(path: &Path, records: &Records) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(records).map_err(std::io::Error::other)?;
    let _writing = WRITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        self.stop_worker_handle();
        let loaded = read(&path);
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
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

pub fn path_beside(journal: &Path) -> Option<PathBuf> {
    journal.parent().map(|dir| dir.join(FILE_NAME))
}

fn read(path: &Path) -> Records {
    std::fs::read(path)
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
