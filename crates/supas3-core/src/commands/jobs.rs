//! Durable, opt-in, in-process local-folder sync jobs. No background service or deletes.
use super::{profiles::ProfileState, transfer::TransferState};
use crate::host::{AppHandle, Emitter, State};
use crate::{
    error::{AppError, Result},
    s3::S3State,
    transfer::{
        controls::{validate_bandwidth, Filters, SyncDirection, SyncOptions},
        sync,
        sync_download::{self, DownloadAction},
        TransferJob, TransferStatus, TransferType,
    },
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;

fn invalid(message: &str) -> AppError {
    AppError::ConfigError(message.into())
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Formats a Unix epoch timestamp (seconds) in local time as `YYYY-MM-DD HH:MM`.
pub fn format_local_timestamp(epoch_secs: i64) -> String {
    chrono::DateTime::from_timestamp(epoch_secs, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| epoch_secs.to_string())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    pub name: String,
    pub local_path: String,
    pub profile_id: String,
    pub bucket: String,
    pub region: Option<String>,
    pub prefix: String,
    pub options: SyncOptions,
    pub bandwidth: u64,
    pub interval_minutes: Option<u32>,
    pub allow_replacement: bool,
    /// One-way sync direction. Omitted when `Upload` so upload-only job files
    /// remain 100% compatible with `v0.9.0`, while `Download` fails closed on
    /// `v0.9.0`'s `deny_unknown_fields` instead of uploading in reverse.
    #[serde(default, skip_serializing_if = "SyncDirection::is_upload")]
    pub direction: SyncDirection,
}

/// Returns names of existing saved jobs that target the same `(profile, local
/// folder, bucket)` with an overlapping prefix in the **opposite** direction.
pub fn opposite_direction_conflicts(
    jobs: &[SavedJob],
    exclude_job_id: Option<&str>,
    candidate: &JobConfig,
    folder_identity: Option<crate::fsutil::FolderIdentity>,
) -> Vec<String> {
    jobs.iter()
        .filter(|existing| {
            if exclude_job_id.is_some_and(|id| existing.id == id) {
                return false;
            }
            if existing.config.direction == candidate.direction {
                return false;
            }
            if existing.config.profile_id != candidate.profile_id
                || existing.config.bucket != candidate.bucket
            {
                return false;
            }
            let same_folder = match (folder_identity, existing.folder_identity) {
                (Some(a), Some(b)) => a == b,
                _ => {
                    fn norm_path(s: &str) -> &str {
                        let trimmed = s.trim();
                        if trimmed.len() > 1 {
                            trimmed.trim_end_matches(['/', '\\'])
                        } else {
                            trimmed
                        }
                    }
                    norm_path(&existing.config.local_path) == norm_path(&candidate.local_path)
                }
            };
            if !same_folder {
                return false;
            }
            let a = existing.config.prefix.as_str();
            let b = candidate.prefix.as_str();
            a.starts_with(b) || b.starts_with(a)
        })
        .map(|existing| existing.config.name.clone())
        .collect()
}
impl JobConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty()
            || self.name.len() > 120
            || self.name.chars().any(char::is_control)
        {
            return Err(invalid(
                "Use a job name of 1 to 120 bytes without control characters.",
            ));
        }
        if !PathBuf::from(&self.local_path).is_absolute() || self.local_path.len() > 4096 {
            return Err(invalid("Choose an absolute local folder path."));
        }
        if self.profile_id.is_empty()
            || self.bucket.is_empty()
            || self.bucket.len() > 255
            || self.bucket.chars().any(char::is_control)
            || self.prefix.len() > 1024
            || self.prefix.chars().any(char::is_control)
            || (!self.prefix.is_empty() && !self.prefix.ends_with('/'))
        {
            return Err(invalid("Choose a profile, bucket, and folder destination."));
        }
        if self
            .interval_minutes
            .is_some_and(|m| !(15..=10080).contains(&m))
        {
            return Err(invalid("Schedule intervals must be 15 minutes to 7 days."));
        }
        if !self.options.skip_existing && !self.allow_replacement {
            return Err(invalid(
                "Approve replacement for future runs, or skip existing objects.",
            ));
        }
        Filters::new(&self.options)?;
        validate_bandwidth(self.bandwidth)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Run {
    #[serde(default)]
    pub cancel_requested: bool,
    pub id: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub status: String,
    pub message: String,
    pub transfer_ids: Vec<String>,
}
#[derive(Clone, Deserialize, Serialize)]
pub struct SavedJob {
    pub id: String,
    pub config: JobConfig,
    pub profile_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_identity: Option<crate::fsutil::FolderIdentity>,
    pub enabled: bool,
    pub next_run: Option<i64>,
    pub last_run: Option<Run>,
}
impl SavedJob {
    fn cancel(&mut self) -> Result<Vec<String>> {
        if !self.active() {
            return Err(invalid("This run has already finished. Refresh Jobs."));
        }
        self.enabled = false;
        self.next_run = None;
        let run = self
            .last_run
            .as_mut()
            .ok_or_else(|| invalid("Run not found."))?;
        run.cancel_requested = true;
        run.message =
            "Cancellation requested. Waiting for preparation or active transfers to stop.".into();
        Ok(run.transfer_ids.clone())
    }
    fn mark_running(&mut self, ids: Vec<String>) -> Result<()> {
        let noun = if self.config.direction.is_download() {
            "downloads"
        } else {
            "uploads"
        };
        let run = self
            .last_run
            .as_mut()
            .ok_or_else(|| invalid("Run disappeared."))?;
        if run.cancel_requested || run.finished_at.is_some() {
            return Err(invalid(&format!(
                "Run cancelled before {noun} were queued."
            )));
        }
        run.message = format!(
            "{} {noun} queued. View or cancel them in Transfers.",
            ids.len()
        );
        run.transfer_ids = ids;
        run.status = "Running".into();
        Ok(())
    }
    pub fn active(&self) -> bool {
        self.last_run
            .as_ref()
            .is_some_and(|r| r.finished_at.is_none())
    }
    fn schedule_from(&mut self, time: i64) {
        self.next_run = if self.enabled {
            self.config
                .interval_minutes
                .map(|m| time + i64::from(m) * 60)
        } else {
            None
        };
    }
    fn reserve(&mut self, time: i64) -> Result<()> {
        if self.active() {
            return Err(invalid("This job is already running."));
        }
        self.last_run = Some(Run {
            cancel_requested: false,
            id: uuid::Uuid::new_v4().to_string(),
            started_at: time,
            finished_at: None,
            status: "Preparing".into(),
            message: "Scanning and comparing fresh content.".into(),
            transfer_ids: vec![],
        });
        self.next_run = None;
        Ok(())
    }
    fn finish(&mut self, time: i64, status: &str, message: String) {
        if let Some(run) = &mut self.last_run {
            run.status = status.into();
            run.message = message;
            run.finished_at = Some(time);
        }
        if status != "Completed" {
            self.enabled = false;
        }
        self.schedule_from(time);
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u8,
    jobs: Vec<SavedJob>,
}
pub struct JobStore {
    // The OS releases this lock on process exit, including crashes.
    _lock: Option<std::fs::File>,
    path: PathBuf,
    data: Journal,
    error: Option<String>,
    notify: Arc<tokio::sync::Notify>,
    launches: Vec<tokio::task::AbortHandle>,
    app: Option<AppHandle>,
}
pub type JobState = Arc<Mutex<JobStore>>;

impl JobStore {
    pub fn unavailable(path: PathBuf, error: String) -> Self {
        Self {
            _lock: None,
            path,
            data: Journal {
                version: 1,
                jobs: vec![],
            },
            error: Some(error),
            notify: Arc::new(tokio::sync::Notify::new()),
            launches: Vec::new(),
            app: None,
        }
    }
    pub fn set_app_handle(&mut self, app: AppHandle) {
        self.app = Some(app);
    }
    pub fn clear_app_handle(&mut self) {
        self.app = None;
    }
    pub fn open(path: PathBuf, time: i64) -> Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| invalid("Missing jobs directory."))?;
        std::fs::create_dir_all(parent)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(path.with_extension("lock"))?;
        lock.try_lock().map_err(|_| invalid("Saved jobs are already open in another supaS3 instance, or cannot be locked. Close other instances and restart supaS3."))?;
        let data = match crate::fsutil::read_bounded_file(&path, 16 * 1024 * 1024) {
            Ok(bytes) => serde_json::from_slice::<Journal>(&bytes).map_err(|_| {
                invalid(
                    "Saved jobs could not be read. Scheduling is disabled; the original file was kept.",
                )
            })?,
            Err(crate::fsutil::BoundedReadError::NotFound) => Journal {
                version: 1,
                jobs: vec![],
            },
            Err(crate::fsutil::BoundedReadError::TooLarge { .. }) => {
                return Err(invalid(
                    "Saved jobs file is too large. Scheduling is disabled.",
                ));
            }
            Err(crate::fsutil::BoundedReadError::NotRegularFile) => {
                return Err(invalid(
                    "Saved jobs path is not a regular file. Scheduling is disabled.",
                ));
            }
            Err(crate::fsutil::BoundedReadError::Io(e)) => return Err(e.into()),
        };
        if data.version != 1 || data.jobs.len() > 50 {
            return Err(invalid(
                "Unsupported saved jobs file. Scheduling is disabled.",
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for job in &data.jobs {
            job.config.validate()?;
            if !ids.insert(&job.id) {
                return Err(invalid("Duplicate saved job IDs. Scheduling is disabled."));
            }
        }
        let needs_recovery_write = data.jobs.iter().any(|job| {
            job.active() || (job.enabled && job.next_run.is_some_and(|due| due <= time))
        });
        let mut store = Self {
            _lock: Some(lock),
            path,
            data,
            error: None,
            notify: Arc::new(tokio::sync::Notify::new()),
            launches: Vec::new(),
            app: None,
        };
        if needs_recovery_write {
            store.change(|data| {
                for job in &mut data.jobs {
                    if job.active() {
                        job.finish(time, "Interrupted", "supaS3 closed during this run. Review Uploads before running again.".into());
                    } else if job.enabled && job.next_run.is_some_and(|due| due <= time) {
                        // No surprise catch-up writes when the application is reopened.
                        job.enabled = false;
                        job.next_run = None;
                        job.last_run = Some(Run { cancel_requested: false, id: uuid::Uuid::new_v4().to_string(), started_at: time,
                            finished_at: Some(time), status: "Missed".into(), message: "A run was missed while supaS3 was closed. Resume the schedule or run now.".into(), transfer_ids: vec![] });
                    }
                }
                Ok(())
            })?;
        }
        Ok(store)
    }
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn jobs_snapshot(&self) -> Vec<SavedJob> {
        self.data.jobs.clone()
    }

    pub(crate) fn job_count(&self) -> usize {
        self.data.jobs.len()
    }

    pub(crate) fn has_active_job_for_profile(&self, profile_id: &str) -> bool {
        self.count_active_jobs_for_profile(profile_id) > 0
    }

    pub(crate) fn count_active_jobs_for_profile(&self, profile_id: &str) -> usize {
        self.data
            .jobs
            .iter()
            .filter(|job| job.config.profile_id == profile_id && job.active())
            .count()
    }

    pub(crate) fn count_jobs_for_profile(&self, profile_id: &str) -> usize {
        self.data
            .jobs
            .iter()
            .filter(|job| job.config.profile_id == profile_id)
            .count()
    }

    /// Atomically appends a validated batch of imported saved jobs, enforcing
    /// the 50-job cap, 16 MiB journal limit, and `enabled = false` invariant
    /// (imported schedules never auto-start).
    pub(crate) fn import_jobs(&mut self, incoming: Vec<SavedJob>) -> Result<Vec<SavedJob>> {
        if incoming.is_empty() {
            return Ok(Vec::new());
        }
        self.change(|data| {
            if data.jobs.len() + incoming.len() > 50 {
                return Err(invalid("At most 50 saved jobs are supported."));
            }
            let mut imported = Vec::with_capacity(incoming.len());
            for mut job in incoming {
                job.config.validate()?;
                job.id = uuid::Uuid::new_v4().to_string();
                job.enabled = false;
                job.next_run = None;
                job.last_run = None;
                data.jobs.push(job.clone());
                imported.push(job);
            }
            Ok(imported)
        })
    }

    // Commit disk before publishing state. A failed write can never authorize a run.
    fn change<T>(&mut self, update: impl FnOnce(&mut Journal) -> Result<T>) -> Result<T> {
        if let Some(error) = &self.error {
            return Err(invalid(error));
        }
        let mut candidate = self.data.clone();
        let result = update(&mut candidate)?;
        let bytes = serde_json::to_vec(&candidate).map_err(|e| invalid(&e.to_string()))?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(invalid("Saved jobs storage reached its 16 MiB limit. Delete unused jobs before trying again."));
        }
        crate::credentials::write_private_file(&self.path, &bytes)?;
        self.data = candidate;
        self.notify.notify_waiters();
        if let Some(app) = &self.app {
            let _ = app.emit("saved-job-changed", ());
        }
        Ok(result)
    }
}
fn find<'a>(data: &'a mut Journal, id: &str) -> Result<&'a mut SavedJob> {
    data.jobs
        .iter_mut()
        .find(|j| j.id == id)
        .ok_or_else(|| invalid("Saved job not found."))
}

async fn verify_local_folder(local_path: String) -> Result<crate::fsutil::FolderIdentity> {
    let (_canonical, identity) = tokio::task::spawn_blocking(move || {
        crate::fsutil::inspect_local_folder(&PathBuf::from(&local_path))
    })
    .await
    .map_err(|e| invalid(&e.to_string()))??;
    Ok(identity)
}

pub async fn list_saved_jobs(state: State<'_, JobState>) -> Result<Vec<SavedJob>> {
    let store = state.lock().await;
    if let Some(error) = &store.error {
        return Err(invalid(error));
    }
    Ok(store.data.jobs.clone())
}
pub async fn save_sync_job(
    config: JobConfig,
    approved: bool,
    expected_profile_identity: Option<String>,
    state: State<'_, JobState>,
    profiles: State<'_, ProfileState>,
) -> Result<SavedJob> {
    config.validate()?;
    if !approved {
        return Err(invalid("Approve this saved job before saving."));
    }
    let profile = profiles
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| invalid("Select a profile."))?;
    super::operations::validate_operation_profile(Some(&config.profile_id), &profile.id)?;
    crate::credentials::ensure_profile_credentials_ready(&profile)?;
    crate::s3::client::ensure_bucket_allowed(&profile, &config.bucket)?;
    let profile_identity = profile.cache_identity();
    if let Some(expected) = expected_profile_identity {
        if profile_identity != expected {
            return Err(invalid(
                "Profile settings changed while editing. Reopen the form and review the destination again.",
            ));
        }
    }
    let folder_identity = verify_local_folder(config.local_path.clone()).await?;
    let mut job = SavedJob {
        id: uuid::Uuid::new_v4().to_string(),
        profile_identity,
        folder_identity: Some(folder_identity),
        enabled: config.interval_minutes.is_some(),
        config,
        next_run: None,
        last_run: None,
    };
    job.schedule_from(now());
    state.lock().await.change(|data| {
        if data.jobs.len() >= 50 {
            return Err(invalid("At most 50 saved jobs are supported."));
        }
        data.jobs.push(job.clone());
        Ok(job)
    })
}
pub async fn update_saved_job(
    id: String,
    config: JobConfig,
    expected_profile_identity: String,
    approved_profile_identity: Option<String>,
    state: State<'_, JobState>,
    profiles: State<'_, ProfileState>,
) -> Result<SavedJob> {
    config.validate()?;
    let profile = profiles
        .read()
        .await
        .get_profile(&config.profile_id)
        .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &config.bucket)?;
    let credentials_ready = crate::credentials::ensure_profile_credentials_ready(&profile).is_ok();
    let new_identity = profile.cache_identity();
    if let Some(approved_identity) = approved_profile_identity.as_deref() {
        if approved_identity != new_identity {
            return Err(invalid(
                "Profile settings changed while editing. Reopen the form and review the destination again.",
            ));
        }
    }
    let folder_identity = verify_local_folder(config.local_path.clone()).await?;
    state.lock().await.change(|data| {
        let job = find(data, &id)?;
        if job.active() {
            return Err(invalid(
                "Wait for this run to finish, or cancel it, before editing the job.",
            ));
        }
        if job.profile_identity != expected_profile_identity {
            return Err(invalid(
                "This saved job changed while you were editing it. Reopen and review the destination before saving.",
            ));
        }
        let folder_changed = job.folder_identity != Some(folder_identity);
        let destination_or_policy_changed = job.profile_identity != new_identity
            || job.config.profile_id != config.profile_id
            || job.config.bucket != config.bucket
            || job.config.region != config.region
            || job.config.prefix != config.prefix
            || job.config.local_path != config.local_path
            || job.config.direction != config.direction
            || folder_changed
            || job.config.allow_replacement != config.allow_replacement;
        if destination_or_policy_changed && approved_profile_identity.is_none() {
            return Err(invalid(
                "Re-approve the destination and replacement settings before saving these changes.",
            ));
        }
        let was_enabled = job.enabled;
        job.config = config;
        job.profile_identity = new_identity;
        job.folder_identity = Some(folder_identity);
        if job.config.interval_minutes.is_none() || !credentials_ready {
            job.enabled = false;
            job.next_run = None;
        } else if was_enabled {
            job.enabled = true;
            job.schedule_from(now());
        } else {
            // Preserve paused, failed, interrupted, missed, or previously manual jobs
            // in the paused state until the user explicitly enables the schedule.
            job.enabled = false;
            job.next_run = None;
        }
        Ok(job.clone())
    })
}
pub async fn set_saved_job_enabled(
    id: String,
    enabled: bool,
    state: State<'_, JobState>,
    profiles: State<'_, ProfileState>,
) -> Result<()> {
    // Global lock order: JobState -> ProfileState.
    let mut store = state.lock().await;
    if let Some(error) = &store.error {
        return Err(invalid(error));
    }
    if enabled {
        let (profile_id, expected_identity, bucket, has_schedule) = {
            let job = store
                .data
                .jobs
                .iter()
                .find(|j| j.id == id)
                .ok_or_else(|| invalid("Saved job not found."))?;
            (
                job.config.profile_id.clone(),
                job.profile_identity.clone(),
                job.config.bucket.clone(),
                job.config.interval_minutes.is_some(),
            )
        };
        if !has_schedule {
            return Err(invalid("This is a manual job."));
        }
        let profile = profiles.read().await.get_profile(&profile_id).await?;
        crate::credentials::ensure_profile_credentials_ready(&profile)?;
        crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;
        if profile.cache_identity() != expected_identity {
            return Err(invalid(
                "Profile settings changed. Edit this job to review and re-approve the destination before enabling.",
            ));
        }
    }
    store.change(|data| {
        let job = find(data, &id)?;
        if enabled && job.config.interval_minutes.is_none() {
            return Err(invalid("This is a manual job."));
        }
        job.enabled = enabled;
        if !job.active() {
            job.schedule_from(now());
        }
        Ok(())
    })
}
pub async fn delete_saved_job(id: String, state: State<'_, JobState>) -> Result<()> {
    state.lock().await.change(|data| {
        if find(data, &id)?.active() { return Err(invalid("Wait for this run to finish, or cancel its transfers in Uploads, before deleting the job.")); }
        data.jobs.retain(|j| j.id != id); Ok(())
    })
}
pub async fn run_saved_job(id: String, state: State<'_, JobState>, app: AppHandle) -> Result<()> {
    // Global lock order: JobState -> ProfileState. Validate credentials,
    // bucket binding, and profile identity BEFORE reserving a run record.
    let job = {
        let mut store = state.lock().await;
        if let Some(error) = &store.error {
            return Err(invalid(error));
        }
        if let Some(profiles) = app.try_state::<ProfileState>() {
            let (profile_id, expected_identity, bucket) = {
                let existing = store
                    .data
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .ok_or_else(|| invalid("Saved job not found."))?;
                (
                    existing.config.profile_id.clone(),
                    existing.profile_identity.clone(),
                    existing.config.bucket.clone(),
                )
            };
            let profile = profiles.read().await.get_profile(&profile_id).await?;
            crate::credentials::ensure_profile_credentials_ready(&profile)?;
            crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;
            if profile.cache_identity() != expected_identity {
                return Err(invalid(
                    "Profile settings changed. Edit or recreate this job to approve the new destination.",
                ));
            }
        }
        store.change(|data| {
            let job = find(data, &id)?;
            job.reserve(now())?;
            Ok(job.clone())
        })?
    };
    launch(app, state.inner().clone(), job).await;
    Ok(())
}
pub async fn cancel_saved_job(
    id: String,
    state: State<'_, JobState>,
    transfers: State<'_, TransferState>,
) -> Result<()> {
    let ids = state.lock().await.change(|data| {
        let job = find(data, &id)?;
        job.cancel()
    })?;
    for id in ids {
        transfers.cancel_job(&id).await;
    }
    Ok(())
}
async fn reserve(state: &JobState, id: &str, due: Option<i64>) -> Result<SavedJob> {
    state.lock().await.change(|data| {
        let job = find(data, id)?;
        if let Some(time) = due {
            if !job.enabled || job.next_run.is_none_or(|n| n > time) {
                return Err(invalid("Schedule changed."));
            }
        }
        job.reserve(now())?;
        Ok(job.clone())
    })
}

