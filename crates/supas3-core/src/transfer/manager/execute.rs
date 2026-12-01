use super::{ServerRestoreOutcome, TransferManager, METADATA_REQUEST_TIMEOUT};
use crate::credentials::{Profile, ProfileManager};
use crate::s3::S3ClientManager;
use crate::transfer::{TransferJob, TransferStatus, TransferType};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::Client;
use std::sync::Arc;
use tokio::sync::RwLock;

impl TransferManager {
    pub(super) async fn execute_queued_job(
        &self,
        job: &TransferJob,
        s3_manager: Arc<RwLock<S3ClientManager>>,
        destination: &Profile,
        profiles: Arc<RwLock<ProfileManager>>,
    ) -> crate::error::Result<()> {
        crate::transfer::controls::validate_bandwidth(job.bandwidth_limit.unwrap_or(0))?;
        crate::s3::client::ensure_bucket_allowed(destination, &job.bucket)?;
        if let Some(source) = &job.url_import {
            if source.profile_identity != destination.cache_identity() {
                return Err(crate::error::AppError::ConfigError(
                    "Connection settings changed. Import the URLs again.".into(),
                ));
            }
            let client = {
                let s3 = s3_manager.read().await;
                match &job.bucket_region {
                    Some(region) => s3.get_client_for_region(destination, region).await?.clone(),
                    None => s3.get_client(destination).await?.clone(),
                }
            };
            // Refuse a destination conflict before downloading the source.
            crate::s3::guard::preflight_before_large_write(
                &client,
                &job.bucket,
                &job.key,
                job.destination_etag(),
            )
            .await?;
            let temporary = Arc::new(crate::transfer::url_import::stage(source, job, self).await?);
            self.ensure_multipart_job_active(&job.id).await?;
            let mut prepared = job.clone();
            prepared.local_path = temporary.path().to_string_lossy().into_owned();
            prepared.total_bytes = temporary.as_file().metadata()?.len();
            let attributes = if let Some(etag) = &source.expected_etag {
                Some(crate::transfer::sync::attributes(&client, &job.bucket, &job.key, etag).await?)
            } else {
                None
            };
            self.upload_prepared_with_staging(
                &client,
                &prepared,
                &crate::s3::infer_content_type(&job.key),
                attributes.as_ref(),
                Some(temporary),
            )
            .await?;
            s3_manager
                .read()
                .await
                .remove_bucket_cache(&destination.id, &job.bucket);
            return Ok(());
        }
        let Some(source) = &job.remote_source else {
            return self.execute_job(job, s3_manager, destination).await;
        };
        let source_profile = profiles
            .read()
            .await
            .get_profile(&source.profile_id)
            .await?;
        source.validate_profiles(&source_profile, destination)?;
        crate::s3::client::ensure_bucket_allowed(&source_profile, &source.bucket)?;
        let (source_client, destination_client) = {
            let s3 = s3_manager.read().await;
            let source_client = s3
                .get_client_for_region(&source_profile, &source.region)
                .await?
                .clone();
            let destination_client = match &job.bucket_region {
                Some(region) => s3.get_client_for_region(destination, region).await?.clone(),
                None => s3.get_client(destination).await?.clone(),
            };
            (source_client, destination_client)
        };
        self.execute_remote_copy(&source_client, &destination_client, job)
            .await?;
        s3_manager
            .read()
            .await
            .remove_bucket_cache(&destination.id, &job.bucket);
        Ok(())
    }

