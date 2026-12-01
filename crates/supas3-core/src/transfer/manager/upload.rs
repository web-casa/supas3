use super::{
    upload_timeout_for, TransferManager, METADATA_REQUEST_TIMEOUT, MULTIPART_PART_CONCURRENCY,
};
use crate::s3::{plan_multipart_upload, MultipartUploadGuard, MULTIPART_UPLOAD_THRESHOLD};
use crate::transfer::TransferJob;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use aws_sdk_s3::Client;
use aws_smithy_types::byte_stream::Length;
use std::collections::VecDeque;
use std::sync::Arc;

/// supaS3: a whole file as an upload body, read in large pieces. The SDK's
/// `from_path` reads 4 KiB at a time, and those small writes held a single
/// upload to a distant service to a tenth of what the link carries. Slow
/// pacing keeps small pieces, as parts already do.
pub(crate) async fn file_body(
    path: impl AsRef<std::path::Path>,
    rate: u64,
) -> Result<ByteStream, aws_smithy_types::byte_stream::error::Error> {
    ByteStream::read_from()
        .path(path)
        .buffer_size(if rate == 0 { 1024 * 1024 } else { 16 * 1024 })
        .build()
        .await
}

impl TransferManager {
    pub(super) async fn upload_file(
        &self,
        client: &Client,
        job: &TransferJob,
        content_type: &str,
    ) -> crate::error::Result<()> {
        // Sync uploads use a verified, immutable disk snapshot. Ordinary uploads retain
        // their existing path and no-overwrite behavior.
        let snapshot = if let Some(source) = job.sync_source.clone() {
            let staging_dir = self.staging_dir();
            Some(Arc::new(
                tokio::task::spawn_blocking(move || {
                    crate::transfer::sync::snapshot_in(&source, staging_dir.as_deref())
                })
                .await
                .map_err(|e| crate::error::AppError::IoError(e.to_string()))??,
            ))
        } else {
            None
        };
        let mut prepared_job = job.clone();
        if let Some(snapshot) = &snapshot {
            prepared_job.local_path = snapshot.path().to_string_lossy().into_owned();
        }
        let job = &prepared_job;
        let expected_etag = job
            .sync_source
            .as_ref()
            .and_then(|s| s.expected_etag.as_deref());
        let attributes = if let Some(etag) = expected_etag {
            Some(crate::transfer::sync::attributes(client, &job.bucket, &job.key, etag).await?)
        } else {
            None
        };
        self.upload_prepared_with_staging(client, job, content_type, attributes.as_ref(), snapshot)
            .await
    }

    #[cfg(test)]
    pub(super) async fn upload_prepared(
        &self,
        client: &Client,
        job: &TransferJob,
        content_type: &str,
        attributes: Option<&crate::transfer::sync::Attributes>,
    ) -> crate::error::Result<()> {
        self.upload_prepared_with_staging(client, job, content_type, attributes, None)
            .await
    }

