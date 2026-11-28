use super::acl::{
    acl_to_preserve, classify_acl_error, copy_source, encode_object_tags, s3_error_message,
    CopyAclHeaders,
};
use super::client::{detect_region_client, resolve_active_profile, resolve_bucket_client};
use super::copy_move::multipart_copy_content_type;
use crate::commands::profiles::ProfileState;
use crate::error::Result;
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::types::{MetadataDirective, TaggingDirective};
use aws_sdk_s3::Client;

pub(in crate::commands) async fn save_object_text(
    client: &Client,
    bucket: &str,
    key: &str,
    content: String,
    expected_etag: &str,
) -> Result<Option<String>> {
    let conflict = || {
        crate::error::AppError::S3Error(
        "This object has changed since it was opened. Copy your edits, then reopen it before saving.".into()
    )
    };
    if expected_etag.is_empty() {
        return Err(conflict());
    }
    let head = client
        .head_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map_err(|error| crate::error::AppError::S3Error(error.to_string()))?;
    if !head
        .e_tag()
        .is_some_and(|etag| crate::s3::same_etag(etag, expected_etag))
    {
        return Err(conflict());
    }
    if head.sse_customer_algorithm().is_some() {
        return Err(crate::error::AppError::ConfigError(
            "This object requires a customer encryption key and cannot be edited safely.".into(),
        ));
    }
    let acl = match client
        .get_object_acl()
        .bucket(bucket)
        .key(key)
        .set_version_id(head.version_id.clone())
        .send()
        .await
    {
        Ok(output) => acl_to_preserve(
            &output,
            crate::s3::guard::owner_grant_without_id_is_default(client),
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
                "Cannot save because the current permissions could not be preserved: {error}"
            )))
        }
    };
    let tags = match client
        .get_object_tagging()
        .bucket(bucket)
        .key(key)
        .set_version_id(head.version_id.clone())
        .send()
        .await
    {
        Ok(output) => encode_object_tags(output.tag_set()),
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
                "Cannot save because the current tags could not be preserved: {error}"
            )))
        }
    };
    match crate::s3::guard::before_write(
        client,
        bucket,
        key,
        Some(expected_etag),
        crate::s3::guard::Operation::Put,
    )
    .await
    {
        Ok(()) => {}
        Err(crate::s3::guard::Refusal::Conflict(_)) => return Err(conflict()),
        Err(refusal) => return Err(refusal.into()),
    }
    let bytes = content.into_bytes();
    let build_request = |acl: Option<&CopyAclHeaders>| {
        let mut request = client
            .put_object()
            .bucket(bucket)
            .key(key)
            .if_match(expected_etag)
            .body(aws_sdk_s3::primitives::ByteStream::from(bytes.clone()))
            .set_content_type(head.content_type.clone())
            .set_cache_control(head.cache_control.clone())
            .set_content_disposition(head.content_disposition.clone())
            .set_content_encoding(head.content_encoding.clone())
            .set_content_language(head.content_language.clone())
            .set_metadata(crate::transfer::sync_state::without_hash(
                head.metadata.clone(),
            ))
            .set_website_redirect_location(head.website_redirect_location.clone())
            .set_storage_class(head.storage_class.clone())
            .set_server_side_encryption(head.server_side_encryption.clone())
            .set_ssekms_key_id(head.ssekms_key_id.clone())
            .set_bucket_key_enabled(head.bucket_key_enabled)
            .set_object_lock_mode(head.object_lock_mode.clone())
            .set_object_lock_retain_until_date(head.object_lock_retain_until_date)
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status.clone())
            .set_tagging(tags.clone());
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
    let mut result = build_request(acl.as_ref()).send().await;
    if let Err(error) = &result {
        if acl.is_some()
            && matches!(
                classify_acl_error(&s3_error_message(error)),
                Some(("unsupported", _))
            )
        {
            result = build_request(None).send().await;
        }
    }
    result.map(|output| output.e_tag).map_err(|error| {
        if error
            .raw_response()
            .is_some_and(|response| matches!(response.status().as_u16(), 409 | 412))
        {
            conflict()
        } else {
            crate::error::AppError::S3Error(format!("Save failed: {error}"))
        }
    })
}

