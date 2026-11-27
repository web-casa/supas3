use crate::commands::profiles::ProfileState;
use crate::error::Result;
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{
    CompletedMultipartUpload, CompletedPart, Delete, MetadataDirective, ObjectCannedAcl,
    ObjectIdentifier, Permission, TaggingDirective,
};
use aws_sdk_s3::Client;
use std::collections::HashSet;
use std::path::Path;

pub(super) fn validate_operation_profile(expected: Option<&str>, actual: &str) -> Result<()> {
    if expected != Some(actual) {
        return Err(crate::error::AppError::ConfigError(
            "The active profile changed. Copy or select the items again.".to_string(),
        ));
    }
    Ok(())
}

async fn detect_and_cache_bucket_region(
    active_profile: &crate::credentials::Profile,
    bucket_name: &str,
    s3_state: &S3State,
) -> Result<Option<String>> {
    let retry_client = {
        let mut s3_manager = s3_state.write().await;
        s3_manager.get_client(active_profile).await?.clone()
    };

    let detected_region = crate::s3::get_bucket_region(&retry_client, bucket_name)
        .await
        .ok();

    if let Some(ref new_region) = detected_region {
        let mut s3_manager = s3_state.write().await;
        s3_manager.set_bucket_region(active_profile, bucket_name, new_region.clone());
    }

    Ok(detected_region)
}

fn validate_folder_target(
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

fn parse_object_canned_acl(value: &str) -> Result<ObjectCannedAcl> {
    match value {
        "private" => Ok(ObjectCannedAcl::Private),
        "public-read" => Ok(ObjectCannedAcl::PublicRead),
        "public-read-write" => Ok(ObjectCannedAcl::PublicReadWrite),
        "authenticated-read" => Ok(ObjectCannedAcl::AuthenticatedRead),
        "aws-exec-read" => Ok(ObjectCannedAcl::AwsExecRead),
        "bucket-owner-read" => Ok(ObjectCannedAcl::BucketOwnerRead),
        "bucket-owner-full-control" => Ok(ObjectCannedAcl::BucketOwnerFullControl),
        _ => Err(crate::error::AppError::ConfigError(format!(
            "Unsupported object ACL '{}'",
            value
        ))),
    }
}

pub(crate) fn classify_acl_error(error: &str) -> Option<(&'static str, &'static str)> {
    let normalized = error.to_ascii_lowercase();

    if normalized.contains("accesscontrollistnotsupported")
        || normalized.contains("acl is not supported")
        || normalized.contains("acls are not supported")
        || normalized.contains("bucket does not allow acls")
        || normalized.contains("the bucket does not allow acls")
        || normalized.contains("notimplemented")
        || normalized.contains("not implemented")
        || normalized.contains("methodnotallowed")
        || normalized.contains("method not allowed")
        || normalized.contains("xnotimplemented")
    {
        return Some((
            "unsupported",
            "ACL permissions are not supported for this bucket or provider. The bucket may use Object Ownership with ACLs disabled.",
        ));
    }

    if normalized.contains("accessdenied")
        || normalized.contains("access denied")
        || normalized.contains("forbidden")
        || normalized.contains("status code: 403")
        || normalized.contains(" 403")
    {
        return Some((
            "access_denied",
            "Your credentials do not allow viewing or changing ACL permissions for this object.",
        ));
    }

    None
}

pub(crate) fn s3_error_message<E: aws_sdk_s3::error::ProvideErrorMetadata>(
    error: &aws_sdk_s3::error::SdkError<E>,
) -> String {
    match error.as_service_error() {
        Some(service) => format!(
            "{}: {}",
            service.code().unwrap_or("S3Error"),
            service.message().unwrap_or("Request failed"),
        ),
        None => error.to_string(),
    }
}

fn map_acl_error<E: aws_sdk_s3::error::ProvideErrorMetadata>(
    error: aws_sdk_s3::error::SdkError<E>,
) -> crate::error::AppError {
    let error_string = s3_error_message(&error);
    match classify_acl_error(&error_string) {
        // A refusal is not always about the credentials: the service's own
        // words say why, for example that the bucket blocks public access.
        Some(("access_denied", _)) => crate::error::AppError::S3Error(format!(
            "The service refused the change: {error_string}"
        )),
        Some((_, message)) => {
            crate::error::AppError::S3Error(format!("{message} ({error_string})"))
        }
        None => crate::error::AppError::S3Error(error_string),
    }
}

#[derive(Debug, Default)]
pub(crate) struct CopyAclHeaders {
    pub(crate) full_control: Vec<String>,
    pub(crate) read: Vec<String>,
    pub(crate) read_acp: Vec<String>,
    pub(crate) write_acp: Vec<String>,
}

impl CopyAclHeaders {
    pub(crate) fn joined(values: &[String]) -> Option<String> {
        (!values.is_empty()).then(|| values.join(", "))
    }
}

fn quoted_acl_value(kind: &str, value: &str) -> Result<String> {
    if value.chars().any(|character| character.is_control()) {
        return Err(crate::error::AppError::InvalidContent(
            "Object ACL contains an invalid control character".to_string(),
        ));
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("{kind}=\"{escaped}\""))
}

fn acl_grantee_header(grantee: &aws_sdk_s3::types::Grantee) -> Result<String> {
    match grantee.r#type() {
        aws_sdk_s3::types::Type::CanonicalUser => grantee
            .id()
            .ok_or_else(|| {
                crate::error::AppError::InvalidContent(
                    "Object ACL canonical user is missing its ID".to_string(),
                )
            })
            .and_then(|value| quoted_acl_value("id", value)),
        aws_sdk_s3::types::Type::AmazonCustomerByEmail => grantee
            .email_address()
            .ok_or_else(|| {
                crate::error::AppError::InvalidContent(
                    "Object ACL email grantee is missing its address".to_string(),
                )
            })
            .and_then(|value| quoted_acl_value("emailAddress", value)),
        aws_sdk_s3::types::Type::Group => grantee
            .uri()
            .ok_or_else(|| {
                crate::error::AppError::InvalidContent(
                    "Object ACL group grantee is missing its URI".to_string(),
                )
            })
            .and_then(|value| quoted_acl_value("uri", value)),
        other => Err(crate::error::AppError::InvalidContent(format!(
            "Cannot safely preserve unsupported ACL grantee type '{}'",
            other.as_str()
        ))),
    }
}

pub(crate) fn copy_acl_headers(
    output: &aws_sdk_s3::operation::get_object_acl::GetObjectAclOutput,
) -> Result<CopyAclHeaders> {
    let mut headers = CopyAclHeaders::default();
    for grant in output.grants() {
        // A grant that cannot be read whole cannot be kept whole.
        let (Some(grantee), Some(permission)) = (grant.grantee(), grant.permission()) else {
            return Err(crate::error::AppError::InvalidContent(
                "Object ACL has a grant without a grantee or permission".to_string(),
            ));
        };
        let header = acl_grantee_header(grantee)?;

        match permission {
            Permission::FullControl => headers.full_control.push(header),
            Permission::Read => headers.read.push(header),
            Permission::ReadAcp => headers.read_acp.push(header),
            Permission::WriteAcp => headers.write_acp.push(header),
            other => {
                return Err(crate::error::AppError::InvalidContent(format!(
                    "Cannot safely preserve unsupported object ACL permission '{}'",
                    other.as_str()
                )))
            }
        }
    }
    Ok(headers)
}

