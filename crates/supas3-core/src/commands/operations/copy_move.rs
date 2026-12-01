use super::acl::{
    acl_to_preserve, classify_acl_error, copy_source, encode_object_tags, s3_error_message,
    CopyAclHeaders,
};
use super::client::{invalidate_bucket_cache, resolve_active_profile, resolve_bucket_client};
use super::crud::put_object_with_profile;
use crate::commands::profiles::ProfileState;
use crate::error::Result;
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use aws_sdk_s3::Client;
use std::collections::HashSet;

pub(super) fn validate_folder_target(
    source_bucket: &str,
    source_key: &str,
    destination_bucket: &str,
    destination_key: &str,
) -> Result<()> {
    if source_bucket != destination_bucket {
        return Ok(());
    }

    if source_key.ends_with('/') {
        let normalized_destination = if destination_key.ends_with('/') {
            destination_key.to_string()
        } else {
            format!("{}/", destination_key)
        };

        if normalized_destination.starts_with(source_key) {
            return Err(crate::error::AppError::ConfigError(format!(
                "Cannot copy or move folder '{}' into its own subtree '{}'",
                source_key, destination_key
            )));
        }
    }

    Ok(())
}
pub(super) async fn multipart_copy_content_type(
    client: &Client,
    bucket_name: &str,
    key: &str,
    content_type: &str,
    head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
    acl_headers: Option<&CopyAclHeaders>,
) -> Result<()> {
    multipart_copy_object(
        (client, bucket_name, key),
        (client, bucket_name, key),
        content_type,
        head,
        acl_headers,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn multipart_copy_object(
    source: (&Client, &str, &str),
    destination: (&Client, &str, &str),
    content_type: &str,
    head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
    acl_headers: Option<&CopyAclHeaders>,
    destination_etag: Option<&str>,
    tracking: Option<(
        &std::sync::Arc<crate::s3::multipart::ActiveUploadRegistry>,
        &str,
    )>,
) -> Result<()> {
    let (source_client, source_bucket, source_key) = source;
    let (client, bucket_name, key) = destination;
    if head.e_tag().is_none() {
        return Err(crate::error::AppError::S3Error(
            "Cannot safely copy an object without an ETag".into(),
        ));
    }
    let object_size = head
        .content_length()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            crate::error::AppError::S3Error(format!(
                "S3 returned an invalid size for s3://{bucket_name}/{key}"
            ))
        })?;
    let copy_source = copy_source(source_bucket, source_key, head.version_id());
    let tag_output = match source_client
        .get_object_tagging()
        .bucket(source_bucket)
        .key(source_key)
        .set_version_id(head.version_id.clone())
        .send()
        .await
    {
        Ok(output) => Some(output),
        Err(error) => {
            let error_string = s3_error_message(&error);
            if matches!(classify_acl_error(&error_string), Some(("unsupported", _))) {
                None
            } else {
                return Err(crate::error::AppError::S3Error(format!(
                    "Cannot safely copy the object because the object's tags could not be read and preserved: {error_string}"
                )));
            }
        }
    };
    let tagging = tag_output
        .as_ref()
        .and_then(|output| encode_object_tags(output.tag_set()));
    let plan = crate::s3::plan_multipart_upload(object_size)?;

    let build_create_request = |acl: Option<&CopyAclHeaders>| {
        let mut request = client
            .create_multipart_upload()
            .bucket(bucket_name)
            .key(key)
            .content_type(content_type)
            .set_cache_control(head.cache_control.clone())
            .set_content_disposition(head.content_disposition.clone())
            .set_content_encoding(head.content_encoding.clone())
            .set_content_language(head.content_language.clone())
            .set_metadata(head.metadata.clone())
            .set_website_redirect_location(head.website_redirect_location.clone())
            .set_storage_class(head.storage_class.clone())
            .set_server_side_encryption(head.server_side_encryption.clone())
            .set_ssekms_key_id(head.ssekms_key_id.clone())
            .set_bucket_key_enabled(head.bucket_key_enabled)
            .set_object_lock_mode(head.object_lock_mode.clone())
            .set_object_lock_retain_until_date(head.object_lock_retain_until_date)
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status.clone())
            .set_tagging(tagging.clone());

        #[allow(deprecated)]
        {
            request = request.set_expires(head.expires);
        }

        if let Some(acl) = acl {
            request = request
                .set_grant_full_control(CopyAclHeaders::joined(&acl.full_control))
                .set_grant_read(CopyAclHeaders::joined(&acl.read))
                .set_grant_read_acp(CopyAclHeaders::joined(&acl.read_acp))
                .set_grant_write_acp(CopyAclHeaders::joined(&acl.write_acp));
        }

        request
    };

    let _pending_create =
        tracking.map(|(registry, profile_id)| registry.begin_create(profile_id, bucket_name, key));
    let created = match build_create_request(acl_headers).send().await {
        Ok(output) => output,
        Err(error) => {
            let error_string = s3_error_message(&error);
            if acl_headers.is_some()
                && matches!(classify_acl_error(&error_string), Some(("unsupported", _)))
            {
                build_create_request(None).send().await.map_err(|retry_error| {
                    crate::error::AppError::S3Error(format!(
                        "Could not start multipart object copy after retrying without ACL headers: {retry_error}"
                    ))
                })?
            } else {
                return Err(crate::error::AppError::S3Error(format!(
                    "Could not start multipart object copy: {error_string}"
                )));
            }
        }
    };
    let upload_id = created.upload_id().ok_or_else(|| {
        crate::error::AppError::S3Error(format!(
            "S3 did not return an upload ID while copying the object for s3://{bucket_name}/{key}"
        ))
    })?;
    let mut guard = match tracking {
        Some((registry, profile_id)) => crate::s3::MultipartUploadGuard::with_tracking(
            client.clone(),
            bucket_name,
            key,
            upload_id.to_string(),
            registry,
            profile_id,
            None,
        ),
        None => crate::s3::MultipartUploadGuard::new(
            client.clone(),
            bucket_name,
            key,
            upload_id.to_string(),
        ),
    };
    drop(_pending_create);

    let copy_result: Result<()> = async {
        let mut completed_parts = Vec::with_capacity(plan.parts.len());
        for part in &plan.parts {
            let end = part.offset + part.length - 1;
            let output = client
                .upload_part_copy()
                .bucket(bucket_name)
                .key(key)
                .upload_id(guard.upload_id())
                .part_number(part.number)
                .copy_source(&copy_source)
                .copy_source_range(format!("bytes={}-{}", part.offset, end))
                .set_copy_source_if_match(head.e_tag.clone())
                .send()
                .await
                .map_err(|error| {
                    crate::error::AppError::S3Error(format!(
                        "Multipart object copy failed at part {} of {} for s3://{bucket_name}/{key}: {error}",
                        part.number,
                        plan.parts.len()
                    ))
                })?;
            let e_tag = output
                .copy_part_result()
                .and_then(|result| result.e_tag())
                .ok_or_else(|| {
                    crate::error::AppError::S3Error(format!(
                        "S3 did not return an ETag for copied part {} of s3://{bucket_name}/{key}",
                        part.number
                    ))
                })?;
            completed_parts.push(
                CompletedPart::builder()
                    .part_number(part.number)
                    .e_tag(e_tag)
                    .build(),
            );
        }

        let elsewhere = source_bucket != bucket_name || source_key != key;
        if elsewhere {
            crate::s3::guard::before_write(
                client,
                bucket_name,
                key,
                destination_etag,
                crate::s3::guard::Operation::CompleteMultipart,
            )
            .await?;
        }
        client
            .complete_multipart_upload()
            .set_if_none_match((elsewhere && destination_etag.is_none()).then(|| "*".to_string()))
            .set_if_match(destination_etag.filter(|_| elsewhere).map(str::to_owned))
            .bucket(bucket_name)
            .key(key)
            .upload_id(guard.upload_id())
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(completed_parts))
                    .build(),
            )
            .send()
            .await
            .map_err(|error| {
                crate::error::AppError::S3Error(format!(
                    "Could not complete multipart object copy for s3://{bucket_name}/{key}: {error}"
                ))
            })?;

        Ok(())
    }
    .await;

    if let Err(error) = copy_result {
        if let Err(abort_error) = guard.abort().await {
            log::error!("{}", abort_error);
        }
        return Err(error);
    }

    guard.disarm();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn copy_object(
    source_bucket: String,
    source_region: Option<String>,
    source_key: String,
    destination_bucket: String,
    destination_region: Option<String>,
    destination_key: String,
    expected_profile_id: Option<String>,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    if source_bucket == destination_bucket && source_key == destination_key {
        return Ok(());
    }
    validate_folder_target(
        &source_bucket,
        &source_key,
        &destination_bucket,
        &destination_key,
    )?;

    let active_profile =
        resolve_active_profile(expected_profile_id.as_deref(), &profile_state).await?;
    crate::s3::client::ensure_bucket_allowed(&active_profile, &source_bucket)?;
    crate::s3::client::ensure_bucket_allowed(&active_profile, &destination_bucket)?;
    copy_object_with_profile(
        source_bucket,
        source_region,
        source_key,
        destination_bucket,
        destination_region,
        destination_key,
        active_profile,
        &s3_state,
    )
    .await
}