    pub(super) async fn upload_prepared_with_staging(
        &self,
        client: &Client,
        job: &TransferJob,
        content_type: &str,
        attributes: Option<&crate::transfer::sync::Attributes>,
        staged: Option<Arc<crate::transfer::staging::StagingFile>>,
    ) -> crate::error::Result<()> {
        let expected_etag = job.destination_etag();
        let offset = if job.phase.is_some() {
            0
        } else {
            job.remote_source
                .as_ref()
                .filter(|s| job.total_bytes == s.size.saturating_mul(2))
                .map_or(0, |s| s.size)
        };
        crate::s3::guard::before_write(
            client,
            &job.bucket,
            &job.key,
            expected_etag,
            crate::s3::guard::Operation::Put,
        )
        .await?;
        let file_size = if let Some(staging_file) = &staged {
            let meta = staging_file.as_file().metadata().map_err(|error| {
                crate::error::AppError::IoError(format!(
                    "Cannot read staged upload file '{}': {error}",
                    staging_file.path().display()
                ))
            })?;
            meta.len()
        } else {
            let metadata = tokio::fs::metadata(&job.local_path)
                .await
                .map_err(|error| {
                    crate::error::AppError::IoError(format!(
                        "Cannot read upload file '{}': {error}",
                        job.local_path
                    ))
                })?;
            if !metadata.is_file() {
                return Err(crate::error::AppError::IoError(format!(
                    "Upload source '{}' is not a regular file",
                    job.local_path
                )));
            }
            metadata.len()
        };
        if job.remote_source.is_none() && job.total_bytes != file_size {
            self.update_job_total_size(&job.id, file_size).await;
        }

        if file_size < MULTIPART_UPLOAD_THRESHOLD {
            if let Some(guard) = &job.restore_guard {
                crate::s3::versions::validate_restore(client, &job.bucket, &job.key, guard).await?;
                self.ensure_multipart_job_active(&job.id).await?;
            }
            let rate = job.bandwidth_limit.unwrap_or(0);
            let open_whole_body = || async {
                if let Some(staging_file) = &staged {
                    let reopened = staging_file.reopen_read_only().map_err(|error| {
                        crate::error::AppError::IoError(format!(
                            "Cannot open verified staging file '{}': {error}",
                            staging_file.path().display()
                        ))
                    })?;
                    ByteStream::read_from()
                        .file(tokio::fs::File::from_std(reopened))
                        .length(Length::Exact(file_size))
                        .buffer_size(if rate == 0 { 1024 * 1024 } else { 16 * 1024 })
                        .build()
                        .await
                        .map_err(|error| crate::error::AppError::IoError(error.to_string()))
                } else {
                    file_body(&job.local_path, rate)
                        .await
                        .map_err(|error| crate::error::AppError::IoError(error.to_string()))
                }
            };
            let body = open_whole_body().await?;
            let body =
                crate::transfer::speed::track_limited(body, job.progress.clone(), offset, rate);
            let timeout = upload_timeout_for(file_size, rate);
            let mut request = client
                .put_object()
                .bucket(&job.bucket)
                .key(&job.key)
                .content_type(content_type)
                .set_if_none_match(expected_etag.is_none().then(|| "*".into()))
                .set_if_match(expected_etag.map(str::to_owned))
                .body(body);
            if let Some(attributes) = &attributes {
                request = crate::transfer::sync::apply_put(request, attributes);
            }
            let sync_metadata = job.sync_source.as_ref().map(|source| {
                crate::transfer::sync_state::with_hash(
                    attributes.and_then(|a| a.head.metadata.as_ref()),
                    &source.sha256,
                )
            });
            if let Some(metadata) = &sync_metadata {
                request = request.set_metadata(Some(metadata.clone()));
            }
            let without_acl = if let Some(attributes) = &attributes {
                let body = open_whole_body().await?;
                let request = client
                    .put_object()
                    .bucket(&job.bucket)
                    .key(&job.key)
                    .set_if_match(expected_etag.map(str::to_owned))
                    .set_if_none_match(expected_etag.is_none().then(|| "*".into()))
                    .body(crate::transfer::speed::track_limited(
                        body,
                        job.progress.clone(),
                        offset,
                        job.bandwidth_limit.unwrap_or(0),
                    ));
                Some(
                    // Only a sync upload replaces the metadata; anything
                    // else keeps what `apply_put` carried over.
                    match &sync_metadata {
                        Some(metadata) => crate::transfer::sync::apply_put(request, attributes)
                            .set_metadata(Some(metadata.clone())),
                        None => crate::transfer::sync::apply_put(request, attributes),
                    }
                    .set_grant_full_control(None)
                    .set_grant_read(None)
                    .set_grant_read_acp(None)
                    .set_grant_write_acp(None),
                )
            } else {
                None
            };
            let send = async {
                let result = request.send().await;
                if result
                    .as_ref()
                    .err()
                    .is_some_and(crate::transfer::sync::rejects_acl_grants)
                    && attributes.as_ref().is_some_and(|a| a.acl.is_some())
                {
                    // Explicit bucket-owner-enforced rejection: retry without ACL grants,
                    // preserving the same If-Match and every other object attribute.
                    without_acl
                        .expect("replacement attributes were checked")
                        .send()
                        .await
                } else {
                    result
                }
            };
            match tokio::time::timeout(timeout, send).await {
                Ok(Ok(output)) => self.record_result_etag(&job.id, output.e_tag()).await,
                Ok(Err(error)) => {
                    return Err(crate::error::AppError::S3Error(format!(
                        "Single-part upload failed for s3://{}/{}: {}",
                        job.bucket,
                        job.key,
                        DisplayErrorContext(&error)
                    )));
                }
                Err(_) => {
                    return Err(crate::error::AppError::S3Error(format!(
                        "Single-part upload timed out after {}s for s3://{}/{} with no response from S3 \
                         (check the endpoint, region, network/proxy, and TLS configuration)",
                        timeout.as_secs(),
                        job.bucket,
                        job.key
                    )));
                }
            }
            self.update_job_progress(&job.id, offset + file_size).await;
            return Ok(());
        }

        if file_size >= MULTIPART_UPLOAD_THRESHOLD && job.restore_guard.is_none() {
            // Early advisory HEAD avoids uploading gigabytes only to hit a
            // destination conflict at CompleteMultipartUpload; the final
            // CompleteMultipartUpload still enforces conditional headers.
            crate::s3::guard::preflight_before_large_write(
                client,
                &job.bucket,
                &job.key,
                expected_etag,
            )
            .await?;
        }

        self.multipart_upload_file(client, job, content_type, file_size, attributes, staged)
            .await
    }

