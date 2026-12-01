use super::acl::{
    acl_to_preserve, classify_s3_feature_error, copy_source, encode_object_tags, s3_error_message,
    CopyAclHeaders, S3FeatureErrorKind,
};
use super::client::{detect_region_client, resolve_active_profile, resolve_bucket_client};
use super::copy_move::multipart_copy_content_type;
use crate::commands::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::guard::{Operation, Protection};
use crate::s3::S3State;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::types::{MetadataDirective, StorageClass, TaggingDirective};
use aws_sdk_s3::Client;
use chrono::{DateTime, NaiveDateTime, Utc};

/// Maximum object size permitted for single-request atomic/conditional in-place copy (5 GiB).
pub(crate) const MAX_SINGLE_COPY_SIZE: u64 = 5 * 1024 * 1024 * 1024;
/// Maximum permitted storage class name length.
const MAX_STORAGE_CLASS_LEN: usize = 64;

/// Unified archive-tier and restore state for an S3 object, shared across
/// `supas3-core` and `supas3-app` so backend enforcement and UI display never drift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveState {
    /// Immediately readable (including `GLACIER_IR` and unarchived `INTELLIGENT_TIERING`).
    NotArchived,
    /// Object is in an archive storage class or Intelligent-Tiering archive tier and has not been restored.
    Archived,
    /// An asynchronous archive restore is currently in progress (`ongoing-request="true"`).
    Restoring,
    /// Temporary restored copy is available and has not expired.
    Restored { expires_at: Option<String> },
    /// Temporary restored copy's `expiry-date` is in the past; treated conservatively as unreadable.
    RestoreExpired { expired_at: String },
    /// Unrecognized `ArchiveStatus` or unparseable `x-amz-restore` value; treated conservatively.
    Unknown(String),
}

impl ArchiveState {
    /// Whether the object's bytes can be read or copied in place right now.
    pub fn is_readable(&self) -> bool {
        matches!(self, Self::NotArchived | Self::Restored { .. })
    }

    /// Human-readable reason explaining why an archived object cannot be copied or modified in place.
    pub fn refusal_reason(&self) -> Option<String> {
        match self {
            Self::NotArchived | Self::Restored { .. } => None,
            Self::Archived => Some(
                "This object is in an archive storage class and has not been restored yet. Restore it before changing its properties or storage class."
                    .to_string(),
            ),
            Self::Restoring => Some(
                "This archived object is currently being restored. Wait until the restore completes before changing its properties or storage class."
                    .to_string(),
            ),
            Self::RestoreExpired { expired_at } => Some(format!(
                "The temporary restored copy of this archived object expired at {expired_at}. Restore it again before changing its properties or storage class."
            )),
            Self::Unknown(detail) => Some(format!(
                "Cannot safely determine whether this archived object is readable ({detail})."
            )),
        }
    }
}

fn normalize_class_token(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Normalizes an S3 storage class for equality comparison: S3 omits the header
/// for default `STANDARD`, so `None`, `""`, `"STANDARD"`, and `"Standard"` compare equal.
pub fn normalize_storage_class(value: Option<&str>) -> &str {
    match value.map(str::trim) {
        None | Some("") => "STANDARD",
        Some(other) if other.eq_ignore_ascii_case("standard") => "STANDARD",
        Some(other) => other,
    }
}

/// Validates a target storage class name. Allows both standard AWS values and
/// custom provider names (e.g. OSS `IA`/`ColdArchive`, COS `ARCHIVE`, OBS `WARM`/`COLD`).
pub fn validate_storage_class(value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AppError::ConfigError(
            "Storage class cannot be empty.".to_string(),
        ));
    }
    if trimmed.len() > MAX_STORAGE_CLASS_LEN {
        return Err(AppError::ConfigError(format!(
            "Storage class name must be at most {MAX_STORAGE_CLASS_LEN} characters."
        )));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_graphic() && !b.is_ascii_whitespace())
    {
        return Err(AppError::ConfigError(
            "Storage class must contain only visible ASCII characters without spaces.".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Returns true when a storage class reported by `ListObjects` may require an
/// archive restore check via `HeadObject` (either an archived tier or
/// `INTELLIGENT_TIERING`, whose `x-amz-archive-status` is only returned on HEAD).
pub(crate) fn storage_class_may_be_archived(storage_class: Option<&str>) -> bool {
    let Some(raw) = storage_class.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    is_archived_storage_class(Some(raw)) || normalize_class_token(raw) == "intelligenttiering"
}

fn is_archived_storage_class(storage_class: Option<&str>) -> bool {
    let Some(raw) = storage_class.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let token = normalize_class_token(raw);
    match token.as_str() {
        // Explicitly immediately readable classes (including Glacier Instant Retrieval).
        "standard"
        | "standardia"
        | "onezoneia"
        | "intelligenttiering"
        | "glacierir"
        | "glacierinstantretrieval"
        | "reducedredundancy"
        | "expressonezone"
        | "ia"
        | "warm"
        | "mazstandard"
        | "mazstandardia"
        | "mazia" => false,
        // Known archive / cold classes across AWS, OSS, COS, OBS, and S3-compatible providers.
        "glacier" | "deeparchive" | "archive" | "coldarchive" | "deepcoldarchive" | "cold"
        | "archiveaccess" | "deeparchiveaccess" | "mazarchive" | "mazdeeparchive" => true,
        _ => false,
    }
}

fn extract_restore_param<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    let lower = header.to_ascii_lowercase();
    let needle = format!("{key}=");
    let bytes = lower.as_bytes();
    let mut search_from = 0usize;
    let pos = loop {
        let rel = lower[search_from..].find(&needle)?;
        let candidate = search_from + rel;
        let at_boundary =
            candidate == 0 || matches!(bytes[candidate - 1], b' ' | b'\t' | b',' | b';');
        if at_boundary {
            break candidate;
        }
        search_from = candidate + 1;
    };
    let rest = header[pos + needle.len()..].trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        Some(&after_quote[..end])
    } else {
        let end = rest.find(',').unwrap_or(rest.len());
        Some(rest[..end].trim())
    }
}

fn parse_restore_expiry(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    // RFC 7231 IMF-fixdate with explicit GMT timezone (standard `x-amz-restore` format).
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%a, %d %b %Y %H:%M:%S GMT") {
        return Some(naive.and_utc());
    }
    None
}

