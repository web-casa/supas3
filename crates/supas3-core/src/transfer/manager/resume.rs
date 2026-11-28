use super::{TransferManager, METADATA_REQUEST_TIMEOUT};
use crate::transfer::{TransferJob, TransferStatus, TransferType};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::Client;
use std::sync::Arc;
use std::time::Duration;

/// supaS3: pausing, going on, and what a stopped transfer keeps.
impl TransferManager {
    /// Whether a transfer can be paused and gone on with later: a plain
    /// download, or a plain upload large enough to go in parts.
    pub fn can_pause(job: &TransferJob) -> bool {
        crate::transfer::resume::may_keep(job)
            && (matches!(job.transfer_type, TransferType::Download)
                || Self::is_multipart_upload_job(job))
    }

    /// Marks transfers the user started directly; only these keep what they
    /// sent when they stop.
    pub async fn mark_resumable(&self, ids: &[String]) {
        let mut marked = Vec::new();
        {
            let mut jobs = self.jobs.write().await;
            for id in ids {
                if let Some(job) = jobs.get_mut(id) {
                    job.resumable = true;
                    marked.push(job.clone());
                }
            }
            if !marked.is_empty() {
                self.mark_journal_dirty();
            }
        }
        if !marked.is_empty() {
            self.schedule_persist();
        }
        for job in &marked {
            self.emit_update(job).await;
        }
    }

    /// Stops a transfer so that it can be gone on with: its attempt ends
    /// and keeps what it sent.
    pub async fn pause_job(&self, id: &str) -> bool {
        let paused = {
            let mut jobs = self.jobs.write().await;
            let Some(job) = jobs.get_mut(id) else {
                return false;
            };
            if job.committing
                || !Self::can_pause(job)
                || !matches!(
                    job.status,
                    TransferStatus::Pending | TransferStatus::InProgress
                )
            {
                return false;
            }
            job.status = TransferStatus::Paused;
            job.bytes_per_second = 0.0;
            job.progress.lock().unwrap().cancelled = true;
            job.cancel_notify.notify_waiters();
            self.mark_journal_dirty();
            job.clone()
        };
        self.queue.lock().await.retain(|queued| queued != id);
        self.persist_or_log().await;
        self.emit_update(&paused).await;
        true
    }

    /// Goes on with a paused transfer, or a failed one that kept what it
    /// sent, under the same id, once its stopped attempt has ended. A
    /// download from an earlier run needs its destination again.
    pub async fn continue_job(
        &self,
        id: &str,
        destination: Option<Arc<crate::transfer::download::DownloadDestination>>,
    ) -> bool {
        // The stopped attempt must have ended: two attempts on one transfer
        // would write over each other's state and data.
        if !self.wait_for_attempt_end(id, Duration::from_secs(10)).await {
            return false;
        }
        let job = {
            let mut jobs = self.jobs.write().await;
            let Some(job) = jobs.get_mut(id) else {
                return false;
            };
            let may = match &job.status {
                TransferStatus::Paused => true,
                TransferStatus::Failed(_) => job.resume.is_some(),
                _ => false,
            };
            if !may {
                return false;
            }
            if destination.is_some() {
                job.download_destination = destination;
            }
            if matches!(job.transfer_type, TransferType::Download)
                && job.download_destination.is_none()
            {
                return false;
            }
            job.status = TransferStatus::Pending;
            job.finished_at = None;
            job.bytes_per_second = 0.0;
            job.progress = Default::default();
            job.cancel_notify = Arc::new(tokio::sync::Notify::new());
            job.processed_bytes = job.resume.as_ref().map_or(0, |kept| kept.done_bytes());
            self.mark_journal_dirty();
            job.clone()
        };
        self.queue.lock().await.push_back(id.to_string());
        self.persist_or_log().await;
        self.emit_update(&job).await;
        true
    }

    /// Takes what a stopped transfer kept, leaving it to the caller.
    pub async fn take_resume(&self, id: &str) -> Option<crate::transfer::resume::ResumeState> {
        let taken = {
            let mut jobs = self.jobs.write().await;
            let taken = jobs.get_mut(id).and_then(|job| job.resume.take());
            if taken.is_some() {
                self.mark_journal_dirty();
            }
            taken
        };
        if taken.is_some() {
            self.persist_or_log().await;
        }
        taken
    }