/// Aborts any in-flight scheduled job preparation or monitor tasks on shutdown.
pub(crate) async fn abort_launches(state: &JobState) {
    let handles = std::mem::take(&mut state.lock().await.launches);
    for handle in handles {
        handle.abort();
    }
}

async fn launch(app: AppHandle, state: JobState, job: SavedJob) {
    let state_for_task = state.clone();
    let handle = crate::host::async_runtime::spawn(async move {
        let state = state_for_task;
        static PREPARATIONS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let permit = PREPARATIONS
            .acquire()
            .await
            .expect("preparation semaphore remains open");
        let (Some(profiles), Some(s3), Some(transfers)) = (
            app.try_state::<ProfileState>().map(|s| s.inner().clone()),
            app.try_state::<S3State>().map(|s| s.inner().clone()),
            app.try_state::<TransferState>().map(|s| s.inner().clone()),
        ) else {
            return;
        };
        let cancelled = state
            .lock()
            .await
            .data
            .jobs
            .iter()
            .find(|j| j.id == job.id)
            .and_then(|j| j.last_run.as_ref())
            .is_none_or(|r| r.cancel_requested);
        let result = if cancelled {
            Err(invalid("Run cancelled before preparation."))
        } else {
            // What earlier sync uploads/downloads recorded, so unchanged files
            // are not transferred again on services without content ETags.
            let upload_records = transfers.sync_records().await;
            let download_records = if job.config.direction.is_download() {
                transfers.download_sync_records().await
            } else {
                Default::default()
            };
            prepare(&job, &profiles, &s3, &upload_records, &download_records).await
        };
        drop(permit);
        let mut queued = vec![];
        let mut skip_summary = (0usize, 0usize);
        let result = match result {
            Ok(prepared) => {
                skip_summary = (prepared.unverified_skipped, prepared.archived_skipped);
                let jobs = prepared.jobs;
                // Record IDs before queueing, so restart recovery can never repeat this run.
                let ids: Vec<_> = jobs.iter().map(|j| j.id.clone()).collect();
                // Serialize cancellation with publication to the transfer queue.
                let mut store = state.lock().await;
                let persisted = store.change(|data| {
                    let current = find(data, &job.id)?;
                    current.mark_running(ids.clone())
                });
                match persisted {
                    Err(error) => Err(error),
                    Ok(()) => {
                        queued = ids;
                        if jobs.is_empty() {
                            drop(store);
                            Ok(())
                        } else {
                            transfers.set_app_handle(app.clone()).await;
                            let added = transfers.try_add_jobs(jobs).await;
                            drop(store);
                            match added {
                                Ok(()) => {
                                    transfers.clone().process_queue(s3, profiles).await;
                                    Ok(())
                                }
                                Err(error) => Err(error),
                            }
                        }
                    }
                }
            }
            Err(error) => Err(error),
        };
        let (status, message) = match result {
            Err(error) => ("Failed", error.to_string()),
            Ok(()) => {
                monitor(
                    &transfers,
                    &queued,
                    job.config.direction,
                    skip_summary.0,
                    skip_summary.1,
                )
                .await
            }
        };
        let completed = state.lock().await.change(|data| {
            let current = find(data, &job.id)?;
            if current
                .last_run
                .as_ref()
                .is_some_and(|r| r.cancel_requested)
            {
                let noun = if current.config.direction.is_download() {
                    "downloads"
                } else {
                    "uploads"
                };
                current.finish(
                    now(),
                    "Cancelled",
                    format!("Run cancelled. Completed {noun} are kept. Schedule paused."),
                );
            } else {
                current.finish(now(), status, message);
            }
            Ok(current.clone())
        });
        match completed {
            Ok(job) => {
                let _ = app.emit("saved-job-finished", job);
            }
            // Retain the active reservation on storage failure: no subsequent automatic writes.
            Err(error) => {
                log::error!("Could not save job outcome: {error}");
                let _ = app.emit("saved-job-storage-error", "Could not save the job result. Scheduling for this job is stopped. Check disk space and restart supaS3.");
            }
        }
    });
    let mut store = state.lock().await;
    store.launches.retain(|existing| !existing.is_finished());
    store.launches.push(handle.abort_handle());
}