/// The ACL a copy or a rewrite has to carry over. With `owner_without_id`
/// (IDrive e2), a single FULL_CONTROL grant to a canonical user without an
/// ID is that service's default ACL for new objects (measured: the owner's
/// ID is reported empty) and is not carried over: it names no one
/// who could be written back. Anything else is carried over grant by grant,
/// and an ACL that cannot be read whole is refused.
pub(crate) fn acl_to_preserve(
    output: &aws_sdk_s3::operation::get_object_acl::GetObjectAclOutput,
    owner_without_id: bool,
) -> Result<Option<CopyAclHeaders>> {
    if let ([grant], true) = (output.grants(), owner_without_id) {
        let default = grant.permission() == Some(&Permission::FullControl)
            && grant.grantee().is_some_and(|grantee| {
                grantee.r#type() == &aws_sdk_s3::types::Type::CanonicalUser
                    && grantee.id().is_none_or(str::is_empty)
                    && grantee.uri().is_none()
                    && grantee.email_address().is_none()
            });
        if default {
            return Ok(None);
        }
    }
    copy_acl_headers(output).map(Some)
}

fn copy_source(bucket_name: &str, key: &str, version_id: Option<&str>) -> String {
    let base = format!("{}/{}", bucket_name, urlencoding::encode(key));
    match version_id {
        Some(version_id) => format!("{base}?versionId={}", urlencoding::encode(version_id)),
        None => base,
    }
}

pub(crate) fn encode_object_tags(tags: &[aws_sdk_s3::types::Tag]) -> Option<String> {
    (!tags.is_empty()).then(|| {
        tags.iter()
            .map(|tag| {
                format!(
                    "{}={}",
                    urlencoding::encode(tag.key()),
                    urlencoding::encode(tag.value())
                )
            })
            .collect::<Vec<_>>()
            .join("&")
    })
}

async fn multipart_copy_content_type(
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
    )
    .await
}

async fn multipart_copy_object(
    source: (&Client, &str, &str),
    destination: (&Client, &str, &str),
    content_type: &str,
    head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
    acl_headers: Option<&CopyAclHeaders>,
    destination_etag: Option<&str>,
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
    let mut guard = crate::s3::MultipartUploadGuard::new(
        client.clone(),
        bucket_name,
        key,
        upload_id.to_string(),
    );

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

async fn list_keys_for_permission_target(
    client: &Client,
    bucket_name: &str,
    key: &str,
    is_folder: bool,
) -> Result<Vec<String>> {
    if !is_folder {
        return Ok(vec![key.to_string()]);
    }

    let mut keys: Vec<String> = crate::s3::listing::list_recursive(client, bucket_name, key)
        .await?
        .into_iter()
        .filter_map(|object| object.key)
        .collect();
    if keys.is_empty() {
        keys.push(key.to_string());
    }

    Ok(keys)
}

pub async fn put_object(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    local_path: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    // Get active profile
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    put_object_with_profile(
        bucket_name,
        bucket_region,
        key,
        local_path,
        active_profile,
        &s3_state,
    )
    .await
}

async fn put_object_with_profile(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    local_path: Option<String>,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    // Check cache for bucket region first
    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    // Get S3 client
    let client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref d) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, d)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    crate::s3::guard::before_write(
        &client,
        &bucket_name,
        &key,
        None,
        crate::s3::guard::Operation::Put,
    )
    .await?;
    let content_type = local_path
        .as_ref()
        .map(|_| crate::s3::infer_content_type(&key));
    let mut request = client
        .put_object()
        .if_none_match("*")
        .bucket(&bucket_name)
        .key(&key)
        .set_content_type(content_type.clone());

    if let Some(ref path) = local_path {
        // Upload file
        let body = crate::transfer::manager::file_body(Path::new(path), 0)
            .await
            .map_err(|e| crate::error::AppError::IoError(e.to_string()))?;
        request = request.body(body);
    } else {
        // Create empty object (folder)
        request = request.content_length(0).body(ByteStream::from_static(b""));
    }

    if let Err(err) = request.send().await {
        if matches!(
            active_profile.credential_type,
            crate::credentials::CredentialType::CustomEndpoint { .. }
        ) {
            return Err(crate::error::AppError::S3Error(format!(
                "{}",
                aws_sdk_s3::error::DisplayErrorContext(&err)
            )));
        }
        log::warn!("put_object failed, attempting region discovery: {}", err);

        if let Some(new_region) =
            detect_and_cache_bucket_region(&active_profile, &bucket_name, s3_state).await?
        {
            let new_client = {
                let mut s3_manager = s3_state.write().await;
                s3_manager
                    .get_client_for_region(&active_profile, &new_region)
                    .await?
                    .clone()
            };

            let mut retry_request = new_client
                .put_object()
                .if_none_match("*")
                .bucket(&bucket_name)
                .key(&key)
                .set_content_type(content_type);

            if let Some(ref path) = local_path {
                let body = crate::transfer::manager::file_body(Path::new(path), 0)
                    .await
                    .map_err(|e| crate::error::AppError::IoError(e.to_string()))?;
                retry_request = retry_request.body(body);
            } else {
                retry_request = retry_request
                    .content_length(0)
                    .body(ByteStream::from_static(b""));
            }

            retry_request.send().await.map_err(|e| {
                crate::error::AppError::S3Error(format!(
                    "Retry put failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&e)
                ))
            })?;
        } else {
            return Err(crate::error::AppError::S3Error(format!(
                "{}",
                aws_sdk_s3::error::DisplayErrorContext(&err)
            )));
        }
    }

    {
        let mut s3_manager = s3_state.write().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
    }

    Ok(())
}

pub async fn get_object(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    local_path: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    // Get active profile
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;

    // Check cache for bucket region first
    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    // Get S3 client
    let client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref d) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, d)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    // Get object
    let result = client
        .get_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await;

    let mut output = match result {
        Ok(output) => output,
        Err(err) => {
            log::warn!("get_object failed, attempting region discovery: {}", err);

            if let Some(new_region) =
                detect_and_cache_bucket_region(&active_profile, &bucket_name, &s3_state).await?
            {
                let new_client = {
                    let mut s3_manager = s3_state.write().await;
                    s3_manager
                        .get_client_for_region(&active_profile, &new_region)
                        .await?
                        .clone()
                };

                new_client
                    .get_object()
                    .bucket(&bucket_name)
                    .key(&key)
                    .send()
                    .await
                    .map_err(|e| {
                        crate::error::AppError::S3Error(format!("Retry get failed: {}", e))
                    })?
            } else {
                return Err(crate::error::AppError::S3Error(err.to_string()));
            }
        }
    };

    let destination =
        crate::transfer::download::DownloadDestination::from_path(Path::new(&local_path), false)?;
    let mut download = destination.begin()?;

    // Stream to file
    while let Some(bytes) = output
        .body
        .try_next()
        .await
        .map_err(|e| crate::error::AppError::S3Error(e.to_string()))?
    {
        download
            .write_all(&bytes)
            .await
            .map_err(|e| crate::error::AppError::IoError(e.to_string()))?;
    }

    download.finish_writing().await?;
    download.commit()?;
    Ok(())
}

pub async fn delete_object(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    // Get active profile
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    delete_object_with_profile(bucket_name, bucket_region, key, active_profile, &s3_state).await
}