    /// Waits for any running attempt on `id` to stop and then atomically takes
    /// its kept resume state only if the transfer is still stopped (never
    /// racing with a concurrent `continue_job` or an active commit).
    pub async fn take_stopped_resume(
        &self,
        id: &str,
        wait_timeout: Duration,
    ) -> crate::error::Result<Option<crate::transfer::resume::ResumeState>> {
        if !self.wait_for_attempt_end(id, wait_timeout).await {
            return Err(crate::error::AppError::IoError(
                "Transfer is still stopping; wait a moment and try again.".into(),
            ));
        }
        let taken = {
            let mut jobs = self.jobs.write().await;
            let Some(job) = jobs.get_mut(id) else {
                return Ok(None);
            };
            if job.committing
                || matches!(
                    job.status,
                    TransferStatus::Pending | TransferStatus::InProgress
                )
            {
                return Err(crate::error::AppError::ConfigError(
                    "Transfer is active and cannot release kept data.".into(),
                ));
            }
            let taken = job.resume.take();
            if taken.is_some() {
                self.mark_journal_dirty();
            }
            taken
        };
        if taken.is_some() {
            self.persist_or_log().await;
        }
        Ok(taken)
    }

    /// Gives back what [`Self::take_resume`] took, when letting go of it
    /// failed.
    pub async fn restore_resume(&self, id: &str, state: crate::transfer::resume::ResumeState) {
        self.keep_resume(id, state).await;
    }

    /// Records what a stopped transfer kept, unless it was cancelled or
    /// removed meanwhile: then nobody would let go of it. True when kept.
    pub(super) async fn keep_resume(
        &self,
        id: &str,
        state: crate::transfer::resume::ResumeState,
    ) -> bool {
        let kept = {
            let mut jobs = self.jobs.write().await;
            match jobs.get_mut(id) {
                Some(job) if job.status != TransferStatus::Cancelled => {
                    job.resume = Some(state);
                    self.mark_journal_dirty();
                    Some(job.clone())
                }
                _ => None,
            }
        };
        if let Some(job) = kept {
            self.persist_or_log().await;
            self.emit_update(&job).await;
            true
        } else {
            false
        }
    }

    /// Atomically updates an in-progress resumable upload's checkpoint without
    /// ever writing resume state back onto a cancelled, paused, or removed job.
    pub(super) async fn checkpoint_upload(
        &self,
        id: &str,
        state: crate::transfer::resume::UploadResume,
        sync_flush: bool,
    ) {
        let updated = {
            let mut jobs = self.jobs.write().await;
            match jobs.get_mut(id) {
                Some(job)
                    if job.status == TransferStatus::InProgress
                        && crate::transfer::resume::may_keep(job) =>
                {
                    job.resume = Some(crate::transfer::resume::ResumeState::Upload(state));
                    self.mark_journal_dirty();
                    true
                }
                _ => false,
            }
        };
        if updated {
            if sync_flush {
                self.persist_or_log().await;
            } else {
                self.schedule_persist();
            }
        }
    }

    /// Atomically updates an in-progress resumable chunked download's barrier
    /// checkpoint after `sync_data()` and `FileIdentity` capture.
    pub(super) async fn checkpoint_chunked_download(
        &self,
        id: &str,
        state: crate::transfer::resume::ChunkedDownloadResume,
        sync_flush: bool,
    ) {
        let updated = {
            let mut jobs = self.jobs.write().await;
            match jobs.get_mut(id) {
                Some(job)
                    if job.status == TransferStatus::InProgress
                        && crate::transfer::resume::may_keep(job) =>
                {
                    job.resume = Some(crate::transfer::resume::ResumeState::ChunkedDownload(state));
                    self.mark_journal_dirty();
                    true
                }
                _ => false,
            }
        };
        if updated {
            if sync_flush {
                self.persist_or_log().await;
            } else {
                self.schedule_persist();
            }
        }
    }

    /// Clears persisted resume state for `id` and synchronously flushes it.
    pub(super) async fn clear_resume(&self, id: &str) {
        let cleared = {
            let mut jobs = self.jobs.write().await;
            match jobs.get_mut(id) {
                Some(job) if job.resume.is_some() => {
                    job.resume = None;
                    self.mark_journal_dirty();
                    Some(job.clone())
                }
                _ => None,
            }
        };
        if let Some(job) = cleared {
            self.persist_or_log().await;
            self.emit_update(&job).await;
        }
    }

