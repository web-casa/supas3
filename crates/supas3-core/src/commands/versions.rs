use super::{profiles::ProfileState, transfer::TransferState};
use crate::host::{AppHandle, State};
use crate::{
    credentials::Profile,
    error::{AppError, Result},
    s3::{
        versions::{self, Cursor, History, RestoreGuard},
        S3State,
    },
    transfer::{
        remote::{self, RemoteSource},
        TransferJob, TransferStatus, TransferType,
    },
};
use aws_sdk_s3::{error::DisplayErrorContext, Client};
use std::{path::PathBuf, time::Duration};

async fn selected(profiles: &ProfileState, expected: &str) -> Result<Profile> {
    let profile = profiles
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| AppError::ConfigError("Select a profile.".into()))?;
    super::operations::validate_operation_profile(Some(expected), &profile.id)?;
    Ok(profile)
}
async fn client(s3: &S3State, profile: &Profile, region: &str) -> Result<Client> {
    Ok(s3
        .read()
        .await
        .get_client_for_region(profile, region)
        .await?
        .clone())
}

#[allow(clippy::too_many_arguments)]
pub async fn list_object_versions(
    bucket: String,
    region: String,
    key: String,
    cursor: Option<Cursor>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<History> {
    versions::validate_key(&key)?;
    let profile = selected(profile_state.inner(), &expected_profile_id).await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;
    let client = client(s3_state.inner(), &profile, &region).await?;
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        let versioning = versions::versioning(&client, &bucket).await?;
        let (versions, next) = versions::page(&client, &bucket, &key, cursor, 100).await?;
        Ok::<_, AppError>(History {
            versioning,
            versions,
            next,
        })
    })
    .await
    .map_err(|_| AppError::S3Error("Loading history timed out. Try again.".into()))??;
    if selected(profile_state.inner(), &expected_profile_id)
        .await?
        .cache_identity()
        != profile.cache_identity()
    {
        return Err(AppError::ConfigError(
            "Profile settings changed. Load history again.".into(),
        ));
    }
    Ok(result)
}

pub(crate) async fn prepare_restore(
    client: &Client,
    bucket: &str,
    key: &str,
    version_id: &str,
    expected_current_version: &str,
    confirmed: bool,
) -> Result<(RestoreGuard, String, u64)> {
    versions::validate_key(key)?;
    if !confirmed
        || version_id.is_empty()
        || expected_current_version.is_empty()
        || version_id == expected_current_version
    {
        return Err(AppError::ConfigError(
            "Select an older data version and confirm the restore.".into(),
        ));
    }
    tokio::time::timeout(Duration::from_secs(60), async {
        let latest = versions::current(client, bucket, key).await?;
        let guard = RestoreGuard { current_version: expected_current_version.into(), current_etag: latest.etag, deleted: latest.is_delete_marker };
        versions::validate_restore(client, bucket, key, &guard).await?;
        let head = client.head_object().bucket(bucket).key(key).version_id(version_id).send().await
            .map_err(|e| AppError::S3Error(format!("Cannot restore this version. Delete markers, archived or inaccessible versions cannot be read: {}", DisplayErrorContext(&e))))?;
        if head.delete_marker().unwrap_or(false) || head.version_id() != Some(version_id) {
            return Err(AppError::S3Error("Provider did not return the selected data version.".into()));
        }
        let (etag, size) = remote::validate_head(&head)?;
        Ok((guard, etag, size))
    }).await.map_err(|_| AppError::S3Error("Restore preparation timed out; nothing was queued.".into()))?
}

