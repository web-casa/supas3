// SPDX-License-Identifier: AGPL-3.0-or-later
//! Streaming cross-connection copy: forwards objects from source to destination
//! in bounded in-memory parts under a global 64 MiB memory budget, falling back
//! cleanly to the configured staging directory when required (very large parts,
//! source ignoring `Range`, or services without conditional ranged reads).

use super::{
    upload_timeout_for, TransferManager, METADATA_REQUEST_TIMEOUT, MULTIPART_PART_CONCURRENCY,
    STREAMING_MAX_PART_SIZE,
};
use crate::error::{AppError, Result};
use crate::s3::{plan_multipart_upload, MultipartPart, MultipartUploadGuard};
use crate::transfer::remote::RemoteSource;
use crate::transfer::resume::{is_strong_etag, matches_range, next_chunk_cancellable, DonePart};
use crate::transfer::speed::{track_limited, track_part_limited, SharedRateLimiter};
use crate::transfer::sync::Attributes;
use crate::transfer::TransferJob;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::operation::get_object::GetObjectOutput;
use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use aws_sdk_s3::Client;
use bytes::{Bytes, BytesMut};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit};

const STREAM_WORKER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded grace window to capture the `upload_id` of an already-dispatched
/// `CreateMultipartUpload` request when cancellation arrives mid-flight, so we
/// can immediately abort it instead of orphaning an unknown server-side upload.
const CREATE_MPU_CANCEL_GRACE: Duration = Duration::from_secs(5);

pub(super) enum StreamCopyOutcome {
    Completed,
    /// Fallback to staged copy; optionally carries an already-open `200 OK`
    /// full-body response from a source that ignored `Range`.
    FallbackToStaging(Option<Box<GetObjectOutput>>),
}

/// Extracts portable content metadata from a source `GetObjectOutput`,
/// stripping provider-specific internal metadata (e.g. IDrive e2 headers) and
/// omitting source encryption/ACL/storage-class headers.
pub(super) fn portable_attributes_from_get(output: &GetObjectOutput) -> Attributes {
    let head = HeadObjectOutput::builder()
        .set_content_type(output.content_type.clone())
        .set_cache_control(output.cache_control.clone())
        .set_content_disposition(output.content_disposition.clone())
        .set_content_encoding(output.content_encoding.clone())
        .set_content_language(output.content_language.clone())
        .set_metadata(crate::s3::guard::without_e2_metadata(
            output.metadata.clone(),
        ))
        .build();
    Attributes {
        head,
        acl: None,
        tags: None,
    }
}

/// Overlays restored historical content metadata onto the destination's current
/// ACL, tags, storage class, and SSE attributes when performing a version restore.
pub(super) async fn merge_restore_attributes(
    destination_client: &Client,
    job: &TransferJob,
    mut attributes: Attributes,
) -> Result<Attributes> {
    if let Some(guard) = &job.restore_guard {
        if let Some(etag) = &guard.current_etag {
            let mut current =
                crate::transfer::sync::attributes(destination_client, &job.bucket, &job.key, etag)
                    .await?;
            if current.head.version_id() != Some(guard.current_version.as_str()) {
                return Err(AppError::S3Error(
                    "Current version changed. Refresh history and confirm again.".into(),
                ));
            }
            current.head.content_type = attributes.head.content_type;
            current.head.cache_control = attributes.head.cache_control;
            current.head.content_disposition = attributes.head.content_disposition;
            current.head.content_encoding = attributes.head.content_encoding;
            current.head.content_language = attributes.head.content_language;
            current.head.metadata = attributes.head.metadata;
            attributes = current;
        }
    }
    Ok(attributes)
}

fn budget_permits_for(bytes: u64) -> Result<u32> {
    let kib = bytes.div_ceil(1024).max(1);
    u32::try_from(kib).map_err(|_| {
        AppError::ConfigError("Streaming buffer size exceeds memory budget range.".into())
    })
}