/// `expected_etag`, when given, is the object as the user saw it: the
/// change is made only to that content, and only by a single copy.
#[allow(clippy::too_many_arguments)]
pub async fn set_object_content_type(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    content_type: String,
    expected_etag: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    replace_in_place(
        bucket_name,
        bucket_region,
        key,
        Some(content_type),
        None,
        None,
        expected_etag,
        expected_profile_id,
        profile_state,
        s3_state,
    )
    .await
}

/// An object's properties as the user saw them before changing some.
#[derive(Debug, Clone)]
pub struct SeenProperties {
    pub etag: String,
    pub content_type: Option<String>,
    pub metadata: std::collections::HashMap<String, String>,
    /// As [`ObjectMetadata::last_modified`] reports it.
    pub last_modified: Option<String>,
}

impl SeenProperties {
    /// Whether an object now has the Content-Type, user metadata and
    /// modification time that were seen. No metadata and empty metadata
    /// are the same.
    pub fn matches(
        &self,
        content_type: Option<&str>,
        metadata: Option<&std::collections::HashMap<String, String>>,
        last_modified: Option<&str>,
    ) -> bool {
        content_type == self.content_type.as_deref()
            && metadata.cloned().unwrap_or_default() == self.metadata
            && last_modified == self.last_modified.as_deref()
    }
}

/// The most user metadata an object may carry, keys and values together.
const METADATA_LIMIT: usize = 2048;

/// Replaces an object's user metadata, keeping everything else. Copying an
/// object onto itself keeps its content and so its ETag: the metadata,
/// Content-Type and modification time seen are compared as well, and the
/// copy is made only if the object was not modified since.
#[allow(clippy::too_many_arguments)]
pub async fn set_object_metadata(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    metadata: std::collections::HashMap<String, String>,
    seen: SeenProperties,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let size: usize = metadata.iter().map(|(k, v)| k.len() + v.len()).sum();
    if size > METADATA_LIMIT {
        return Err(crate::error::AppError::ConfigError(format!(
            "User metadata is limited to {METADATA_LIMIT} bytes of keys and values; this is {size}."
        )));
    }
    let etag = seen.etag.clone();
    replace_in_place(
        bucket_name,
        bucket_region,
        key,
        None,
        Some(metadata),
        Some(seen),
        Some(etag),
        expected_profile_id,
        profile_state,
        s3_state,
    )
    .await
}

