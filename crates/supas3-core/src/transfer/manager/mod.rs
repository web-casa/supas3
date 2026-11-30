mod dispatch;
mod download_chunked;
mod execute;
mod journal;
mod queue;
mod restore;
mod resume;
mod stream_copy;
mod upload;

#[cfg(test)]
mod phase2_tests;
#[cfg(test)]
mod tests;

pub(crate) use upload::file_body;

use crate::host::{AppHandle, Emitter};
#[cfg(test)]
use crate::s3::S3ClientManager;
use crate::s3::MULTIPART_UPLOAD_THRESHOLD;
use crate::transfer::{TransferEvent, TransferJob, TransferStatus, TransferType};
#[cfg(test)]
use aws_sdk_s3::Client;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify, RwLock};

const MIN_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MIN_ASSUMED_THROUGHPUT_BYTES_PER_SEC: u64 = 100 * 1024;
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) fn transfer_timeout_for(size_bytes: u64) -> Duration {
    let scaled_secs = size_bytes.div_ceil(MIN_ASSUMED_THROUGHPUT_BYTES_PER_SEC);
    Duration::from_secs(scaled_secs).clamp(MIN_TRANSFER_TIMEOUT, MAX_TRANSFER_TIMEOUT)
}

pub(super) fn upload_timeout_for(size: u64, rate: u64) -> Duration {
    if rate == 0 {
        return transfer_timeout_for(size);
    }
    // Deliberate pacing and retry allowance, in addition to network time.
    transfer_timeout_for(size).max(Duration::from_secs(
        size.div_ceil(rate).saturating_mul(4).saturating_add(60),
    ))
}

const JOURNAL_DEBOUNCE_WINDOW: Duration = Duration::from_millis(500);
const JOURNAL_ERROR_RETRY_DELAY: Duration = Duration::from_secs(2);
const MULTIPART_PART_CONCURRENCY: usize = 4;
/// Default size threshold above which eligible downloads use concurrent
/// multi-range fetching (32 MiB, matching multipart upload threshold).
pub const MULTI_RANGE_DOWNLOAD_THRESHOLD: u64 = 32 * 1024 * 1024;
/// Maximum object size forwarded via single-request in-memory `PutObject`
/// during cross-connection copy (8 MiB).
pub(super) const STREAMING_SINGLE_PUT_MAX: u64 = 8 * 1024 * 1024;
/// Maximum planned multipart part size eligible for in-memory streaming copy
/// (32 MiB, covering objects up to ~312 GiB under the 10,000-part S3 limit).
pub(super) const STREAMING_MAX_PART_SIZE: u64 = 32 * 1024 * 1024;
/// Global memory budget (in KiB) shared across all streaming cross-connection
/// copies (64 MiB). Acquired atomically per part to prevent deadlocks.
pub(super) const STREAMING_MEMORY_BUDGET_KIB: usize = 64 * 1024;

// Define a safe shared state for the manager
pub struct TransferManager {
    jobs: Arc<RwLock<HashMap<String, TransferJob>>>,
    queue: Arc<Mutex<VecDeque<String>>>, // List of Job IDs
    abort_handles: Arc<RwLock<HashMap<String, (u64, tokio::task::AbortHandle)>>>,
    dispatcher_active: Arc<AtomicBool>,
    dispatcher_shutdown: Arc<AtomicBool>,
    next_attempt_id: Arc<AtomicU64>,
    max_concurrency: Arc<AtomicUsize>,
    active_count: Arc<AtomicUsize>,
    slot_notify: Arc<Notify>,
    part_active_count: Arc<AtomicUsize>,
    part_slot_notify: Arc<Notify>,
    streaming_mem_budget: Arc<tokio::sync::Semaphore>,
    multi_range_threshold: Arc<AtomicU64>,
    streaming_single_put_max: Arc<AtomicU64>,
    staging_dir: Arc<std::sync::RwLock<Option<std::path::PathBuf>>>,
    app_handle: Arc<RwLock<Option<AppHandle>>>,
    journal: Arc<Mutex<Option<std::path::PathBuf>>>,
    journal_dirty_gen: Arc<AtomicU64>,
    journal_flushed_gen: Arc<AtomicU64>,
    journal_flush_lock: Arc<Mutex<()>>,
    journal_notify: Arc<Notify>,
    journal_stopped: Arc<AtomicBool>,
    journal_worker: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    sync_state: Arc<crate::transfer::sync_state::SyncStateStore>,
    bandwidth_limit: AtomicU64,
}