#[derive(Debug)]
struct PreparedRun {
    jobs: Vec<TransferJob>,
    unverified_skipped: usize,
    archived_skipped: usize,
}

async fn prepare(
    job: &SavedJob,
    profiles: &ProfileState,
    s3: &S3State,
    upload_records: &std::collections::HashMap<String, String>,
    download_records: &std::collections::HashMap<
        String,
        crate::transfer::sync_state::DownloadRecord,
    >,
) -> Result<PreparedRun> {
    let profile = profiles
        .read()
        .await
        .get_profile(&job.config.profile_id)
        .await?;
    if profile.cache_identity() != job.profile_identity {
        return Err(invalid(
            "Profile settings changed. Edit or recreate this job to approve the new destination.",
        ));
    }
    crate::credentials::ensure_profile_credentials_ready(&profile)?;
    crate::s3::client::ensure_bucket_allowed(&profile, &job.config.bucket)?;
    let client = {
        let manager = s3.read().await;
        match &job.config.region {
            Some(region) => manager
                .get_client_for_region(&profile, region)
                .await?
                .clone(),
            None => manager.get_client(&profile).await?.clone(),
        }
    };

    let prepared = match job.config.direction {
        SyncDirection::Upload => {
            let config = job.config.clone();
            let expected_folder = job.folder_identity;
            let local = tokio::task::spawn_blocking(move || {
                sync::scan_verified(
                    &PathBuf::from(config.local_path),
                    &config.prefix,
                    expected_folder,
                )
            })
            .await
            .map_err(|e| invalid(&e.to_string()))??;
            let (_, files) = super::sync::compare_options(
                &client,
                &job.config.bucket,
                &job.config.prefix,
                local,
                &job.config.options,
                Some((&job.profile_identity, upload_records)),
            )
            .await?;
            let run = job
                .last_run
                .as_ref()
                .ok_or_else(|| invalid("Missing run reservation."))?;
            let jobs = files
                .into_iter()
                .map(|mut file| {
                    file.source.profile_identity = job.profile_identity.clone();
                    let mut transfer = TransferJob::new(
                        TransferType::Upload,
                        job.config.profile_id.clone(),
                        job.config.bucket.clone(),
                        job.config.region.clone(),
                        file.key,
                        file.source.root.join(&file.source.relative),
                        file.source.size,
                    )
                    .with_group(run.id.clone(), format!("Job: {}", job.config.name));
                    transfer.sync_source = Some(file.source);
                    transfer.bandwidth_limit = Some(job.config.bandwidth);
                    transfer
                })
                .collect();
            PreparedRun {
                jobs,
                unverified_skipped: 0,
                archived_skipped: 0,
            }
        }
        SyncDirection::Download => {
            let local_path = PathBuf::from(&job.config.local_path);
            let expected_folder = job.folder_identity;
            let inventory = tokio::task::spawn_blocking(move || {
                sync_download::scan_local_target_folder(&local_path, expected_folder)
            })
            .await
            .map_err(|e| invalid(&e.to_string()))??;
            let cmp = sync_download::compare_download_options(
                &client,
                &job.config.bucket,
                &job.config.prefix,
                inventory,
                &job.config.options,
                &job.profile_identity,
                upload_records,
                download_records,
                true,
            )
            .await?;
            if cmp.blocked_entries > 0 {
                return Err(invalid(&format!(
                    "Download sync aborted: {} remote path(s) are unsafe or collide locally. Update job filters.",
                    cmp.blocked_entries
                )));
            }
            let run = job
                .last_run
                .as_ref()
                .ok_or_else(|| invalid("Missing run reservation."))?;
            let mut unverified_skipped = 0usize;
            let mut jobs = Vec::new();
            for item in cmp.items {
                match item.action {
                    DownloadAction::New => {}
                    DownloadAction::Changed => {
                        if !job.config.allow_replacement {
                            continue;
                        }
                    }
                    // Scheduled Download Sync NEVER auto-overwrites Unverified
                    // local files (fail-closed skip with explicit summary warning).
                    DownloadAction::Unverified => {
                        unverified_skipped += 1;
                        continue;
                    }
                    _ => continue,
                }
                let local_target = item.source.root.join(&item.source.relative);
                let mut transfer = TransferJob::new(
                    TransferType::Download,
                    job.config.profile_id.clone(),
                    job.config.bucket.clone(),
                    job.config.region.clone(),
                    item.key,
                    local_target,
                    item.size,
                )
                .with_group(run.id.clone(), format!("Job: {}", job.config.name));
                transfer.version_id = item.source.expected_version_id.clone();
                transfer.download_sync = Some(item.source);
                transfer.bandwidth_limit = Some(job.config.bandwidth);
                jobs.push(transfer);
            }
            PreparedRun {
                jobs,
                unverified_skipped,
                archived_skipped: cmp.archived_files,
            }
        }
    };

    if profiles
        .read()
        .await
        .get_profile(&job.config.profile_id)
        .await?
        .cache_identity()
        != job.profile_identity
    {
        return Err(invalid(
            "Profile changed while preparing this run. Recreate the saved job.",
        ));
    }
    Ok(prepared)
}