    /// The parts an earlier attempt kept that can still be used, or `None`
    /// to start afresh (after letting go of anything unusable). The persisted
    /// resume record stays intact while `ListParts` is checked, so a crash or
    /// unreachable service never loses the upload ID.
    pub(super) async fn resumed_upload(
        &self,
        client: &Client,
        job: &TransferJob,
        started_as: Option<crate::fsutil::FileIdentity>,
    ) -> crate::error::Result<Option<crate::transfer::resume::UploadResume>> {
        use crate::transfer::resume::{list_parts, usable, ListError, Listed, ResumeState};
        let current = self.get_job(&job.id).await;
        let Some(ResumeState::Upload(kept)) = current.as_ref().and_then(|j| j.resume.clone())
        else {
            return Ok(None);
        };
        if current
            .as_ref()
            .is_some_and(crate::transfer::resume::may_keep)
            && started_as == Some(kept.file)
        {
            let listed = tokio::time::timeout(
                METADATA_REQUEST_TIMEOUT,
                list_parts(client, &job.bucket, &job.key, &kept.upload_id),
            )
            .await
            .unwrap_or_else(|_| Err(ListError::Unreachable("no answer".into())));
            match listed {
                Ok(Listed::Parts(listed)) => {
                    let parts = usable(&kept.parts, &listed);
                    if !parts.is_empty() {
                        return Ok(Some(crate::transfer::resume::UploadResume {
                            parts,
                            ..kept
                        }));
                    }
                }
                Ok(Listed::Gone) => {
                    self.clear_resume(&job.id).await;
                    return Ok(None);
                }
                Err(ListError::Unreachable(error)) => {
                    return Err(crate::error::AppError::S3Error(format!(
                        "Could not reach the service to go on with the upload: {error}"
                    )));
                }
                Err(ListError::Refused(error)) => {
                    log::warn!("Could not list the kept parts: {error}")
                }
            }
        }
        let _ = tokio::time::timeout(
            METADATA_REQUEST_TIMEOUT,
            client
                .abort_multipart_upload()
                .bucket(&job.bucket)
                .key(&job.key)
                .upload_id(&kept.upload_id)
                .send(),
        )
        .await;
        self.clear_resume(&job.id).await;
        Ok(None)
    }

    /// Keeps the parts of an upload that was paused, or cut off while
    /// sending a part, while the file is unchanged. True when kept.
    pub(super) async fn keep_upload(
        &self,
        job: &TransferJob,
        started_as: Option<crate::fsutil::FileIdentity>,
        in_part: bool,
        kept: crate::transfer::resume::UploadResume,
    ) -> bool {
        // The record as it is now: marked resumable perhaps after this
        // attempt started.
        let Some(current) = self.get_job(&job.id).await else {
            return false;
        };
        let paused = current.status == TransferStatus::Paused;
        if !crate::transfer::resume::may_keep(&current)
            || kept.parts.is_empty()
            || !(paused || (in_part && current.status == TransferStatus::InProgress))
        {
            return false;
        }
        let now = crate::fsutil::FileIdentity::of(std::path::Path::new(&job.local_path)).ok();
        if started_as.is_none() || now != started_as {
            return false;
        }
        self.keep_resume(&job.id, crate::transfer::resume::ResumeState::Upload(kept))
            .await
    }