pub(super) enum ServerRestoreOutcome {
    Completed,
    Unsupported(String),
}

pub(super) struct ActiveSlotGuard {
    active_count: Arc<AtomicUsize>,
    slot_notify: Arc<Notify>,
}

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        self.active_count.fetch_sub(1, Ordering::AcqRel);
        self.slot_notify.notify_waiters();
    }
}

/// Ensures an aborted or panicked worker cleans up its abort handle and never
/// leaves a job stuck in `InProgress`.
pub(super) struct WorkerCleanupGuard {
    manager: Arc<TransferManager>,
    job_id: String,
    attempt_id: u64,
    finished: bool,
}

impl Drop for WorkerCleanupGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let manager = self.manager.clone();
        let job_id = self.job_id.clone();
        let attempt_id = self.attempt_id;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                manager.remove_abort_handle(&job_id, attempt_id).await;
                let stuck = manager
                    .get_job(&job_id)
                    .await
                    .is_some_and(|job| job.status == TransferStatus::InProgress);
                if stuck {
                    manager
                        .update_job_status(
                            &job_id,
                            TransferStatus::Failed("Transfer stopped unexpectedly.".into()),
                        )
                        .await;
                }
            });
        }
    }
}

impl Default for TransferManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TransferManager {
    fn drop(&mut self) {
        self.journal_stopped.store(true, Ordering::Release);
        self.journal_notify.notify_waiters();
        if let Some(handle) = self
            .journal_worker
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

impl TransferManager {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(RwLock::new(HashMap::new())),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            abort_handles: Arc::new(RwLock::new(HashMap::new())),
            dispatcher_active: Arc::new(AtomicBool::new(false)),
            dispatcher_shutdown: Arc::new(AtomicBool::new(false)),
            next_attempt_id: Arc::new(AtomicU64::new(1)),
            max_concurrency: Arc::new(AtomicUsize::new(5)),
            active_count: Arc::new(AtomicUsize::new(0)),
            slot_notify: Arc::new(Notify::new()),
            part_active_count: Arc::new(AtomicUsize::new(0)),
            part_slot_notify: Arc::new(Notify::new()),
            streaming_mem_budget: Arc::new(tokio::sync::Semaphore::new(
                STREAMING_MEMORY_BUDGET_KIB,
            )),
            multi_range_threshold: Arc::new(AtomicU64::new(MULTI_RANGE_DOWNLOAD_THRESHOLD)),
            streaming_single_put_max: Arc::new(AtomicU64::new(STREAMING_SINGLE_PUT_MAX)),
            staging_dir: Arc::new(std::sync::RwLock::new(None)),
            app_handle: Arc::new(RwLock::new(None)),
            journal: Arc::new(Mutex::new(None)),
            journal_dirty_gen: Arc::new(AtomicU64::new(0)),
            journal_flushed_gen: Arc::new(AtomicU64::new(0)),
            journal_flush_lock: Arc::new(Mutex::new(())),
            journal_notify: Arc::new(Notify::new()),
            journal_stopped: Arc::new(AtomicBool::new(false)),
            journal_worker: std::sync::Mutex::new(None),
            sync_state: Arc::new(crate::transfer::sync_state::SyncStateStore::new()),
            bandwidth_limit: AtomicU64::new(0),
        }
    }

    /// Prevents the queue dispatcher from starting new transfers during shutdown.
    pub async fn begin_shutdown(&self) {
        self.dispatcher_shutdown.store(true, Ordering::Release);
        self.slot_notify.notify_waiters();
    }

    /// Stops the background journal and sync-state debouncers cleanly after
    /// final flushes have completed.
    pub async fn stop_background_flushers(&self) {
        self.journal_stopped.store(true, Ordering::Release);
        self.journal_notify.notify_waiters();
        let handle = self
            .journal_worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        self.sync_state.stop().await;
    }

    pub(super) async fn remove_abort_handle(&self, id: &str, attempt_id: u64) {
        let mut handles = self.abort_handles.write().await;
        if handles
            .get(id)
            .is_some_and(|(stored, _)| *stored == attempt_id)
        {
            handles.remove(id);
        }
    }