/// Classifies an object's archive and restore state from `HeadObject` headers.
pub fn classify_archive_state(
    storage_class: Option<&str>,
    archive_status: Option<&str>,
    restore_status: Option<&str>,
    now: DateTime<Utc>,
) -> ArchiveState {
    let mut archived = false;

    if let Some(status) = archive_status.map(str::trim).filter(|s| !s.is_empty()) {
        match normalize_class_token(status).as_str() {
            "archiveaccess" | "deeparchiveaccess" => archived = true,
            _ => return ArchiveState::Unknown(format!("archive status '{status}'")),
        }
    }

    if !archived && is_archived_storage_class(storage_class) {
        archived = true;
    }

    let restore_trimmed = restore_status.map(str::trim).filter(|s| !s.is_empty());

    let Some(restore) = restore_trimmed else {
        return if archived {
            ArchiveState::Archived
        } else {
            ArchiveState::NotArchived
        };
    };

    // Any object carrying an `x-amz-restore` header (even with a non-standard
    // provider archive class name) must go through full restore-header inspection
    // so expired or malformed restore states are never misclassified as readable.
    let Some(ongoing) = extract_restore_param(restore, "ongoing-request") else {
        return ArchiveState::Unknown(format!("restore header '{restore}'"));
    };

    if ongoing.eq_ignore_ascii_case("true") {
        return ArchiveState::Restoring;
    }
    if !ongoing.eq_ignore_ascii_case("false") {
        return ArchiveState::Unknown(format!("restore header '{restore}'"));
    }

    match extract_restore_param(restore, "expiry-date") {
        Some(raw_expiry) => match parse_restore_expiry(raw_expiry) {
            Some(expiry) if expiry <= now => ArchiveState::RestoreExpired {
                expired_at: raw_expiry.to_string(),
            },
            Some(_) => ArchiveState::Restored {
                expires_at: Some(raw_expiry.to_string()),
            },
            None => ArchiveState::Unknown(format!("unparseable restore expiry '{raw_expiry}'")),
        },
        None => ArchiveState::Restored { expires_at: None },
    }
}

/// Convenience wrapper around [`classify_archive_state`] evaluated at `Utc::now()`.
pub fn classify_archive_state_now(
    storage_class: Option<&str>,
    archive_status: Option<&str>,
    restore_status: Option<&str>,
) -> ArchiveState {
    classify_archive_state(storage_class, archive_status, restore_status, Utc::now())
}