async fn delete_object_with_profile(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    // Check cache for bucket region first
    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    // Get S3 client
    let client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref d) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, d)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    let result = client
        .delete_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await;

    if let Err(err) = result {
        log::warn!("delete_object failed, attempting region discovery: {}", err);

        if let Some(new_region) =
            detect_and_cache_bucket_region(&active_profile, &bucket_name, s3_state).await?
        {
            let new_client = {
                let mut s3_manager = s3_state.write().await;
                s3_manager
                    .get_client_for_region(&active_profile, &new_region)
                    .await?
                    .clone()
            };

            new_client
                .delete_object()
                .bucket(&bucket_name)
                .key(&key)
                .send()
                .await
                .map_err(|e| {
                    crate::error::AppError::S3Error(format!("Retry delete failed: {}", e))
                })?;
        } else {
            return Err(crate::error::AppError::S3Error(err.to_string()));
        }
    }

    {
        let mut s3_manager = s3_state.write().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
    }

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

    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    validate_operation_profile(expected_profile_id.as_deref(), &active_profile.id)?;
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
    let profile = profile_state
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    validate_operation_profile(Some(&expected_profile_id), &profile.id)?;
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
async fn copy_object_with_profile(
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
        let source_region_resolved = {
            let s3_manager = s3_state.read().await;
            s3_manager.get_bucket_region(&active_profile, &source_bucket)
        }
        .or(source_region.clone());

        let client = {
            let mut s3_manager = s3_state.write().await;
            if let Some(ref r) = source_region_resolved {
                s3_manager
                    .get_client_for_region(&active_profile, r)
                    .await?
                    .clone()
            } else {
                s3_manager.get_client(&active_profile).await?.clone()
            }
        };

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
    // Check cache for bucket region first
    let destination_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(active_profile, destination_bucket)
    }
    .or(destination_region);

    let client = {
        let mut s3_manager = s3_state.write().await;
        // We need the client for the destination region to initiate the copy.
        if let Some(ref d) = destination_region {
            s3_manager
                .get_client_for_region(active_profile, d)
                .await?
                .clone()
        } else {
            s3_manager.get_client(active_profile).await?.clone()
        }
    };

    let source_client = {
        let mut manager = s3_state.write().await;
        let region = manager
            .get_bucket_region(active_profile, source_bucket)
            .or(source_region);
        if let Some(region) = region {
            manager
                .get_client_for_region(active_profile, &region)
                .await?
                .clone()
        } else {
            manager.get_client(active_profile).await?.clone()
        }
    };
    let head = source_client
        .head_object()
        .bucket(source_bucket)
        .key(source_key)
        .send()
        .await
        .map_err(|error| crate::error::AppError::S3Error(error.to_string()))?;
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
    copy_object_from_head(
        (&source_client, source_bucket, source_key),
        (&client, destination_bucket, destination_key),
        &head,
        acl.as_ref(),
        destination_etag,
    )
    .await?;

    {
        let mut s3_manager = s3_state.write().await;
        s3_manager.remove_bucket_cache(&active_profile.id, destination_bucket);
    }

    Ok(etag)
}

async fn copy_object_from_head(
    source: (&Client, &str, &str),
    destination: (&Client, &str, &str),
    head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
    acl: Option<&CopyAclHeaders>,
    destination_etag: Option<&str>,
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
        result.map_err(|error| crate::error::AppError::S3Error(error.to_string()))?;
        Ok(())
    }
}

fn build_delete_request(chunk: &[String]) -> Result<Delete> {
    let mut delete_ids = Vec::new();
    for key in chunk {
        let obj_id = ObjectIdentifier::builder().key(key).build().map_err(|e| {
            crate::error::AppError::S3Error(format!("Invalid object key '{}': {}", key, e))
        })?;
        delete_ids.push(obj_id);
    }

    Delete::builder()
        .set_objects(Some(delete_ids))
        .build()
        .map_err(|e| {
            crate::error::AppError::S3Error(format!("Failed to build delete request: {}", e))
        })
}

fn validate_delete_result(
    bucket_name: &str,
    response: &aws_sdk_s3::operation::delete_objects::DeleteObjectsOutput,
) -> Result<()> {
    let Some(errors) = response.errors.as_ref() else {
        return Ok(());
    };

    if errors.is_empty() {
        return Ok(());
    }

    let failures = errors
        .iter()
        .map(|err| {
            let key = err.key.as_deref().unwrap_or("<unknown>");
            let code = err.code.as_deref().unwrap_or("Unknown");
            let message = err.message.as_deref().unwrap_or("Delete failed");
            format!("{key} ({code}: {message})")
        })
        .collect::<Vec<_>>()
        .join(", ");

    Err(crate::error::AppError::S3Error(format!(
        "Failed to delete some objects in bucket '{}': {}",
        bucket_name, failures
    )))
}

async fn delete_keys_individually(
    client: &aws_sdk_s3::Client,
    bucket_name: &str,
    keys: &[String],
) -> Result<()> {
    for key in keys {
        client
            .delete_object()
            .bucket(bucket_name)
            .key(key)
            .send()
            .await
            .map_err(|err| {
                crate::error::AppError::S3Error(format!(
                    "Fallback delete failed for '{}': {}",
                    key, err
                ))
            })?;
    }

    Ok(())
}

pub async fn delete_objects(
    bucket_name: String,
    bucket_region: Option<String>,
    keys: Vec<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }

    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    delete_objects_with_profile(bucket_name, bucket_region, keys, active_profile, &s3_state).await
}

/// Deletes every object under a folder prefix, the folder's own placeholder
/// included. The whole prefix is listed before anything is deleted, so a
/// listing that fails or exceeds the listing limits deletes nothing. Returns
/// how many objects were deleted.
pub async fn delete_prefix(
    bucket_name: String,
    bucket_region: Option<String>,
    prefix: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<usize> {
    // An empty prefix would be the whole bucket; that is never a folder.
    if prefix.is_empty() || !prefix.ends_with('/') {
        return Err(crate::error::AppError::ConfigError(
            "A folder to delete must be a non-empty prefix ending with '/'.".into(),
        ));
    }
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;

    let region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);
    let client = {
        let mut s3_manager = s3_state.write().await;
        match &region {
            Some(region) => s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
                .clone(),
            None => s3_manager.get_client(&active_profile).await?.clone(),
        }
    };
    let keys: Vec<String> = crate::s3::listing::list_recursive(&client, &bucket_name, &prefix)
        .await?
        .into_iter()
        .filter_map(|object| object.key)
        .collect();
    let count = keys.len();
    if count > 0 {
        delete_objects_with_profile(bucket_name, region, keys, active_profile, &s3_state).await?;
    }
    Ok(count)
}

