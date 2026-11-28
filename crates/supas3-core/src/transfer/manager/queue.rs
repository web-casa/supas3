use super::{ActiveSlotGuard, TransferManager};
use crate::host::Emitter;
use crate::transfer::{TransferJob, TransferStatus, TransferType};
use std::sync::atomic::Ordering;

impl TransferManager {
    pub async fn add_job(&self, job: TransferJob) {
        self.add_jobs(vec![job]).await;
    }

    /// Queues transfers, recording a journal failure on the jobs themselves.
    /// Callers that can report an error should use [`Self::try_add_jobs`].
    pub async fn add_jobs(&self, added: Vec<TransferJob>) {
        let _ = self.try_add_jobs(added).await;
    }

    pub async fn try_add_job(&self, job: TransferJob) -> crate::error::Result<()> {
        self.try_add_jobs(vec![job]).await
    }

    /// Queues transfers and reports a journal failure to the caller. On
    /// failure nothing is queued and the jobs stay listed as failed.
    pub async fn try_add_jobs(&self, mut added: Vec<TransferJob>) -> crate::error::Result<()> {
        let missing_sizes: Vec<(usize, String)> = added
            .iter()
            .enumerate()
            .filter(|(_, job)| {
                matches!(job.transfer_type, TransferType::Upload)
                    && job.total_bytes == 0
                    && !job.local_path.is_empty()
                    && job.remote_source.is_none()
                    && job.url_import.is_none()
            })
            .map(|(index, job)| (index, job.local_path.clone()))
            .collect();
        if !missing_sizes.is_empty() {
            if let Ok(measured) = tokio::task::spawn_blocking(move || {
                missing_sizes
                    .into_iter()
                    .filter_map(|(index, path)| {
                        std::fs::metadata(&path)
                            .ok()
                            .map(|meta| (index, meta.len()))
                    })
                    .collect::<Vec<_>>()
            })
            .await
            {
                for (index, len) in measured {
                    if let Some(job) = added.get_mut(index) {
                        job.total_bytes = len;
                    }
                }
            }
        }
        for job in &mut added {
            job.bandwidth_limit
                .get_or_insert(self.bandwidth_limit.load(Ordering::Acquire));
        }
        {
            let mut jobs = self.jobs.write().await;
            for job in &added {
                jobs.insert(job.id.clone(), job.clone());
            }
            self.mark_journal_dirty();
        }
        if let Err(error) = self.persist_jobs().await {
            let mut jobs = self.jobs.write().await;
            for job in &added {
                if let Some(current) = jobs.get_mut(&job.id) {
                    current.status =
                        TransferStatus::Failed(format!("Could not save queued transfer: {error}"));
                }
            }
            return Err(crate::error::AppError::IoError(format!(
                "Could not save queued transfer: {error}"
            )));
        }
        {
            let mut queue = self.queue.lock().await;
            queue.extend(added.iter().map(|job| job.id.clone()));
        }
        for job in added {
            if let Some(app) = self.app_handle.read().await.as_ref() {
                let _ = app.emit("transfer-added", &job);
            }
            self.emit_update(&job).await;
        }
        Ok(())
    }

    pub fn set_max_concurrency(&self, max: usize) {
        let clamped = max.clamp(1, 20);
        self.max_concurrency.store(clamped, Ordering::Release);
        self.slot_notify.notify_waiters();
        self.part_slot_notify.notify_waiters();
    }

    pub(super) fn max_part_concurrency(&self) -> usize {
        self.max_concurrency
            .load(Ordering::Acquire)
            .saturating_mul(2)
            .max(8)
    }