/// Checks whether a `HeadObject` response indicates that an object's bytes are
/// currently readable for read/download/preview/copy workflows.
///
/// Unlike destructive in-place property edits (which fail closed on
/// [`ArchiveState::Unknown`]), read paths block confirmed unreadable states
/// (`Archived`, `Restoring`, `RestoreExpired`) with [`AppError::ArchiveBlocked`]
/// while allowing `Unknown` to proceed so non-standard provider restore headers
/// fall through to the authoritative [`classify_archive_read_error`] guard.
pub(crate) fn ensure_head_object_readable_for_read(
    storage_class: Option<&str>,
    archive_status: Option<&str>,
    restore_status: Option<&str>,
    action_label: &str,
) -> Result<()> {
    match classify_archive_state_now(storage_class, archive_status, restore_status) {
        ArchiveState::NotArchived | ArchiveState::Restored { .. } | ArchiveState::Unknown(_) => {
            Ok(())
        }
        ArchiveState::Archived => Err(AppError::ArchiveBlocked(format!(
            "Cannot {action_label}: this object is in an archive storage class and has not been restored yet. Restore (unfreeze) it first."
        ))),
        ArchiveState::Restoring => Err(AppError::ArchiveBlocked(format!(
            "Cannot {action_label}: this archived object is currently being restored. Wait until the restore completes."
        ))),
        ArchiveState::RestoreExpired { expired_at } => Err(AppError::ArchiveBlocked(format!(
            "Cannot {action_label}: the temporary restored copy expired at {expired_at}. Restore (unfreeze) it again."
        ))),
    }
}