#[allow(clippy::too_many_arguments)]
pub async fn restore_object_version(
    bucket: String,
    region: String,
    key: String,
    version_id: String,
    expected_current_version: String,
    confirmed: bool,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    transfer_state: State<'_, TransferState>,
    app_handle: AppHandle,
) -> Result<String> {
    let profile = selected(profile_state.inner(), &expected_profile_id).await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;
    let client = client(s3_state.inner(), &profile, &region).await?;
    let (guard, etag, size) = prepare_restore(
        &client,
        &bucket,
        &key,
        &version_id,
        &expected_current_version,
        confirmed,
    )
    .await?;
    if selected(profile_state.inner(), &expected_profile_id)
        .await?
        .cache_identity()
        != profile.cache_identity()
    {
        return Err(AppError::ConfigError(
            "Profile settings changed. Refresh history and confirm again.".into(),
        ));
    }
    let mut job = TransferJob::new(
        TransferType::Upload,
        profile.id.clone(),
        bucket.clone(),
        Some(region.clone()),
        key.clone(),
        PathBuf::new(),
        size,
    )
    .with_group(uuid::Uuid::new_v4().to_string(), "Version restore".into());
    job.remote_source = Some(RemoteSource {
        profile_id: profile.id.clone(),
        profile_identity: profile.cache_identity(),
        destination_identity: profile.cache_identity(),
        bucket,
        region,
        key,
        etag,
        size,
        version_id: Some(version_id),
        current_session: true,
    });
    job.restore_guard = Some(guard);
    let id = job.id.clone();
    transfer_state.set_app_handle(app_handle).await;
    transfer_state.try_add_job(job).await?;
    if let Some(job) = transfer_state.get_job(&id).await {
        if let TransferStatus::Failed(error) = job.status {
            return Err(AppError::IoError(error));
        }
    }
    transfer_state
        .inner()
        .clone()
        .process_queue(s3_state.inner().clone(), profile_state.inner().clone())
        .await;
    Ok(id)
}

/// Hard per-version byte ceiling for version text comparison (2 MiB per version;
/// at most 4 MiB total across the two versions in a diff).
pub const MAX_VERSION_DIFF_BYTES: u64 = 2 * 1024 * 1024;
const VERSION_CONTENT_TIMEOUT: Duration = Duration::from_secs(60);

/// Verified UTF-8 text and metadata of one pinned S3 object version.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ObjectVersionText {
    pub content: String,
    pub version_id: String,
    pub e_tag: Option<String>,
    pub content_type: Option<String>,
    pub last_modified: Option<String>,
    pub size_bytes: u64,
}

fn validate_version_id_for_read(version_id: &str) -> Result<()> {
    if version_id.is_empty()
        || version_id.len() > 1024
        || version_id.chars().any(|c| c.is_control())
    {
        return Err(AppError::ConfigError("Invalid object version ID.".into()));
    }
    Ok(())
}

/// Classifies non-retryable `GetObject(?versionId=...)` errors so we fail fast
/// with actionable messages instead of issuing futile region-discovery probes.
fn classify_non_retryable_version_read_error(
    error: &aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::get_object::GetObjectError>,
) -> Option<AppError> {
    use aws_sdk_s3::error::ProvideErrorMetadata as _;

    if let Some(archive_err) = super::operations::classify_archive_read_error(error) {
        return Some(archive_err);
    }
    let raw = error.raw_response();
    let status = raw.map(|r| r.status().as_u16());
    let dm_header = raw
        .and_then(|r| r.headers().get("x-amz-delete-marker"))
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let code = error
        .as_service_error()
        .and_then(|s| s.code())
        .unwrap_or("");

    if status == Some(405) || dm_header || code.eq_ignore_ascii_case("MethodNotAllowed") {
        return Some(AppError::InvalidContent(
            "Selected version is a Delete Marker and has no content.".into(),
        ));
    }
    if status == Some(404)
        || code.eq_ignore_ascii_case("NoSuchVersion")
        || code.eq_ignore_ascii_case("NoSuchKey")
    {
        return Some(AppError::S3Error(
            "The requested object version no longer exists.".into(),
        ));
    }
    if status == Some(403) || code.eq_ignore_ascii_case("AccessDenied") {
        return Some(AppError::AccessDenied(format!(
            "Access denied reading object version: {}",
            DisplayErrorContext(error)
        )));
    }
    if status == Some(400) && code.eq_ignore_ascii_case("InvalidArgument") {
        return Some(AppError::ConfigError(format!(
            "Invalid version argument rejected by storage service: {}",
            DisplayErrorContext(error)
        )));
    }
    None
}

#[derive(Debug)]
pub(crate) enum VersionReadFailure {
    NonRetryable(AppError),
    Retryable(String),
}