/// Copies one object within a connection over an existing target, which is
/// replaced only while it still has `expected_etag`.
#[allow(clippy::too_many_arguments)]
pub async fn copy_object_replacing(
    source_bucket: String,
    source_key: String,
    destination_bucket: String,
    destination_key: String,
    expected_etag: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    if source_key.ends_with('/') || destination_key.ends_with('/') {
        return Err(crate::error::AppError::ConfigError(
            "Only files can replace existing objects.".into(),
        ));
    }
    if expected_etag.is_empty() {
        return Err(crate::error::AppError::ConfigError(
            "The object to replace has no ETag; it cannot be replaced safely.".into(),
        ));
    }
    let profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &source_bucket)?;
    crate::s3::client::ensure_bucket_allowed(&profile, &destination_bucket)?;
    copy_single_object_over(
        &source_bucket,
        None,
        &source_key,
        &destination_bucket,
        None,
        &destination_key,
        Some(&expected_etag),
        &profile,
        s3_state.inner(),
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn copy_object_with_profile(
    source_bucket: String,
    source_region: Option<String>,
    source_key: String,
    destination_bucket: String,
    destination_region: Option<String>,
    destination_key: String,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    // Check if this is a folder copy (key ends with /)
    if source_key.ends_with('/') {
        // RECURSIVE FOLDER COPY
        log::info!(
            "Starting recursive folder copy from {}/{} to {}/{}",
            source_bucket,
            source_key,
            destination_bucket,
            destination_key
        );

        // Get client for listing source bucket
        let (client, _) = resolve_bucket_client(
            &active_profile,
            &source_bucket,
            source_region.clone(),
            s3_state,
        )
        .await?;

        let all_keys: Vec<String> =
            crate::s3::listing::list_recursive(&client, &source_bucket, &source_key)
                .await?
                .into_iter()
                .filter_map(|object| object.key)
                .collect();

        log::info!("Found {} objects to copy in folder", all_keys.len());
        let has_folder_marker = all_keys.iter().any(|key| key == &source_key);

        let destination_folder_key = if destination_key.ends_with('/') {
            destination_key.clone()
        } else {
            format!("{}/", destination_key)
        };

        // Copy each object individually
        for key in &all_keys {
            // Calculate destination key by replacing source prefix with destination prefix
            let relative_path = key.strip_prefix(&source_key).unwrap_or(key);
            let new_key = format!("{}{}", destination_folder_key, relative_path);

            // Perform the copy using internal helper (non-recursive single file copy)
            copy_single_object(
                &source_bucket,
                source_region.clone(),
                key,
                &destination_bucket,
                destination_region.clone(),
                &new_key,
                &active_profile,
                s3_state,
            )
            .await?;
        }

        // Preserve explicitly-created empty folders without duplicating an existing marker.
        if !has_folder_marker {
            put_object_with_profile(
                destination_bucket.clone(),
                destination_region,
                destination_folder_key,
                None,
                active_profile.clone(),
                s3_state,
            )
            .await?;
        }

        log::info!(
            "Recursive folder copy completed: {} objects copied",
            all_keys.len()
        );
        Ok(())
    } else {
        // Single file copy
        copy_single_object(
            &source_bucket,
            source_region.clone(),
            &source_key,
            &destination_bucket,
            destination_region,
            &destination_key,
            &active_profile,
            s3_state,
        )
        .await?;

        Ok(())
    }
}

/// Internal helper for copying a single object (non-recursive)
#[allow(clippy::too_many_arguments)]
async fn copy_single_object(
    source_bucket: &str,
    source_region: Option<String>,
    source_key: &str,
    destination_bucket: &str,
    destination_region: Option<String>,
    destination_key: &str,
    active_profile: &crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<String> {
    copy_single_object_over(
        source_bucket,
        source_region,
        source_key,
        destination_bucket,
        destination_region,
        destination_key,
        None,
        active_profile,
        s3_state,
    )
    .await
}

/// Copies a single object. With `destination_etag`, an existing target is
/// replaced, but only while it still has that ETag; without, a target that
/// exists is never overwritten.
#[allow(clippy::too_many_arguments)]
async fn copy_single_object_over(
    source_bucket: &str,
    source_region: Option<String>,
    source_key: &str,
    destination_bucket: &str,
    destination_region: Option<String>,
    destination_key: &str,
    destination_etag: Option<&str>,
    active_profile: &crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<String> {
    // We need the client for the destination region to initiate the copy.
    let (client, _) = resolve_bucket_client(
        active_profile,
        destination_bucket,
        destination_region,
        s3_state,
    )
    .await?;
    let (source_client, _) =
        resolve_bucket_client(active_profile, source_bucket, source_region, s3_state).await?;
    let head = source_client
        .head_object()
        .bucket(source_bucket)
        .key(source_key)
        .send()
        .await
        .map_err(|error| crate::error::AppError::S3Error(error.to_string()))?;
    super::ensure_head_object_readable_for_read(
        head.storage_class().map(|s| s.as_str()),
        head.archive_status().map(|s| s.as_str()),
        head.restore(),
        "copy or move this object",
    )?;
    let etag = head
        .e_tag()
        .ok_or_else(|| {
            crate::error::AppError::S3Error("Cannot safely copy an object without an ETag".into())
        })?
        .to_string();
    let acl = match source_client
        .get_object_acl()
        .bucket(source_bucket)
        .key(source_key)
        .set_version_id(head.version_id.clone())
        .send()
        .await
    {
        Ok(output) => acl_to_preserve(
            &output,
            crate::s3::guard::owner_grant_without_id_is_default(&source_client),
        )?,
        Err(error)
            if matches!(
                classify_acl_error(&s3_error_message(&error)),
                Some(("unsupported", _))
            ) =>
        {
            None
        }
        Err(error) => {
            return Err(crate::error::AppError::S3Error(format!(
                "Cannot preserve source permissions: {error}"
            )))
        }
    };
    let upload_registry = s3_state.read().await.upload_registry();
    copy_object_from_head_with_tracking(
        (&source_client, source_bucket, source_key),
        (&client, destination_bucket, destination_key),
        &head,
        acl.as_ref(),
        destination_etag,
        Some((&upload_registry, &active_profile.id)),
    )
    .await?;

    {
        let s3_manager = s3_state.read().await;
        s3_manager.remove_bucket_cache(&active_profile.id, destination_bucket);
    }

    Ok(etag)
}

#[cfg(test)]
pub(super) async fn copy_object_from_head(
    source: (&Client, &str, &str),
    destination: (&Client, &str, &str),
    head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
    acl: Option<&CopyAclHeaders>,
    destination_etag: Option<&str>,
) -> Result<()> {
    copy_object_from_head_with_tracking(source, destination, head, acl, destination_etag, None)
        .await
}

async fn copy_object_from_head_with_tracking(
    source: (&Client, &str, &str),
    destination: (&Client, &str, &str),
    head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
    acl: Option<&CopyAclHeaders>,
    destination_etag: Option<&str>,
    tracking: Option<(
        &std::sync::Arc<crate::s3::multipart::ActiveUploadRegistry>,
        &str,
    )>,
) -> Result<()> {
    let size = head
        .content_length()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            crate::error::AppError::S3Error("S3 did not return a valid object size".into())
        })?;
    if size > 5 * 1024 * 1024 * 1024 {
        multipart_copy_object(
            source,
            destination,
            head.content_type().unwrap_or("application/octet-stream"),
            head,
            acl,
            destination_etag,
            tracking,
        )
        .await
    } else {
        crate::s3::guard::before_write(
            destination.0,
            destination.1,
            destination.2,
            destination_etag,
            crate::s3::guard::Operation::Copy,
        )
        .await?;
        let build = |acl: Option<&CopyAclHeaders>| {
            let mut request = destination
                .0
                .copy_object()
                .set_if_none_match(destination_etag.is_none().then(|| "*".to_string()))
                .set_if_match(destination_etag.map(str::to_owned))
                .bucket(destination.1)
                .key(destination.2)
                .copy_source(copy_source(source.1, source.2, head.version_id()))
                .set_copy_source_if_match(head.e_tag.clone())
                .set_storage_class(head.storage_class.clone())
                .set_server_side_encryption(head.server_side_encryption.clone())
                .set_ssekms_key_id(head.ssekms_key_id.clone())
                .set_bucket_key_enabled(head.bucket_key_enabled);
            if let Some(acl) = acl {
                request = request
                    .set_grant_full_control(CopyAclHeaders::joined(&acl.full_control))
                    .set_grant_read(CopyAclHeaders::joined(&acl.read))
                    .set_grant_read_acp(CopyAclHeaders::joined(&acl.read_acp))
                    .set_grant_write_acp(CopyAclHeaders::joined(&acl.write_acp));
            }
            request
        };
        let mut result = build(acl).send().await;
        if let Err(error) = &result {
            if acl.is_some()
                && matches!(
                    classify_acl_error(&s3_error_message(error)),
                    Some(("unsupported", _))
                )
            {
                result = build(None).send().await;
            }
        }
        result.map_err(|error| {
            super::classify_archive_read_error(&error)
                .unwrap_or_else(|| crate::error::AppError::S3Error(error.to_string()))
        })?;
        Ok(())
    }
}
#[allow(clippy::too_many_arguments)]
pub async fn move_object(
    source_bucket: String,
    source_region: Option<String>,
    source_key: String,
    destination_bucket: String,
    destination_region: Option<String>,
    destination_key: String,
    expected_profile_id: Option<String>,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    if source_bucket == destination_bucket && source_key == destination_key {
        return Ok(());
    }
    validate_folder_target(
        &source_bucket,
        &source_key,
        &destination_bucket,
        &destination_key,
    )?;

    let active_profile =
        resolve_active_profile(expected_profile_id.as_deref(), &profile_state).await?;
    crate::s3::client::ensure_bucket_allowed(&active_profile, &source_bucket)?;
    crate::s3::client::ensure_bucket_allowed(&active_profile, &destination_bucket)?;
    move_object_with_profile(
        source_bucket,
        source_region,
        source_key,
        destination_bucket,
        destination_region,
        destination_key,
        active_profile,
        &s3_state,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn move_object_with_profile(
    source_bucket: String,
    source_region: Option<String>,
    source_key: String,
    destination_bucket: String,
    destination_region: Option<String>,
    destination_key: String,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    // Check if this is a folder move (key ends with /)
    if source_key.ends_with('/') {
        // RECURSIVE FOLDER MOVE

        // Get client for listing source bucket
        let (client, _) = resolve_bucket_client(
            &active_profile,
            &source_bucket,
            source_region.clone(),
            s3_state,
        )
        .await?;

        let all_keys: Vec<String> =
            crate::s3::listing::list_recursive(&client, &source_bucket, &source_key)
                .await?
                .into_iter()
                .filter_map(|object| object.key)
                .collect();

        let unique_keys: HashSet<String> = all_keys.into_iter().collect();
        let mut all_keys: Vec<String> = unique_keys.into_iter().collect();
        all_keys.sort();

        let destination_folder_key = if destination_key.ends_with('/') {
            destination_key.clone()
        } else {
            format!("{}/", destination_key)
        };

        let mut copied = Vec::new();
        // Move each object individually
        for key in &all_keys {
            // Calculate destination key by replacing source prefix with destination prefix
            if key == &source_key {
                let etag = copy_single_object(
                    &source_bucket,
                    source_region.clone(),
                    key,
                    &destination_bucket,
                    destination_region.clone(),
                    &destination_folder_key,
                    &active_profile,
                    s3_state,
                )
                .await?;
                copied.push((key.clone(), etag));
            } else {
                let relative_path = key.strip_prefix(&source_key).unwrap_or(key);
                let new_key = format!("{}{}", destination_folder_key, relative_path);

                let etag = copy_single_object(
                    &source_bucket,
                    source_region.clone(),
                    key,
                    &destination_bucket,
                    destination_region.clone(),
                    &new_key,
                    &active_profile,
                    s3_state,
                )
                .await?;
                copied.push((key.clone(), etag));
            }
        }

        let deletion = async {
            for (key, etag) in copied {
                delete_copied_source(&client, &source_bucket, &key, &etag).await?;
            }
            Ok(())
        }
        .await;
        s3_state
            .read()
            .await
            .remove_bucket_cache(&active_profile.id, &source_bucket);

        deletion
    } else {
        let etag = copy_single_object(
            &source_bucket,
            source_region.clone(),
            &source_key,
            &destination_bucket,
            destination_region,
            &destination_key,
            &active_profile,
            s3_state,
        )
        .await?;
        let (client, _) =
            resolve_bucket_client(&active_profile, &source_bucket, source_region, s3_state).await?;
        let result = delete_copied_source(&client, &source_bucket, &source_key, &etag).await;
        invalidate_bucket_cache(s3_state, &active_profile.id, &source_bucket).await;
        result
    }
}

pub(crate) async fn delete_copied_source(
    client: &Client,
    bucket: &str,
    key: &str,
    etag: &str,
) -> Result<()> {
    crate::s3::guard::before_write(
        client,
        bucket,
        key,
        Some(etag),
        crate::s3::guard::Operation::Delete,
    )
    .await
    .map_err(|refusal| {
        crate::error::AppError::S3Error(format!(
            "Copied {key}, but the source was not removed and the destination copy remains: {}",
            crate::error::AppError::from(refusal)
        ))
    })?;
    client.delete_object().bucket(bucket).key(key).if_match(etag).send().await
        .map_err(|error| crate::error::AppError::S3Error(format!(
            "Copied {key}, but could not conditionally remove the source. It may have changed, or the provider may not support conditional deletion. The destination copy remains: {error}"
        )))?;
    Ok(())
}