    pub(super) async fn multipart_upload_file(
        &self,
        client: &Client,
        job: &TransferJob,
        content_type: &str,
        file_size: u64,
        attributes: Option<&crate::transfer::sync::Attributes>,
        staged: Option<Arc<crate::transfer::staging::StagingFile>>,
    ) -> crate::error::Result<()> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PartErrorKind {
            Definitive,
            TransientOrStopped,
        }
        enum PartOutcome {
            Done(crate::transfer::resume::DonePart),
            Failed {
                part_number: i32,
                kind: PartErrorKind,
                error: crate::error::AppError,
            },
        }
        fn is_definitive_status(status: Option<u16>) -> bool {
            status.is_some_and(|code| code < 500 && code != 408 && code != 429)
        }

        self.ensure_multipart_job_active(&job.id).await?;
        let plan = plan_multipart_upload(file_size)?;
        // supaS3: go on with the parts an earlier attempt kept, while the
        // file is unchanged and the service still has them.
        let started_as = match &staged {
            Some(staging_file) => crate::fsutil::FileIdentity::of_file(staging_file.as_file()).ok(),
            None => crate::fsutil::FileIdentity::of(std::path::Path::new(&job.local_path)).ok(),
        };
        let resumed = self.resumed_upload(client, job, started_as).await?;
        let plan = match &resumed {
            Some(kept) => crate::transfer::resume::plan_of(file_size, kept.part_size),
            None => plan,
        };
        let _pending_create = if resumed.is_none() {
            Some(
                self.upload_registry
                    .begin_create(&job.profile_id, &job.bucket, &job.key),
            )
        } else {
            None
        };
        let upload_id = match &resumed {
            Some(kept) => kept.upload_id.clone(),
            None => {
                let mut create_request = client
                    .create_multipart_upload()
                    .bucket(&job.bucket)
                    .key(&job.key)
                    .content_type(content_type);
                if let Some(attributes) = attributes {
                    create_request =
                        crate::transfer::sync::apply_multipart(create_request, attributes);
                }
                if let Some(source) = &job.sync_source {
                    create_request =
                        create_request.set_metadata(Some(crate::transfer::sync_state::with_hash(
                            attributes.and_then(|a| a.head.metadata.as_ref()),
                            &source.sha256,
                        )));
                }
                let create_send = async {
                    let result = create_request.clone().send().await;
                    if result
                        .as_ref()
                        .err()
                        .is_some_and(crate::transfer::sync::rejects_acl_grants)
                        && attributes.is_some_and(|a| a.acl.is_some())
                    {
                        create_request
                            .set_grant_full_control(None)
                            .set_grant_read(None)
                            .set_grant_read_acp(None)
                            .set_grant_write_acp(None)
                            .send()
                            .await
                    } else {
                        result
                    }
                };
                let created = match tokio::time::timeout(METADATA_REQUEST_TIMEOUT, create_send)
                    .await
                {
                    Ok(Ok(output)) => output,
                    Ok(Err(error)) => {
                        return Err(crate::error::AppError::S3Error(format!(
                            "Could not start multipart upload for s3://{}/{}: {}",
                            job.bucket,
                            job.key,
                            DisplayErrorContext(&error)
                        )));
                    }
                    Err(_) => {
                        return Err(crate::error::AppError::S3Error(format!(
                    "Starting multipart upload timed out after {}s for s3://{}/{} with no response from S3 \
                     (check the endpoint, region, network/proxy, and TLS configuration)",
                    METADATA_REQUEST_TIMEOUT.as_secs(),
                    job.bucket,
                    job.key
                )));
                    }
                };
                let upload_id = created
                    .upload_id()
                    .ok_or_else(|| {
                        crate::error::AppError::S3Error(format!(
                            "S3 did not return an upload ID for s3://{}/{}",
                            job.bucket, job.key
                        ))
                    })?
                    .to_string();
                // Persist the newly created upload ID right away for resumable
                // jobs so a crash before part 1 completes can still clean it up.
                if let Some(file_identity) = started_as {
                    self.checkpoint_upload(
                        &job.id,
                        crate::transfer::resume::UploadResume {
                            upload_id: upload_id.clone(),
                            part_size: plan.part_size,
                            file: file_identity,
                            parts: Vec::new(),
                        },
                        true,
                    )
                    .await;
                }
                upload_id
            }
        };
        let mut guard = MultipartUploadGuard::with_tracking(
            client.clone(),
            &job.bucket,
            &job.key,
            upload_id,
            &self.upload_registry,
            &job.profile_id,
            Some(job.id.clone()),
        );
        drop(_pending_create);
        let kept_parts = resumed.map(|kept| kept.parts).unwrap_or_default();
        let mut completed_map: std::collections::BTreeMap<i32, crate::transfer::resume::DonePart> =
            kept_parts
                .iter()
                .map(|part| (part.number, part.clone()))
                .collect();
        let kept_numbers: std::collections::HashSet<i32> =
            kept_parts.iter().map(|part| part.number).collect();
        let mut had_definitive_error = false;
        let mut had_transient_error = false;