    pub(super) async fn execute_remote_copy(
        &self,
        source_client: &Client,
        destination_client: &Client,
        job: &TransferJob,
    ) -> crate::error::Result<()> {
        let source = job
            .remote_source
            .as_ref()
            .ok_or_else(|| crate::error::AppError::ConfigError("Missing remote source.".into()))?;
        if let Some(guard) = &job.restore_guard {
            let same_bucket = source.profile_identity == source.destination_identity
                && source.bucket == job.bucket
                && source.region == job.bucket_region.as_deref().unwrap_or(&source.region)
                && source.version_id.is_some();
            if same_bucket {
                match self
                    .try_server_side_restore(destination_client, source, guard, job)
                    .await?
                {
                    ServerRestoreOutcome::Completed => return Ok(()),
                    ServerRestoreOutcome::Unsupported(reason) => {
                        log::warn!(
                            "Server-side version restore unsupported for s3://{}/{} ({reason}); falling back to client-side copy",
                            job.bucket,
                            job.key
                        );
                        self.update_job_total_size(&job.id, source.size).await;
                    }
                }
            }
            crate::s3::versions::validate_restore(destination_client, &job.bucket, &job.key, guard)
                .await?;
        } else {
            // Refuse a destination conflict before downloading the source.
            crate::s3::guard::preflight_before_large_write(
                destination_client,
                &job.bucket,
                &job.key,
                job.destination_etag(),
            )
            .await?;
        }

        // Prefer bounded in-memory streaming; fall back to staging directory
        // only when needed (oversized part plan, source ignoring Range, or
        // unguarded multi-range source without version_id).
        let prefetched_full_body = match self
            .try_stream_remote_copy(source_client, destination_client, source, job)
            .await?
        {
            super::stream_copy::StreamCopyOutcome::Completed => return Ok(()),
            super::stream_copy::StreamCopyOutcome::FallbackToStaging(output) => output,
        };

        self.set_job_phase(&job.id, "Staging source", source.size, 0)
            .await;
        let (temporary, attributes) = match prefetched_full_body {
            Some(output) => {
                crate::transfer::remote::stage_from_output(*output, source, job, self).await?
            }
            None => crate::transfer::remote::stage(source_client, source, job, self).await?,
        };
        self.ensure_multipart_job_active(&job.id).await?;
        let attributes =
            super::stream_copy::merge_restore_attributes(destination_client, job, attributes)
                .await?;
        self.set_job_phase(&job.id, "Uploading to S3", source.size, 0)
            .await;
        let mut prepared = job.clone();
        prepared.phase = Some("Uploading to S3".into());
        prepared.total_bytes = source.size;
        prepared.local_path = temporary.path().to_string_lossy().into_owned();
        self.upload_prepared_with_staging(
            destination_client,
            &prepared,
            "application/octet-stream",
            Some(&attributes),
            Some(Arc::new(temporary)),
        )
        .await?;
        Ok(())
    }
    pub(super) async fn execute_job(
        &self,
        job: &TransferJob,
        s3_manager: Arc<RwLock<S3ClientManager>>,
        profile: &Profile,
    ) -> crate::error::Result<()> {
        if job
            .profile_identity
            .as_ref()
            .is_some_and(|queued| *queued != profile.cache_identity())
        {
            return Err(crate::error::AppError::ConfigError(
                "The connection was edited after this transfer was queued. Queue it again to use the new settings."
                    .into(),
            ));
        }
        crate::credentials::ensure_profile_credentials_ready(profile)?;
        if job
            .sync_source
            .as_ref()
            .is_some_and(|s| !s.current_session || s.profile_identity != profile.cache_identity())
        {
            return Err(crate::error::AppError::ConfigError(
                "Sync profile settings changed or the app restarted. Create a fresh preview."
                    .into(),
            ));
        }
        if job
            .download_sync
            .as_ref()
            .is_some_and(|d| !d.current_session || d.profile_identity != profile.cache_identity())
        {
            return Err(crate::error::AppError::ConfigError(
                "Download sync profile settings changed or the app restarted. Create a fresh preview."
                    .into(),
            ));
        }
        let _folder_sync_guard =
            if let Some(folder) = job.sync_source.as_ref().and_then(|s| s.folder_identity) {
                Some(
                    self.acquire_folder_sync_guard(
                        folder,
                        crate::transfer::controls::SyncDirection::Upload,
                    )
                    .await,
                )
            } else if let Some(ds) = job.download_sync.as_ref() {
                Some(
                    self.acquire_folder_sync_guard(
                        ds.folder_identity,
                        crate::transfer::controls::SyncDirection::Download,
                    )
                    .await,
                )
            } else {
                None
            };
        let resolved_region = {
            let s3 = s3_manager.read().await;
            s3.get_bucket_region(profile, &job.bucket)
        }
        .or(job.bucket_region.clone());

        let client = {
            let s3 = s3_manager.read().await;
            let c = if let Some(ref region) = resolved_region {
                s3.get_client_for_region(profile, region).await?
            } else {
                s3.get_client(profile).await?
            };
            c.clone()
        };

        let detect_region = async {
            let retry_client = {
                let s3 = s3_manager.read().await;
                s3.get_client(profile).await?.clone()
            };

            let new_region = crate::s3::get_bucket_region(&retry_client, &job.bucket)
                .await
                .ok();
            if let Some(ref region) = new_region {
                let s3 = s3_manager.read().await;
                s3.set_bucket_region(profile, &job.bucket, region.clone());
            }
            Ok::<Option<String>, crate::error::AppError>(new_region)
        };

        match job.transfer_type {
            TransferType::Upload => {
                let content_type = crate::s3::infer_content_type(&job.key);
                if let Err(first_error) = self.upload_file(&client, job, &content_type).await {
                    if !matches!(
                        self.get_job(&job.id).await.map(|current| current.status),
                        Some(TransferStatus::InProgress)
                    ) {
                        return Err(first_error);
                    }
                    log::warn!(
                        "Upload failed using configured region {:?}; checking the bucket region once before returning the error: {}",
                        resolved_region,
                        first_error
                    );

                    let detected_region = detect_region.await?;
                    let retry_region = detected_region
                        .filter(|region| resolved_region.as_deref() != Some(region.as_str()));
                    if let Some(new_region) = retry_region {
                        let retry_client = {
                            let s3 = s3_manager.read().await;
                            s3.get_client_for_region(profile, &new_region)
                                .await?
                                .clone()
                        };
                        // supaS3: parts kept against the first region go.
                        if let Some(crate::transfer::resume::ResumeState::Upload(kept)) =
                            self.take_resume(&job.id).await
                        {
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
                        }
                        self.update_job_progress(&job.id, 0).await;
                        self.upload_file(&retry_client, job, &content_type)
                            .await
                            .map_err(|error| {
                                crate::error::AppError::S3Error(format!(
                                    "Upload retry in detected bucket region '{new_region}' failed: {error}"
                                ))
                            })?;
                    } else {
                        return Err(first_error);
                    }
                }

                {
                    let s3 = s3_manager.read().await;
                    s3.remove_bucket_cache(&profile.id, &job.bucket);
                }
            }
            TransferType::Download => {
                // For Download Sync transfers, re-open the verified target root
                // without following symlinks and construct a strict no-follow
                // `DownloadDestination` right before executing.
                let prepared_download_job = if let Some(ds) = job.download_sync.clone() {
                    let display_path = ds.root.join(&ds.relative);
                    let destination = tokio::task::spawn_blocking(move || {
                        let (_canonical, dir_file, actual_identity) =
                            crate::fsutil::open_verified_folder(&ds.root)?;
                        if actual_identity != ds.folder_identity {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "The local folder was replaced or moved since preview. Preview again before syncing.",
                            ));
                        }
                        let root_dir = Arc::new(cap_std::fs::Dir::from_std_file(dir_file));
                        match ds.replace_local_identity {
                            Some(identity) => {
                                crate::transfer::download::DownloadDestination::new_replacing_verified_root(
                                    root_dir,
                                    ds.relative,
                                    display_path,
                                    identity,
                                )
                            }
                            None => {
                                crate::transfer::download::DownloadDestination::new_verified_root(
                                    root_dir,
                                    ds.relative,
                                )
                            }
                        }
                    })
                    .await
                    .map_err(|e| crate::error::AppError::IoError(e.to_string()))?
                    .map_err(crate::error::AppError::from)?;
                    let mut cloned = job.clone();
                    cloned.download_destination = Some(Arc::new(destination));
                    if cloned.version_id.is_none() {
                        cloned.version_id = cloned
                            .download_sync
                            .as_ref()
                            .and_then(|d| d.expected_version_id.clone());
                    }
                    Some(cloned)
                } else {
                    None
                };
                let job = prepared_download_job.as_ref().unwrap_or(job);

                // supaS3: resume a kept chunked multi-range download if present.
                let has_chunked_resume = matches!(
                    self.get_job(&job.id).await.and_then(|j| j.resume),
                    Some(crate::transfer::resume::ResumeState::ChunkedDownload(_))
                );
                if has_chunked_resume {
                    match self.resume_chunked_download(&client, job).await? {
                        super::download_chunked::ChunkedResumeAction::Completed => return Ok(()),
                        super::download_chunked::ChunkedResumeAction::RestartFresh => {}
                    }
                }

                // supaS3: a kept part of a single-stream download is gone on with
                // while the object is unchanged (also preserves old journal compat).
                let resumed = self.resumed_download(&client, job).await?;
                let (mut output, mut download, mut downloaded, resumed_total) = match resumed {
                    Some(resumed) => (
                        resumed.output,
                        resumed.download,
                        resumed.from,
                        Some(resumed.total),
                    ),
                    None => {
                        let fresh_action = self
                            .try_fresh_chunked_download(
                                &client,
                                job,
                                &s3_manager,
                                profile,
                                resolved_region.as_deref(),
                            )
                            .await?;
                        let output = match fresh_action {
                            super::download_chunked::FreshDownloadAction::Completed => {
                                return Ok(());
                            }
                            super::download_chunked::FreshDownloadAction::ReuseSingleStreamResponse(
                                output,
                            ) => *output,
                            super::download_chunked::FreshDownloadAction::SingleStream(
                                active_client,
                            ) => {
                                let notified = job.cancel_notify.notified();
                                tokio::pin!(notified);
                                notified.as_mut().enable();
                                if job.progress.lock().unwrap().cancelled {
                                    return Err(crate::error::AppError::ConfigError(
                                        "The download was stopped".into(),
                                    ));
                                }
                                let sync_if_match = job.download_sync.as_ref().and_then(|ds| {
                                    crate::s3::guard::enforces_conditional_get(&active_client)
                                        .then(|| ds.expected_etag.clone())
                                });
                                let result = tokio::select! {
                                    biased;
                                    _ = notified => {
                                        return Err(crate::error::AppError::ConfigError(
                                            "The download was stopped".into(),
                                        ));
                                    }
                                    res = tokio::time::timeout(
                                        METADATA_REQUEST_TIMEOUT,
                                        active_client
                                            .get_object()
                                            .bucket(&job.bucket)
                                            .key(&job.key)
                                            .set_version_id(job.version_id.clone())
                                            .set_if_match(sync_if_match)
                                            .send(),
                                    ) => res,
                                };

                                match result {
                                    Ok(Ok(output)) => output,
                                    Err(_) => {
                                        return Err(crate::error::AppError::S3Error(format!(
                                            "Download timed out after {}s for s3://{}/{} with no response from S3 \
                                             (check the endpoint, region, network/proxy, and TLS configuration)",
                                            METADATA_REQUEST_TIMEOUT.as_secs(),
                                            job.bucket,
                                            job.key
                                        )));
                                    }
                                    Ok(Err(err)) => {
                                        if let Some(archive_err) =
                                            crate::commands::operations::classify_archive_read_error(
                                                &err,
                                            )
                                        {
                                            return Err(archive_err);
                                        }
                                        log::warn!(
                                            "download transfer failed, attempting region discovery: {}",
                                            DisplayErrorContext(&err)
                                        );

                                        if let Some(new_region) = detect_region.await? {
                                            let retry_client = {
                                                let s3 = s3_manager.read().await;
                                                s3.get_client_for_region(profile, &new_region)
                                                    .await?
                                                    .clone()
                                            };
                                            let retry_if_match =
                                                job.download_sync.as_ref().and_then(|ds| {
                                                    crate::s3::guard::enforces_conditional_get(
                                                        &retry_client,
                                                    )
                                                    .then(|| ds.expected_etag.clone())
                                                });

                                            tokio::time::timeout(
                                                METADATA_REQUEST_TIMEOUT,
                                                retry_client
                                                    .get_object()
                                                    .bucket(&job.bucket)
                                                    .key(&job.key)
                                                    .set_version_id(job.version_id.clone())
                                                    .set_if_match(retry_if_match)
                                                    .send(),
                                            )
                                            .await
                                            .map_err(|_| {
                                                crate::error::AppError::S3Error(format!(
                                                    "Retry download timed out after {}s for s3://{}/{} with no response \
                                                     from S3 (check the endpoint, region, network/proxy, and TLS configuration)",
                                                    METADATA_REQUEST_TIMEOUT.as_secs(),
                                                    job.bucket,
                                                    job.key
                                                ))
                                            })?
                                            .map_err(|e| {
                                                if let Some(archive_err) =
                                                    crate::commands::operations::classify_archive_read_error(&e)
                                                {
                                                    return archive_err;
                                                }
                                                crate::error::AppError::S3Error(format!(
                                                    "Retry download failed: {}",
                                                    DisplayErrorContext(&e)
                                                ))
                                            })?
                                        } else {
                                            return Err(crate::error::AppError::S3Error(format!(
                                                "{}",
                                                DisplayErrorContext(&err)
                                            )));
                                        }
                                    }
                                }
                            }
                        };

                        // A version asked for by id must be the one that arrived.
                        if let Some(expected) = &job.version_id {
                            // In a bucket without versioning the one version is
                            // "null", and the answer may name no version at all.
                            let answered = output.version_id().unwrap_or("null");
                            if answered != expected {
                                return Err(crate::error::AppError::S3Error(format!(
                                    "The service returned a different version of s3://{}/{} than the one \
                                     asked for; nothing was saved.",
                                    job.bucket, job.key
                                )));
                            }
                        }
                        if let Some(ds) = &job.download_sync {
                            if !output.e_tag().is_some_and(|actual| {
                                crate::s3::same_etag(actual, &ds.expected_etag)
                            }) {
                                return Err(crate::error::AppError::S3Error(format!(
                                    "Remote object s3://{}/{} changed since preview; nothing was saved.",
                                    job.bucket, job.key
                                )));
                            }
                        }
                        let destination = job.download_destination.as_ref().ok_or_else(|| {
                            crate::error::AppError::IoError(
                                "Missing download destination. Queue the download again."
                                    .to_string(),
                            )
                        })?;
                        let download = destination.begin()?;
                        (output, download, 0_u64, None)
                    }
                };

                let mut last_update = std::time::Instant::now();
                // supaS3: what a stopped download needs to be gone on with.
                let etag = output.e_tag().map(str::to_string);
                let total = resumed_total
                    .or_else(|| output.content_length().map(|length| length.max(0) as u64));
                let mut sync_sha256 = job.download_sync.as_ref().map(|_| {
                    use sha2::Digest as _;
                    sha2::Sha256::new()
                });
                let mut cut_off = false;
                let read: crate::error::Result<()> = async {
                    use sha2::Digest as _;
                    while let Some(bytes) = crate::transfer::resume::next_chunk_cancellable(
                        &mut output.body,
                        &job.progress,
                        &job.cancel_notify,
                        METADATA_REQUEST_TIMEOUT,
                    )
                    .await
                    .inspect_err(|_| cut_off = true)?
                    {
                        for chunk in bytes.chunks(16 * 1024) {
                            self.pace_download(job, chunk.len() as u64).await?;
                            download.write_all(chunk).await?;
                            if let Some(hasher) = sync_sha256.as_mut() {
                                hasher.update(chunk);
                            }
                        }

                        downloaded += bytes.len() as u64;

                        if last_update.elapsed() >= std::time::Duration::from_millis(100) {
                            self.update_job_progress(&job.id, downloaded).await;
                            last_update = std::time::Instant::now();
                        }
                    }
                    Ok(())
                }
                .await;
                if let Err(error) = read {
                    self.keep_download(job, download, cut_off, etag, total)
                        .await;
                    return Err(error);
                }
                // A download gone on with must come out whole.
                if let Some(total) = resumed_total {
                    if download.written().await? != total {
                        return Err(crate::error::AppError::S3Error(
                            "The resumed download did not add up to the object's size; try again."
                                .into(),
                        ));
                    }
                }
                if let Some(ds) = &job.download_sync {
                    if downloaded != ds.expected_size {
                        return Err(crate::error::AppError::S3Error(format!(
                            "Downloaded size ({downloaded}) for s3://{}/{} did not match previewed size ({}); nothing was saved.",
                            job.bucket, job.key, ds.expected_size
                        )));
                    }
                }

                self.update_job_progress(&job.id, downloaded).await;
                if job.total_bytes == 0 {
                    self.update_job_total_size(&job.id, downloaded).await;
                }
                download.finish_writing().await?;
                {
                    let mut jobs = self.jobs.write().await;
                    let current = jobs.get_mut(&job.id).ok_or_else(|| {
                        crate::error::AppError::IoError("Download was removed".to_string())
                    })?;
                    // supaS3: paused after the last byte arrived: it is done.
                    if !matches!(
                        current.status,
                        TransferStatus::InProgress | TransferStatus::Paused
                    ) {
                        return Err(crate::error::AppError::IoError(
                            "Download was cancelled".to_string(),
                        ));
                    }
                    current.committing = true;
                }
                let commit_result = tokio::task::spawn_blocking(move || download.commit())
                    .await
                    .map_err(|error| crate::error::AppError::IoError(error.to_string()))
                    .and_then(|res| res.map_err(crate::error::AppError::from));
                let completed = {
                    let mut jobs = self.jobs.write().await;
                    match commit_result {
                        Ok(()) => {
                            let current = jobs.get_mut(&job.id).ok_or_else(|| {
                                crate::error::AppError::IoError("Download was removed".to_string())
                            })?;
                            current.committing = false;
                            current.status = TransferStatus::Completed;
                            current.resume = None;
                            current.bytes_per_second = 0.0;
                            current.finished_at = Some(chrono::Utc::now().timestamp_millis());
                            self.mark_journal_dirty();
                            current.clone()
                        }
                        Err(err) => {
                            if let Some(current) = jobs.get_mut(&job.id) {
                                current.committing = false;
                            }
                            return Err(err);
                        }
                    }
                };
                if let (Some(ds), Some(hasher)) = (&job.download_sync, sync_sha256) {
                    use sha2::Digest as _;
                    let digest = format!("{:x}", hasher.finalize());
                    let record_etag = etag.as_deref().unwrap_or(&ds.expected_etag);
                    self.record_download_sync(
                        ds,
                        &job.bucket,
                        &job.key,
                        record_etag,
                        downloaded,
                        digest,
                    )
                    .await;
                }
                self.schedule_persist();
                self.emit_update(&completed).await;
            }
        }

        Ok(())
    }
}