/// Inspects an S3 `GetObject` / `CopyObject` / `UploadPartCopy` SDK error and
/// maps archive-state refusals (`InvalidObjectState` or archive-restore 403
/// messages) to [`AppError::ArchiveBlocked`].
///
/// Always run this BEFORE bucket region-discovery retries so archived objects
/// never trigger useless `GetBucketLocation` calls and `GetObject`-only IAM
/// accounts still receive an actionable restore prompt.
pub(crate) fn classify_archive_read_error<E>(
    error: &aws_sdk_s3::error::SdkError<E>,
) -> Option<AppError>
where
    E: ProvideErrorMetadata,
{
    let code = error
        .as_service_error()
        .and_then(|service| service.code())
        .unwrap_or_default();
    if code.eq_ignore_ascii_case("InvalidObjectState") {
        return Some(AppError::ArchiveBlocked(
            "This object is in an archive storage class and is not currently readable. Restore (unfreeze) it first and wait for the restore to complete."
                .into(),
        ));
    }
    let status = error.raw_response().map(|raw| raw.status().as_u16());
    let message = error
        .as_service_error()
        .and_then(|service| service.message())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if status == Some(403)
        && (message.contains("invalidobjectstate")
            || message.contains("not valid for the object's storage class")
            || message.contains("must be restored")
            || message.contains("restore object first")
            || message.contains("is archived"))
    {
        return Some(AppError::ArchiveBlocked(
            "This object is in an archive storage class and is not currently readable. Restore (unfreeze) it first and wait for the restore to complete."
                .into(),
        ));
    }
    None
}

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
                classify_s3_feature_error(&error),
                S3FeatureErrorKind::AclDisabled | S3FeatureErrorKind::Unsupported
            ) =>
        {
            None
        }
        Err(error) => {
            return Err(crate::error::AppError::S3Error(format!(
                "Cannot save because the current permissions could not be preserved: {}",
                s3_error_message(&error)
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
                classify_s3_feature_error(&error),
                S3FeatureErrorKind::Unsupported
            ) =>
        {
            None
        }
        Err(error) => {
            return Err(crate::error::AppError::S3Error(format!(
                "Cannot save because the current tags could not be preserved: {}",
                s3_error_message(&error)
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
    let content_md5 = {
        use md5::Digest as _;
        aws_smithy_types::base64::encode(md5::Md5::digest(&bytes))
    };
    let (active_lock_mode, active_retain_until) =
        crate::transfer::sync::active_object_lock_retention(
            head.object_lock_mode.as_ref(),
            head.object_lock_retain_until_date,
        );
    let build_request = |acl: Option<&CopyAclHeaders>| {
        let mut request = client
            .put_object()
            .bucket(bucket)
            .key(key)
            .if_match(expected_etag)
            .content_md5(content_md5.clone())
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
            .set_object_lock_mode(active_lock_mode.clone())
            .set_object_lock_retain_until_date(active_retain_until)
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
                classify_s3_feature_error(error),
                S3FeatureErrorKind::AclDisabled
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
    pub storage_class: Option<String>,
    /// As [`ObjectMetadata::last_modified`] reports it.
    pub last_modified: Option<String>,
}

impl SeenProperties {
    /// Whether an object now has the Content-Type, user metadata, storage class,
    /// and modification time that were seen. No metadata and empty metadata are
    /// the same, and omitted storage class is normalized to `"STANDARD"`.
    pub fn matches(
        &self,
        content_type: Option<&str>,
        metadata: Option<&std::collections::HashMap<String, String>>,
        storage_class: Option<&str>,
        last_modified: Option<&str>,
    ) -> bool {
        content_type == self.content_type.as_deref()
            && metadata.cloned().unwrap_or_default() == self.metadata
            && normalize_storage_class(storage_class)
                == normalize_storage_class(self.storage_class.as_deref())
            && last_modified == self.last_modified.as_deref()
    }
}

/// The most user metadata an object may carry, keys and values together.
pub(super) const METADATA_LIMIT: usize = 2048;

/// Replaces an object's user metadata, keeping everything else. Copying an
/// object onto itself keeps its content and so its ETag: the metadata,
/// Content-Type, storage class, and modification time seen are compared as well.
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
        None,
        Some(seen),
        Some(etag),
        expected_profile_id,
        profile_state,
        s3_state,
    )
    .await
}

/// Changes an object's storage class in place via single-request `CopyObject`
/// (strictly limited to objects up to 5 GiB with an observed ETag).
///
/// On native AWS S3, destination `If-Match` is sent alongside `CopySourceIfMatch`
/// so a concurrent overwrite to a different ETag cannot be clobbered even when
/// the older source `versionId` still exists. Same-ETag metadata races and
/// custom endpoints without destination `If-Match` remain best-effort.
#[allow(clippy::too_many_arguments)]
pub async fn set_object_storage_class(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    storage_class: String,
    seen: SeenProperties,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    if seen.etag.trim().is_empty() {
        return Err(AppError::ConfigError(
            "Cannot safely change storage class without the object's observed ETag.".to_string(),
        ));
    }
    let storage_class = validate_storage_class(&storage_class)?;
    let etag = seen.etag.clone();
    replace_in_place(
        bucket_name,
        bucket_region,
        key,
        None,
        None,
        Some(storage_class),
        Some(seen),
        Some(etag),
        expected_profile_id,
        profile_state,
        s3_state,
    )
    .await
}

/// Copies an object onto itself with a new Content-Type, user metadata,
/// storage class, or any combination; anything not given stays as it is.
#[allow(clippy::too_many_arguments)]
async fn replace_in_place(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    content_type: Option<String>,
    metadata: Option<std::collections::HashMap<String, String>>,
    storage_class: Option<String>,
    seen: Option<SeenProperties>,
    expected_etag: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;

    replace_in_place_with_client(
        &client,
        &bucket_name,
        &key,
        content_type,
        metadata,
        storage_class,
        seen,
        expected_etag,
    )
    .await?;

    {
        let s3_manager = s3_state.read().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn replace_in_place_with_client(
    client: &Client,
    bucket_name: &str,
    key: &str,
    content_type: Option<String>,
    metadata: Option<std::collections::HashMap<String, String>>,
    storage_class: Option<String>,
    seen: Option<SeenProperties>,
    expected_etag: Option<String>,
) -> Result<()> {
    let content_type = content_type
        .map(|value| crate::s3::validate_content_type(&value))
        .transpose()?;
    let storage_class = storage_class
        .map(|value| validate_storage_class(&value))
        .transpose()?;

    let head = client
        .head_object()
        .bucket(bucket_name)
        .key(key)
        .set_if_match(expected_etag.clone())
        .send()
        .await
        .map_err(|error| {
            if expected_etag.is_some()
                && error.raw_response().map(|r| r.status().as_u16()) == Some(412)
            {
                crate::error::AppError::S3Error(
                    "The object changed since it was shown. Refresh and try again; nothing was changed."
                        .to_string(),
                )
            } else {
                crate::error::AppError::S3Error(s3_error_message(&error))
            }
        })?;

    // Endpoints such as IDrive e2 and CheckFirst ignore `If-Match` on HEAD and
    // return 200 OK with the new object's metadata; verify ETag client-side too.
    if let Some(expected) = expected_etag.as_deref() {
        if !head
            .e_tag()
            .is_some_and(|etag| crate::s3::same_etag(etag, expected))
        {
            return Err(crate::error::AppError::S3Error(
                "The object changed since it was shown. Refresh and try again; nothing was changed."
                    .to_string(),
            ));
        }
    }

    if let Some(seen) = &seen {
        let unchanged = seen.matches(
            head.content_type.as_deref(),
            head.metadata.as_ref(),
            head.storage_class.as_ref().map(|s| s.as_str()),
            head.last_modified.map(|time| time.to_string()).as_deref(),
        );
        if !unchanged {
            return Err(crate::error::AppError::S3Error(
                "The object's properties changed since they were shown. Refresh and try again; nothing was changed."
                    .to_string(),
            ));
        }
    }

    let archive_state = classify_archive_state(
        head.storage_class().map(|s| s.as_str()),
        head.archive_status().map(|s| s.as_str()),
        head.restore(),
        Utc::now(),
    );
    if let Some(reason) = archive_state.refusal_reason() {
        return Err(AppError::ConfigError(reason));
    }

    let same_type = content_type
        .as_deref()
        .is_none_or(|value| head.content_type() == Some(value));
    let same_metadata = metadata
        .as_ref()
        .is_none_or(|value| *value == head.metadata.clone().unwrap_or_default());
    let same_storage_class = storage_class.as_deref().is_none_or(|value| {
        normalize_storage_class(head.storage_class().map(|s| s.as_str()))
            == normalize_storage_class(Some(value))
    });
    if same_type && same_metadata && same_storage_class {
        return Ok(());
    }
    // Replacing metadata without a type would leave the service to pick one.
    let content_type = content_type.or_else(|| head.content_type.clone());
    let metadata = metadata.or_else(|| head.metadata.clone());
    let target_storage_class = storage_class
        .as_deref()
        .map(StorageClass::from)
        .or_else(|| head.storage_class.clone());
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
        .bucket(bucket_name)
        .key(key)
        .set_version_id(head.version_id.clone())
        .send()
        .await
    {
        Ok(output) => acl_to_preserve(
            &output,
            crate::s3::guard::owner_grant_without_id_is_default(client),
        )?,
        Err(error) => {
            let error_string = s3_error_message(&error);
            if matches!(
                classify_s3_feature_error(&error),
                S3FeatureErrorKind::AclDisabled | S3FeatureErrorKind::Unsupported
            ) {
                None
            } else {
                return Err(crate::error::AppError::S3Error(format!(
                    "Cannot safely change the object's properties because the current object ACL could not be read and preserved: {error_string}"
                )));
            }
        }
    };

    let copy_source = copy_source(bucket_name, key, head.version_id());
    if object_size > MAX_SINGLE_COPY_SIZE
        && (expected_etag.is_some() || seen.is_some() || storage_class.is_some())
    {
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
            client,
            bucket_name,
            key,
            &content_type,
            &head,
            acl_headers.as_ref(),
        )
        .await?;
        return Ok(());
    }

    let observed_etag = expected_etag.clone().or_else(|| head.e_tag.clone());
    let enforces_dest_if_match = Protection::of(client).enforces_if_match(Operation::Copy);

    if !enforces_dest_if_match {
        // Best-effort destination check on custom endpoints that do not enforce
        // destination `If-Match` on CopyObject.
        match crate::s3::guard::before_write(
            client,
            bucket_name,
            key,
            observed_etag.as_deref(),
            Operation::Copy,
        )
        .await
        {
            Ok(()) => {}
            Err(crate::s3::guard::Refusal::Conflict(_)) => {
                return Err(AppError::S3Error(
                    "The object changed since it was shown. Refresh and try again; nothing was changed."
                        .to_string(),
                ));
            }
            Err(refusal) => return Err(refusal.into()),
        }
    }

    let build_request = |acl: Option<&CopyAclHeaders>| {
        let mut request = client
            .copy_object()
            .bucket(bucket_name)
            .key(key)
            .copy_source(&copy_source)
            .set_content_type(content_type.clone())
            .metadata_directive(MetadataDirective::Replace)
            .tagging_directive(TaggingDirective::Copy)
            .set_copy_source_if_match(observed_etag.clone())
            // Note: S3 prioritizes CopySourceIfMatch over CopySourceIfUnmodifiedSince
            // when both are present, so same-ETag metadata races rely on the HEAD
            // comparison above. On native AWS S3 we also attach destination `If-Match`
            // so a newer current version with a different ETag cannot be overwritten
            // even while the older source versionId still exists.
            .set_copy_source_if_unmodified_since(seen.as_ref().and(head.last_modified))
            .set_cache_control(head.cache_control.clone())
            .set_content_disposition(head.content_disposition.clone())
            .set_content_encoding(head.content_encoding.clone())
            .set_content_language(head.content_language.clone())
            .set_metadata(metadata.clone())
            .set_website_redirect_location(head.website_redirect_location.clone())
            .set_storage_class(target_storage_class.clone())
            .set_server_side_encryption(head.server_side_encryption.clone())
            .set_ssekms_key_id(head.ssekms_key_id.clone())
            .set_bucket_key_enabled(head.bucket_key_enabled)
            .set_object_lock_mode({
                let (m, _) = crate::transfer::sync::active_object_lock_retention(
                    head.object_lock_mode.as_ref(),
                    head.object_lock_retain_until_date,
                );
                m
            })
            .set_object_lock_retain_until_date({
                let (_, u) = crate::transfer::sync::active_object_lock_retention(
                    head.object_lock_mode.as_ref(),
                    head.object_lock_retain_until_date,
                );
                u
            })
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status.clone());

        if enforces_dest_if_match {
            request = request.set_if_match(observed_etag.clone());
        }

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

    let map_copy_error = |error: aws_sdk_s3::error::SdkError<
        aws_sdk_s3::operation::copy_object::CopyObjectError,
    >| {
        if error
            .raw_response()
            .is_some_and(|r| matches!(r.status().as_u16(), 409 | 412))
        {
            return AppError::S3Error(
                "The object changed since it was shown. Refresh and try again; nothing was changed."
                    .to_string(),
            );
        }
        if error
            .as_service_error()
            .and_then(|s| s.code())
            .is_some_and(|c| c.eq_ignore_ascii_case("InvalidObjectState"))
        {
            return AppError::ConfigError(
                "This object is in an archive storage class and is not currently readable. Restore it before changing its properties or storage class."
                    .to_string(),
            );
        }
        AppError::S3Error(format!(
            "Changing the object's properties failed: {}",
            s3_error_message(&error)
        ))
    };

    let result = build_request(acl_headers.as_ref()).send().await;
    if let Err(error) = result {
        if acl_headers.is_some()
            && matches!(
                classify_s3_feature_error(&error),
                S3FeatureErrorKind::AclDisabled
            )
        {
            // Object Ownership with ACLs disabled can still return an ACL-like
            // response while rejecting grant headers with AccessControlListNotSupported.
            build_request(None).send().await.map_err(map_copy_error)?;
        } else {
            return Err(map_copy_error(error));
        }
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
    /// Current object version ID when versioning is enabled.
    #[serde(default)]
    pub version_id: Option<String>,
    /// Raw `x-amz-restore` header for archived objects (e.g. `ongoing-request="true"`).
    #[serde(default)]
    pub restore_status: Option<String>,
    /// Intelligent-Tiering archive tier (`ARCHIVE_ACCESS`, `DEEP_ARCHIVE_ACCESS`, etc.).
    #[serde(default)]
    pub archive_status: Option<String>,
    /// Object Lock retention mode (`GOVERNANCE` or `COMPLIANCE`) from `HeadObject`.
    #[serde(default)]
    pub object_lock_mode: Option<String>,
    /// Object Lock retain-until timestamp (RFC 3339 / ISO-8601 UTC) from `HeadObject`.
    #[serde(default)]
    pub object_lock_retain_until_date: Option<String>,
    /// Object Lock Legal Hold status (`ON` or `OFF`) from `HeadObject`.
    #[serde(default)]
    pub object_lock_legal_hold_status: Option<String>,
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
        version_id: output.version_id,
        restore_status: output.restore,
        archive_status: output.archive_status.map(|s| s.as_str().to_string()),
        object_lock_mode: output.object_lock_mode.map(|m| m.as_str().to_string()),
        object_lock_retain_until_date: output.object_lock_retain_until_date.map(|d| {
            d.fmt(aws_smithy_types::date_time::Format::DateTime)
                .unwrap_or_else(|_| d.to_string())
        }),
        object_lock_legal_hold_status: output
            .object_lock_legal_hold_status
            .map(|s| s.as_str().to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{head_response, header, response, scripted_endpoint};
    use crate::credentials::WriteGuard;
    use crate::s3::guard::WriteGuardInterceptor;

    fn test_client(endpoint: &str, guard: Option<WriteGuard>) -> Client {
        let mut builder = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "AKIA", "SECRET", None, None, "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard().with_max_attempts(1));
        if let Some(guard) = guard {
            builder = builder.interceptor(WriteGuardInterceptor::new(guard));
        }
        Client::from_conf(builder.build())
    }

    #[test]
    fn classify_archive_state_handles_intelligent_tiering_provider_classes_and_expiry() {
        let now = DateTime::parse_from_rfc3339("2026-11-29T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // Immediately readable classes, including GLACIER_IR.
        assert_eq!(
            classify_archive_state(Some("STANDARD"), None, None, now),
            ArchiveState::NotArchived
        );
        assert_eq!(
            classify_archive_state(Some("GLACIER_IR"), None, None, now),
            ArchiveState::NotArchived
        );
        assert_eq!(
            classify_archive_state(Some("INTELLIGENT_TIERING"), None, None, now),
            ArchiveState::NotArchived
        );

        // Intelligent-Tiering archive tiers via x-amz-archive-status.
        assert_eq!(
            classify_archive_state(
                Some("INTELLIGENT_TIERING"),
                Some("ARCHIVE_ACCESS"),
                None,
                now
            ),
            ArchiveState::Archived
        );
        assert_eq!(
            classify_archive_state(
                Some("INTELLIGENT_TIERING"),
                Some("DEEP_ARCHIVE_ACCESS"),
                Some("ongoing-request=\"true\""),
                now
            ),
            ArchiveState::Restoring
        );

        // Unknown archive_status is treated conservatively.
        assert!(matches!(
            classify_archive_state(Some("INTELLIGENT_TIERING"), Some("FUTURE_TIER"), None, now),
            ArchiveState::Unknown(_)
        ));

        // Provider-specific archive class names (OSS ColdArchive / COS ARCHIVE / OBS COLD).
        for cls in [
            "GLACIER",
            "DEEP_ARCHIVE",
            "Archive",
            "ColdArchive",
            "COLD_ARCHIVE",
            "DeepColdArchive",
            "COLD",
        ] {
            assert_eq!(
                classify_archive_state(Some(cls), None, None, now),
                ArchiveState::Archived,
                "expected {cls} to be classified as Archived"
            );
        }

        // Restored with future expiry -> readable.
        assert_eq!(
            classify_archive_state(
                Some("GLACIER"),
                None,
                Some("ongoing-request=\"false\", expiry-date=\"Tue, 01 Dec 2026 00:00:00 GMT\""),
                now
            ),
            ArchiveState::Restored {
                expires_at: Some("Tue, 01 Dec 2026 00:00:00 GMT".to_string()),
            }
        );

        // Restored with past expiry -> RestoreExpired (not readable!).
        let expired = classify_archive_state(
            Some("DEEP_ARCHIVE"),
            None,
            Some("ongoing-request=\"false\", expiry-date=\"Fri, 21 Dec 2012 00:00:00 GMT\""),
            now,
        );
        assert!(matches!(expired, ArchiveState::RestoreExpired { .. }));
        assert!(!expired.is_readable());
    }

    #[tokio::test]
    async fn native_storage_class_change_sends_destination_if_match_and_rejects_replaced_current_version(
    ) {
        let head = head_response(
            200,
            12,
            "ETag: \"etag-v1\"\r\nContent-Type: text/plain\r\nx-amz-storage-class: STANDARD\r\nx-amz-version-id: v1\r\nLast-Modified: Sun, 29 Nov 2026 10:00:00 GMT\r\n",
        );
        let acl = response(
            200,
            "",
            "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>",
        );
        let copy_ok = response(
            200,
            "",
            "<CopyObjectResult><ETag>\"etag-v1\"</ETag></CopyObjectResult>",
        );

        // 1. Success path sends destination If-Match + x-amz-storage-class.
        let (endpoint, server) = scripted_endpoint(vec![head.clone(), acl.clone(), copy_ok]).await;
        let client = test_client(&endpoint, None);
        replace_in_place_with_client(
            &client,
            "b",
            "k",
            None,
            None,
            Some("STANDARD_IA".into()),
            None,
            Some("\"etag-v1\"".into()),
        )
        .await
        .unwrap();
        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(header(&reqs[2], "if-match"), Some("\"etag-v1\""));
        assert_eq!(
            header(&reqs[2], "x-amz-copy-source-if-match"),
            Some("\"etag-v1\"")
        );
        assert_eq!(header(&reqs[2], "x-amz-storage-class"), Some("STANDARD_IA"));

        // 2. Concurrent overwrite replaced current version while v1 still exists:
        // destination If-Match returns 412 and must be surfaced as a conflict.
        let (endpoint, _server) = scripted_endpoint(vec![
            head,
            acl,
            response(412, "", "<Error><Code>PreconditionFailed</Code></Error>"),
        ])
        .await;
        let client = test_client(&endpoint, None);
        let err = replace_in_place_with_client(
            &client,
            "b",
            "k",
            None,
            None,
            Some("STANDARD_IA".into()),
            None,
            Some("\"etag-v1\"".into()),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("changed since it was shown"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn same_etag_storage_class_change_is_caught_by_seen_properties() {
        let head = head_response(
            200,
            10,
            "ETag: \"same\"\r\nContent-Type: text/plain\r\nx-amz-storage-class: STANDARD_IA\r\nLast-Modified: Sun, 29 Nov 2026 10:00:00 GMT\r\n",
        );
        let (endpoint, server) = scripted_endpoint(vec![head]).await;
        let client = test_client(&endpoint, None);
        let seen = SeenProperties {
            etag: "\"same\"".into(),
            content_type: Some("text/plain".into()),
            metadata: Default::default(),
            storage_class: Some("STANDARD".into()),
            last_modified: Some("2026-11-29T10:00:00Z".into()),
        };
        let err = replace_in_place_with_client(
            &client,
            "b",
            "k",
            None,
            None,
            Some("GLACIER_IR".into()),
            Some(seen),
            Some("\"same\"".into()),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("properties changed"), "{err}");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn storage_class_change_blocks_unrestored_archive_and_allows_restored_archive() {
        let archived_head =
            head_response(200, 10, "ETag: \"e1\"\r\nx-amz-storage-class: GLACIER\r\n");
        let (endpoint, server) = scripted_endpoint(vec![archived_head]).await;
        let client = test_client(&endpoint, None);
        let err = replace_in_place_with_client(
            &client,
            "b",
            "k",
            None,
            None,
            Some("STANDARD".into()),
            None,
            Some("\"e1\"".into()),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("archive"), "{err}");
        assert_eq!(server.await.unwrap().len(), 1);

        // Restored copy with future expiry is allowed.
        let restored_head = head_response(
            200,
            10,
            "ETag: \"e1\"\r\nx-amz-storage-class: GLACIER\r\nx-amz-restore: ongoing-request=\"false\", expiry-date=\"Thu, 31 Dec 2099 00:00:00 GMT\"\r\n",
        );
        let acl = response(
            200,
            "",
            "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>",
        );
        let copy_ok = response(
            200,
            "",
            "<CopyObjectResult><ETag>\"e1\"</ETag></CopyObjectResult>",
        );
        let (endpoint, server) = scripted_endpoint(vec![restored_head, acl, copy_ok]).await;
        let client = test_client(&endpoint, None);
        replace_in_place_with_client(
            &client,
            "b",
            "k",
            None,
            None,
            Some("STANDARD".into()),
            None,
            Some("\"e1\"".into()),
        )
        .await
        .unwrap();
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn storage_class_change_rejects_objects_larger_than_5_gib() {
        let huge = MAX_SINGLE_COPY_SIZE + 1;
        let head = head_response(200, huge, "ETag: \"big\"\r\n");
        let acl = response(
            200,
            "",
            "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>",
        );
        let (endpoint, _server) = scripted_endpoint(vec![head, acl]).await;
        let client = test_client(&endpoint, None);
        let err = replace_in_place_with_client(
            &client,
            "b",
            "k",
            None,
            None,
            Some("STANDARD_IA".into()),
            None,
            Some("\"big\"".into()),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("5 GiB"), "{err}");
    }

    #[tokio::test]
    async fn custom_endpoint_in_place_copy_runs_before_write_and_omits_dest_if_match() {
        let head = head_response(
            200,
            10,
            "ETag: \"e1\"\r\nContent-Type: text/plain\r\nx-amz-storage-class: STANDARD\r\n",
        );
        let acl = response(
            200,
            "",
            "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>",
        );
        let copy_ok = response(
            200,
            "",
            "<CopyObjectResult><ETag>\"e1\"</ETag></CopyObjectResult>",
        );

        // Sequence: initial HEAD -> GetObjectAcl -> before_write HEAD -> CopyObject
        let (endpoint, server) = scripted_endpoint(vec![head.clone(), acl, head, copy_ok]).await;
        let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));
        replace_in_place_with_client(
            &client,
            "b",
            "k",
            None,
            None,
            Some("IA".into()),
            None,
            Some("\"e1\"".into()),
        )
        .await
        .unwrap();
        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 4);
        assert!(reqs[2].starts_with("HEAD "));
        assert_eq!(header(&reqs[3], "if-match"), None);
        assert_eq!(header(&reqs[3], "x-amz-storage-class"), Some("IA"));
    }

    #[test]
    fn oss_semicolon_restore_header_and_read_guard_policies_work() {
        let now = DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let state = classify_archive_state(
            Some("Archive"),
            None,
            Some("ongoing-request=\"false\"; expiry-date=\"Thu, 01 Jan 2099 00:00:00 GMT\""),
            now,
        );
        assert!(matches!(state, ArchiveState::Restored { .. }));
        assert!(state.is_readable());

        // Confirmed archived / restoring / expired -> ArchiveBlocked on read paths
        assert!(matches!(
            ensure_head_object_readable_for_read(Some("GLACIER"), None, None, "download"),
            Err(AppError::ArchiveBlocked(_))
        ));
        assert!(matches!(
            ensure_head_object_readable_for_read(
                Some("GLACIER"),
                None,
                Some("ongoing-request=\"true\""),
                "preview",
            ),
            Err(AppError::ArchiveBlocked(_))
        ));
        assert!(matches!(
            ensure_head_object_readable_for_read(
                Some("GLACIER"),
                None,
                Some("ongoing-request=\"false\", expiry-date=\"Wed, 01 Jan 2020 00:00:00 GMT\""),
                "copy",
            ),
            Err(AppError::ArchiveBlocked(_))
        ));
        // Unknown restore header allows read path to attempt GET (fallback to InvalidObjectState error mapping)
        assert!(ensure_head_object_readable_for_read(
            Some("GLACIER"),
            None,
            Some("custom-nonstandard-token"),
            "download",
        )
        .is_ok());
    }

    #[tokio::test]
    async fn invalid_object_state_get_error_maps_to_archive_blocked() {
        let (endpoint, _server) = scripted_endpoint(vec![response(
            403,
            "",
            "<Error><Code>InvalidObjectState</Code><Message>The operation is not valid for the object's storage class</Message></Error>",
        )])
        .await;
        let client = test_client(&endpoint, None);
        let err = client
            .get_object()
            .bucket("b")
            .key("archived.bin")
            .send()
            .await
            .unwrap_err();
        let mapped = classify_archive_read_error(&err);
        assert!(matches!(mapped, Some(AppError::ArchiveBlocked(_))));
    }
}