pub(crate) async fn read_object_version_with_client(
    client: &Client,
    bucket: &str,
    key: &str,
    version_id: &str,
    deadline: tokio::time::Instant,
) -> std::result::Result<ObjectVersionText, VersionReadFailure> {
    versions::validate_key(key).map_err(VersionReadFailure::NonRetryable)?;
    validate_version_id_for_read(version_id).map_err(VersionReadFailure::NonRetryable)?;

    let send_res = tokio::time::timeout_at(
        deadline,
        client
            .get_object()
            .bucket(bucket)
            .key(key)
            .version_id(version_id)
            .send(),
    )
    .await
    .map_err(|_| {
        VersionReadFailure::NonRetryable(AppError::S3Error(
            "Reading object version timed out.".into(),
        ))
    })?;

    let response = match send_res {
        Ok(res) => res,
        Err(sdk_err) => {
            if let Some(non_retryable) = classify_non_retryable_version_read_error(&sdk_err) {
                return Err(VersionReadFailure::NonRetryable(non_retryable));
            }
            return Err(VersionReadFailure::Retryable(
                DisplayErrorContext(&sdk_err).to_string(),
            ));
        }
    };

    if response.delete_marker().unwrap_or(false) {
        return Err(VersionReadFailure::NonRetryable(AppError::InvalidContent(
            "Selected version is a Delete Marker and has no content.".into(),
        )));
    }
    // Strict version_id match (never unwrap_or("null")): unversioned buckets or
    // endpoints that ignore `?versionId` omit `x-amz-version-id` and are rejected.
    if response.version_id() != Some(version_id) {
        return Err(VersionReadFailure::NonRetryable(AppError::S3Error(
            "Provider did not return the requested object version.".into(),
        )));
    }

    let content_length = match response.content_length() {
        Some(len) if len < 0 => {
            return Err(VersionReadFailure::NonRetryable(AppError::S3Error(
                "Provider returned a malformed negative Content-Length header.".into(),
            )));
        }
        Some(len) => Some(len as u64),
        None => None,
    };
    if content_length.is_some_and(|len| len > MAX_VERSION_DIFF_BYTES) {
        return Err(VersionReadFailure::NonRetryable(AppError::InvalidContent(
            format!(
                "Version exceeds the 2 MiB diff size limit ({} bytes). Download the version to compare locally.",
                content_length.unwrap_or(0)
            ),
        )));
    }

    let initial_cap = content_length
        .unwrap_or(0)
        .min(MAX_VERSION_DIFF_BYTES)
        .try_into()
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    let e_tag = response.e_tag.clone();
    let content_type = response.content_type.clone();
    let last_modified = response.last_modified.map(|d| d.to_string());
    let mut body = response.body;

    loop {
        let next = tokio::time::timeout_at(deadline, body.try_next())
            .await
            .map_err(|_| {
                VersionReadFailure::NonRetryable(AppError::S3Error(
                    "Reading object version timed out.".into(),
                ))
            })?
            .map_err(|e| {
                VersionReadFailure::NonRetryable(AppError::S3Error(format!(
                    "Failed while streaming version: {e}"
                )))
            })?;
        let Some(chunk) = next else {
            break;
        };
        if !super::objects::preview_chunk_fits(bytes.len(), chunk.len(), MAX_VERSION_DIFF_BYTES) {
            return Err(VersionReadFailure::NonRetryable(AppError::InvalidContent(
                "Version stream exceeded the 2 MiB diff size limit. Download the version to compare locally.".into(),
            )));
        }
        bytes.extend_from_slice(&chunk);
    }

    let size_bytes = bytes.len() as u64;
    if let Some(expected_len) = content_length {
        if size_bytes != expected_len {
            return Err(VersionReadFailure::NonRetryable(AppError::S3Error(
                format!(
                    "Incomplete object version stream received ({size_bytes} of {expected_len} bytes)."
                ),
            )));
        }
    }
    if super::objects::is_likely_binary_text_mismatch(&bytes) {
        return Err(VersionReadFailure::NonRetryable(AppError::InvalidContent(
            "This object version appears to contain binary data and cannot be diffed as text."
                .into(),
        )));
    }
    let content = String::from_utf8(bytes).map_err(|_| {
        VersionReadFailure::NonRetryable(AppError::InvalidContent(
            "This object version is not valid UTF-8 text and cannot be diffed as text.".into(),
        ))
    })?;

    Ok(ObjectVersionText {
        content,
        version_id: version_id.to_string(),
        e_tag,
        content_type,
        last_modified,
        size_bytes,
    })
}