    pub async fn set_app_handle(&self, app_handle: AppHandle) {
        let mut handle = self.app_handle.write().await;
        *handle = Some(app_handle);
    }

    /// Number of transfer tasks currently executing.
    pub fn running_count(&self) -> usize {
        self.active_count.load(Ordering::Acquire)
    }

    /// Stops emitting events and releases the host handle.
    pub async fn clear_app_handle(&self) {
        *self.app_handle.write().await = None;
    }

    pub(super) async fn emit_update(&self, job: &TransferJob) {
        if let Some(app) = self.app_handle.read().await.as_ref() {
            let event = TransferEvent {
                phase: job.phase.clone(),
                job_id: job.id.clone(),
                bytes_per_second: job.bytes_per_second,
                processed_bytes: job.processed_bytes,
                total_bytes: job.total_bytes,
                status: job.status.clone(),
                finished_at: job.finished_at,
                pausable: Self::can_pause(job),
                kept: job.resume.is_some(),
            };
            let _ = app.emit("transfer-update", event);
        }
    }

    pub(super) fn is_multipart_upload_job(job: &TransferJob) -> bool {
        matches!(job.transfer_type, TransferType::Upload)
            && job.total_bytes >= MULTIPART_UPLOAD_THRESHOLD
    }

    /// Whether cancelling or removing `job` must stop cooperatively so its
    /// workers, blocking writer actor, file handles, or server-side multipart
    /// upload can shut down cleanly without leaking handles or orphan parts.
    pub(super) fn requires_cooperative_stop(&self, job: &TransferJob) -> bool {
        Self::is_multipart_upload_job(job)
            || job.remote_source.is_some()
            || job.url_import.is_some()
            || (matches!(job.transfer_type, TransferType::Download)
                && (job.total_bytes >= self.multi_range_threshold()
                    || job.total_bytes == 0
                    || matches!(
                        job.resume,
                        Some(crate::transfer::resume::ResumeState::ChunkedDownload(_))
                    )))
    }

    /// Configures the optional custom staging directory used for large-object
    /// temporary files (cross-connection fallback, URL import, sync snapshots).
    /// Passing `None` restores the system default temporary directory.
    pub fn set_staging_dir(&self, dir: Option<std::path::PathBuf>) -> crate::error::Result<()> {
        let validated = match dir {
            Some(path) if !path.as_os_str().is_empty() => {
                Some(crate::transfer::staging::validate_staging_dir(&path)?)
            }
            _ => None,
        };
        let mut slot = self
            .staging_dir
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = validated;
        Ok(())
    }

    /// Currently configured custom staging directory, or `None` for the system
    /// default temporary directory.
    pub fn staging_dir(&self) -> Option<std::path::PathBuf> {
        self.staging_dir
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Creates a private staging temporary file in the configured staging
    /// directory (or system temp dir), optionally checking free space first.
    pub(crate) fn create_staging_file(
        &self,
        needed: Option<u64>,
    ) -> crate::error::Result<crate::transfer::staging::StagingFile> {
        let dir = self.staging_dir();
        crate::transfer::staging::create_staging_file(dir.as_deref(), needed)
    }

    /// Counts queued or in-progress transfers that reference `profile_id`
    /// either as destination/primary connection or as cross-profile source.
    pub async fn count_active_jobs_for_profile(&self, profile_id: &str) -> usize {
        self.jobs
            .read()
            .await
            .values()
            .filter(|job| {
                matches!(
                    job.status,
                    TransferStatus::Pending | TransferStatus::InProgress
                ) && (job.profile_id == profile_id
                    || job
                        .remote_source
                        .as_ref()
                        .is_some_and(|src| src.profile_id == profile_id))
            })
            .count()
    }

    pub(super) fn multi_range_threshold(&self) -> u64 {
        self.multi_range_threshold.load(Ordering::Acquire)
    }

    pub(super) fn streaming_single_put_max(&self) -> u64 {
        self.streaming_single_put_max.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_multi_range_threshold(&self, bytes: u64) {
        self.multi_range_threshold.store(bytes, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn with_streaming_memory_budget_kib(budget_kib: usize) -> Self {
        let mut manager = Self::new();
        manager.streaming_mem_budget = Arc::new(tokio::sync::Semaphore::new(budget_kib));
        manager
    }
}