        let upload_result: crate::error::Result<()> = async {
            self.ensure_multipart_job_active(&job.id).await?;
            let offset = if job.phase.is_some() {
                0
            } else {
                job.remote_source
                    .as_ref()
                    .filter(|s| job.total_bytes == s.size.saturating_mul(2))
                    .map_or(0, |s| s.size)
            };
            let mut uploaded_bytes: u64 = completed_map.values().map(|part| part.length).sum();
            {
                let mut progress = job.progress.lock().unwrap();
                progress.reset_concurrent(offset, uploaded_bytes);
            }
            if uploaded_bytes > 0 {
                self.update_job_progress(&job.id, offset + uploaded_bytes)
                    .await;
            }

            let mut remaining: VecDeque<crate::s3::MultipartPart> = plan
                .parts
                .iter()
                .copied()
                .filter(|part| !kept_numbers.contains(&part.number))
                .collect();
            let rate = job.bandwidth_limit.unwrap_or(0);
            let limiter = (rate > 0).then(|| Arc::new(crate::transfer::speed::SharedRateLimiter::new(rate)));
            let total_parts = plan.parts.len();
            let mut in_flight: tokio::task::JoinSet<PartOutcome> = tokio::task::JoinSet::new();
            let mut stop_spawning = false;
            let mut first_error: Option<crate::error::AppError> = None;

            while (!stop_spawning && !remaining.is_empty()) || !in_flight.is_empty() {
                while !stop_spawning
                    && in_flight.len() < MULTIPART_PART_CONCURRENCY
                    && !remaining.is_empty()
                {
                    if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
                        stop_spawning = true;
                        first_error.get_or_insert(err);
                        break;
                    }
                    let slot = self.acquire_part_slot().await;
                    if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
                        drop(slot);
                        stop_spawning = true;
                        first_error.get_or_insert(err);
                        break;
                    }
                    let part = remaining.pop_front().unwrap();
                    let client = client.clone();
                    let bucket = job.bucket.clone();
                    let key = job.key.clone();
                    let local_path = job.local_path.clone();
                    let staged_clone = staged.clone();
                    let upload_id = guard.upload_id().to_string();
                    let progress = job.progress.clone();
                    let limiter = limiter.clone();
                    let part_timeout = upload_timeout_for(part.length, rate);
                    let buffer_size = if rate == 0 { 1024 * 1024 } else { 16 * 1024 };

                    in_flight.spawn(async move {
                        let _slot = slot;
                        let body = if let Some(staging_file) = staged_clone {
                            let reopened = match staging_file.reopen_read_only() {
                                Ok(file) => file,
                                Err(error) => {
                                    return PartOutcome::Failed {
                                        part_number: part.number,
                                        kind: PartErrorKind::Definitive,
                                        error: crate::error::AppError::IoError(format!(
                                            "Could not open verified staging file for part {}: {error}",
                                            part.number
                                        )),
                                    };
                                }
                            };
                            match ByteStream::read_from()
                                .file(tokio::fs::File::from_std(reopened))
                                .offset(part.offset)
                                .length(Length::Exact(part.length))
                                .buffer_size(buffer_size)
                                .build()
                                .await
                            {
                                Ok(body) => body,
                                Err(error) => {
                                    return PartOutcome::Failed {
                                        part_number: part.number,
                                        kind: PartErrorKind::Definitive,
                                        error: crate::error::AppError::IoError(format!(
                                            "Could not read part {} from verified staging file: {error}",
                                            part.number
                                        )),
                                    };
                                }
                            }
                        } else {
                            match ByteStream::read_from()
                                .path(&local_path)
                                .offset(part.offset)
                                .length(Length::Exact(part.length))
                                .buffer_size(buffer_size)
                                .build()
                                .await
                            {
                                Ok(body) => body,
                                Err(error) => {
                                    return PartOutcome::Failed {
                                        part_number: part.number,
                                        kind: PartErrorKind::Definitive,
                                        error: crate::error::AppError::IoError(format!(
                                            "Could not read part {} from '{}': {error}",
                                            part.number, local_path
                                        )),
                                    };
                                }
                            }
                        };
                        let body = crate::transfer::speed::track_part_limited(
                            body,
                            progress.clone(),
                            part.number,
                            limiter,
                        );
                        let part_send = client
                            .upload_part()
                            .bucket(&bucket)
                            .key(&key)
                            .upload_id(&upload_id)
                            .part_number(part.number)
                            .content_length(part.length as i64)
                            .body(body)
                            .send();
                        match tokio::time::timeout(part_timeout, part_send).await {
                            Ok(Ok(output)) => match output.e_tag() {
                                Some(e_tag) => PartOutcome::Done(crate::transfer::resume::DonePart {
                                    number: part.number,
                                    etag: e_tag.to_string(),
                                    length: part.length,
                                }),
                                None => PartOutcome::Failed {
                                    part_number: part.number,
                                    kind: PartErrorKind::Definitive,
                                    error: crate::error::AppError::S3Error(format!(
                                        "S3 did not return an ETag for multipart part {} of s3://{}/{}",
                                        part.number, bucket, key
                                    )),
                                },
                            },
                            Ok(Err(error)) => {
                                let status = error.raw_response().map(|raw| raw.status().as_u16());
                                let cancelled = progress.lock().unwrap().cancelled;
                                let kind = if !cancelled && is_definitive_status(status) {
                                    PartErrorKind::Definitive
                                } else {
                                    PartErrorKind::TransientOrStopped
                                };
                                PartOutcome::Failed {
                                    part_number: part.number,
                                    kind,
                                    error: crate::error::AppError::S3Error(format!(
                                        "Multipart upload failed at part {} of {} for s3://{}/{}: {}",
                                        part.number,
                                        total_parts,
                                        bucket,
                                        key,
                                        DisplayErrorContext(&error)
                                    )),
                                }
                            }
                            Err(_) => PartOutcome::Failed {
                                part_number: part.number,
                                kind: PartErrorKind::TransientOrStopped,
                                error: crate::error::AppError::S3Error(format!(
                                    "Multipart upload timed out after {}s at part {} of {} for s3://{}/{} with no \
                                     response from S3 (check the endpoint, region, network/proxy, and TLS configuration)",
                                    part_timeout.as_secs(),
                                    part.number,
                                    total_parts,
                                    bucket,
                                    key
                                )),
                            },
                        }
                    });
                }