async fn delete_objects_with_profile(
    bucket_name: String,
    bucket_region: Option<String>,
    keys: Vec<String>,
    active_profile: crate::credentials::Profile,
    s3_state: &S3State,
) -> Result<()> {
    // Check cache for bucket region first
    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref d) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, d)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    let result = async {
        // Delete in batches of 1000. Some S3-compatible providers support single-object
        // deletion but return service errors for DeleteObjects, so fall back per key.
        for chunk in keys.chunks(1000) {
            let delete = build_delete_request(chunk)?;

            let result = client
                .delete_objects()
                .bucket(&bucket_name)
                .delete(delete.clone())
                .send()
                .await;

            match result {
                Ok(output) => validate_delete_result(&bucket_name, &output)?,
                Err(err) => {
                    // Retry logic for bulk delete
                    log::warn!(
                        "delete_objects failed, attempting region discovery: {}",
                        err
                    );
                    let detected_region = {
                        let retry_client = {
                            let mut s3_manager = s3_state.write().await;
                            s3_manager.get_client(&active_profile).await?.clone()
                        };
                        crate::s3::get_bucket_region(&retry_client, &bucket_name)
                            .await
                            .ok()
                    };

                    if let Some(new_region) = detected_region {
                        let new_client = {
                            let mut s3_manager = s3_state.write().await;
                            s3_manager.set_bucket_region(&active_profile, &bucket_name, new_region.clone());
                            s3_manager
                                .get_client_for_region(&active_profile, &new_region)
                                .await?
                                .clone()
                        };

                        match new_client
                            .delete_objects()
                            .bucket(&bucket_name)
                            .delete(delete)
                            .send()
                            .await
                        {
                            Ok(output) => validate_delete_result(&bucket_name, &output)?,
                            Err(retry_err) => {
                                log::warn!(
                                    "delete_objects retry failed, falling back to single deletes: {}",
                                    retry_err
                                );
                                delete_keys_individually(&new_client, &bucket_name, chunk).await?;
                            }
                        }
                    } else {
                        log::warn!(
                             "delete_objects region discovery failed, falling back to single deletes: {}",
                             err
                         );
                        delete_keys_individually(&client, &bucket_name, chunk).await?;
                    }
                }
            }
        }

        Ok(())
    }
    .await;

    {
        let mut s3_manager = s3_state.write().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
    }

    result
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

    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    validate_operation_profile(expected_profile_id.as_deref(), &active_profile.id)?;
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
async fn move_object_with_profile(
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
        let source_region_resolved = {
            let s3_manager = s3_state.read().await;
            s3_manager.get_bucket_region(&active_profile, &source_bucket)
        }
        .or(source_region.clone());

        let client = {
            let mut s3_manager = s3_state.write().await;
            if let Some(ref r) = source_region_resolved {
                s3_manager
                    .get_client_for_region(&active_profile, r)
                    .await?
                    .clone()
            } else {
                s3_manager.get_client(&active_profile).await?.clone()
            }
        };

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
            .write()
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
        let client = {
            let mut manager = s3_state.write().await;
            let region = manager
                .get_bucket_region(&active_profile, &source_bucket)
                .or(source_region);
            match region {
                Some(region) => manager
                    .get_client_for_region(&active_profile, &region)
                    .await?
                    .clone(),
                None => manager.get_client(&active_profile).await?.clone(),
            }
        };
        let result = delete_copied_source(&client, &source_bucket, &source_key, &etag).await;
        s3_state
            .write()
            .await
            .remove_bucket_cache(&active_profile.id, &source_bucket);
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

pub(super) async fn save_object_text(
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
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;

    let resolved_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref region) = resolved_region {
            s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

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

        let mut s3_manager = s3_state.write().await;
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
        let mut s3_manager = s3_state.write().await;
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

#[derive(serde::Serialize)]
pub struct ObjectAclGrant {
    pub grantee_type: Option<String>,
    pub display_name: Option<String>,
    pub id: Option<String>,
    pub uri: Option<String>,
    pub email_address: Option<String>,
    pub permission: Option<String>,
}

#[derive(serde::Serialize)]
pub struct ObjectPermissions {
    pub key: String,
    pub is_folder: bool,
    pub status: String,
    pub message: Option<String>,
    pub owner_display_name: Option<String>,
    pub owner_id: Option<String>,
    pub grants: Vec<ObjectAclGrant>,
    pub target_count: usize,
}

#[derive(serde::Serialize)]
pub struct SetObjectPermissionsResult {
    pub affected_count: usize,
}

pub async fn get_object_permissions(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    is_folder: bool,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectPermissions> {
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;

    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let mut client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref region) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    let mut target_keys =
        match list_keys_for_permission_target(&client, &bucket_name, &key, is_folder).await {
            Ok(keys) => keys,
            Err(err) => {
                log::warn!(
                    "Permission target listing failed, attempting region discovery: {}",
                    err
                );
                if let Some(new_region) =
                    detect_and_cache_bucket_region(&active_profile, &bucket_name, &s3_state).await?
                {
                    client = {
                        let mut s3_manager = s3_state.write().await;
                        s3_manager
                            .get_client_for_region(&active_profile, &new_region)
                            .await?
                            .clone()
                    };
                    list_keys_for_permission_target(&client, &bucket_name, &key, is_folder).await?
                } else {
                    return Err(err);
                }
            }
        };

    target_keys.sort();
    let representative_key = target_keys
        .first()
        .cloned()
        .ok_or_else(|| crate::error::AppError::S3Error("No permission target found".to_string()))?;

    let output = match client
        .get_object_acl()
        .bucket(&bucket_name)
        .key(&representative_key)
        .send()
        .await
    {
        Ok(output) => output,
        Err(err) => {
            let error_string = s3_error_message(&err);
            if let Some((status, message)) = classify_acl_error(&error_string) {
                return Ok(ObjectPermissions {
                    key,
                    is_folder,
                    status: status.to_string(),
                    message: Some(message.to_string()),
                    owner_display_name: None,
                    owner_id: None,
                    grants: Vec::new(),
                    target_count: target_keys.len(),
                });
            }
            return Err(crate::error::AppError::S3Error(error_string));
        }
    };

    let grants = output
        .grants()
        .iter()
        .map(|grant| {
            let grantee = grant.grantee();
            ObjectAclGrant {
                grantee_type: grantee.map(|g| g.r#type().as_str().to_string()),
                display_name: grantee
                    .and_then(|g| g.display_name())
                    .map(|value| value.to_string()),
                id: grantee.and_then(|g| g.id()).map(|value| value.to_string()),
                uri: grantee.and_then(|g| g.uri()).map(|value| value.to_string()),
                email_address: grantee
                    .and_then(|g| g.email_address())
                    .map(|value| value.to_string()),
                permission: grant.permission().map(|value| value.as_str().to_string()),
            }
        })
        .collect();

    Ok(ObjectPermissions {
        key,
        is_folder,
        status: "available".to_string(),
        message: None,
        owner_display_name: output
            .owner()
            .and_then(|owner| owner.display_name())
            .map(|value| value.to_string()),
        owner_id: output
            .owner()
            .and_then(|owner| owner.id())
            .map(|value| value.to_string()),
        grants,
        target_count: target_keys.len(),
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn set_object_permissions(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    is_folder: bool,
    canned_acl: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<SetObjectPermissionsResult> {
    let acl = parse_object_canned_acl(&canned_acl)?;
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;

    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let mut client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref region) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    let target_keys =
        match list_keys_for_permission_target(&client, &bucket_name, &key, is_folder).await {
            Ok(keys) => keys,
            Err(err) => {
                log::warn!(
                    "Permission target listing failed, attempting region discovery: {}",
                    err
                );
                if let Some(new_region) =
                    detect_and_cache_bucket_region(&active_profile, &bucket_name, &s3_state).await?
                {
                    client = {
                        let mut s3_manager = s3_state.write().await;
                        s3_manager
                            .get_client_for_region(&active_profile, &new_region)
                            .await?
                            .clone()
                    };
                    list_keys_for_permission_target(&client, &bucket_name, &key, is_folder).await?
                } else {
                    return Err(err);
                }
            }
        };

    for target_key in &target_keys {
        client
            .put_object_acl()
            .bucket(&bucket_name)
            .key(target_key)
            .acl(acl.clone())
            .send()
            .await
            .map_err(map_acl_error)?;
    }

    {
        let profile_id = active_profile.id.clone();
        let mut s3_manager = s3_state.write().await;
        s3_manager.remove_bucket_cache(&profile_id, &bucket_name);
    }

    Ok(SetObjectPermissionsResult {
        affected_count: target_keys.len(),
    })
}

pub async fn get_object_metadata(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectMetadata> {
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;

    // Check cache for bucket region first
    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let client = {
        let mut s3_manager = s3_state.write().await;
        if let Some(ref d) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, d)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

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
            let detected_region = {
                let retry_client = {
                    let mut s3_manager = s3_state.write().await;
                    s3_manager.get_client(&active_profile).await?.clone()
                };
                crate::s3::get_bucket_region(&retry_client, &bucket_name)
                    .await
                    .ok()
            };

            if let Some(new_region) = detected_region {
                let new_client = {
                    let mut s3_manager = s3_state.write().await;
                    s3_manager.set_bucket_region(&active_profile, &bucket_name, new_region.clone());
                    s3_manager
                        .get_client_for_region(&active_profile, &new_region)
                        .await?
                        .clone()
                };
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

#[cfg(test)]
mod tests {
    #[test]
    fn properties_seen_are_compared_whole() {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("e2iid".to_string(), "1".to_string());
        let seen = super::SeenProperties {
            etag: "\"e\"".into(),
            content_type: Some("text/plain".into()),
            metadata: metadata.clone(),
            last_modified: Some("2026-10-22T10:00:00Z".into()),
        };
        let now = Some("2026-10-22T10:00:00Z");
        assert!(seen.matches(Some("text/plain"), Some(&metadata), now));
        assert!(!seen.matches(Some("text/html"), Some(&metadata), now));
        assert!(!seen.matches(Some("text/plain"), None, now));
        assert!(!seen.matches(
            Some("text/plain"),
            Some(&metadata),
            Some("2026-10-22T10:00:01Z")
        ));
        let bare = super::SeenProperties {
            content_type: None,
            metadata: Default::default(),
            ..seen
        };
        // No metadata reported is the same as none seen.
        assert!(bare.matches(None, None, now));
        assert!(!bare.matches(Some("application/octet-stream"), None, now));
    }

    use super::{
        classify_acl_error, copy_source, encode_object_tags, multipart_copy_content_type,
        quoted_acl_value,
    };
    use crate::credentials::{CredentialType, Profile};
    use aws_sdk_s3::primitives::ByteStream;
    use aws_sdk_s3::types::{Tag, Tagging};

    #[test]
    fn e2s_owner_grant_without_an_id_is_its_default_acl() {
        use super::acl_to_preserve;
        use aws_sdk_s3::operation::get_object_acl::GetObjectAclOutput;
        use aws_sdk_s3::types::{Grant, Grantee, Owner, Permission, Type};
        let grant = |id: Option<&str>, permission: Permission| {
            let mut grantee = Grantee::builder().r#type(Type::CanonicalUser);
            if let Some(id) = id {
                grantee = grantee.id(id);
            }
            Grant::builder()
                .permission(permission)
                .grantee(grantee.build().unwrap())
                .build()
        };
        let acl = |grants: Vec<Grant>| {
            GetObjectAclOutput::builder()
                .owner(Owner::builder().id("owner").build())
                .set_grants(Some(grants))
                .build()
        };
        // The owner's grant, by ID, is carried over as it always was.
        let own = acl(vec![grant(Some("owner"), Permission::FullControl)]);
        assert!(acl_to_preserve(&own, false).unwrap().is_some());
        // e2: the owner's grant without an ID is the default there only.
        let e2 = acl(vec![grant(None, Permission::FullControl)]);
        assert!(acl_to_preserve(&e2, true).unwrap().is_none());
        assert!(acl_to_preserve(&e2, false).is_err());
        // Another grant beside it is carried over, or refused if unreadable.
        let shared = acl(vec![
            grant(Some("owner"), Permission::FullControl),
            grant(Some("friend"), Permission::Read),
        ]);
        assert!(acl_to_preserve(&shared, true).unwrap().is_some());
        let with_e2_owner = acl(vec![
            grant(None, Permission::FullControl),
            grant(Some("friend"), Permission::Read),
        ]);
        assert!(acl_to_preserve(&with_e2_owner, true).is_err());
        // A grant with no permission is malformed.
        let malformed = acl(vec![
            grant(Some("owner"), Permission::FullControl),
            Grant::builder()
                .grantee(
                    Grantee::builder()
                        .r#type(Type::CanonicalUser)
                        .id("x")
                        .build()
                        .unwrap(),
                )
                .build(),
        ]);
        assert!(acl_to_preserve(&malformed, true).is_err());
        // Someone else's single grant is not the default.
        let other = acl(vec![grant(Some("someone"), Permission::FullControl)]);
        assert!(acl_to_preserve(&other, false).unwrap().is_some());
    }

    #[test]
    fn copy_source_encodes_keys_and_pins_versioned_objects() {
        assert_eq!(
            copy_source("bucket", "folder/a file#.txt", None),
            "bucket/folder%2Fa%20file%23.txt"
        );
        assert_eq!(
            copy_source("bucket", "folder/a.txt", Some("version+one=")),
            "bucket/folder%2Fa.txt?versionId=version%2Bone%3D"
        );
    }

    #[test]
    fn multipart_copy_tag_header_is_url_encoded() {
        let tags = vec![
            Tag::builder()
                .key("team name")
                .value("web+docs")
                .build()
                .unwrap(),
            Tag::builder().key("empty").value("").build().unwrap(),
        ];

        assert_eq!(
            encode_object_tags(&tags).as_deref(),
            Some("team%20name=web%2Bdocs&empty=")
        );
        assert_eq!(encode_object_tags(&[]), None);
    }

    #[test]
    fn acl_preservation_escapes_values_and_classifies_provider_errors() {
        assert_eq!(
            quoted_acl_value("id", "user\\\"one").unwrap(),
            "id=\"user\\\\\\\"one\""
        );
        assert!(quoted_acl_value("id", "bad\nvalue").is_err());
        assert_eq!(
            classify_acl_error("AccessControlListNotSupported"),
            Some((
                "unsupported",
                "ACL permissions are not supported for this bucket or provider. The bucket may use Object Ownership with ACLs disabled."
            ))
        );
        assert!(matches!(
            classify_acl_error("403 AccessDenied"),
            Some(("access_denied", _))
        ));
    }

    /// Run with SUPAS3_S3_TEST_ENDPOINT=http://127.0.0.1:<port> against MinIO.
    #[tokio::test]
    #[ignore = "requires an S3-compatible integration-test endpoint"]
    async fn multipart_content_type_copy_preserves_object_state() {
        let endpoint = std::env::var("SUPAS3_S3_TEST_ENDPOINT")
            .expect("SUPAS3_S3_TEST_ENDPOINT must identify the test S3 endpoint");
        let access_key =
            std::env::var("SUPAS3_S3_TEST_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".into());
        let secret_key =
            std::env::var("SUPAS3_S3_TEST_SECRET_KEY").unwrap_or_else(|_| "minioadmin".into());
        let profile = Profile::new(
            "content-type-integration".to_string(),
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint,
                access_key_id: access_key,
                secret_access_key: secret_key,
            },
            Some("us-east-1".to_string()),
        );
        let sdk_config = crate::s3::client::load_sdk_config(&profile, None).await;
        let client = crate::s3::client::client_from_sdk_config(&sdk_config, &profile);
        let bucket = format!("supas3-content-type-{}", uuid::Uuid::new_v4().simple());
        let key = "folder/a file.bin";
        client
            .create_bucket()
            .bucket(&bucket)
            .send()
            .await
            .expect("test bucket should be created");

        let path = std::env::temp_dir().join(format!(
            "supas3-content-type-{}.bin",
            uuid::Uuid::new_v4().simple()
        ));
        let file = tokio::fs::File::create(&path)
            .await
            .expect("sparse test file should be created");
        let size = 129 * 1024 * 1024;
        file.set_len(size)
            .await
            .expect("sparse test file should be sized");
        drop(file);

        client
            .put_object()
            .bucket(&bucket)
            .key(key)
            .content_type("application/octet-stream")
            .cache_control("max-age=60")
            .metadata("owner", "supas3")
            .body(
                ByteStream::from_path(&path)
                    .await
                    .expect("test body should be readable"),
            )
            .send()
            .await
            .expect("source object should be uploaded");
        client
            .put_object_tagging()
            .bucket(&bucket)
            .key(key)
            .tagging(
                Tagging::builder()
                    .tag_set(
                        Tag::builder()
                            .key("team name")
                            .value("web+docs")
                            .build()
                            .unwrap(),
                    )
                    .build()
                    .unwrap(),
            )
            .send()
            .await
            .expect("source tags should be applied");

        let head = client
            .head_object()
            .bucket(&bucket)
            .key(key)
            .send()
            .await
            .expect("source metadata should be readable");
        multipart_copy_content_type(
            &client,
            &bucket,
            key,
            "text/html; charset=utf-8",
            &head,
            None,
        )
        .await
        .expect("multipart copy should complete");

        let copied = client
            .head_object()
            .bucket(&bucket)
            .key(key)
            .send()
            .await
            .expect("copied metadata should be readable");
        assert_eq!(copied.content_length(), Some(size as i64));
        assert_eq!(copied.content_type(), Some("text/html; charset=utf-8"));
        assert_eq!(copied.cache_control(), Some("max-age=60"));
        assert_eq!(
            copied
                .metadata()
                .and_then(|metadata| metadata.get("owner"))
                .map(String::as_str),
            Some("supas3")
        );

        let tags = client
            .get_object_tagging()
            .bucket(&bucket)
            .key(key)
            .send()
            .await
            .expect("copied tags should be readable");
        assert_eq!(tags.tag_set().len(), 1);
        assert_eq!(tags.tag_set()[0].key(), "team name");
        assert_eq!(tags.tag_set()[0].value(), "web+docs");
        let incomplete = client
            .list_multipart_uploads()
            .bucket(&bucket)
            .send()
            .await
            .expect("multipart uploads should be listable");
        assert!(incomplete.uploads().is_empty());

        client
            .delete_object()
            .bucket(&bucket)
            .key(key)
            .send()
            .await
            .expect("test object should be deleted");
        client
            .delete_bucket()
            .bucket(&bucket)
            .send()
            .await
            .expect("test bucket should be deleted");
        tokio::fs::remove_file(path)
            .await
            .expect("sparse test file should be deleted");
    }
}

#[cfg(test)]
mod operation_profile_tests {
    use super::validate_operation_profile;

    #[test]
    fn recursive_targets_cannot_point_inside_the_source_folder() {
        for destination in ["folder", "folder/", "folder/nested", "folder/nested/"] {
            assert!(
                super::validate_folder_target("bucket", "folder/", "bucket", destination).is_err()
            );
        }
        for (bucket, key) in [
            ("other", "folder/nested/"),
            ("bucket", "folder-copy/"),
            ("bucket", "sibling/"),
        ] {
            assert!(super::validate_folder_target("bucket", "folder/", bucket, key).is_ok());
        }
        assert!(super::validate_folder_target("bucket", "file", "bucket", "file-copy").is_ok());
    }

    #[test]
    fn rejects_operations_from_a_different_profile() {
        assert!(validate_operation_profile(Some("profile-a"), "profile-b").is_err());
        assert!(validate_operation_profile(Some("profile-a"), "profile-a").is_ok());
        assert!(validate_operation_profile(None, "profile-a").is_err());
    }
}

#[cfg(test)]
mod move_profile_tests {
    use super::*;
    use crate::credentials::{CredentialType, Profile, ProfileManager};
    use crate::s3::S3ClientManager;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn changed_move_source_is_never_deleted_unconditionally() {
        let (client, server) =
            crate::commands::test_s3::scripted_client(vec![crate::commands::test_s3::response(
                412,
                "",
                "<Error><Code>PreconditionFailed</Code></Error>",
            )])
            .await;
        let error = delete_copied_source(&client, "bucket", "source", "\"copied\"")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("destination copy remains"));
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("if-match: \"copied\""));
    }

    #[tokio::test]
    async fn move_keeps_its_profile_when_selection_changes_after_copy() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let directory =
            std::env::temp_dir().join(format!("supas3-move-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut profiles = ProfileManager::new(directory.clone(), true).unwrap();
        let profile = profiles
            .add_profile(Profile::new(
                "A".into(),
                CredentialType::CustomEndpoint {
                    endpoint_url: endpoint,
                    access_key_id: "TEST-A".into(),
                    secret_access_key: "test-secret".into(),
                },
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();
        let other = profiles
            .add_profile(Profile::new(
                "B".into(),
                CredentialType::Environment,
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();
        profiles.set_active_profile(&profile.id).await.unwrap();
        let captured = profiles.get_active_profile().await.unwrap().unwrap();
        let profiles = Arc::new(RwLock::new(profiles));
        let server_profiles = profiles.clone();
        let other_id = other.id.clone();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            // A generic custom endpoint cannot be trusted to enforce the copy
            // and delete conditions, so the destination and the source are
            // each checked with a HEAD before the write.
            for _ in 0..6 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).await.unwrap();
                    request.push(byte[0]);
                }
                let request = String::from_utf8(request).unwrap();
                let (status, body) = if request.starts_with("PUT ") {
                    server_profiles
                        .write()
                        .await
                        .set_active_profile(&other_id)
                        .await
                        .unwrap();
                    ("200 OK", "<CopyObjectResult><ETag>&quot;test&quot;</ETag><LastModified>2026-01-01T00:00:00Z</LastModified></CopyObjectResult>")
                } else if request.starts_with("GET ") {
                    (
                        "200 OK",
                        "<AccessControlPolicy><AccessControlList/></AccessControlPolicy>",
                    )
                } else if request.starts_with("HEAD /bucket/dest.txt") {
                    ("404 Not Found", "")
                } else {
                    ("200 OK", "")
                };
                requests.push(request);
                let response = format!(
                    "HTTP/1.1 {status}\r\nETag: \"test\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            move_object_with_profile(
                "bucket".into(),
                Some("us-east-1".into()),
                "source.txt".into(),
                "bucket".into(),
                Some("us-east-1".into()),
                "dest.txt".into(),
                captured,
                &s3,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("HEAD /bucket/source.txt"));
        assert!(requests[2].starts_with("HEAD /bucket/dest.txt"));
        assert!(requests[3].starts_with("PUT /bucket/dest.txt"));
        assert!(requests[4].starts_with("HEAD /bucket/source.txt"));
        assert!(requests[5].starts_with("DELETE /bucket/source.txt"));
        assert!(requests[5].contains("if-match: \"test\""));
        assert!(requests
            .iter()
            .all(|request| request.contains("Credential=TEST-A/")));
        assert_eq!(
            profiles
                .read()
                .await
                .get_active_profile()
                .await
                .unwrap()
                .unwrap()
                .id,
            other.id
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod text_save_tests {
    use super::save_object_text;
    use crate::commands::test_s3::{response, scripted_client};

    fn head(etag: &str) -> String {
        response(200, &format!("ETag: {etag}\r\nContent-Type: text/plain\r\nCache-Control: max-age=60\r\nx-amz-meta-owner: supas3\r\nx-amz-version-id: v1\r\n"), "")
    }

    fn acl() -> String {
        response(200, "", "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>")
    }

    fn tags() -> String {
        response(200, "", "<Tagging><TagSet><Tag><Key>team name</Key><Value>web+docs</Value></Tag></TagSet></Tagging>")
    }

    #[tokio::test]
    async fn save_preserves_attributes_and_returns_the_written_etag() {
        let (client, server) = scripted_client(vec![
            head("\"old\""),
            acl(),
            tags(),
            response(200, "ETag: \"new\"\r\n", ""),
        ])
        .await;
        assert_eq!(
            save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
                .await
                .unwrap()
                .as_deref(),
            Some("\"new\"")
        );
        let requests = server.await.unwrap();
        assert!(requests[1].contains("versionId=v1"));
        assert!(requests[2].contains("versionId=v1"));
        let put = requests[3].to_ascii_lowercase();
        assert!(put.starts_with("put /bucket/file.txt"));
        for header in [
            "if-match: \"old\"",
            "content-type: text/plain",
            "cache-control: max-age=60",
            "x-amz-meta-owner: supas3",
            "x-amz-grant-full-control: id=\"owner\"",
            "x-amz-tagging: team%20name=web%2bdocs",
        ] {
            assert!(put.contains(header), "Missing {header}: {put}");
        }
        assert!(put.contains("edited"));
    }

    #[tokio::test]
    async fn disabled_acls_retry_without_grants_and_keep_the_write_condition() {
        let (client, server) = scripted_client(vec![
            head("\"old\""), acl(), tags(),
            response(400, "", "<Error><Code>AccessControlListNotSupported</Code><Message>ACLs are disabled</Message></Error>"),
            response(200, "ETag: \"new\"\r\n", ""),
        ]).await;
        assert_eq!(
            save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
                .await
                .unwrap()
                .as_deref(),
            Some("\"new\"")
        );
        let requests = server.await.unwrap();
        assert!(requests[3].contains("x-amz-grant-full-control:"));
        assert!(!requests[4].contains("x-amz-grant-"));
        assert!(requests[4].contains("if-match: \"old\""));
        assert!(requests[4].contains("x-amz-tagging: team%20name=web%2Bdocs"));
    }

    #[tokio::test]
    async fn providers_without_acls_or_tags_can_still_save_conditionally() {
        let unsupported = response(501, "", "<Error><Code>NotImplemented</Code></Error>");
        let (client, server) = scripted_client(vec![
            head("\"old\""),
            unsupported.clone(),
            unsupported,
            response(200, "ETag: \"new\"\r\n", ""),
        ])
        .await;
        save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert!(!requests[3].contains("x-amz-grant-"));
        assert!(requests[3].contains("if-match: \"old\""));
    }

    #[tokio::test]
    async fn changed_objects_are_rejected_before_writing() {
        let (client, server) = scripted_client(vec![head("\"changed\"")]).await;
        let error = save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("changed since it was opened"));
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_concurrent_write_is_reported_as_a_conflict() {
        let (client, server) = scripted_client(vec![
            head("\"old\""),
            acl(),
            tags(),
            response(412, "", "<Error><Code>PreconditionFailed</Code></Error>"),
        ])
        .await;
        let error = save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("changed since it was opened"));
        assert_eq!(server.await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn unreadable_permissions_prevent_a_destructive_save() {
        let (client, server) = scripted_client(vec![
            head("\"old\""),
            response(403, "", "<Error><Code>AccessDenied</Code></Error>"),
        ])
        .await;
        let error = save_object_text(&client, "bucket", "file.txt", "edited".into(), "\"old\"")
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("permissions could not be preserved"));
        assert_eq!(server.await.unwrap().len(), 2);
    }
}

#[cfg(test)]
mod large_copy_tests {
    use super::copy_object_from_head;
    use crate::commands::test_s3::{response, scripted_client};
    use aws_sdk_s3::operation::head_object::HeadObjectOutput;

    const LARGE_SIZE: u64 = 5 * 1024 * 1024 * 1024 + 1;

    #[tokio::test]
    async fn ordinary_copy_preserves_acl_and_refuses_destination_replacement() {
        let (client, server) = scripted_client(vec![response(
            200,
            "",
            "<CopyObjectResult><ETag>&quot;copy&quot;</ETag></CopyObjectResult>",
        )])
        .await;
        let acl = super::CopyAclHeaders {
            read: vec!["uri=\"http://acs.amazonaws.com/groups/global/AllUsers\"".into()],
            ..Default::default()
        };
        copy_object_from_head(
            (&client, "source", "file"),
            (&client, "dest", "file"),
            &head(10),
            Some(&acl),
            None,
        )
        .await
        .unwrap();
        let requests = server.await.unwrap();
        assert!(requests[0].contains("if-none-match: *"));
        assert!(requests[0]
            .contains("x-amz-grant-read: uri=\"http://acs.amazonaws.com/groups/global/AllUsers\""));
    }

    fn head(size: u64) -> HeadObjectOutput {
        HeadObjectOutput::builder()
            .content_length(size as i64)
            .e_tag("\"source\"")
            .version_id("v1")
            .content_type("text/plain")
            .cache_control("max-age=60")
            .metadata("owner", "supas3")
            .build()
    }

    fn start_responses() -> Vec<String> {
        vec![
            response(200, "", "<Tagging><TagSet><Tag><Key>team</Key><Value>docs</Value></Tag></TagSet></Tagging>"),
            response(200, "", "<InitiateMultipartUploadResult><UploadId>upload</UploadId></InitiateMultipartUploadResult>"),
        ]
    }

    #[tokio::test]
    async fn large_copy_uses_contiguous_parts_and_preserves_metadata() {
        let plan = crate::s3::plan_multipart_upload(LARGE_SIZE).unwrap();
        let mut responses = start_responses();
        responses.extend(plan.parts.iter().map(|_| {
            response(
                200,
                "",
                "<CopyPartResult><ETag>&quot;part&quot;</ETag></CopyPartResult>",
            )
        }));
        responses.push(response(200, "", "<CompleteMultipartUploadResult><ETag>&quot;complete&quot;</ETag></CompleteMultipartUploadResult>"));
        let (client, server) = scripted_client(responses).await;
        copy_object_from_head(
            (&client, "source", "original.txt"),
            (&client, "destination", "renamed.txt"),
            &head(LARGE_SIZE),
            None,
            None,
        )
        .await
        .unwrap();
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /source/original.txt?tagging"));
        assert!(requests[0].contains("versionId=v1"));
        assert!(requests[1].starts_with("POST /destination/renamed.txt?uploads"));
        for header in [
            "content-type: text/plain",
            "cache-control: max-age=60",
            "x-amz-meta-owner: supas3",
            "x-amz-tagging: team=docs",
        ] {
            assert!(requests[1].contains(header));
        }
        for (request, part) in requests[2..requests.len() - 1].iter().zip(plan.parts) {
            assert!(request.starts_with("PUT /destination/renamed.txt?"));
            assert!(request.contains("x-amz-copy-source: source/original.txt?versionId=v1"));
            assert!(request.contains("x-amz-copy-source-if-match: \"source\""));
            assert!(request.contains(&format!(
                "x-amz-copy-source-range: bytes={}-{}",
                part.offset,
                part.offset + part.length - 1
            )));
        }
        assert!(requests
            .last()
            .unwrap()
            .starts_with("POST /destination/renamed.txt?uploadId=upload"));
    }

    #[tokio::test]
    async fn failed_large_copy_aborts_without_completing_or_deleting_the_source() {
        let mut responses = start_responses();
        responses.push(response(
            412,
            "",
            "<Error><Code>PreconditionFailed</Code></Error>",
        ));
        responses.push(response(204, "", ""));
        let (client, server) = scripted_client(responses).await;
        assert!(copy_object_from_head(
            (&client, "source", "original.txt"),
            (&client, "destination", "renamed.txt"),
            &head(LARGE_SIZE),
            None,
            None,
        )
        .await
        .is_err(),);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[3].starts_with("DELETE /destination/renamed.txt?"));
        assert!(requests[3].contains("uploadId=upload"));
    }

    #[tokio::test]
    async fn objects_at_the_single_copy_limit_keep_using_copy_object() {
        let (client, server) = scripted_client(vec![response(
            200,
            "",
            "<CopyObjectResult><ETag>&quot;copy&quot;</ETag></CopyObjectResult>",
        )])
        .await;
        copy_object_from_head(
            (&client, "source", "original.txt"),
            (&client, "destination", "renamed.txt"),
            &head(LARGE_SIZE - 1),
            None,
            None,
        )
        .await
        .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("PUT /destination/renamed.txt"));
        assert!(requests[0].contains("x-amz-copy-source: source/original.txt?versionId=v1"));
    }
}

#[cfg(test)]
mod partial_delete_tests {
    use super::delete_objects_with_profile;
    use crate::commands::test_s3::{response, scripted_endpoint};
    use crate::credentials::{CredentialType, Profile};
    use crate::s3::{FolderContent, S3ClientManager};
    use std::sync::Arc;
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn partial_delete_reports_the_failed_key_and_invalidates_cached_results() {
        let (endpoint, server) = scripted_endpoint(vec![response(200, "", "<DeleteResult><Deleted><Key>deleted.txt</Key></Deleted><Error><Key>denied.txt</Key><Code>AccessDenied</Code><Message>Denied</Message></Error></DeleteResult>")]).await;
        let profile = Profile::new(
            "test".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint,
                access_key_id: "TEST".into(),
                secret_access_key: "test-secret".into(),
            },
            Some("us-east-1".into()),
        );
        let mut manager = S3ClientManager::new();
        manager.set_sorted_folder_content(
            &profile.id,
            "bucket",
            "",
            "name",
            "asc",
            FolderContent::default(),
        );
        let state = Arc::new(RwLock::new(manager));
        let error = delete_objects_with_profile(
            "bucket".into(),
            None,
            vec!["deleted.txt".into(), "denied.txt".into()],
            profile.clone(),
            &state,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("denied.txt (AccessDenied"));
        assert!(state
            .read()
            .await
            .get_sorted_folder_content(&profile.id, "bucket", "", "name", "asc")
            .is_none());
        assert_eq!(server.await.unwrap().len(), 1);
    }
}

#[cfg(test)]
mod folder_creation_tests {
    use super::put_object_with_profile;
    use crate::commands::test_s3::{response, scripted_endpoint};
    use crate::credentials::{CredentialType, Profile};
    use crate::s3::S3ClientManager;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    #[tokio::test]
    #[ignore = "requires a disposable S3-compatible bucket"]
    async fn folder_round_trip_against_compatibility_endpoint() {
        let bucket = std::env::var("SUPAS3_S3_TEST_BUCKET").unwrap();
        let region = std::env::var("SUPAS3_S3_TEST_REGION").unwrap_or_else(|_| "us-east-1".into());
        let profile = Profile::new(
            "Compatibility test".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: std::env::var("SUPAS3_S3_TEST_ENDPOINT").unwrap(),
                access_key_id: std::env::var("SUPAS3_S3_TEST_ACCESS_KEY").unwrap(),
                secret_access_key: std::env::var("SUPAS3_S3_TEST_SECRET_KEY").unwrap(),
            },
            Some(region),
        );
        let key = format!("supas3-test-{}/", uuid::Uuid::new_v4());
        let state = Arc::new(RwLock::new(S3ClientManager::new()));
        put_object_with_profile(
            bucket.clone(),
            None,
            key.clone(),
            None,
            profile.clone(),
            &state,
        )
        .await
        .unwrap();
        let client = crate::s3::client::build_s3_client(&profile, None)
            .await
            .unwrap();
        let result = client.head_object().bucket(&bucket).key(&key).send().await;
        client
            .delete_object()
            .bucket(&bucket)
            .key(&key)
            .send()
            .await
            .unwrap();
        assert_eq!(result.unwrap().content_length(), Some(0));
    }

    #[tokio::test]
    async fn empty_folder_put_signs_a_fixed_content_length() {
        let (endpoint, server) = scripted_endpoint(vec![response(200, "", "")]).await;
        let profile = Profile::new(
            "Garage".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint,
                access_key_id: "TEST".into(),
                secret_access_key: "test-secret".into(),
            },
            Some("garage".into()),
        );
        let state = Arc::new(RwLock::new(S3ClientManager::new()));
        put_object_with_profile(
            "bucket".into(),
            None,
            "folder/".into(),
            None,
            profile,
            &state,
        )
        .await
        .unwrap();
        let requests = server.await.unwrap();
        let request = requests[0].to_lowercase();
        assert!(request.starts_with("put /bucket/folder/"));
        assert!(request.contains("content-length: 0\r\n"));
        assert!(request.contains("signedheaders=content-length;"));
        assert!(!request.contains("transfer-encoding: chunked"));
    }

    #[tokio::test]
    async fn folder_copy_normalizes_missing_trailing_slash_on_destination() {
        let list_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>bucket</Name>
  <Prefix>src/</Prefix>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>src/nested.txt</Key>
    <ETag>"abc"</ETag>
    <Size>5</Size>
  </Contents>
</ListBucketResult>"#;
        let copy_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CopyObjectResult><ETag>"abc"</ETag></CopyObjectResult>"#;
        let unsupported = response(501, "", "<Error><Code>NotImplemented</Code></Error>");
        let (endpoint, server) = scripted_endpoint(vec![
            // 1. list_recursive
            response(200, "Content-Type: application/xml\r\n", list_xml),
            // 2. head_object(source)
            response(200, "ETag: \"abc\"\r\nContent-Type: text/plain\r\n", ""),
            // 3. get_object_acl(source) -> NotImplemented (ignored)
            unsupported,
            // 4. before_write(HEAD dest) -> 404 (not found)
            response(404, "", ""),
            // 5. copy_object -> must target /bucket/dest/nested.txt, NOT /bucket/destnested.txt
            response(200, "Content-Type: application/xml\r\n", copy_xml),
            // 6. put_object_with_profile for folder marker /bucket/dest/
            response(200, "ETag: \"d41d8cd98f00b204e9800998ecf8427e\"\r\n", ""),
        ])
        .await;
        let profile = Profile::new(
            "Test".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint,
                access_key_id: "TEST".into(),
                secret_access_key: "test-secret".into(),
            },
            Some("us-east-1".into()),
        );
        let state = Arc::new(RwLock::new(S3ClientManager::new()));
        super::copy_object_with_profile(
            "bucket".into(),
            None,
            "src/".into(),
            "bucket".into(),
            None,
            "dest".into(),
            profile,
            &state,
        )
        .await
        .unwrap();
        let requests = server.await.unwrap();
        assert!(
            requests
                .iter()
                .any(|req| req.starts_with("PUT /bucket/dest/nested.txt")),
            "expected child copy under dest/, got: {requests:?}"
        );
        assert!(
            !requests
                .iter()
                .any(|req| req.starts_with("PUT /bucket/destnested.txt")),
            "child must not escape dest/ when destination_key lacks trailing slash"
        );
    }
}