async fn monitor(
    transfers: &TransferState,
    ids: &[String],
    direction: SyncDirection,
    unverified_skipped: usize,
    archived_skipped: usize,
) -> (&'static str, String) {
    let noun = if direction.is_download() {
        "downloads"
    } else {
        "uploads"
    };
    // Remember terminal outcomes even if the user later clears transfer history.
    let mut pending: std::collections::HashSet<_> = ids.iter().cloned().collect();
    let mut failed = 0;
    let mut cancelled = 0;
    while !pending.is_empty() {
        let mut done = vec![];
        for id in &pending {
            match transfers.get_job(id).await.map(|j| j.status) {
                Some(TransferStatus::Completed) => done.push(id.clone()),
                Some(TransferStatus::Failed(_)) | None => {
                    failed += 1;
                    done.push(id.clone());
                }
                Some(TransferStatus::Cancelled) => {
                    cancelled += 1;
                    done.push(id.clone());
                }
                _ => {}
            }
        }
        for id in done {
            pending.remove(&id);
        }
        if !pending.is_empty() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let mut skip_notes = Vec::new();
    if unverified_skipped > 0 {
        skip_notes.push(format!("{unverified_skipped} unverified skipped"));
    }
    if archived_skipped > 0 {
        skip_notes.push(format!("{archived_skipped} archived skipped"));
    }
    let skip_suffix = if skip_notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", skip_notes.join(", "))
    };
    if failed > 0 {
        (
            "Failed",
            format!(
                "{failed} failed or unavailable transfers; {cancelled} cancelled{skip_suffix}. Schedule paused. Review Transfers."
            ),
        )
    } else if cancelled > 0 {
        (
            "Cancelled",
            format!("{cancelled} transfers cancelled{skip_suffix}. Schedule paused."),
        )
    } else {
        (
            "Completed",
            if ids.is_empty() {
                format!("No {noun} needed. Destination already matches these rules{skip_suffix}.")
            } else {
                format!("{} {noun} completed{skip_suffix}.", ids.len())
            },
        )
    }
}