    /// The rest of a download an earlier attempt kept part of, or `None` to
    /// start afresh (after removing the kept file if it cannot be used).
    pub(super) async fn resumed_download(
        &self,
        client: &Client,
        job: &TransferJob,
    ) -> crate::error::Result<Option<crate::transfer::resume::ResumedDownload>> {
        use crate::transfer::resume::{continues, ResumeState, ResumedDownload};
        let Some(ResumeState::Download(kept)) = self.take_resume(&job.id).await else {
            return Ok(None);
        };
        let Some(destination) = job.download_destination.as_ref() else {
            let _ = crate::transfer::resume::discard_download(&kept);
            return Ok(None);
        };
        if !self
            .get_job(&job.id)
            .await
            .is_some_and(|current| crate::transfer::resume::may_keep(&current))
        {
            destination.discard(&kept.temporary_name, kept.file);
            return Ok(None);
        }
        let answer = tokio::time::timeout(
            METADATA_REQUEST_TIMEOUT,
            client
                .get_object()
                .bucket(&job.bucket)
                .key(&job.key)
                .set_version_id(job.version_id.clone())
                .range(format!("bytes={}-", kept.bytes))
                .if_match(&kept.etag)
                .send(),
        )
        .await;
        let output = match answer {
            Ok(Ok(output)) if continues(output.content_range(), output.e_tag(), &kept) => output,
            Ok(Ok(_)) => {
                destination.discard(&kept.temporary_name, kept.file);
                return Ok(None);
            }
            Ok(Err(error)) => {
                let status = error.raw_response().map(|raw| raw.status().as_u16());
                match status {
                    // Everything was there already.
                    Some(416) if kept.bytes == kept.total => {
                        aws_sdk_s3::operation::get_object::GetObjectOutput::builder().build()
                    }
                    // The object changed or is gone: start over.
                    Some(404 | 412 | 416) => {
                        destination.discard(&kept.temporary_name, kept.file);
                        return Ok(None);
                    }
                    // No answer, a busy service, or a refusal that may pass:
                    // keep it for the next try.
                    _ => {
                        self.keep_resume(&job.id, ResumeState::Download(kept)).await;
                        return Err(crate::error::AppError::S3Error(
                            DisplayErrorContext(&error).to_string(),
                        ));
                    }
                }
            }
            Err(_) => {
                self.keep_resume(&job.id, ResumeState::Download(kept)).await;
                return Err(crate::error::AppError::S3Error(format!(
                    "Download timed out after {}s with no response from S3",
                    METADATA_REQUEST_TIMEOUT.as_secs()
                )));
            }
        };
        match destination
            .resume(&kept.temporary_name, kept.bytes, kept.file)
            .await
        {
            Ok(download) => {
                job.progress.lock().unwrap().position = kept.bytes;
                self.update_job_progress(&job.id, kept.bytes).await;
                Ok(Some(ResumedDownload {
                    output,
                    download,
                    from: kept.bytes,
                    total: kept.total,
                }))
            }
            // Gone or changed since: start over (a changed file is left
            // alone, as it is not the one kept).
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                ) =>
            {
                log::warn!("Could not go on with the kept download: {error}");
                Ok(None)
            }
            // Something in the way (such as a file now at the target): keep
            // it, and say why.
            Err(error) => {
                self.keep_resume(&job.id, ResumeState::Download(kept)).await;
                Err(error.into())
            }
        }
    }

    /// Keeps the temporary file of a download that was paused or cut off by
    /// the network, when the object's ETag and size are known.
    pub(super) async fn keep_download(
        &self,
        job: &TransferJob,
        mut download: crate::transfer::download::PendingDownload,
        cut_off: bool,
        etag: Option<String>,
        total: Option<u64>,
    ) {
        let Some(current) = self.get_job(&job.id).await else {
            return;
        };
        let paused = current.status == TransferStatus::Paused;
        if !crate::transfer::resume::may_keep(&current)
            || !(paused || (cut_off && current.status == TransferStatus::InProgress))
        {
            return;
        }
        let (Some(etag), Some(total)) = (etag, total) else {
            return;
        };
        if !matches!(download.written().await, Ok(written) if written > 0 && written <= total) {
            return;
        }
        let Some(folder) = std::path::Path::new(&job.local_path).parent() else {
            return;
        };
        match download.keep().await {
            Ok((temporary_name, bytes, file)) => {
                let kept = crate::transfer::resume::DownloadResume {
                    folder: folder.to_path_buf(),
                    temporary_name,
                    bytes,
                    total,
                    etag,
                    file,
                };
                // Cancelled meanwhile: nobody would let go of it.
                if !self
                    .keep_resume(
                        &job.id,
                        crate::transfer::resume::ResumeState::Download(kept.clone()),
                    )
                    .await
                {
                    let _ = crate::transfer::resume::discard_download(&kept);
                }
            }
            Err(error) => log::warn!("Could not keep the download's temporary file: {error}"),
        }
    }
}
