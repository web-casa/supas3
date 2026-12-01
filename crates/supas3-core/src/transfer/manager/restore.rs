use super::{
    transfer_timeout_for, ServerRestoreOutcome, TransferManager, METADATA_REQUEST_TIMEOUT,
};
use crate::s3::{plan_multipart_upload, MultipartUploadGuard};
use crate::transfer::TransferJob;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use aws_sdk_s3::Client;

impl TransferManager {
    /// Restores an older version within the same bucket using server-side
    /// `CopyObject` (≤ 5 GiB) or `UploadPartCopy` (> 5 GiB), preserving the
    /// exact attribute contract of the staged restore path (current object's
    /// ACL/tags/storage-class/SSE when not deleted, overlaid with the selected
    /// historical version's content metadata).
    ///
    /// Only returns `Unsupported` on an explicit `NotImplemented` /
    /// `XNotImplemented` response (never on 403/404/409/412, timeouts, or
    /// disconnects). Note: as with staged restore, S3 offers no atomic
    /// `If-Current-Version-Id` precondition for DeleteMarkers or identical-ETag
    /// versions, so `validate_restore` guards version state before writing and
    /// `If-Match` protects non-deleted ETag changes atomically where supported.
    pub(super) async fn try_server_side_restore(
        &self,
        client: &Client,
        source: &crate::transfer::remote::RemoteSource,
        guard: &crate::s3::versions::RestoreGuard,
        job: &TransferJob,
    ) -> crate::error::Result<ServerRestoreOutcome> {
        const SINGLE_COPY_LIMIT: u64 = 5 * 1024 * 1024 * 1024;
        fn is_explicit_unsupported<
            E: aws_sdk_s3::error::ProvideErrorMetadata + std::error::Error + 'static,
        >(
            error: &aws_sdk_s3::error::SdkError<E, aws_sdk_s3::config::http::HttpResponse>,
        ) -> Option<String> {
            if crate::transfer::sync::rejects_acl_grants(error) {
                return None;
            }
            let status = error.raw_response().map(|r| r.status().as_u16());
            let code = error.as_service_error().and_then(|s| s.code());
            if matches!(status, Some(403 | 404 | 409 | 412))
                || matches!(
                    code,
                    Some("AccessDenied" | "PreconditionFailed" | "NoSuchVersion" | "NoSuchKey")
                )
            {
                return None;
            }
            if status == Some(501) || matches!(code, Some("NotImplemented" | "XNotImplemented")) {
                return Some(DisplayErrorContext(error).to_string());
            }
            None
        }

        let Some(version_id) = source.version_id.as_deref() else {
            return Ok(ServerRestoreOutcome::Unsupported(
                "missing version ID".into(),
            ));
        };
        crate::s3::versions::validate_restore(client, &job.bucket, &job.key, guard).await?;
        self.ensure_multipart_job_active(&job.id).await?;

        // Read and pin the historical version's portable content metadata.
        let source_head = tokio::time::timeout(
            METADATA_REQUEST_TIMEOUT,
            client
                .head_object()
                .bucket(&source.bucket)
                .key(&source.key)
                .version_id(version_id)
                .send(),
        )
        .await
        .map_err(|_| {
            crate::error::AppError::S3Error("Reading the selected version timed out.".into())
        })?
        .map_err(|error| {
            crate::error::AppError::S3Error(format!(
                "Cannot read selected version: {}",
                DisplayErrorContext(&error)
            ))
        })?;
        if !source_head
            .e_tag()
            .is_some_and(|etag| crate::s3::same_etag(etag, &source.etag))
            || source_head.content_length() != Some(source.size as i64)
            || source_head.version_id() != Some(version_id)
        {
            return Err(crate::error::AppError::S3Error(
                "Selected version changed since restore was queued. Refresh history and retry."
                    .into(),
            ));
        }

        let clean_meta = crate::transfer::sync_state::without_hash(
            crate::s3::guard::without_e2_metadata(source_head.metadata.clone()),
        );
        let portable_head = aws_sdk_s3::operation::head_object::HeadObjectOutput::builder()
            .set_content_type(source_head.content_type.clone())
            .set_cache_control(source_head.cache_control.clone())
            .set_content_disposition(source_head.content_disposition.clone())
            .set_content_encoding(source_head.content_encoding.clone())
            .set_content_language(source_head.content_language.clone())
            .set_metadata(clean_meta)
            .build();

        let attributes = if !guard.deleted {
            if let Some(etag) = &guard.current_etag {
                let mut current =
                    crate::transfer::sync::attributes(client, &job.bucket, &job.key, etag).await?;
                if current.head.version_id() != Some(guard.current_version.as_str()) {
                    return Err(crate::error::AppError::S3Error(
                        "Current version changed. Refresh history and confirm again.".into(),
                    ));
                }
                current.head.content_type = portable_head.content_type;
                current.head.cache_control = portable_head.cache_control;
                current.head.content_disposition = portable_head.content_disposition;
                current.head.content_encoding = portable_head.content_encoding;
                current.head.content_language = portable_head.content_language;
                current.head.metadata = portable_head.metadata;
                current
            } else {
                crate::transfer::sync::Attributes {
                    head: portable_head,
                    acl: None,
                    tags: None,
                }
            }
        } else {
            crate::transfer::sync::Attributes {
                head: portable_head,
                acl: None,
                tags: None,
            }
        };

        let copy_source =
            crate::commands::operations::copy_source(&source.bucket, &source.key, Some(version_id));
        self.update_job_total_size(&job.id, source.size).await;

        if source.size <= SINGLE_COPY_LIMIT {
            crate::s3::guard::before_write(
                client,
                &job.bucket,
                &job.key,
                job.destination_etag(),
                crate::s3::guard::Operation::Copy,
            )
            .await?;
            let build = |include_acl: bool| {
                let request = client
                    .copy_object()
                    .bucket(&job.bucket)
                    .key(&job.key)
                    .copy_source(&copy_source)
                    .copy_source_if_match(&source.etag)
                    .set_if_none_match(job.destination_etag().is_none().then(|| "*".into()))
                    .set_if_match(job.destination_etag().map(str::to_owned));
                let request = crate::transfer::sync::apply_copy(request, &attributes);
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
            let send = async {
                let result = build(true).send().await;
                if result
                    .as_ref()
                    .err()
                    .is_some_and(crate::transfer::sync::rejects_acl_grants)
                    && attributes.acl.is_some()
                {
                    build(false).send().await
                } else {
                    result
                }
            };
            match tokio::time::timeout(transfer_timeout_for(source.size), send).await {
                Ok(Ok(output)) => {
                    self.record_result_etag(
                        &job.id,
                        output.copy_object_result().and_then(|r| r.e_tag()),
                    )
                    .await;
                    self.update_job_progress(&job.id, source.size).await;
                    return Ok(ServerRestoreOutcome::Completed);
                }
                Ok(Err(error)) => {
                    if let Some(reason) = is_explicit_unsupported(&error) {
                        return Ok(ServerRestoreOutcome::Unsupported(reason));
                    }
                    return Err(crate::error::AppError::S3Error(format!(
                        "Could not restore version on server for s3://{}/{}: {}",
                        job.bucket,
                        job.key,
                        DisplayErrorContext(&error)
                    )));
                }
                Err(_) => {
                    return Err(crate::error::AppError::S3Error(format!(
                        "Server-side version restore timed out for s3://{}/{}",
                        job.bucket, job.key
                    )));
                }
            }
        }

        // > 5 GiB: server-side multipart copy (`UploadPartCopy`).
        let plan = plan_multipart_upload(source.size)?;
        let _pending_create =
            self.upload_registry
                .begin_create(&job.profile_id, &job.bucket, &job.key);
        let create_build = |include_acl: bool| {
            let req = crate::transfer::sync::apply_multipart(
                client
                    .create_multipart_upload()
                    .bucket(&job.bucket)
                    .key(&job.key),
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
        let created = tokio::time::timeout(METADATA_REQUEST_TIMEOUT, async {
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
        })
        .await
        .map_err(|_| {
            crate::error::AppError::S3Error("Starting server-side restore timed out.".into())
        })?
        .map_err(|error| {
            crate::error::AppError::S3Error(format!(
                "Could not start server-side restore: {}",
                DisplayErrorContext(&error)
            ))
        })?;
        let upload_id = created
            .upload_id()
            .ok_or_else(|| crate::error::AppError::S3Error("Missing multipart upload ID.".into()))?
            .to_string();
        let mut mp_guard = MultipartUploadGuard::with_tracking(
            client.clone(),
            &job.bucket,
            &job.key,
            upload_id,
            &self.upload_registry,
            &job.profile_id,
            Some(job.id.clone()),
        );
        drop(_pending_create);

        let mut completed_parts = Vec::with_capacity(plan.parts.len());
        let mut copied_bytes = 0u64;
        for part in &plan.parts {
            if let Err(err) = self.ensure_multipart_job_active(&job.id).await {
                let _ = mp_guard.abort().await;
                return Err(err);
            }
            let end = part.offset + part.length - 1;
            let range = format!("bytes={}-{end}", part.offset);
            let part_send = client
                .upload_part_copy()
                .bucket(&job.bucket)
                .key(&job.key)
                .upload_id(mp_guard.upload_id())
                .part_number(part.number)
                .copy_source(&copy_source)
                .copy_source_range(range)
                .copy_source_if_match(&source.etag)
                .send();
            match tokio::time::timeout(transfer_timeout_for(part.length), part_send).await {
                Ok(Ok(output)) => {
                    let Some(etag) = output.copy_part_result().and_then(|r| r.e_tag()) else {
                        let _ = mp_guard.abort().await;
                        return Err(crate::error::AppError::S3Error(format!(
                            "Server did not return an ETag for restore part {}",
                            part.number
                        )));
                    };
                    completed_parts.push(
                        CompletedPart::builder()
                            .part_number(part.number)
                            .e_tag(etag)
                            .build(),
                    );
                    copied_bytes = copied_bytes.saturating_add(part.length);
                    self.update_job_progress(&job.id, copied_bytes).await;
                }
                Ok(Err(error)) => {
                    let _ = mp_guard.abort().await;
                    if let Some(reason) = is_explicit_unsupported(&error) {
                        return Ok(ServerRestoreOutcome::Unsupported(reason));
                    }
                    return Err(crate::error::AppError::S3Error(format!(
                        "Server-side restore failed at part {}: {}",
                        part.number,
                        DisplayErrorContext(&error)
                    )));
                }
                Err(_) => {
                    let _ = mp_guard.abort().await;
                    return Err(crate::error::AppError::S3Error(format!(
                        "Server-side restore timed out at part {}",
                        part.number
                    )));
                }
            }
        }

        if let Err(err) =
            crate::s3::versions::validate_restore(client, &job.bucket, &job.key, guard).await
        {
            let _ = mp_guard.abort().await;
            return Err(err);
        }
        if let Err(err) = crate::s3::guard::before_write(
            client,
            &job.bucket,
            &job.key,
            job.destination_etag(),
            crate::s3::guard::Operation::CompleteMultipart,
        )
        .await
        {
            let _ = mp_guard.abort().await;
            return Err(err.into());
        }
        let completed_upload = CompletedMultipartUpload::builder()
            .set_parts(Some(completed_parts))
            .build();
        let output = tokio::time::timeout(
            METADATA_REQUEST_TIMEOUT,
            client
                .complete_multipart_upload()
                .bucket(&job.bucket)
                .key(&job.key)
                .upload_id(mp_guard.upload_id())
                .set_if_none_match(job.destination_etag().is_none().then(|| "*".into()))
                .set_if_match(job.destination_etag().map(str::to_owned))
                .multipart_upload(completed_upload)
                .send(),
        )
        .await
        .map_err(|_| {
            crate::error::AppError::S3Error("Completing server-side restore timed out.".into())
        })?
        .map_err(|error| {
            crate::error::AppError::S3Error(format!(
                "Could not complete server-side restore: {}",
                DisplayErrorContext(&error)
            ))
        })?;
        mp_guard.disarm();
        self.record_result_etag(&job.id, output.e_tag()).await;
        Ok(ServerRestoreOutcome::Completed)
    }
}