async fn await_or_stop<T>(
    job: &TransferJob,
    local_stop: Option<(&AtomicBool, &Notify)>,
    future: impl std::future::Future<Output = T>,
) -> Result<T> {
    let job_notified = job.cancel_notify.notified();
    tokio::pin!(job_notified);
    job_notified.as_mut().enable();
    if job.progress.lock().unwrap().cancelled {
        return Err(AppError::ConfigError("Transfer cancelled".into()));
    }
    if let Some((flag, notify)) = local_stop {
        let local_notified = notify.notified();
        tokio::pin!(local_notified);
        local_notified.as_mut().enable();
        if flag.load(Ordering::Acquire) {
            return Err(AppError::ConfigError("Transfer cancelled".into()));
        }
        tokio::select! {
            biased;
            _ = job_notified => Err(AppError::ConfigError("Transfer cancelled".into())),
            _ = local_notified => Err(AppError::ConfigError("Transfer cancelled".into())),
            res = future => Ok(res),
        }
    } else {
        tokio::select! {
            biased;
            _ = job_notified => Err(AppError::ConfigError("Transfer cancelled".into())),
            res = future => Ok(res),
        }
    }
}

async fn acquire_memory_budget(
    budget: &Arc<tokio::sync::Semaphore>,
    bytes: u64,
    job: &TransferJob,
    local_stop: Option<(&AtomicBool, &Notify)>,
) -> Result<OwnedSemaphorePermit> {
    let permits = budget_permits_for(bytes)?;
    await_or_stop(job, local_stop, budget.clone().acquire_many_owned(permits))
        .await?
        .map_err(|_| AppError::ConfigError("Streaming memory budget closed".into()))
}