/// Copies an object onto itself with a new Content-Type, new user metadata,
/// or both; anything not given stays as it is.
#[allow(clippy::too_many_arguments)]
async fn replace_in_place(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    content_type: Option<String>,
    metadata: Option<std::collections::HashMap<String, String>>,
    seen: Option<SeenProperties>,
    expected_etag: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    const MAX_SINGLE_COPY_SIZE: u64 = 5 * 1024 * 1024 * 1024;

    let content_type = content_type
        .map(|value| crate::s3::validate_content_type(&value))
        .transpose()?;
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;

    let head = client
        .head_object()
        .bucket(&bucket_name)
        .key(&key)
        .set_if_match(expected_etag.clone())
        .send()
        .await
        .map_err(|error| {
            if expected_etag.is_some() && error.raw_response().map(|r| r.status().as_u16()) == Some(412) {
                crate::error::AppError::S3Error(
                    "The object changed since it was shown. Refresh and try again; nothing was changed."
                        .to_string(),
                )
            } else {
                crate::error::AppError::S3Error(error.to_string())
            }
        })?;

    if let Some(seen) = &seen {
        let unchanged = seen.matches(
            head.content_type.as_deref(),
            head.metadata.as_ref(),
            head.last_modified.map(|time| time.to_string()).as_deref(),
        );
        if !unchanged {
            return Err(crate::error::AppError::S3Error(
                "The object's properties changed since they were shown. Refresh and try again; nothing was changed."
                    .to_string(),
            ));
        }
    }
    let same_type = content_type
        .as_deref()
        .is_none_or(|value| head.content_type() == Some(value));
    let same_metadata = metadata
        .as_ref()
        .is_none_or(|value| *value == head.metadata.clone().unwrap_or_default());
    if same_type && same_metadata {
        return Ok(());
    }
    // Replacing metadata without a type would leave the service to pick one.
    let content_type = content_type.or_else(|| head.content_type.clone());
    let metadata = metadata.or_else(|| head.metadata.clone());
    if head.e_tag().is_none() {
        return Err(crate::error::AppError::S3Error(format!(
            "Cannot safely change the object's properties because S3 did not return an ETag for s3://{bucket_name}/{key}"
        )));
    }

    let object_size = head
        .content_length()
        .ok_or_else(|| {
            crate::error::AppError::S3Error(format!(
                "S3 did not return the size of s3://{bucket_name}/{key}"
            ))
        })
        .and_then(|value| {
            u64::try_from(value).map_err(|_| {
                crate::error::AppError::S3Error(format!(
                    "S3 returned an invalid negative size for s3://{bucket_name}/{key}"
                ))
            })
        })?;
    if head.sse_customer_algorithm().is_some() {
        return Err(crate::error::AppError::ConfigError(
            "The properties of an SSE-C encrypted object cannot be changed safely because its customer encryption key is not available"
                .to_string(),
        ));
    }

    let acl_headers = match client
        .get_object_acl()
        .bucket(&bucket_name)
        .key(&key)
        .set_version_id(head.version_id.clone())
        .send()
        .await
    {
        Ok(output) => acl_to_preserve(
            &output,
            crate::s3::guard::owner_grant_without_id_is_default(&client),
        )?,
        Err(error) => {
            let error_string = s3_error_message(&error);
            if matches!(classify_acl_error(&error_string), Some(("unsupported", _))) {
                None
            } else {
                return Err(crate::error::AppError::S3Error(format!(
                    "Cannot safely change the object's properties because the current object ACL could not be read and preserved: {error_string}"
                )));
            }
        }
    };

    let copy_source = copy_source(&bucket_name, &key, head.version_id());
    if object_size > MAX_SINGLE_COPY_SIZE && (expected_etag.is_some() || seen.is_some()) {
        // A multipart copy is completed without a condition, so a change
        // made just before could be overwritten.
        return Err(crate::error::AppError::ConfigError(
            "Properties are changed here only for objects up to 5 GiB.".to_string(),
        ));
    }
    if object_size > MAX_SINGLE_COPY_SIZE {
        let content_type = content_type.clone().ok_or_else(|| {
            crate::error::AppError::S3Error("The object reports no Content-Type.".to_string())
        })?;
        multipart_copy_content_type(
            &client,
            &bucket_name,
            &key,
            &content_type,
            &head,
            acl_headers.as_ref(),
        )
        .await?;

        let s3_manager = s3_state.read().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
        return Ok(());
    }

    let build_request = |acl: Option<&CopyAclHeaders>| {
        let mut request = client
            .copy_object()
            .bucket(&bucket_name)
            .key(&key)
            .copy_source(&copy_source)
            .set_content_type(content_type.clone())
            .metadata_directive(MetadataDirective::Replace)
            .tagging_directive(TaggingDirective::Copy)
            .set_copy_source_if_match(expected_etag.clone().or_else(|| head.e_tag.clone()))
            // A change of metadata alone keeps the ETag; the time tells.
            .set_copy_source_if_unmodified_since(seen.as_ref().and(head.last_modified))
            .set_cache_control(head.cache_control.clone())
            .set_content_disposition(head.content_disposition.clone())
            .set_content_encoding(head.content_encoding.clone())
            .set_content_language(head.content_language.clone())
            .set_metadata(metadata.clone())
            .set_website_redirect_location(head.website_redirect_location.clone())
            .set_storage_class(head.storage_class.clone())
            .set_server_side_encryption(head.server_side_encryption.clone())
            .set_ssekms_key_id(head.ssekms_key_id.clone())
            .set_bucket_key_enabled(head.bucket_key_enabled)
            .set_object_lock_mode(head.object_lock_mode.clone())
            .set_object_lock_retain_until_date(head.object_lock_retain_until_date)
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status.clone());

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

    let result = build_request(acl_headers.as_ref()).send().await;
    if let Err(error) = result {
        let error_string = s3_error_message(&error);
        if acl_headers.is_some()
            && matches!(classify_acl_error(&error_string), Some(("unsupported", _)))
        {
            // Object Ownership with ACLs disabled can still return an ACL-like
            // response while rejecting grant headers. Retry without ACL headers;
            // there is no ACL state to lose in that mode.
            build_request(None).send().await.map_err(|retry_error| {
                crate::error::AppError::S3Error(format!(
                    "Changing the object's properties failed after retrying without ACL headers: {retry_error}"
                ))
            })?;
        } else {
            return Err(crate::error::AppError::S3Error(format!(
                "Changing the object's properties failed: {error_string}"
            )));
        }
    }

    {
        let s3_manager = s3_state.read().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
    }

    Ok(())
}