/// Reads a specific object version as bounded UTF-8 text (`<= 2 MiB`) for
/// side-by-side / unified version diffing. Never logs object contents.
#[allow(clippy::too_many_arguments)]
pub async fn get_object_version_content(
    bucket: String,
    bucket_region: Option<String>,
    key: String,
    version_id: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectVersionText> {
    versions::validate_key(&key)?;
    validate_version_id_for_read(&version_id)?;
    let deadline = tokio::time::Instant::now() + VERSION_CONTENT_TIMEOUT;
    let resolved = tokio::time::timeout_at(
        deadline,
        super::context::resolve_selected_bucket_context(
            &expected_profile_id,
            &bucket,
            bucket_region,
            &profile_state,
            &s3_state,
        ),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading object version timed out.".into()))??;

    let result = match read_object_version_with_client(
        &resolved.client,
        &bucket,
        &key,
        &version_id,
        deadline,
    )
    .await
    {
        Ok(text) => text,
        Err(VersionReadFailure::NonRetryable(app_err)) => return Err(app_err),
        Err(VersionReadFailure::Retryable(first_detail)) => {
            if !crate::s3::guard::is_native_aws(&resolved.client) {
                return Err(AppError::S3Error(format!(
                    "Could not read object version: {first_detail}"
                )));
            }
            let (probe_client, reg_gen) = tokio::time::timeout_at(deadline, async {
                let s3_manager = s3_state.read().await;
                let gen = s3_manager.region_generation(&resolved.profile.id);
                let cli = s3_manager.get_client(&resolved.profile).await?.clone();
                Ok::<_, AppError>((cli, gen))
            })
            .await
            .map_err(|_| AppError::S3Error("Reading object version timed out.".into()))??;

            let detected = tokio::time::timeout_at(
                deadline,
                crate::s3::get_bucket_region(&probe_client, &bucket),
            )
            .await
            .ok()
            .and_then(|r| r.ok());

            if let Some(new_region) = detected {
                let retry_client = tokio::time::timeout_at(deadline, async {
                    let s3_manager = s3_state.read().await;
                    s3_manager.set_bucket_region_if_current(
                        &resolved.profile,
                        &bucket,
                        new_region.clone(),
                        reg_gen,
                    );
                    s3_manager
                        .get_client_for_region(&resolved.profile, &new_region)
                        .await
                })
                .await
                .map_err(|_| AppError::S3Error("Reading object version timed out.".into()))??;
                match read_object_version_with_client(
                    &retry_client,
                    &bucket,
                    &key,
                    &version_id,
                    deadline,
                )
                .await
                {
                    Ok(text) => text,
                    Err(VersionReadFailure::NonRetryable(app_err)) => return Err(app_err),
                    Err(VersionReadFailure::Retryable(retry_detail)) => {
                        return Err(AppError::S3Error(format!(
                            "Could not read object version: {retry_detail}"
                        )));
                    }
                }
            } else {
                return Err(AppError::S3Error(format!(
                    "Could not read object version: {first_detail}"
                )));
            }
        }
    };

    if selected(profile_state.inner(), &expected_profile_id)
        .await?
        .cache_identity()
        != resolved.profile.cache_identity()
    {
        return Err(AppError::ConfigError(
            "Profile settings changed while loading version content. Reopen the diff.".into(),
        ));
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{response, scripted_client};
    #[tokio::test]
    async fn restore_requires_confirmation_and_a_different_version_before_requests() {
        let (client, server) = scripted_client(vec![]).await;
        assert!(
            prepare_restore(&client, "bucket", "file", "older", "current", false)
                .await
                .is_err()
        );
        assert!(
            prepare_restore(&client, "bucket", "file", "current", "current", true)
                .await
                .is_err()
        );
        assert!(server.await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn restore_preflight_pins_selected_version_and_never_writes() {
        let listing = "<ListVersionsResult><IsTruncated>false</IsTruncated><Version><Key>file</Key><VersionId>current</VersionId><IsLatest>true</IsLatest><ETag>&quot;now&quot;</ETag></Version></ListVersionsResult>";
        for returned_version in ["old+version", "wrong"] {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nETag: \"old\"\r\nx-amz-version-id: {returned_version}\r\nConnection: close\r\n\r\n");
            let (client, server) = scripted_client(vec![
                response(200, "", listing),
                response(
                    200,
                    "",
                    "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
                ),
                response(200, "", listing),
                head,
            ])
            .await;
            let prepared =
                prepare_restore(&client, "bucket", "file", "old+version", "current", true).await;
            if returned_version == "old+version" {
                let (guard, etag, size) = prepared.unwrap();
                assert_eq!(guard.current_etag.as_deref(), Some("\"now\""));
                assert_eq!(etag, "\"old\"");
                assert_eq!(size, 5);
            } else {
                assert!(prepared.is_err());
            }
            let requests = server.await.unwrap();
            assert!(requests.last().unwrap().contains("versionId=old%2Bversion"));
            assert!(requests
                .iter()
                .all(|r| r.starts_with("GET ") || r.starts_with("HEAD ")));
        }
    }

    #[tokio::test]
    async fn read_object_version_enforces_2mib_delete_marker_strict_version_id_and_binary_guards() {
        let valid_resp = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nETag: \"v1\"\r\nx-amz-version-id: ver-1\r\nConnection: close\r\n\r\nhello world\n".to_string();
        let missing_vid_for_null = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nx-amz-request-id: 1\r\nConnection: close\r\n\r\nhello".to_string();
        let explicit_null_vid = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nx-amz-version-id: null\r\nConnection: close\r\n\r\nhello".to_string();
        let dm_405 = "HTTP/1.1 405 Method Not Allowed\r\nx-amz-delete-marker: true\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        let archive_403 = response(
            403,
            "Content-Type: application/xml\r\n",
            "<Error><Code>InvalidObjectState</Code><Message>The operation is not valid for the object's storage class</Message></Error>",
        );
        let too_large_hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-version-id: ver-big\r\nConnection: close\r\n\r\n",
            MAX_VERSION_DIFF_BYTES + 1
        );
        let binary_resp = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nx-amz-version-id: ver-bin\r\nConnection: close\r\n\r\n\x00\x01\x02\x03".to_string();

        let (client, server) = scripted_client(vec![
            valid_resp,
            missing_vid_for_null,
            explicit_null_vid,
            dm_405,
            archive_403,
            too_large_hdr,
            binary_resp,
        ])
        .await;

        let dl = tokio::time::Instant::now() + Duration::from_secs(30);

        // Control chars / empty version_id rejected before network.
        assert!(read_object_version_with_client(&client, "b", "k", "", dl)
            .await
            .is_err());
        assert!(
            read_object_version_with_client(&client, "b", "k", "ver\n1", dl)
                .await
                .is_err()
        );

        // 1. Valid UTF-8 version
        let ok = read_object_version_with_client(&client, "b", "k", "ver-1", dl)
            .await
            .unwrap();
        assert_eq!(ok.content, "hello world\n");
        assert_eq!(ok.version_id, "ver-1");
        assert_eq!(ok.size_bytes, 12);

        // 2. Requesting "null" when server omits x-amz-version-id MUST be rejected (no unwrap_or("null"))
        assert!(
            read_object_version_with_client(&client, "b", "k", "null", dl)
                .await
                .is_err()
        );

        // 3. Explicit x-amz-version-id: null succeeds
        let ok_null = read_object_version_with_client(&client, "b", "k", "null", dl)
            .await
            .unwrap();
        assert_eq!(ok_null.content, "hello");

        // 4. 405 Delete Marker -> non-retryable InvalidContent
        let VersionReadFailure::NonRetryable(dm_err) =
            read_object_version_with_client(&client, "b", "k", "ver-dm", dl)
                .await
                .unwrap_err()
        else {
            panic!("must classify as NonRetryable");
        };
        assert!(matches!(dm_err, AppError::InvalidContent(_)));

        // 5. InvalidObjectState -> non-retryable ArchiveBlocked
        let VersionReadFailure::NonRetryable(arch_err) =
            read_object_version_with_client(&client, "b", "k", "ver-arch", dl)
                .await
                .unwrap_err()
        else {
            panic!("must classify as NonRetryable");
        };
        assert!(matches!(arch_err, AppError::ArchiveBlocked(_)));

        // 6. > 2 MiB -> InvalidContent (diff size limit)
        let VersionReadFailure::NonRetryable(big_err) =
            read_object_version_with_client(&client, "b", "k", "ver-big", dl)
                .await
                .unwrap_err()
        else {
            panic!("must classify as NonRetryable");
        };
        assert!(
            matches!(&big_err, AppError::InvalidContent(m) if m.contains("2 MiB")),
            "{big_err}"
        );

        // 7. Binary content -> InvalidContent
        let VersionReadFailure::NonRetryable(bin_err) =
            read_object_version_with_client(&client, "b", "k", "ver-bin", dl)
                .await
                .unwrap_err()
        else {
            panic!("must classify as NonRetryable");
        };
        assert!(matches!(bin_err, AppError::InvalidContent(_)));

        assert_eq!(server.await.unwrap().len(), 7);
    }
}