async fn read_exact_stream_into_bytes(
    mut body: ByteStream,
    expected_len: u64,
    job: &TransferJob,
    local_stop: Option<(&AtomicBool, &Notify)>,
    limiter: Option<&SharedRateLimiter>,
) -> Result<Bytes> {
    let capacity = usize::try_from(expected_len)
        .map_err(|_| AppError::ConfigError("Part size exceeds addressable memory".into()))?;
    let mut buf = BytesMut::with_capacity(capacity);
    let mut read = 0u64;
    loop {
        if let Some((flag, _)) = local_stop {
            if flag.load(Ordering::Acquire) {
                return Err(AppError::ConfigError("Transfer cancelled".into()));
            }
        }
        let chunk = match local_stop {
            Some((flag, notify)) => {
                let local_notified = notify.notified();
                tokio::pin!(local_notified);
                local_notified.as_mut().enable();
                if flag.load(Ordering::Acquire) {
                    return Err(AppError::ConfigError("Transfer cancelled".into()));
                }
                tokio::select! {
                    biased;
                    _ = local_notified => {
                        return Err(AppError::ConfigError("Transfer cancelled".into()));
                    }
                    step = next_chunk_cancellable(
                        &mut body,
                        &job.progress,
                        &job.cancel_notify,
                        METADATA_REQUEST_TIMEOUT,
                    ) => step?,
                }
            }
            None => {
                next_chunk_cancellable(
                    &mut body,
                    &job.progress,
                    &job.cancel_notify,
                    METADATA_REQUEST_TIMEOUT,
                )
                .await?
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        read = read
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| AppError::S3Error("Source length overflow".into()))?;
        if read > expected_len {
            return Err(AppError::S3Error(
                "Source exceeded its declared part size.".into(),
            ));
        }
        if let Some(limiter) = limiter {
            for slice in chunk.chunks(16 * 1024) {
                if let Some(deadline) = limiter.reserve(slice.len() as u64) {
                    await_or_stop(job, local_stop, tokio::time::sleep_until(deadline)).await?;
                }
            }
        }
        buf.extend_from_slice(&chunk);
    }
    if read != expected_len {
        return Err(AppError::S3Error(
            "Source download was incomplete; nothing was uploaded.".into(),
        ));
    }
    Ok(buf.freeze())
}

enum StreamPartOutcome {
    Done(DonePart),
    RangeIgnored,
    Failed { part_number: i32, error: AppError },
}

impl TransferManager {
    /// Attempts to copy a remote object directly from `source_client` to
    /// `destination_client` via bounded in-memory streaming. Returns
    /// `FallbackToStaging` if the object must be staged on disk instead.
    pub(super) async fn try_stream_remote_copy(
        &self,
        source_client: &Client,
        destination_client: &Client,
        source: &RemoteSource,
        job: &TransferJob,
    ) -> Result<StreamCopyOutcome> {
        self.ensure_multipart_job_active(&job.id).await?;
        let single_max = self.streaming_single_put_max();

        if source.size <= single_max {
            self.stream_single_put(source_client, destination_client, source, job)
                .await?;
            return Ok(StreamCopyOutcome::Completed);
        }

        // Multi-part streaming requires a strong ETag and either an explicit
        // version_id or a source that enforces conditional ranged GetObject.
        if !is_strong_etag(&source.etag)
            || (source.version_id.is_none()
                && !crate::s3::guard::enforces_conditional_get(source_client))
        {
            return Ok(StreamCopyOutcome::FallbackToStaging(None));
        }

        let plan = plan_multipart_upload(source.size)?;
        if plan.part_size > STREAMING_MAX_PART_SIZE {
            log::info!(
                "Object s3://{}/{} requires {} parts (> 32 MiB streaming cap); falling back to staging directory",
                source.bucket,
                source.key,
                crate::s3::format_size(plan.part_size)
            );
            return Ok(StreamCopyOutcome::FallbackToStaging(None));
        }
        if plan.parts.len() < 2 {
            // Single part larger than single_max (can only happen with test overrides).
            return Ok(StreamCopyOutcome::FallbackToStaging(None));
        }

        self.stream_multipart_copy(source_client, destination_client, source, job, plan)
            .await
    }

    async fn stream_single_put(
        &self,
        source_client: &Client,
        destination_client: &Client,
        source: &RemoteSource,
        job: &TransferJob,
    ) -> Result<()> {
        let _mem_permit =
            acquire_memory_budget(&self.streaming_mem_budget, source.size, job, None).await?;
        self.ensure_multipart_job_active(&job.id).await?;
        if job.total_bytes != source.size {
            self.update_job_total_size(&job.id, source.size).await;
        }

        let output = await_or_stop(
            job,
            None,
            tokio::time::timeout(
                METADATA_REQUEST_TIMEOUT,
                source_client
                    .get_object()
                    .bucket(&source.bucket)
                    .key(&source.key)
                    .set_version_id(source.version_id.clone())
                    .if_match(&source.etag)
                    .send(),
            ),
        )
        .await?
        .map_err(|_| AppError::S3Error("Reading the source timed out.".into()))?
        .map_err(|error| {
            crate::commands::operations::classify_archive_read_error(&error).unwrap_or_else(|| {
                AppError::S3Error(format!(
                    "Cannot read source object: {}",
                    DisplayErrorContext(&error)
                ))
            })
        })?;

        if !output
            .e_tag()
            .is_some_and(|etag| crate::s3::same_etag(etag, &source.etag))
            || output.content_length() != Some(source.size as i64)
            || source
                .version_id
                .as_ref()
                .is_some_and(|v| output.version_id() != Some(v.as_str()))
        {
            return Err(AppError::S3Error(
                "Source changed since the copy was queued. Copy again.".into(),
            ));
        }

        let attributes = portable_attributes_from_get(&output);
        let rate = job.bandwidth_limit.unwrap_or(0);
        let read_limiter = (rate > 0).then(|| SharedRateLimiter::new(rate));
        let payload = read_exact_stream_into_bytes(
            output.body,
            source.size,
            job,
            None,
            read_limiter.as_ref(),
        )
        .await?;
        self.ensure_multipart_job_active(&job.id).await?;

        let attributes = merge_restore_attributes(destination_client, job, attributes).await?;
        if let Some(guard) = &job.restore_guard {
            crate::s3::versions::validate_restore(destination_client, &job.bucket, &job.key, guard)
                .await?;
            self.ensure_multipart_job_active(&job.id).await?;
        }

        let expected_etag = job.destination_etag();
        crate::s3::guard::before_write(
            destination_client,
            &job.bucket,
            &job.key,
            expected_etag,
            crate::s3::guard::Operation::Put,
        )
        .await?;

        let build_put = |include_acl: bool| {
            let body = track_limited(
                ByteStream::from(payload.clone()),
                job.progress.clone(),
                0,
                rate,
            );
            let request = destination_client
                .put_object()
                .bucket(&job.bucket)
                .key(&job.key)
                .content_type("application/octet-stream")
                .set_if_none_match(expected_etag.is_none().then(|| "*".into()))
                .set_if_match(expected_etag.map(str::to_owned))
                .body(body);
            let request = crate::transfer::sync::apply_put(request, &attributes);
            if include_acl {
                request
            } else {
                request
                    .set_grant_full_control(None)
                    .set_grant_read(None)
                    .set_grant_read_acp(None)
                    .set_grant_write_acp(None)
            }
        };

        let timeout = upload_timeout_for(source.size, rate);
        let send = async {
            let result = build_put(true).send().await;
            if result
                .as_ref()
                .err()
                .is_some_and(crate::transfer::sync::rejects_acl_grants)
                && attributes.acl.is_some()
            {
                build_put(false).send().await
            } else {
                result
            }
        };

        match await_or_stop(job, None, tokio::time::timeout(timeout, send)).await? {
            Ok(Ok(output)) => self.record_result_etag(&job.id, output.e_tag()).await,
            Ok(Err(error)) => {
                return Err(AppError::S3Error(format!(
                    "Streaming cross-connection copy failed for s3://{}/{}: {}",
                    job.bucket,
                    job.key,
                    DisplayErrorContext(&error)
                )));
            }
            Err(_) => {
                return Err(AppError::S3Error(format!(
                    "Streaming cross-connection copy timed out after {}s for s3://{}/{}",
                    timeout.as_secs(),
                    job.bucket,
                    job.key
                )));
            }
        }
        self.update_job_progress(&job.id, source.size).await;
        Ok(())
    }

    async fn stream_multipart_copy(
        &self,
        source_client: &Client,
        destination_client: &Client,
        source: &RemoteSource,
        job: &TransferJob,
        plan: crate::s3::MultipartPlan,
    ) -> Result<StreamCopyOutcome> {
        let rate = job.bandwidth_limit.unwrap_or(0);
        let limiter = (rate > 0).then(|| Arc::new(SharedRateLimiter::new(rate)));

        // 1. Fetch Part 1 BEFORE creating the destination MPU. This extracts
        //    portable source metadata and detects sources that ignore `Range`
        //    (returning 200 OK) with zero orphan multipart uploads created.
        let part1 = plan.parts[0];
        let part1_permit =
            acquire_memory_budget(&self.streaming_mem_budget, part1.length, job, None).await?;
        self.ensure_multipart_job_active(&job.id).await?;

        let end1 = part1.offset + part1.length - 1;
        let part1_output = await_or_stop(
            job,
            None,
            tokio::time::timeout(
                METADATA_REQUEST_TIMEOUT,
                source_client
                    .get_object()
                    .bucket(&source.bucket)
                    .key(&source.key)
                    .set_version_id(source.version_id.clone())
                    .range(format!("bytes={}-{end1}", part1.offset))
                    .if_match(&source.etag)
                    .send(),
            ),
        )
        .await?
        .map_err(|_| AppError::S3Error("Reading the source timed out.".into()))?
        .map_err(|error| {
            crate::commands::operations::classify_archive_read_error(&error).unwrap_or_else(|| {
                AppError::S3Error(format!(
                    "Cannot read source object: {}",
                    DisplayErrorContext(&error)
                ))
            })
        })?;

        if source
            .version_id
            .as_ref()
            .is_some_and(|v| part1_output.version_id() != Some(v.as_str()))
        {
            return Err(AppError::S3Error(
                "Source changed since the copy was queued. Copy again.".into(),
            ));
        }

        if !matches_range(
            part1_output.content_range(),
            part1_output.e_tag(),
            &source.etag,
            part1.offset,
            end1,
            source.size,
        ) {
            let full_ok = part1_output.content_range().is_none()
                && part1_output.content_length() == Some(source.size as i64)
                && part1_output
                    .e_tag()
                    .is_some_and(|e| crate::s3::same_etag(e, &source.etag));
            drop(part1_permit);
            if full_ok {
                log::info!(
                    "Source ignored Range header for s3://{}/{}; falling back to staging directory",
                    source.bucket,
                    source.key
                );
                return Ok(StreamCopyOutcome::FallbackToStaging(Some(Box::new(
                    part1_output,
                ))));
            }
            return Err(AppError::S3Error(
                "Source changed or returned an invalid byte range. Copy again.".into(),
            ));
        }

        let attributes = portable_attributes_from_get(&part1_output);
        let part1_bytes = read_exact_stream_into_bytes(
            part1_output.body,
            part1.length,
            job,
            None,
            limiter.as_deref(),
        )
        .await?;
        self.ensure_multipart_job_active(&job.id).await?;

        let attributes = merge_restore_attributes(destination_client, job, attributes).await?;

        // 2. Create destination multipart upload guarded immediately by
        //    `MultipartUploadGuard`. Check cancellation before dispatching, and
        //    if cancellation arrives while the request is already in flight,
        //    wait briefly to observe any server-created `upload_id` and abort it.
        self.ensure_multipart_job_active(&job.id).await?;
        let _pending_create =
            self.upload_registry
                .begin_create(&job.profile_id, &job.bucket, &job.key);
        let create_build = |include_acl: bool| {
            let req = crate::transfer::sync::apply_multipart(
                destination_client
                    .create_multipart_upload()
                    .bucket(&job.bucket)
                    .key(&job.key)
                    .content_type("application/octet-stream"),
                &attributes,
            );
            if include_acl {
                req
            } else {
                req.set_grant_full_control(None)
                    .set_grant_read(None)
                    .set_grant_read_acp(None)
                    .set_grant_write_acp(None)
            }
        };
        let create_fut = tokio::time::timeout(METADATA_REQUEST_TIMEOUT, async {
            let res = create_build(true).send().await;
            if res
                .as_ref()
                .err()
                .is_some_and(crate::transfer::sync::rejects_acl_grants)
                && attributes.acl.is_some()
            {
                create_build(false).send().await
            } else {
                res
            }
        });
        tokio::pin!(create_fut);
        let cancel_notified = job.cancel_notify.notified();
        tokio::pin!(cancel_notified);
        cancel_notified.as_mut().enable();
        let created = if job.progress.lock().unwrap().cancelled {
            return Err(AppError::ConfigError("Transfer cancelled".into()));
        } else {
            tokio::select! {
                biased;
                _ = cancel_notified => {
                    // Request is already in flight: allow a bounded cleanup
                    // window to capture and immediately abort any created MPU.
                    // If the network itself stalls past this grace window,
                    // creation remains ambiguous and relies on bucket lifecycle.
                    if let Ok(Ok(Ok(created))) =
                        tokio::time::timeout(CREATE_MPU_CANCEL_GRACE, &mut create_fut).await
                    {
                        if let Some(upload_id) = created.upload_id() {
                            let mut cleanup_guard = MultipartUploadGuard::new(
                                destination_client.clone(),
                                &job.bucket,
                                &job.key,
                                upload_id.to_string(),
                            );
                            let _ = cleanup_guard.abort().await;
                        }
                    }
                    return Err(AppError::ConfigError("Transfer cancelled".into()));
                }
                result = &mut create_fut => result
                    .map_err(|_| AppError::S3Error("Starting multipart upload timed out.".into()))?
                    .map_err(|error| {
                        AppError::S3Error(format!(
                            "Could not start multipart upload for s3://{}/{}: {}",
                            job.bucket,
                            job.key,
                            DisplayErrorContext(&error)
                        ))
                    })?,
            }
        };
        let upload_id = created
            .upload_id()
            .ok_or_else(|| {
                AppError::S3Error(format!(
                    "S3 did not return an upload ID for s3://{}/{}",
                    job.bucket, job.key
                ))
            })?
            .to_string();

        let mut guard = MultipartUploadGuard::with_tracking(
            destination_client.clone(),
            &job.bucket,
            &job.key,
            upload_id,
            &self.upload_registry,
            &job.profile_id,
            Some(job.id.clone()),
        );
        drop(_pending_create);

        if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
            let _ = guard.abort().await;
            return Err(err);
        }

        if job.total_bytes != source.size {
            self.update_job_total_size(&job.id, source.size).await;
        }
        job.progress.lock().unwrap().reset_concurrent(0, 0);

        // Local stop channel so internal errors / Range-200 fallback stop
        // sibling workers cleanly without polluting `job.progress.cancelled`.
        let local_stop_flag = Arc::new(AtomicBool::new(false));
        let local_stop_notify = Arc::new(Notify::new());
        let slot_pool = self.part_slot_pool();

        let mut remaining: VecDeque<MultipartPart> = plan.parts.iter().copied().collect();
        let total_parts = plan.parts.len();
        let mut prefetched_part1: Option<(Bytes, OwnedSemaphorePermit)> =
            Some((part1_bytes, part1_permit));
        let mut completed_map: BTreeMap<i32, DonePart> = BTreeMap::new();
        let mut in_flight: tokio::task::JoinSet<StreamPartOutcome> = tokio::task::JoinSet::new();
        let mut stop_spawning = false;
        let mut range_ignored = false;
        let mut first_error: Option<AppError> = None;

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

                let part = remaining.pop_front().unwrap();
                let prefetched = if part.number == 1 {
                    prefetched_part1.take()
                } else {
                    None
                };
                let source_client = source_client.clone();
                let destination_client = destination_client.clone();
                let source_clone = source.clone();
                let job_clone = job.clone();
                let upload_id = guard.upload_id().to_string();
                let limiter_clone = limiter.clone();
                let budget = self.streaming_mem_budget.clone();
                let slot_pool_clone = slot_pool.clone();
                let stop_flag = local_stop_flag.clone();
                let stop_notify = local_stop_notify.clone();

                // Resource acquisition order is strictly Memory Budget -> Part Slot
                // across every streaming copy worker (and other transfer types only
                // acquire Part Slots), making cross-job lock-order deadlocks impossible.
                in_flight.spawn(async move {
                    let (payload, _mem_permit, _slot) = match prefetched {
                        Some((bytes, permit)) => {
                            let slot = match await_or_stop(
                                &job_clone,
                                Some((&stop_flag, &stop_notify)),
                                slot_pool_clone.acquire(),
                            )
                            .await
                            {
                                Ok(slot) => slot,
                                Err(error) => {
                                    return StreamPartOutcome::Failed {
                                        part_number: part.number,
                                        error,
                                    };
                                }
                            };
                            (bytes, permit, slot)
                        }
                        None => {
                            let permit = match acquire_memory_budget(
                                &budget,
                                part.length,
                                &job_clone,
                                Some((&stop_flag, &stop_notify)),
                            )
                            .await
                            {
                                Ok(permit) => permit,
                                Err(error) => {
                                    return StreamPartOutcome::Failed {
                                        part_number: part.number,
                                        error,
                                    };
                                }
                            };
                            let slot = match await_or_stop(
                                &job_clone,
                                Some((&stop_flag, &stop_notify)),
                                slot_pool_clone.acquire(),
                            )
                            .await
                            {
                                Ok(slot) => slot,
                                Err(error) => {
                                    return StreamPartOutcome::Failed {
                                        part_number: part.number,
                                        error,
                                    };
                                }
                            };
                            let end = part.offset + part.length - 1;
                            let get_res = await_or_stop(
                                &job_clone,
                                Some((&stop_flag, &stop_notify)),
                                tokio::time::timeout(
                                    METADATA_REQUEST_TIMEOUT,
                                    source_client
                                        .get_object()
                                        .bucket(&source_clone.bucket)
                                        .key(&source_clone.key)
                                        .set_version_id(source_clone.version_id.clone())
                                        .range(format!("bytes={}-{end}", part.offset))
                                        .if_match(&source_clone.etag)
                                        .send(),
                                ),
                            )
                            .await;
                            let output = match get_res {
                                Ok(Ok(Ok(output))) => output,
                                Ok(Ok(Err(error))) => {
                                    return StreamPartOutcome::Failed {
                                        part_number: part.number,
                                        error: AppError::S3Error(format!(
                                            "Cannot read source part {} of {}: {}",
                                            part.number,
                                            total_parts,
                                            DisplayErrorContext(&error)
                                        )),
                                    };
                                }
                                Ok(Err(_)) => {
                                    return StreamPartOutcome::Failed {
                                        part_number: part.number,
                                        error: AppError::S3Error(format!(
                                            "Reading source part {} of {} timed out.",
                                            part.number, total_parts
                                        )),
                                    };
                                }
                                Err(error) => {
                                    return StreamPartOutcome::Failed {
                                        part_number: part.number,
                                        error,
                                    };
                                }
                            };
                            if source_clone
                                .version_id
                                .as_ref()
                                .is_some_and(|v| output.version_id() != Some(v.as_str()))
                            {
                                return StreamPartOutcome::Failed {
                                    part_number: part.number,
                                    error: AppError::S3Error(
                                        "Source version changed during copy. Copy again.".into(),
                                    ),
                                };
                            }
                            if !matches_range(
                                output.content_range(),
                                output.e_tag(),
                                &source_clone.etag,
                                part.offset,
                                end,
                                source_clone.size,
                            ) {
                                let ignored = output.content_range().is_none()
                                    && output.content_length() == Some(source_clone.size as i64)
                                    && output.e_tag().is_some_and(|e| {
                                        crate::s3::same_etag(e, &source_clone.etag)
                                    });
                                if ignored {
                                    return StreamPartOutcome::RangeIgnored;
                                }
                                return StreamPartOutcome::Failed {
                                    part_number: part.number,
                                    error: AppError::S3Error(format!(
                                        "Source changed or returned an invalid byte range at part {}.",
                                        part.number
                                    )),
                                };
                            }
                            let bytes = match read_exact_stream_into_bytes(
                                output.body,
                                part.length,
                                &job_clone,
                                Some((&stop_flag, &stop_notify)),
                                limiter_clone.as_deref(),
                            )
                            .await
                            {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    return StreamPartOutcome::Failed {
                                        part_number: part.number,
                                        error,
                                    };
                                }
                            };
                            (bytes, permit, slot)
                        }
                    };

                    let body = track_part_limited(
                        ByteStream::from(payload),
                        job_clone.progress.clone(),
                        part.number,
                        limiter_clone,
                    );
                    let timeout = upload_timeout_for(part.length, rate);
                    let upload_res = await_or_stop(
                        &job_clone,
                        Some((&stop_flag, &stop_notify)),
                        tokio::time::timeout(
                            timeout,
                            destination_client
                                .upload_part()
                                .bucket(&job_clone.bucket)
                                .key(&job_clone.key)
                                .upload_id(&upload_id)
                                .part_number(part.number)
                                .content_length(part.length as i64)
                                .body(body)
                                .send(),
                        ),
                    )
                    .await;
                    match upload_res {
                        Ok(Ok(Ok(output))) => match output.e_tag() {
                            Some(e_tag) => StreamPartOutcome::Done(DonePart {
                                number: part.number,
                                etag: e_tag.to_string(),
                                length: part.length,
                            }),
                            None => StreamPartOutcome::Failed {
                                part_number: part.number,
                                error: AppError::S3Error(format!(
                                    "S3 did not return an ETag for streamed part {} of s3://{}/{}",
                                    part.number, job_clone.bucket, job_clone.key
                                )),
                            },
                        },
                        Ok(Ok(Err(error))) => StreamPartOutcome::Failed {
                            part_number: part.number,
                            error: AppError::S3Error(format!(
                                "Streaming copy failed uploading part {} of {} for s3://{}/{}: {}",
                                part.number,
                                total_parts,
                                job_clone.bucket,
                                job_clone.key,
                                DisplayErrorContext(&error)
                            )),
                        },
                        Ok(Err(_)) => StreamPartOutcome::Failed {
                            part_number: part.number,
                            error: AppError::S3Error(format!(
                                "Streaming copy timed out after {}s at part {} of {} for s3://{}/{}",
                                timeout.as_secs(),
                                part.number,
                                total_parts,
                                job_clone.bucket,
                                job_clone.key
                            )),
                        },
                        Err(error) => StreamPartOutcome::Failed {
                            part_number: part.number,
                            error,
                        },
                    }
                });
            }

            let joined = if stop_spawning {
                match tokio::time::timeout(STREAM_WORKER_DRAIN_TIMEOUT, in_flight.join_next()).await
                {
                    Ok(Some(res)) => Some(res),
                    Ok(None) => None,
                    Err(_) => {
                        in_flight.abort_all();
                        while in_flight.join_next().await.is_some() {}
                        None
                    }
                }
            } else {
                in_flight.join_next().await
            };

            let Some(joined) = joined else {
                break;
            };

            match joined {
                Ok(StreamPartOutcome::Done(done)) => {
                    job.progress
                        .lock()
                        .unwrap()
                        .confirm_part(done.number, done.length);
                    completed_map.insert(done.number, done);
                    if !stop_spawning {
                        let current_pos = job.progress.lock().unwrap().position;
                        self.update_job_progress(&job.id, current_pos).await;
                    }
                }
                Ok(StreamPartOutcome::RangeIgnored) => {
                    range_ignored = true;
                    if !stop_spawning {
                        stop_spawning = true;
                        local_stop_flag.store(true, Ordering::Release);
                        local_stop_notify.notify_waiters();
                    }
                }
                Ok(StreamPartOutcome::Failed { part_number, error }) => {
                    job.progress.lock().unwrap().clear_part(part_number);
                    if !stop_spawning {
                        stop_spawning = true;
                        local_stop_flag.store(true, Ordering::Release);
                        local_stop_notify.notify_waiters();
                    }
                    first_error.get_or_insert(error);
                }
                Err(join_error) => {
                    if !stop_spawning {
                        stop_spawning = true;
                        local_stop_flag.store(true, Ordering::Release);
                        local_stop_notify.notify_waiters();
                    }
                    first_error.get_or_insert(AppError::S3Error(format!(
                        "Streaming copy worker failed unexpectedly: {join_error}"
                    )));
                }
            }
        }

        // Release any unconsumed prefetched Part 1 buffer before aborting or falling back.
        drop(prefetched_part1);

        // All workers have exited and released their memory permits and part slots.
        if range_ignored {
            // Abort the partial destination MPU before considering staged
            // fallback. Never silently fall back if cleanup fails, so partial
            // server-side uploads are not forgotten.
            let mut abort_err = None;
            for attempt in 0..2 {
                match guard.abort().await {
                    Ok(()) => {
                        abort_err = None;
                        break;
                    }
                    Err(err) => {
                        abort_err = Some(err);
                        if attempt == 0 {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                }
            }
            if let Some(err) = abort_err {
                return Err(AppError::S3Error(format!(
                    "Source ignored Range headers and aborting the partial destination multipart upload failed (upload {} may remain incomplete): {}",
                    guard.upload_id(),
                    err
                )));
            }
            // Only fall back if the job itself was not cancelled while draining.
            self.ensure_multipart_job_active(&job.id).await?;
            return Ok(StreamCopyOutcome::FallbackToStaging(None));
        }

        if let Some(error) = first_error {
            if let Err(abort_err) = guard.abort().await {
                log::error!("{abort_err}");
            }
            return Err(error);
        }

        if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
            let _ = guard.abort().await;
            return Err(err);
        }

        if let Some(restore_guard) = &job.restore_guard {
            if let Err(err) = crate::s3::versions::validate_restore(
                destination_client,
                &job.bucket,
                &job.key,
                restore_guard,
            )
            .await
            {
                let _ = guard.abort().await;
                return Err(err);
            }
            if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
                let _ = guard.abort().await;
                return Err(err);
            }
        }

        if let Err(err) = crate::s3::guard::before_write(
            destination_client,
            &job.bucket,
            &job.key,
            job.destination_etag(),
            crate::s3::guard::Operation::CompleteMultipart,
        )
        .await
        {
            let _ = guard.abort().await;
            return Err(err.into());
        }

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

        let complete_res = tokio::time::timeout(
            METADATA_REQUEST_TIMEOUT,
            destination_client
                .complete_multipart_upload()
                .set_if_none_match(job.destination_etag().is_none().then(|| "*".into()))
                .set_if_match(job.destination_etag().map(str::to_owned))
                .bucket(&job.bucket)
                .key(&job.key)
                .upload_id(guard.upload_id())
                .multipart_upload(completed_upload)
                .send(),
        )
        .await;

        match complete_res {
            Ok(Ok(output)) => {
                guard.disarm();
                self.record_result_etag(&job.id, output.e_tag()).await;
                self.update_job_progress(&job.id, source.size).await;
                Ok(StreamCopyOutcome::Completed)
            }
            Ok(Err(error)) => {
                let _ = guard.abort().await;
                Err(AppError::S3Error(format!(
                    "Could not complete streamed multipart upload for s3://{}/{}: {}",
                    job.bucket,
                    job.key,
                    DisplayErrorContext(&error)
                )))
            }
            Err(_) => {
                let _ = guard.abort().await;
                Err(AppError::S3Error(format!(
                    "Completing streamed multipart upload timed out after {}s for s3://{}/{}",
                    METADATA_REQUEST_TIMEOUT.as_secs(),
                    job.bucket,
                    job.key
                )))
            }
        }
    }
}