#[derive(serde::Serialize)]
pub struct ObjectMetadata {
    pub key: String,
    pub size: i64,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub e_tag: Option<String>,
    pub storage_class: Option<String>,
    pub user_metadata: std::collections::HashMap<String, String>,
    /// Server-side encryption as the service reports it, such as `aws:kms`.
    /// With KMS the ETag is not the content's MD5.
    #[serde(default)]
    pub server_side_encryption: Option<String>,
}

pub async fn get_object_metadata(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectMetadata> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;

    let result = client
        .head_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await;

    let output = match result {
        Ok(out) => out,
        Err(err) => {
            let error_str = err.to_string();
            // If access denied (403), likely permissions, but could be region mismatch too in some cases.
            // But usually region mismatch is 301 or 400.
            if error_str.contains("403") || error_str.contains("Access Denied") {
                return Err(crate::error::AppError::AccessDenied(error_str));
            }

            // Retry logic
            log::warn!("head_object failed, attempting region discovery: {}", err);
            if let Some(new_client) =
                detect_region_client(&active_profile, &bucket_name, &s3_state).await?
            {
                new_client
                    .head_object()
                    .bucket(&bucket_name)
                    .key(&key)
                    .send()
                    .await
                    .map_err(|e| {
                        let e_str = e.to_string();
                        if e_str.contains("403") || e_str.contains("Access Denied") {
                            crate::error::AppError::AccessDenied(e_str)
                        } else {
                            crate::error::AppError::S3Error(format!("Retry head failed: {}", e_str))
                        }
                    })?
            } else {
                return Err(crate::error::AppError::S3Error(error_str));
            }
        }
    };

    let last_modified = output.last_modified.map(|d| d.to_string());

    // Convert HashMap<String, String> from SDK to standard HashMap
    let user_metadata = output.metadata.unwrap_or_default();

    Ok(ObjectMetadata {
        key,
        size: output.content_length.unwrap_or(0),
        last_modified,
        content_type: output.content_type,
        e_tag: output.e_tag,
        storage_class: output.storage_class.map(|s| s.as_str().to_string()),
        user_metadata: user_metadata.into_iter().collect(),
        server_side_encryption: output
            .server_side_encryption
            .map(|s| s.as_str().to_string()),
    })
}
