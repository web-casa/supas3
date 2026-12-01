use super::{TransferManager, JOURNAL_DEBOUNCE_WINDOW, JOURNAL_ERROR_RETRY_DELAY};
use crate::host::Emitter;
use crate::transfer::{TransferJob, TransferStatus, TransferType};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

impl TransferManager {
    /// Linearizably flushes all pending transfer journal and sync-state updates.
    pub async fn flush_journal(&self) -> crate::error::Result<()> {
        let journal_result = self.persist_jobs().await;
        let sync_result = self
            .sync_state
            .flush()
            .await
            .map_err(|error| crate::error::AppError::IoError(error.to_string()));
        journal_result?;
        sync_result
    }

    /// Marks the transfer journal dirty. Call while holding `self.jobs.write()`
    /// so any subsequent flush that observes the returned generation is
    /// guaranteed to capture this mutation.
    pub(super) fn mark_journal_dirty(&self) -> u64 {
        self.journal_dirty_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Requests a debounced background flush of `transfers.json`.
    pub(super) fn schedule_persist(&self) {
        self.journal_notify.notify_one();
    }

    pub(super) fn spawn_journal_worker(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.journal_stopped.store(false, Ordering::Release);
        let jobs = self.jobs.clone();
        let journal = self.journal.clone();
        let dirty_gen = self.journal_dirty_gen.clone();
        let flushed_gen = self.journal_flushed_gen.clone();
        let flush_lock = self.journal_flush_lock.clone();
        let notify = self.journal_notify.clone();
        let stopped = self.journal_stopped.clone();
        let app_handle = self.app_handle.clone();
        let task = runtime.spawn(async move {
            loop {
                // Register waiter BEFORE checking `stopped` / `dirty_gen` so a
                // concurrent `notify_waiters()` during shutdown can never be lost.
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if dirty_gen.load(Ordering::Acquire) <= flushed_gen.load(Ordering::Acquire) {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    notified.await;
                    if stopped.load(Ordering::Acquire) {
                        let target = dirty_gen.load(Ordering::Acquire);
                        if target > flushed_gen.load(Ordering::Acquire) {
                            let _ = flush_jobs_to(
                                &jobs,
                                &journal,
                                &dirty_gen,
                                &flushed_gen,
                                &flush_lock,
                                target,
                            )
                            .await;
                        }
                        break;
                    }
                    continue;
                }
                let stop_notified = notify.notified();
                tokio::pin!(stop_notified);
                stop_notified.as_mut().enable();
                if !stopped.load(Ordering::Acquire) {
                    tokio::select! {
                        _ = tokio::time::sleep(JOURNAL_DEBOUNCE_WINDOW) => {}
                        _ = stop_notified => {}
                    }
                }
                if stopped.load(Ordering::Acquire) {
                    let target = dirty_gen.load(Ordering::Acquire);
                    if target > flushed_gen.load(Ordering::Acquire) {
                        let _ = flush_jobs_to(
                            &jobs,
                            &journal,
                            &dirty_gen,
                            &flushed_gen,
                            &flush_lock,
                            target,
                        )
                        .await;
                    }
                    break;
                }
                let target = dirty_gen.load(Ordering::Acquire);
                if target <= flushed_gen.load(Ordering::Acquire) {
                    continue;
                }
                if let Err(error) = flush_jobs_to(
                    &jobs,
                    &journal,
                    &dirty_gen,
                    &flushed_gen,
                    &flush_lock,
                    target,
                )
                .await
                {
                    log::error!("Transfer recovery journal could not be saved: {error}");
                    if let Some(app) = app_handle.read().await.as_ref() {
                        let _ = app.emit("transfer-journal-error", error.to_string());
                    }
                    let retry_notified = notify.notified();
                    tokio::pin!(retry_notified);
                    retry_notified.as_mut().enable();
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(JOURNAL_ERROR_RETRY_DELAY) => {}
                        _ = retry_notified => {}
                    }
                }
            }
        });
        let mut slot = self
            .journal_worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(old) = slot.replace(task) {
            old.abort();
        }
    }
    pub async fn configure_journal(&self, path: std::path::PathBuf) -> crate::error::Result<()> {
        *self.journal.lock().await = Some(path.clone());
        if let Some(sync_path) = crate::transfer::sync_state::path_beside(&path) {
            let sync_store = self.sync_state.clone();
            tokio::task::spawn_blocking(move || sync_store.configure(sync_path))
                .await
                .map_err(|error| crate::error::AppError::IoError(error.to_string()))?;
            // Ensure the background worker runs on the Tokio runtime if
            // `configure` ran on a blocking thread where `try_current` was absent.
            self.sync_state.ensure_worker();
        }
        if path.exists() {
            let content = std::fs::read(&path)?;
            let mut restored: Vec<TransferJob> = match serde_json::from_slice(&content) {
                Ok(jobs) => jobs,
                Err(error) => {
                    let backup = path
                        .with_file_name(format!("transfers.invalid-{}.json", uuid::Uuid::new_v4()));
                    std::fs::rename(&path, &backup)?;
                    log::error!(
                        "Invalid transfer journal preserved at {}: {error}",
                        backup.display()
                    );
                    Vec::new()
                }
            };
            for job in &mut restored {
                job.bytes_per_second = 0.0;
                if matches!(
                    job.status,
                    TransferStatus::Pending | TransferStatus::InProgress
                ) {
                    job.status = TransferStatus::Failed(match job.transfer_type {
                        TransferType::Upload => "Interrupted when the app closed. Check the destination before retrying; existing objects will not be replaced.".into(),
                        TransferType::Download => "Interrupted when the app closed. Queue the download again to choose its destination.".into(),
                    });
                    job.finished_at = Some(chrono::Utc::now().timestamp_millis());
                }
            }
            let mut jobs = self.jobs.write().await;
            *jobs = restored
                .into_iter()
                .map(|job| (job.id.clone(), job))
                .collect();
            self.mark_journal_dirty();
        } else {
            let _jobs = self.jobs.write().await;
            self.mark_journal_dirty();
        }
        self.spawn_journal_worker();
        self.persist_jobs().await
    }