                let Some(joined) = in_flight.join_next().await else {
                    break;
                };
                match joined {
                    Ok(PartOutcome::Done(done)) => {
                        {
                            let mut progress = job.progress.lock().unwrap();
                            progress.confirm_part(done.number, done.length);
                        }
                        uploaded_bytes = uploaded_bytes.saturating_add(done.length);
                        completed_map.insert(done.number, done);
                        if !stop_spawning {
                            if let Some(file_identity) = started_as {
                                self.checkpoint_upload(
                                    &job.id,
                                    crate::transfer::resume::UploadResume {
                                        upload_id: guard.upload_id().to_string(),
                                        part_size: plan.part_size,
                                        file: file_identity,
                                        parts: completed_map.values().cloned().collect(),
                                    },
                                    false,
                                )
                                .await;
                            }
                            let current_pos = job.progress.lock().unwrap().position;
                            self.update_job_progress(&job.id, current_pos).await;
                        }
                    }
                    Ok(PartOutcome::Failed {
                        part_number,
                        kind,
                        error,
                    }) => {
                        job.progress.lock().unwrap().clear_part(part_number);
                        match kind {
                            PartErrorKind::Definitive => had_definitive_error = true,
                            PartErrorKind::TransientOrStopped => had_transient_error = true,
                        }
                        if !stop_spawning {
                            stop_spawning = true;
                            job.progress.lock().unwrap().cancelled = true;
                        }
                        first_error.get_or_insert(error);
                    }
                    Err(join_error) => {
                        had_transient_error = true;
                        if !stop_spawning {
                            stop_spawning = true;
                            job.progress.lock().unwrap().cancelled = true;
                        }
                        first_error.get_or_insert(crate::error::AppError::S3Error(format!(
                            "Multipart part task failed unexpectedly: {join_error}"
                        )));
                    }
                }
            }

            if let Some(error) = first_error {
                return Err(error);
            }

            self.ensure_multipart_job_active(&job.id).await?;
            let completed_parts: Vec<CompletedPart> = completed_map
                .values()
                .map(|part| {
                    CompletedPart::builder()
                        .part_number(part.number)
                        .e_tag(&part.etag)
                        .build()
                })
                .collect();
            let completed_upload = CompletedMultipartUpload::builder()
                .set_parts(Some(completed_parts))
                .build();
            if let Some(guard) = &job.restore_guard {
                crate::s3::versions::validate_restore(client, &job.bucket, &job.key, guard).await?;
                self.ensure_multipart_job_active(&job.id).await?;
            }
            crate::s3::guard::before_write(
                client,
                &job.bucket,
                &job.key,
                job.destination_etag(),
                crate::s3::guard::Operation::CompleteMultipart,
            )
            .await?;
            let complete_send = client
                .complete_multipart_upload()
                .set_if_none_match(job.destination_etag().is_none().then(|| "*".into()))
                .set_if_match(job.destination_etag().map(str::to_owned))
                .bucket(&job.bucket)
                .key(&job.key)
                .upload_id(guard.upload_id())
                .multipart_upload(completed_upload)
                .send();
            match tokio::time::timeout(METADATA_REQUEST_TIMEOUT, complete_send).await {
                Ok(Ok(output)) => {
                    self.record_result_etag(&job.id, output.e_tag()).await;
                    let mut jobs = self.jobs.write().await;
                    if let Some(current) = jobs.get_mut(&job.id) {
                        if current.resume.take().is_some() {
                            self.mark_journal_dirty();
                        }
                    }
                }
                Ok(Err(error)) => {
                    let status = error.raw_response().map(|raw| raw.status().as_u16());
                    if is_definitive_status(status) {
                        had_definitive_error = true;
                    } else {
                        had_transient_error = true;
                    }
                    return Err(crate::error::AppError::S3Error(format!(
                        "Could not complete multipart upload for s3://{}/{}: {}",
                        job.bucket,
                        job.key,
                        DisplayErrorContext(&error)
                    )));
                }
                Err(_) => {
                    had_transient_error = true;
                    return Err(crate::error::AppError::S3Error(format!(
                        "Completing multipart upload timed out after {}s for s3://{}/{} with no response from S3 \
                         (check the endpoint, region, network/proxy, and TLS configuration)",
                        METADATA_REQUEST_TIMEOUT.as_secs(),
                        job.bucket,
                        job.key
                    )));
                }
            }

            Ok(())
        }
        .await;

        if let Err(error) = upload_result {
            // supaS3: paused, or cut off while sending parts (without any
            // definitive refusal): keep all confirmed parts for the next try.
            let sent: Vec<crate::transfer::resume::DonePart> =
                completed_map.into_values().collect();
            let kept = crate::transfer::resume::UploadResume {
                upload_id: guard.upload_id().to_string(),
                part_size: plan.part_size,
                file: started_as.unwrap_or(crate::fsutil::FileIdentity {
                    size: 0,
                    modified_nanos: 0,
                    changed_nanos: 0,
                    volume: 0,
                    index: 0,
                }),
                parts: sent,
            };
            if !had_definitive_error
                && self
                    .keep_upload(job, started_as, had_transient_error, kept)
                    .await
            {
                guard.disarm();
                return Err(error);
            }
            self.clear_resume(&job.id).await;
            if let Err(abort_error) = guard.abort().await {
                log::error!("{}", abort_error);
            }
            return Err(error);
        }

        guard.disarm();
        Ok(())
    }
}