    pub(super) async fn acquire_part_slot(&self) -> ActiveSlotGuard {
        loop {
            let notified = self.part_slot_notify.notified();
            let max = self.max_part_concurrency();
            let mut current = self.part_active_count.load(Ordering::Acquire);
            while current < max {
                match self.part_active_count.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        return ActiveSlotGuard {
                            active_count: self.part_active_count.clone(),
                            slot_notify: self.part_slot_notify.clone(),
                        };
                    }
                    Err(actual) => current = actual,
                }
            }
            notified.await;
        }
    }

    pub fn set_bandwidth_limit(&self, rate: u64) -> crate::error::Result<()> {
        crate::transfer::controls::validate_bandwidth(rate)?;
        self.bandwidth_limit.store(rate, Ordering::Release);
        Ok(())
    }

    pub(crate) async fn pace_download(
        &self,
        job: &TransferJob,
        bytes: u64,
    ) -> crate::error::Result<()> {
        let rate = job.bandwidth_limit.unwrap_or(0);
        crate::transfer::controls::validate_bandwidth(rate)?;
        self.ensure_multipart_job_active(&job.id).await?;
        if rate > 0 {
            let deadline = {
                let mut progress = job.progress.lock().unwrap();
                let start = *progress
                    .download_started
                    .get_or_insert_with(tokio::time::Instant::now);
                progress.download_bytes =
                    progress.download_bytes.checked_add(bytes).ok_or_else(|| {
                        crate::error::AppError::IoError("Download length overflow".into())
                    })?;
                start + crate::transfer::controls::delay(progress.download_bytes, rate)
            };
            tokio::time::sleep_until(deadline).await;
        }
        self.ensure_multipart_job_active(&job.id).await
    }

    pub async fn get_job(&self, id: &str) -> Option<TransferJob> {
        let jobs = self.jobs.read().await;
        jobs.get(id).cloned()
    }

    pub async fn list_jobs(&self) -> Vec<TransferJob> {
        let jobs = self.jobs.read().await;
        let mut list: Vec<TransferJob> = jobs.values().cloned().collect();
        list.sort_by_key(|job| std::cmp::Reverse(job.created_at)); // Newest first
        list
    }

    /// Cancel a transfer job
    pub async fn cancel_job(&self, id: &str) -> bool {
        let mut jobs = self.jobs.write().await;
        if let Some(job) = jobs.get_mut(id) {
            // Can only cancel Pending or InProgress jobs (supaS3: or Paused)
            match job.status {
                TransferStatus::Pending | TransferStatus::InProgress | TransferStatus::Paused => {
                    job.status = TransferStatus::Cancelled;
                    job.progress.lock().unwrap().cancelled = true;
                    job.bytes_per_second = 0.0;
                    self.mark_journal_dirty();
                    let job_clone = job.clone();
                    let needs_graceful_cleanup = Self::is_multipart_upload_job(job);

                    {
                        let mut queue = self.queue.lock().await;
                        queue.retain(|job_id| job_id != id);
                    }

                    // Multipart uploads finish their current bounded part and
                    // abort by upload ID. Other transfers can stop immediately.
                    let mut handles = self.abort_handles.write().await;
                    if let Some((_, handle)) = handles.remove(id) {
                        if needs_graceful_cleanup {
                            log::info!(
                                "Cancellation requested for multipart job {}; waiting for the current part so the server-side upload can be aborted cleanly",
                                id
                            );
                        } else {
                            handle.abort();
                            log::info!("Aborted job task: {}", id);
                        }
                    }

                    drop(handles);
                    drop(jobs);
                    self.persist_or_log().await;
                    self.emit_update(&job_clone).await;
                    return true;
                }
                _ => return false,
            }
        }
        false
    }

    /// Remove a specific transfer job from history
    pub async fn remove_job(&self, id: &str) -> bool {
        let needs_graceful_cleanup = self
            .get_job(id)
            .await
            .as_ref()
            .is_some_and(Self::is_multipart_upload_job);

        {
            let mut queue = self.queue.lock().await;
            queue.retain(|job_id| job_id != id);
        }

        let mut handles = self.abort_handles.write().await;
        if let Some((_, handle)) = handles.remove(id) {
            if !needs_graceful_cleanup {
                handle.abort();
            }
        }
        drop(handles);

        let mut jobs = self.jobs.write().await;
        let removed = jobs.remove(id).is_some_and(|job| {
            job.progress.lock().unwrap().cancelled = true;
            true
        });
        if removed {
            self.mark_journal_dirty();
        }
        drop(jobs);
        if removed {
            self.persist_or_log().await;
        }
        removed
    }

    /// Clear all completed/failed/cancelled transfers that hold no resume data.
    pub async fn clear_completed(&self) -> usize {
        let mut jobs = self.jobs.write().await;
        let initial_count = jobs.len();
        jobs.retain(|_, job| {
            matches!(
                job.status,
                TransferStatus::Pending | TransferStatus::InProgress | TransferStatus::Paused
            ) || job.resume.is_some()
        });
        let removed = initial_count - jobs.len();
        if removed > 0 {
            self.mark_journal_dirty();
        }
        drop(jobs);
        if removed > 0 {
            self.persist_or_log().await;
        }
        removed
    }

    /// Retry a failed transfer
    pub async fn retry_job(&self, id: &str) -> Option<String> {
        // supaS3: a transfer that kept what it sent goes on under its own id.
        if self.get_job(id).await.is_some_and(|job| {
            job.resume.is_some()
                && matches!(job.status, TransferStatus::Failed(_))
                && (!matches!(job.transfer_type, TransferType::Download)
                    || job.download_destination.is_some())
        }) {
            return self.continue_job(id, None).await.then(|| id.to_string());
        }
        let jobs = self.jobs.read().await;
        if let Some(job) = jobs.get(id) {
            // Can only retry Failed or Cancelled jobs
            match &job.status {
                TransferStatus::Failed(_) | TransferStatus::Cancelled => {
                    if job.url_import.as_ref().is_some_and(|s| s.url.is_empty()) {
                        return None;
                    }
                    if job
                        .remote_source
                        .as_ref()
                        .is_some_and(|s| !s.current_session)
                    {
                        return None;
                    }
                    // Create a new job with same details
                    let mut new_job = TransferJob::new(
                        job.transfer_type.clone(),
                        job.profile_id.clone(),
                        job.bucket.clone(),
                        job.bucket_region.clone(),
                        job.key.clone(),
                        std::path::PathBuf::from(&job.local_path),
                        job.total_bytes,
                    );

                    // A retry stays tied to the connection settings the
                    // transfer was first queued against.
                    new_job.profile_identity = job.profile_identity.clone();
                    new_job.download_destination = job.download_destination.clone();
                    new_job.sync_source = job.sync_source.clone();
                    new_job.remote_source = job.remote_source.clone();
                    new_job.url_import = job.url_import.clone();
                    new_job.restore_guard = job.restore_guard.clone();
                    // A retried replacement still replaces only what the
                    // user saw.
                    new_job.replace_etag = job.replace_etag.clone();
                    new_job.version_id = job.version_id.clone();
                    new_job.bandwidth_limit = job.bandwidth_limit;
                    new_job.resumable = job.resumable;

                    // Preserve grouping info
                    new_job.parent_group_id = job.parent_group_id.clone();
                    new_job.group_name = job.group_name.clone();
                    new_job.is_group_root = job.is_group_root;

                    let new_id = new_job.id.clone();
                    drop(jobs);

                    // Add the new job to queue
                    self.add_job(new_job).await;
                    return Some(new_id);
                }
                _ => return None,
            }
        }
        None
    }
    pub(in crate::transfer) async fn ensure_multipart_job_active(
        &self,
        id: &str,
    ) -> crate::error::Result<()> {
        match self.get_job(id).await.map(|job| job.status) {
            Some(TransferStatus::InProgress) => Ok(()),
            Some(TransferStatus::Cancelled) | None => Err(crate::error::AppError::ConfigError(
                "Multipart upload was cancelled".to_string(),
            )),
            Some(status) => Err(crate::error::AppError::ConfigError(format!(
                "Multipart upload stopped because the transfer is no longer active ({status:?})"
            ))),
        }
    }

    pub(super) async fn acquire_slot(&self) -> ActiveSlotGuard {
        loop {
            let notified = self.slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let max = self.max_concurrency.load(Ordering::Acquire).max(1);
            let active = self.active_count.load(Ordering::Acquire);

            if active < max {
                if self
                    .active_count
                    .compare_exchange_weak(active, active + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return ActiveSlotGuard {
                        active_count: self.active_count.clone(),
                        slot_notify: self.slot_notify.clone(),
                    };
                }
                continue;
            }

            notified.await;
        }
    }

    pub(super) async fn update_job_status(&self, id: &str, status: TransferStatus) {
        let updated = {
            let mut jobs = self.jobs.write().await;
            let Some(job) = jobs.get_mut(id) else {
                return;
            };
            if matches!(
                job.status,
                TransferStatus::Cancelled | TransferStatus::Completed | TransferStatus::Failed(_)
            ) {
                return;
            }
            // supaS3: the stopped attempt of a paused transfer ends in an
            // error; the transfer stays paused.
            if job.status == TransferStatus::Paused
                && matches!(
                    status,
                    TransferStatus::Failed(_) | TransferStatus::InProgress
                )
            {
                return;
            }
            job.status = status.clone();
            job.bytes_per_second = 0.0;
            // If final status, set finished_at
            match status {
                TransferStatus::Completed => {
                    job.resume = None;
                    job.finished_at = Some(chrono::Utc::now().timestamp_millis());
                }
                TransferStatus::Failed(_) | TransferStatus::Cancelled => {
                    job.finished_at = Some(chrono::Utc::now().timestamp_millis());
                }
                _ => {}
            }
            self.mark_journal_dirty();
            job.clone()
        };
        self.schedule_persist();
        self.emit_update(&updated).await;
    }

    pub(super) async fn update_job_total_size(&self, id: &str, size: u64) {
        {
            let mut jobs = self.jobs.write().await;
            if let Some(job) = jobs.get_mut(id) {
                job.total_bytes = size;
            }
        }
        if let Some(job) = self.get_job(id).await {
            self.emit_update(&job).await;
        }
    }

    pub(in crate::transfer) async fn set_job_phase(
        &self,
        id: &str,
        phase: &str,
        size: u64,
        position: u64,
    ) {
        let updated = {
            let mut jobs = self.jobs.write().await;
            jobs.get_mut(id).map(|job| {
                job.phase = Some(phase.into());
                job.total_bytes = size;
                job.processed_bytes = position;
                job.bytes_per_second = 0.0;
                {
                    let mut progress = job.progress.lock().unwrap();
                    progress.position = position;
                    progress.attempt += 1;
                }
                job.clone()
            })
        };
        if let Some(job) = updated {
            self.emit_update(&job).await;
        }
    }
    pub(super) async fn update_job_progress(&self, id: &str, processed: u64) {
        let updated = {
            let mut jobs = self.jobs.write().await;
            jobs.get_mut(id).and_then(|job| {
                if job.status != TransferStatus::InProgress {
                    return None;
                }
                job.processed_bytes = processed;
                let mut progress = job.progress.lock().unwrap();
                if !progress.concurrent_mode {
                    progress.position = processed;
                }
                drop(progress);
                Some(job.clone())
            })
        };
        if let Some(job) = updated {
            self.emit_update(&job).await;
        }
    }
}