    pub(super) async fn persist_jobs(&self) -> crate::error::Result<()> {
        let target = self.journal_dirty_gen.load(Ordering::Acquire);
        flush_jobs_to(
            &self.jobs,
            &self.journal,
            &self.journal_dirty_gen,
            &self.journal_flushed_gen,
            &self.journal_flush_lock,
            target,
        )
        .await
    }

    pub(super) async fn persist_or_log(&self) {
        if let Err(error) = self.persist_jobs().await {
            log::error!("Transfer recovery journal could not be saved: {error}");
            // The interface says so; the transfers themselves go on.
            if let Some(app) = self.app_handle.read().await.as_ref() {
                let _ = app.emit("transfer-journal-error", error.to_string());
            }
        }
    }

    /// Keeps the ETag the service gave an uploaded object, so whoever waits
    /// on the upload can tell the stored object is the one written.
    pub(super) async fn record_result_etag(&self, id: &str, etag: Option<&str>) {
        let Some(etag) = etag else {
            return;
        };
        let synced = {
            let mut jobs = self.jobs.write().await;
            jobs.get_mut(id).and_then(|job| {
                job.result_etag = Some(etag.to_string());
                self.mark_journal_dirty();
                job.sync_source.as_ref().map(|source| {
                    crate::transfer::sync_state::record_key(
                        &source.profile_identity,
                        &job.bucket,
                        &job.key,
                    )
                })
            })
        };
        // A sync upload remembers what it wrote, so the next comparison can
        // tell the object is still this file.
        if let Some(key) = synced {
            if !self.sync_state.is_configured() {
                let sync_path = self
                    .journal
                    .lock()
                    .await
                    .as_deref()
                    .and_then(crate::transfer::sync_state::path_beside);
                if let Some(path) = sync_path {
                    let store = self.sync_state.clone();
                    let _ = tokio::task::spawn_blocking(move || store.configure(path)).await;
                    self.sync_state.ensure_worker();
                }
            }
            if self.sync_state.is_configured() {
                self.sync_state.record(key, etag);
            }
        }
    }

    /// Every ETag recorded for sync uploads, by `sync_state::record_key`.
    pub async fn sync_records(&self) -> std::collections::HashMap<String, String> {
        if self.sync_state.is_configured() {
            return self.sync_state.snapshot(None);
        }
        let journal = self.journal.lock().await.clone();
        match journal
            .as_deref()
            .and_then(crate::transfer::sync_state::path_beside)
        {
            Some(path) => {
                tokio::task::spawn_blocking(move || crate::transfer::sync_state::load(&path))
                    .await
                    .unwrap_or_default()
            }
            None => Default::default(),
        }
    }

    /// Ensures the `sync_state` store is initialized beside the transfer journal.
    async fn ensure_sync_state_configured(&self) {
        if self.sync_state.is_configured() {
            return;
        }
        let sync_path = self
            .journal
            .lock()
            .await
            .as_deref()
            .and_then(crate::transfer::sync_state::path_beside);
        if let Some(path) = sync_path {
            let store = self.sync_state.clone();
            let _ = tokio::task::spawn_blocking(move || store.configure(path)).await;
            self.sync_state.ensure_worker();
        }
    }