pub fn start_scheduler(
    app: AppHandle,
    state: JobState,
) -> crate::host::async_runtime::JoinHandle<()> {
    crate::host::async_runtime::spawn(async move {
        loop {
            let time = now();
            let (notify, due, next_due) = {
                let store = state.lock().await;
                let notify = store.notify.clone();
                let mut due = Vec::new();
                let mut next_due: Option<i64> = None;
                for job in &store.data.jobs {
                    if !job.enabled || job.active() {
                        continue;
                    }
                    if let Some(run_at) = job.next_run {
                        if run_at <= time {
                            due.push(job.id.clone());
                        } else {
                            next_due =
                                Some(next_due.map_or(run_at, |earliest| earliest.min(run_at)));
                        }
                    }
                }
                (notify, due, next_due)
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !due.is_empty() {
                for id in due {
                    match reserve(&state, &id, Some(time)).await {
                        Ok(job) => launch(app.clone(), state.clone(), job).await,
                        Err(error) => log::warn!("Scheduled run not started: {error}"),
                    }
                }
                continue;
            }

            match next_due {
                None => {
                    // Stay asleep with zero polling until a schedule is created or enabled.
                    notified.await;
                }
                Some(run_at) => {
                    let wait_secs = run_at.saturating_sub(now()).clamp(1, 5) as u64;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(wait_secs)) => {}
                        _ = notified => {}
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{CredentialType, Profile, ProfileManager};
    use crate::s3::S3ClientManager;
    use crate::transfer::TransferManager;
    use tokio::sync::RwLock;

    fn job(root: &std::path::Path) -> SavedJob {
        SavedJob {
            id: "saved".into(),
            profile_identity: "identity".into(),
            folder_identity: None,
            enabled: true,
            next_run: Some(1000),
            last_run: None,
            config: JobConfig {
                name: "Backup".into(),
                local_path: root.to_string_lossy().into(),
                profile_id: "profile".into(),
                bucket: "bucket".into(),
                region: Some("us-east-1".into()),
                prefix: "backup/".into(),
                options: SyncOptions {
                    skip_existing: true,
                    ..Default::default()
                },
                bandwidth: 65536,
                interval_minutes: Some(15),
                allow_replacement: false,
                direction: SyncDirection::Upload,
            },
        }
    }
    fn store(root: &std::path::Path) -> JobStore {
        let mut store = JobStore::open(root.join("jobs.json"), 0).unwrap();
        store
            .change(|data| {
                data.jobs.push(job(root));
                Ok(())
            })
            .unwrap();
        store
    }
    #[test]
    fn validation_rejects_unapproved_replacements_intervals_filters_and_bad_paths() {
        let root = tempfile::tempdir().unwrap();
        let valid = job(root.path()).config;
        assert!(valid.validate().is_ok());
        let mut bad = valid.clone();
        bad.options.skip_existing = false;
        assert!(bad.validate().is_err());
        bad.allow_replacement = true;
        assert!(bad.validate().is_ok());
        for interval in [0, 14, 10081, u32::MAX] {
            let mut bad = valid.clone();
            bad.interval_minutes = Some(interval);
            assert!(bad.validate().is_err());
        }
        let mut bad = valid.clone();
        bad.local_path = "relative".into();
        assert!(bad.validate().is_err());
        let mut bad = valid.clone();
        bad.prefix = "not-a-folder".into();
        assert!(bad.validate().is_err());
        let mut bad = valid.clone();
        bad.options.include = vec!["[".into()];
        assert!(bad.validate().is_err());
        let mut bad = valid;
        bad.bandwidth = 1;
        assert!(bad.validate().is_err());
    }
    #[test]
    fn cancellation_blocks_queue_publication_and_retains_exact_transfer_ids() {
        let root = tempfile::tempdir().unwrap();
        let mut job = job(root.path());
        assert!(job.cancel().is_err());
        job.reserve(0).unwrap();
        assert!(job.cancel().unwrap().is_empty());
        assert!(job.mark_running(vec!["must-not-queue".into()]).is_err());
        assert!(job.last_run.as_ref().unwrap().transfer_ids.is_empty());
        job.finish(1, "Cancelled", "cancelled".into());
        job.reserve(2).unwrap();
        job.mark_running(vec!["a".into(), "b".into()]).unwrap();
        assert_eq!(job.cancel().unwrap(), vec!["a", "b"]);
        assert!(!job.enabled);
        assert_eq!(job.next_run, None);
    }
    #[tokio::test]
    async fn paused_or_deleted_jobs_cannot_be_reserved_by_a_stale_scheduler_tick() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(store(root.path())));
        state
            .lock()
            .await
            .change(|data| {
                data.jobs[0].enabled = false;
                Ok(())
            })
            .unwrap();
        assert!(reserve(&state, "saved", Some(1001)).await.is_err());
        state
            .lock()
            .await
            .change(|data| {
                data.jobs.clear();
                Ok(())
            })
            .unwrap();
        assert!(reserve(&state, "saved", None).await.is_err());
    }
    #[tokio::test]
    #[ignore = "requires a disposable MinIO endpoint"]
    async fn saved_sync_real_endpoint_round_trip_and_repeat() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        std::fs::create_dir(&local).unwrap();
        let (profiles, s3, profile) = setup(
            root.path(),
            std::env::var("SUPAS3_JOBS_TEST_ENDPOINT").expect("disposable endpoint required"),
        )
        .await;
        let client = s3.read().await.get_client(&profile).await.unwrap().clone();
        let bucket = format!("supas3-jobs-test-{}", uuid::Uuid::new_v4().simple());
        client.create_bucket().bucket(&bucket).send().await.unwrap();
        let mut job = job(&local);
        job.config.profile_id = profile.id.clone();
        job.profile_identity = profile.cache_identity();
        job.config.bucket = bucket.clone();
        job.reserve(0).unwrap();
        std::fs::write(local.join("fresh.txt"), b"saved job content").unwrap();
        let transfers = prepare(
            &job,
            &profiles,
            &s3,
            &Default::default(),
            &Default::default(),
        )
        .await
        .unwrap()
        .jobs;
        assert_eq!(transfers.len(), 1);
        let ids: Vec<_> = transfers.iter().map(|t| t.id.clone()).collect();
        let manager = Arc::new(TransferManager::new());
        manager
            .configure_journal(root.path().join("transfers.json"))
            .await
            .unwrap();
        manager.add_jobs(transfers).await;
        manager
            .clone()
            .process_queue(s3.clone(), profiles.clone())
            .await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            monitor(&manager, &ids, SyncDirection::Upload, 0, 0),
        )
        .await
        .unwrap();
        assert_eq!(outcome.0, "Completed", "{}", outcome.1);
        let body = client
            .get_object()
            .bucket(&bucket)
            .key("backup/fresh.txt")
            .send()
            .await
            .unwrap()
            .body
            .collect()
            .await
            .unwrap()
            .into_bytes();
        assert_eq!(body.as_ref(), b"saved job content");
        assert!(prepare(
            &job,
            &profiles,
            &s3,
            &Default::default(),
            &Default::default(),
        )
        .await
        .unwrap()
        .jobs
        .is_empty());
        // A later run sees files created after the job was saved.
        std::fs::write(local.join("later.txt"), b"later content").unwrap();
        assert_eq!(
            prepare(
                &job,
                &profiles,
                &s3,
                &Default::default(),
                &Default::default(),
            )
            .await
            .unwrap()
            .jobs[0]
                .key,
            "backup/later.txt"
        );
        client
            .delete_object()
            .bucket(&bucket)
            .key("backup/fresh.txt")
            .send()
            .await
            .unwrap();
        client.delete_bucket().bucket(&bucket).send().await.unwrap();
    }
    #[test]
    fn restart_never_replays_interrupted_or_missed_runs() {
        let root = tempfile::tempdir().unwrap();
        let mut store = store(root.path());
        store
            .change(|data| {
                data.jobs[0].reserve(10)?;
                Ok(())
            })
            .unwrap();
        let path = store.path.clone();
        drop(store);
        let mut recovered = JobStore::open(path.clone(), 20).unwrap();
        let job = &recovered.data.jobs[0];
        assert!(!job.enabled);
        assert!(!job.active());
        assert_eq!(job.last_run.as_ref().unwrap().status, "Interrupted");
        recovered
            .change(|data| {
                data.jobs[0] = super::tests::job(root.path());
                Ok(())
            })
            .unwrap();
        drop(recovered);
        let missed = JobStore::open(path, 1000).unwrap();
        assert!(!missed.data.jobs[0].enabled);
        assert_eq!(
            missed.data.jobs[0].last_run.as_ref().unwrap().status,
            "Missed"
        );
    }
    #[test]
    fn reopening_before_due_preserves_schedule_and_private_file() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path());
        let path = store.path.clone();
        assert!(JobStore::open(path.clone(), 999).is_err()); // A second instance cannot run the same schedules.
        drop(store);
        let reopened = JobStore::open(path, 999).unwrap();
        assert!(reopened.data.jobs[0].enabled);
        assert_eq!(reopened.data.jobs[0].next_run, Some(1000));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&reopened.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
    }
    #[tokio::test]
    async fn concurrent_manual_and_scheduled_requests_have_one_winner() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(store(root.path())));
        let (a, b) = tokio::join!(
            reserve(&state, "saved", None),
            reserve(&state, "saved", Some(1000))
        );
        assert_ne!(a.is_ok(), b.is_ok());
        assert!(state.lock().await.data.jobs[0].active());
        assert!(reserve(&state, "saved", None).await.is_err());
    }
    #[test]
    fn completion_is_fixed_delay_and_failure_or_pause_prevents_next_run() {
        let root = tempfile::tempdir().unwrap();
        let mut job = job(root.path());
        job.reserve(1000).unwrap();
        assert_eq!(job.next_run, None);
        job.finish(2000, "Completed", "done".into());
        assert_eq!(job.next_run, Some(2900));
        job.reserve(2900).unwrap();
        job.enabled = false;
        job.finish(3000, "Completed", "done".into());
        assert_eq!(job.next_run, None);
        job.enabled = true;
        job.reserve(4000).unwrap();
        job.finish(4100, "Failed", "offline".into());
        assert!(!job.enabled);
        assert_eq!(job.next_run, None);
    }
    #[test]
    fn failed_persistence_rolls_back_reservation_and_keeps_prior_data() {
        let root = tempfile::tempdir().unwrap();
        let mut store = store(root.path());
        let before = std::fs::read(&store.path).unwrap();
        store.path = root.path().to_path_buf(); // A directory cannot be atomically replaced by a file.
        assert!(store.change(|data| data.jobs[0].reserve(1)).is_err());
        assert!(!store.data.jobs[0].active());
        assert_eq!(
            std::fs::read(root.path().join("jobs.json")).unwrap(),
            before
        );
    }
    #[test]
    fn oversized_candidate_cannot_replace_a_readable_journal() {
        let root = tempfile::tempdir().unwrap();
        let mut store = store(root.path());
        let before = std::fs::read(&store.path).unwrap();
        assert!(store
            .change(|data| {
                data.jobs[0].reserve(0)?;
                data.jobs[0].last_run.as_mut().unwrap().message = "x".repeat(16 * 1024 * 1024);
                Ok(())
            })
            .is_err());
        assert!(!store.data.jobs[0].active());
        assert_eq!(std::fs::read(&store.path).unwrap(), before);
    }
    #[test]
    fn corrupt_or_future_journals_are_preserved_and_disabled() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("jobs.json");
        for contents in ["not json", "{\"version\":2,\"jobs\":[]}"] {
            std::fs::write(&path, contents).unwrap();
            assert!(JobStore::open(path.clone(), 0).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
        let mut disabled = JobStore::unavailable(path, "Unavailable".into());
        assert!(disabled.change(|_| Ok(())).is_err());
    }
    #[tokio::test]
    async fn monitor_handles_empty_cancelled_failed_and_cleared_jobs_conservatively() {
        let transfers = Arc::new(TransferManager::new());
        assert_eq!(
            monitor(&transfers, &[], SyncDirection::Upload, 0, 0)
                .await
                .0,
            "Completed"
        );
        assert_eq!(
            monitor(&transfers, &["missing".into()], SyncDirection::Upload, 0, 0)
                .await
                .0,
            "Failed"
        );
        let transfer = TransferJob::new(
            TransferType::Upload,
            "a".into(),
            "b".into(),
            None,
            "key".into(),
            PathBuf::from("local"),
            0,
        );
        let id = transfer.id.clone();
        transfers.add_jobs(vec![transfer]).await;
        transfers.cancel_job(&id).await;
        assert_eq!(
            monitor(&transfers, &[id], SyncDirection::Upload, 0, 0)
                .await
                .0,
            "Cancelled"
        );
    }
    async fn setup(root: &std::path::Path, endpoint: String) -> (ProfileState, S3State, Profile) {
        let mut profiles = ProfileManager::new(root.join("profiles"), true).unwrap();
        let profile = profiles
            .add_profile(Profile::new(
                "Test".into(),
                CredentialType::CustomEndpoint {
                    endpoint_url: endpoint,
                    access_key_id: "TEST".into(),
                    secret_access_key: "test-secret".into(),
                },
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();
        (
            Arc::new(RwLock::new(profiles)),
            Arc::new(RwLock::new(S3ClientManager::new())),
            profile,
        )
    }
    #[tokio::test]
    async fn scheduled_preparation_scans_fresh_files_uses_filters_and_pins_destination() {
        use crate::commands::test_s3::{response, scripted_endpoint};
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        std::fs::create_dir(&local).unwrap();
        let (endpoint, server) = scripted_endpoint(vec![response(
            200,
            "",
            "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
        )])
        .await;
        let (profiles, s3, profile) = setup(root.path(), endpoint).await;
        let mut job = job(&local);
        job.config.profile_id = profile.id.clone();
        job.profile_identity = profile.cache_identity();
        job.config.options.exclude = vec!["*.tmp".into()];
        job.reserve(0).unwrap();
        std::fs::write(local.join("fresh.txt"), b"fresh").unwrap();
        std::fs::write(local.join("skip.tmp"), b"skip").unwrap();
        let transfers = prepare(
            &job,
            &profiles,
            &s3,
            &Default::default(),
            &Default::default(),
        )
        .await
        .unwrap()
        .jobs;
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].key, "backup/fresh.txt");
        assert_eq!(transfers[0].bandwidth_limit, Some(65536));
        assert_eq!(transfers[0].profile_id, profile.id);
        assert_eq!(
            transfers[0].sync_source.as_ref().unwrap().profile_identity,
            job.profile_identity
        );
        assert!(transfers[0].sync_source.as_ref().unwrap().current_session);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET "));
    }
    #[tokio::test]
    async fn changed_profile_and_missing_local_folder_fail_before_network() {
        let root = tempfile::tempdir().unwrap();
        let (profiles, s3, profile) = setup(root.path(), "http://127.0.0.1:1".into()).await;
        let mut job = job(root.path());
        job.config.profile_id = profile.id.clone();
        job.reserve(0).unwrap();
        assert!(prepare(
            &job,
            &profiles,
            &s3,
            &Default::default(),
            &Default::default(),
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("Profile settings changed"));
        job.profile_identity = profile.cache_identity();
        job.config.local_path = root.path().join("missing").to_string_lossy().into();
        assert!(prepare(
            &job,
            &profiles,
            &s3,
            &Default::default(),
            &Default::default(),
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn update_saved_job_enforces_reapproval_active_lock_and_preserves_paused_state() {
        let root = tempfile::tempdir().unwrap();
        let local_a = root.path().join("folder_a");
        let local_b = root.path().join("folder_b");
        std::fs::create_dir(&local_a).unwrap();
        std::fs::create_dir(&local_b).unwrap();
        let (profiles, _s3, profile) = setup(root.path(), "http://127.0.0.1:9000".into()).await;
        let original_identity = profile.cache_identity();

        let emitted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let emitted_sink = emitted.clone();
        let app = AppHandle::new(Arc::new(move |event| {
            emitted_sink.lock().unwrap().push(event.name);
        }));

        let mut job_store = JobStore::open(root.path().join("jobs.json"), 0).unwrap();
        job_store.set_app_handle(app);
        let state: JobState = Arc::new(Mutex::new(job_store));

        let mut cfg = job(&local_a).config;
        cfg.profile_id = profile.id.clone();
        cfg.interval_minutes = Some(30);
        cfg.options.skip_existing = true;
        cfg.allow_replacement = false;

        // A stale reviewed profile identity must be rejected on create even when approved.
        assert!(crate::credentials::with_profile(
            profile.id.clone(),
            save_sync_job(
                cfg.clone(),
                true,
                Some("stale-identity".into()),
                State::new(&state),
                State::new(&profiles),
            ),
        )
        .await
        .is_err());

        let saved = crate::credentials::with_profile(
            profile.id.clone(),
            save_sync_job(
                cfg.clone(),
                true,
                Some(original_identity.clone()),
                State::new(&state),
                State::new(&profiles),
            ),
        )
        .await
        .unwrap();
        assert!(saved.enabled);
        assert!(saved.next_run.is_some());
        assert!(emitted
            .lock()
            .unwrap()
            .iter()
            .any(|n| n == "saved-job-changed"));

        // Non-destination edit (name + interval) succeeds without reapproval and keeps enabled.
        let mut metadata_edit = cfg.clone();
        metadata_edit.name = "Renamed Backup".into();
        metadata_edit.interval_minutes = Some(60);
        let updated = update_saved_job(
            saved.id.clone(),
            metadata_edit.clone(),
            original_identity.clone(),
            None,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();
        assert_eq!(updated.config.name, "Renamed Backup");
        assert!(updated.enabled);
        assert!(updated.next_run.is_some());

        // Destination change without reapproval is rejected.
        let mut dest_edit = metadata_edit.clone();
        dest_edit.local_path = local_b.to_string_lossy().into();
        assert!(update_saved_job(
            saved.id.clone(),
            dest_edit.clone(),
            original_identity.clone(),
            None,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .is_err());

        // Turning on allow_replacement without reapproval is rejected.
        let mut replace_edit = metadata_edit.clone();
        replace_edit.options.skip_existing = false;
        replace_edit.allow_replacement = true;
        assert!(update_saved_job(
            saved.id.clone(),
            replace_edit.clone(),
            original_identity.clone(),
            None,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .is_err());

        // Pause the job; subsequent edits must NOT silently re-enable it.
        set_saved_job_enabled(
            saved.id.clone(),
            false,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();
        let after_dest = update_saved_job(
            saved.id.clone(),
            dest_edit.clone(),
            original_identity.clone(),
            Some(original_identity.clone()),
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();
        assert!(!after_dest.enabled);
        assert_eq!(after_dest.next_run, None);
        assert_eq!(after_dest.config.local_path, dest_edit.local_path);

        // Switching to manual clears enabled and next_run even when previously enabled.
        set_saved_job_enabled(
            saved.id.clone(),
            true,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();
        let mut manual_edit = dest_edit.clone();
        manual_edit.interval_minutes = None;
        let manual = update_saved_job(
            saved.id.clone(),
            manual_edit,
            original_identity.clone(),
            None,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();
        assert!(!manual.enabled);
        assert_eq!(manual.next_run, None);

        // Switching manual -> scheduled keeps it paused until explicitly enabled.
        let mut back_to_sched = manual.config.clone();
        back_to_sched.interval_minutes = Some(15);
        let still_paused = update_saved_job(
            saved.id.clone(),
            back_to_sched.clone(),
            original_identity.clone(),
            None,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();
        assert!(!still_paused.enabled);
        assert_eq!(still_paused.next_run, None);

        // If the profile's identity changed (e.g., endpoint updated), editing requires reapproval.
        let mut updated_profile = profile.clone();
        updated_profile.credential_type = CredentialType::CustomEndpoint {
            endpoint_url: "http://127.0.0.1:9001".into(),
            access_key_id: "TEST".into(),
            secret_access_key: "test-secret".into(),
        };
        let updated_profile = profiles
            .write()
            .await
            .update_profile(&profile.id, updated_profile)
            .await
            .unwrap();
        let new_identity = updated_profile.cache_identity();
        assert_ne!(new_identity, original_identity);

        assert!(update_saved_job(
            saved.id.clone(),
            back_to_sched.clone(),
            original_identity.clone(),
            None,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .is_err());

        // Reapproval bound to the OLD profile identity must be rejected.
        assert!(update_saved_job(
            saved.id.clone(),
            back_to_sched.clone(),
            original_identity.clone(),
            Some(original_identity.clone()),
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .is_err());

        // Stale expected_profile_identity is rejected (optimistic concurrency).
        assert!(update_saved_job(
            saved.id.clone(),
            back_to_sched.clone(),
            "wrong-identity".into(),
            Some(new_identity.clone()),
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .is_err());

        // With reapproval bound to the reviewed new profile identity, update succeeds.
        let reapproved = update_saved_job(
            saved.id.clone(),
            back_to_sched.clone(),
            original_identity,
            Some(new_identity.clone()),
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();
        assert_eq!(reapproved.profile_identity, new_identity);

        // Active jobs cannot be edited.
        reserve(&state, &saved.id, None).await.unwrap();
        assert!(update_saved_job(
            saved.id.clone(),
            back_to_sched,
            new_identity.clone(),
            Some(new_identity),
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn replaced_folder_and_missing_credentials_fail_closed_for_saved_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let sync_dir = dir.path().join("folder");
        std::fs::create_dir(&sync_dir).unwrap();
        std::fs::write(sync_dir.join("file.txt"), b"original").unwrap();

        let profiles = Arc::new(RwLock::new(
            ProfileManager::new(dir.path().to_path_buf(), true).unwrap(),
        ));
        let imported = profiles
            .write()
            .await
            .apply_import_batch(vec![crate::credentials::ImportProfileOp::Create {
                export_key: "k1".into(),
                profile: Profile::new(
                    "Imported".into(),
                    CredentialType::CustomEndpoint {
                        endpoint_url: "http://127.0.0.1:9000".into(),
                        access_key_id: "user".into(),
                        secret_access_key: String::new(),
                    },
                    Some("us-east-1".into()),
                ),
            }])
            .unwrap();
        let pid = imported[0].profile_id.clone();
        let (_, folder_id) = crate::fsutil::inspect_local_folder(&sync_dir).unwrap();
        let state = Arc::new(Mutex::new(
            JobStore::open(dir.path().join("jobs.json"), 100).unwrap(),
        ));
        let imported_jobs = state
            .lock()
            .await
            .import_jobs(vec![SavedJob {
                id: String::new(),
                profile_identity: imported[0].cache_identity.clone(),
                folder_identity: Some(folder_id),
                enabled: true, // import_jobs MUST force false!
                next_run: Some(1),
                last_run: None,
                config: JobConfig {
                    name: "Imported Job".into(),
                    local_path: sync_dir.to_string_lossy().into(),
                    profile_id: pid.clone(),
                    bucket: "bucket".into(),
                    region: Some("us-east-1".into()),
                    prefix: String::new(),
                    options: SyncOptions {
                        skip_existing: true,
                        ..Default::default()
                    },
                    bandwidth: 0,
                    interval_minutes: Some(30),
                    allow_replacement: false,
                    direction: SyncDirection::Upload,
                },
            }])
            .unwrap();
        assert!(!imported_jobs[0].enabled);
        assert_eq!(imported_jobs[0].next_run, None);

        // Enabling while credentials are Missing must fail closed.
        let enable_err = set_saved_job_enabled(
            imported_jobs[0].id.clone(),
            true,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .expect_err("cannot enable job while profile credentials are missing");
        assert!(matches!(enable_err, AppError::MissingCredentials(_)));

        // Fill in credentials -> profile identity changes -> enable still blocked until reapproved.
        let mut recovered = profiles.read().await.get_profile(&pid).await.unwrap();
        recovered.credential_type = CredentialType::CustomEndpoint {
            endpoint_url: "http://127.0.0.1:9000".into(),
            access_key_id: "user".into(),
            secret_access_key: "pass".into(),
        };
        let updated_profile = profiles
            .write()
            .await
            .update_profile(&pid, recovered)
            .await
            .unwrap();
        assert!(set_saved_job_enabled(
            imported_jobs[0].id.clone(),
            true,
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .is_err());

        // Re-approve job with new profile identity.
        let reapproved = update_saved_job(
            imported_jobs[0].id.clone(),
            imported_jobs[0].config.clone(),
            imported[0].cache_identity.clone(),
            Some(updated_profile.cache_identity()),
            State::new(&state),
            State::new(&profiles),
        )
        .await
        .unwrap();

        // Replace local directory with a completely different directory at the same path.
        let decoy = dir.path().join("decoy");
        std::fs::create_dir(&decoy).unwrap();
        std::fs::write(decoy.join("secret.txt"), b"unapproved").unwrap();
        std::fs::remove_dir_all(&sync_dir).unwrap();
        std::fs::rename(&decoy, &sync_dir).unwrap();

        let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
        let err = prepare(
            &reapproved,
            &profiles,
            &s3,
            &Default::default(),
            &Default::default(),
        )
        .await
        .expect_err("replaced directory must fail closed");
        assert!(
            err.to_string().contains("replaced or moved"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn download_job_serialization_downgrade_fail_closed_and_scheduled_unverified_skip() {
        use crate::commands::test_s3::{response, scripted_endpoint};

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("target");
        std::fs::create_dir(&local).unwrap();
        std::fs::write(local.join("unverified.bin"), b"12345").unwrap();
        std::fs::write(local.join("changed.txt"), b"old").unwrap();

        // 1. Upload JobConfig omits `direction` (compatible with v0.9.0);
        // Download JobConfig emits `"direction":"download"` so v0.9.0 deny_unknown_fields fails closed.
        let mut cfg = job(&local).config;
        let upload_json = serde_json::to_string(&cfg).unwrap();
        assert!(!upload_json.contains("direction"));
        cfg.direction = SyncDirection::Download;
        let download_json = serde_json::to_string(&cfg).unwrap();
        assert!(download_json.contains("\"direction\":\"download\""));
        let decoded: JobConfig = serde_json::from_str(&download_json).unwrap();
        assert_eq!(decoded.direction, SyncDirection::Download);

        // 2. Opposite-direction conflict detection matches overlapping prefixes on same folder.
        let existing_upload = job(&local);
        let conflicts = opposite_direction_conflicts(&[existing_upload], None, &cfg, None);
        assert_eq!(conflicts, vec!["Backup".to_string()]);

        // 3. Scheduled Download prepare skips Unverified & Archived fail-closed,
        //    queues only New + provably Changed (when allow_replacement=true).
        let list_xml = r#"<ListBucketResult><IsTruncated>false</IsTruncated>
          <Contents><Key>backup/new.txt</Key><Size>3</Size><ETag>"aaa"</ETag></Contents>
          <Contents><Key>backup/changed.txt</Key><Size>7</Size><ETag>"bbb"</ETag></Contents>
          <Contents><Key>backup/unverified.bin</Key><Size>5</Size><ETag>"mp-2"</ETag></Contents>
          <Contents><Key>backup/glacier.dat</Key><Size>9</Size><StorageClass>GLACIER</StorageClass><ETag>"ccc"</ETag></Contents>
        </ListBucketResult>"#;
        let head = |len: usize, etag: &str, extra: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nETag: {etag}\r\n{extra}Connection: close\r\n\r\n"
            )
        };
        let (endpoint, server) = scripted_endpoint(vec![
            response(200, "", list_xml),
            head(7, "\"bbb\"", ""),
            head(5, "\"mp-2\"", ""),
            head(9, "\"ccc\"", "x-amz-storage-class: GLACIER\r\n"),
        ])
        .await;
        let (profiles, s3, profile) = setup(dir.path(), endpoint).await;
        let (_, fid) = crate::fsutil::inspect_local_folder(&local).unwrap();
        let mut dl_job = job(&local);
        dl_job.config.profile_id = profile.id.clone();
        dl_job.profile_identity = profile.cache_identity();
        dl_job.folder_identity = Some(fid);
        dl_job.config.direction = SyncDirection::Download;
        dl_job.config.options.skip_existing = false;
        dl_job.config.allow_replacement = true;
        dl_job.reserve(0).unwrap();

        let prepared = prepare(
            &dl_job,
            &profiles,
            &s3,
            &Default::default(),
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(prepared.unverified_skipped, 1);
        assert_eq!(prepared.archived_skipped, 1);
        assert_eq!(prepared.jobs.len(), 2);
        assert!(prepared.jobs.iter().all(
            |j| matches!(j.transfer_type, TransferType::Download) && j.download_sync.is_some()
        ));
        let keys: Vec<_> = prepared.jobs.iter().map(|j| j.key.as_str()).collect();
        assert_eq!(keys, vec!["backup/changed.txt", "backup/new.txt"]);
        assert_eq!(server.await.unwrap().len(), 4);
    }
}