    /// Records a committed Download Sync file's integrity tuple in `sync-state.json`.
    pub(super) async fn record_download_sync(
        &self,
        source: &crate::transfer::sync_download::DownloadSyncSource,
        bucket: &str,
        key: &str,
        etag: &str,
        size: u64,
        local_sha256: String,
    ) {
        self.ensure_sync_state_configured().await;
        if !self.sync_state.is_configured() {
            return;
        }
        let relative = crate::transfer::sync_state::normalized_relative_key(&source.relative);
        let record_key = crate::transfer::sync_state::download_record_key(
            &source.profile_identity,
            source.folder_identity,
            bucket,
            &relative,
            key,
        );
        let root_for_stat = source.root.clone();
        let rel_for_stat = source.relative.clone();
        let expected_fid = source.folder_identity;
        let local_identity = tokio::task::spawn_blocking(move || {
            let (_canon, dir_file, fid) =
                crate::fsutil::open_verified_folder(&root_for_stat).ok()?;
            if fid != expected_fid {
                return None;
            }
            let root_dir = cap_std::fs::Dir::from_std_file(dir_file);
            let parent = match rel_for_stat.parent() {
                Some(p) if !p.as_os_str().is_empty() => {
                    crate::fsutil::open_subdir_nofollow(&root_dir, p).ok()?
                }
                _ => root_dir,
            };
            let leaf = rel_for_stat.file_name()?;
            crate::fsutil::FileIdentity::in_dir_nofollow(&parent, leaf).ok()
        })
        .await
        .ok()
        .flatten();
        self.sync_state.record_download(
            record_key,
            crate::transfer::sync_state::DownloadRecord {
                etag: etag.to_string(),
                size,
                local_sha256,
                version_id: source.expected_version_id.clone(),
                local_identity,
                updated_at: chrono::Utc::now().timestamp(),
            },
        );
    }

    /// Every recorded Download Sync entry, by `sync_state::download_record_key`.
    pub async fn download_sync_records(
        &self,
    ) -> std::collections::HashMap<String, crate::transfer::sync_state::DownloadRecord> {
        if self.sync_state.is_configured() {
            return self.sync_state.download_snapshot(None);
        }
        let journal = self.journal.lock().await.clone();
        let fallback = journal
            .as_deref()
            .and_then(crate::transfer::sync_state::path_beside);
        let store = self.sync_state.clone();
        tokio::task::spawn_blocking(move || store.download_snapshot(fallback.as_deref()))
            .await
            .unwrap_or_default()
    }

    /// Whether any prior Download Sync record exists for `(profile_identity, folder, bucket)`.
    pub async fn has_download_sync_records_for_folder(
        &self,
        profile_identity: &str,
        folder: crate::fsutil::FolderIdentity,
        bucket: &str,
    ) -> bool {
        if self.sync_state.is_configured() {
            return self.sync_state.has_download_records_for_folder(
                None,
                profile_identity,
                folder,
                bucket,
            );
        }
        let journal = self.journal.lock().await.clone();
        let fallback = journal
            .as_deref()
            .and_then(crate::transfer::sync_state::path_beside);
        let store = self.sync_state.clone();
        let identity = profile_identity.to_string();
        let bucket = bucket.to_string();
        tokio::task::spawn_blocking(move || {
            store.has_download_records_for_folder(fallback.as_deref(), &identity, folder, &bucket)
        })
        .await
        .unwrap_or(false)
    }
}

/// Linearizably flushes `jobs` to `journal` until `flushed_gen >= target_gen`.
/// Serialized by `flush_lock` so an older snapshot can never overwrite a newer
/// one, while keeping JSON serialization and disk I/O outside `jobs.write()`.
async fn flush_jobs_to(
    jobs_lock: &Arc<RwLock<HashMap<String, TransferJob>>>,
    journal_path: &Arc<Mutex<Option<std::path::PathBuf>>>,
    dirty_gen: &Arc<AtomicU64>,
    flushed_gen: &Arc<AtomicU64>,
    flush_lock: &Arc<Mutex<()>>,
    target_gen: u64,
) -> crate::error::Result<()> {
    let _writer = flush_lock.lock().await;
    loop {
        if flushed_gen.load(Ordering::Acquire) >= target_gen {
            return Ok(());
        }
        let Some(path) = journal_path.lock().await.clone() else {
            return Ok(());
        };
        let (snap_gen, snapshot) = {
            let mut jobs = jobs_lock.write().await;
            let mut finished: Vec<_> = jobs
                .values()
                // supaS3: a record still holding kept parts or a kept file stays.
                .filter(|job| job.resume.is_none())
                .filter(|job| {
                    matches!(
                        job.status,
                        TransferStatus::Completed
                            | TransferStatus::Failed(_)
                            | TransferStatus::Cancelled
                    )
                })
                .map(|job| (job.finished_at.unwrap_or(job.created_at), job.id.clone()))
                .collect();
            finished.sort_unstable();
            let excess = finished.len().saturating_sub(1000);
            for (_, id) in finished.into_iter().take(excess) {
                jobs.remove(&id);
            }
            let snap_gen = dirty_gen.load(Ordering::Acquire);
            let snapshot: Vec<TransferJob> = jobs.values().cloned().collect();
            (snap_gen, snapshot)
        };
        tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&snapshot)?;
            crate::credentials::write_private_file(&path, &bytes)
        })
        .await
        .map_err(|error| crate::error::AppError::IoError(error.to_string()))??;
        flushed_gen.fetch_max(snap_gen, Ordering::Release);
        if flushed_gen.load(Ordering::Acquire) >= target_gen {
            return Ok(());
        }
    }
}
