// SPDX-License-Identifier: AGPL-3.0-or-later
//! Batch object property and tag updates with strict fail-closed preservation,
//! version-pinned tag writes, bounded concurrency, and graceful cancellation.

use super::acl::{
    acl_to_preserve, classify_s3_feature_error, copy_source, encode_object_tags, s3_error_message,
    CopyAclHeaders, S3FeatureErrorKind,
};
use super::client::{invalidate_bucket_cache, resolve_active_profile, resolve_bucket_client};
use super::properties::{
    classify_archive_state, normalize_storage_class, validate_storage_class, MAX_SINGLE_COPY_SIZE,
    METADATA_LIMIT,
};
use super::tags::{normalize_tags, validate_object_tags, ObjectTag};
use crate::commands::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::guard::{is_native_aws, Operation, Protection};
use crate::s3::S3State;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::types::{MetadataDirective, StorageClass, Tag, Tagging, TaggingDirective};
use aws_sdk_s3::Client;
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximum objects allowed in a single batch property update.
pub const MAX_BATCH_PROPERTY_OBJECTS: usize = 1_000;
const BATCH_CONCURRENCY: usize = 8;
const ITEM_TIMEOUT: Duration = Duration::from_secs(60);

const PROTECTED_METADATA_KEYS: &[&str] = &["supas3-sha256", "e2iid", "erid"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagBatchMode {
    /// Add or overwrite the given tag keys while keeping all other existing tags.
    Merge(Vec<ObjectTag>),
    /// Remove the specified tag keys if present.
    Remove(Vec<String>),
    /// Replace the object's entire tag set with the given list (empty clears all tags).
    Replace(Vec<ObjectTag>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataBatchEdit {
    /// Add or overwrite the given user metadata keys while preserving others and protected keys.
    Merge(HashMap<String, String>),
    /// Remove the given user metadata keys if present (protected keys are never removed).
    Remove(Vec<String>),
    /// Replace user metadata with the given map (existing `supas3-sha256` is preserved).
    Replace(HashMap<String, String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchPropertyEdit {
    /// Pure tag update via `Get/Put/DeleteObjectTagging` (does not touch object body,
    /// ACL, or metadata; works on `> 5 GiB` and archived objects).
    Tags { mode: TagBatchMode },
    /// In-place `CopyObject` update for `<= 5 GiB`, non-SSE-C, readable objects.
    ObjectProperties {
        content_type: Option<String>,
        storage_class: Option<String>,
        metadata: Option<MetadataBatchEdit>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BatchItemFailure {
    pub key: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct BatchPropertyOutcome {
    pub total: usize,
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: Vec<BatchItemFailure>,
    pub cancelled: bool,
}

enum ItemResult {
    Succeeded,
    Skipped,
    Failed(String),
}

fn is_protected_metadata_key(key: &str) -> bool {
    PROTECTED_METADATA_KEYS
        .iter()
        .any(|protected| protected.eq_ignore_ascii_case(key))
}

fn validate_metadata_key(key: &str) -> Result<String> {
    let normalized = key.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(AppError::ConfigError(
            "Metadata keys cannot be empty.".to_string(),
        ));
    }
    if is_protected_metadata_key(&normalized) {
        return Err(AppError::ConfigError(format!(
            "Metadata key '{normalized}' is managed internally and cannot be edited."
        )));
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(AppError::ConfigError(format!(
            "Metadata key '{key}' contains invalid characters (allowed: ASCII letters, digits, '-', '_', '.')."
        )));
    }
    Ok(normalized)
}

fn validate_metadata_value(key: &str, value: &str) -> Result<()> {
    if !value.chars().all(|c| (' '..='~').contains(&c)) {
        return Err(AppError::ConfigError(format!(
            "Value for metadata key '{key}' must contain only printable ASCII characters."
        )));
    }
    Ok(())
}

fn validate_metadata_total_bytes(map: &HashMap<String, String>) -> Result<()> {
    let size: usize = map.iter().map(|(k, v)| k.len() + v.len()).sum();
    if size > METADATA_LIMIT {
        return Err(AppError::ConfigError(format!(
            "User metadata is limited to {METADATA_LIMIT} bytes of keys and values; resulting metadata would be {size} bytes."
        )));
    }
    Ok(())
}

fn normalize_metadata_map(entries: &HashMap<String, String>) -> Result<HashMap<String, String>> {
    let mut normalized = HashMap::with_capacity(entries.len());
    for (k, v) in entries {
        let norm = validate_metadata_key(k)?;
        validate_metadata_value(&norm, v)?;
        if normalized.insert(norm.clone(), v.clone()).is_some() {
            return Err(AppError::ConfigError(format!(
                "Duplicate metadata key '{norm}' (metadata keys are case-insensitive)."
            )));
        }
    }
    validate_metadata_total_bytes(&normalized)?;
    Ok(normalized)
}

fn validate_batch_inputs(
    keys: &[String],
    edit: BatchPropertyEdit,
    is_aws_native: bool,
) -> Result<BatchPropertyEdit> {
    if keys.is_empty() {
        return Err(AppError::ConfigError(
            "Select at least one object to update.".to_string(),
        ));
    }
    if keys.len() > MAX_BATCH_PROPERTY_OBJECTS {
        return Err(AppError::ConfigError(format!(
            "At most {MAX_BATCH_PROPERTY_OBJECTS} objects can be updated in one batch (got {}).",
            keys.len()
        )));
    }
    let mut unique = HashSet::with_capacity(keys.len());
    for key in keys {
        if key.is_empty() || key.ends_with('/') {
            return Err(AppError::ConfigError(format!(
                "Batch property updates only apply to object files, not folder key '{key}'."
            )));
        }
        if !unique.insert(key.as_str()) {
            return Err(AppError::ConfigError(format!(
                "Duplicate object key '{key}' in batch request."
            )));
        }
    }

    match edit {
        BatchPropertyEdit::Tags { mode } => {
            match &mode {
                TagBatchMode::Merge(tags) => {
                    if tags.is_empty() {
                        return Err(AppError::ConfigError(
                            "Provide at least one tag to add or update.".to_string(),
                        ));
                    }
                    validate_object_tags(tags, is_aws_native)?;
                }
                TagBatchMode::Remove(tag_keys) => {
                    if tag_keys.is_empty() {
                        return Err(AppError::ConfigError(
                            "Provide at least one tag key to remove.".to_string(),
                        ));
                    }
                    for key in tag_keys {
                        if key.is_empty() || key.chars().any(char::is_control) {
                            return Err(AppError::ConfigError(
                                "Tag keys to remove must be non-empty and contain no control characters."
                                    .to_string(),
                            ));
                        }
                    }
                }
                TagBatchMode::Replace(tags) => {
                    validate_object_tags(tags, is_aws_native)?;
                }
            }
            Ok(BatchPropertyEdit::Tags { mode })
        }
        BatchPropertyEdit::ObjectProperties {
            content_type,
            storage_class,
            metadata,
        } => {
            if content_type.is_none() && storage_class.is_none() && metadata.is_none() {
                return Err(AppError::ConfigError(
                    "Choose at least one property (Content-Type, storage class, or metadata) to update."
                        .to_string(),
                ));
            }
            let content_type = content_type
                .as_deref()
                .map(crate::s3::validate_content_type)
                .transpose()?;
            let storage_class = storage_class
                .as_deref()
                .map(validate_storage_class)
                .transpose()?;
            let metadata = match metadata {
                None => None,
                Some(MetadataBatchEdit::Merge(entries)) => {
                    if entries.is_empty() {
                        return Err(AppError::ConfigError(
                            "Provide at least one metadata entry to add or update.".to_string(),
                        ));
                    }
                    Some(MetadataBatchEdit::Merge(normalize_metadata_map(&entries)?))
                }
                Some(MetadataBatchEdit::Remove(remove_keys)) => {
                    if remove_keys.is_empty() {
                        return Err(AppError::ConfigError(
                            "Provide at least one metadata key to remove.".to_string(),
                        ));
                    }
                    let mut normalized_keys = Vec::with_capacity(remove_keys.len());
                    let mut seen = HashSet::with_capacity(remove_keys.len());
                    for k in &remove_keys {
                        let norm = validate_metadata_key(k)?;
                        if seen.insert(norm.clone()) {
                            normalized_keys.push(norm);
                        }
                    }
                    Some(MetadataBatchEdit::Remove(normalized_keys))
                }
                Some(MetadataBatchEdit::Replace(entries)) => Some(MetadataBatchEdit::Replace(
                    normalize_metadata_map(&entries)?,
                )),
            };
            Ok(BatchPropertyEdit::ObjectProperties {
                content_type,
                storage_class,
                metadata,
            })
        }
    }
}

async fn apply_tags_item(
    client: &Client,
    bucket: &str,
    key: &str,
    mode: &TagBatchMode,
) -> ItemResult {
    let _guard = super::tags::lock_object_tags(bucket, key).await;
    let aws_native = is_native_aws(client);
    match mode {
        TagBatchMode::Replace(new_tags) => {
            // Capture and pin the current version_id via a lightweight HEAD so
            // the write targets the version present when this item ran.
            let head = match tokio::time::timeout(
                ITEM_TIMEOUT,
                client.head_object().bucket(bucket).key(key).send(),
            )
            .await
            {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => return ItemResult::Failed(s3_error_message(&err)),
                Err(_) => return ItemResult::Failed("HEAD request timed out.".into()),
            };
            write_tag_set(client, bucket, key, head.version_id(), new_tags).await
        }
        TagBatchMode::Merge(updates) => {
            let current = match tokio::time::timeout(
                ITEM_TIMEOUT,
                client.get_object_tagging().bucket(bucket).key(key).send(),
            )
            .await
            {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => return ItemResult::Failed(s3_error_message(&err)),
                Err(_) => return ItemResult::Failed("Reading tags timed out.".into()),
            };
            let version_id = current.version_id().map(str::to_string);
            let existing = normalize_tags(
                current
                    .tag_set()
                    .iter()
                    .map(|t| ObjectTag {
                        key: t.key().to_string(),
                        value: t.value().to_string(),
                    })
                    .collect(),
            );
            let mut merged_map: HashMap<String, String> = existing
                .iter()
                .map(|t| (t.key.clone(), t.value.clone()))
                .collect();
            for u in updates {
                merged_map.insert(u.key.clone(), u.value.clone());
            }
            let merged = normalize_tags(
                merged_map
                    .into_iter()
                    .map(|(key, value)| ObjectTag { key, value })
                    .collect(),
            );
            if merged == existing {
                return ItemResult::Skipped;
            }
            if let Err(err) = validate_object_tags(&merged, aws_native) {
                return ItemResult::Failed(err.to_string());
            }
            write_tag_set(client, bucket, key, version_id.as_deref(), &merged).await
        }
        TagBatchMode::Remove(remove_keys) => {
            let current = match tokio::time::timeout(
                ITEM_TIMEOUT,
                client.get_object_tagging().bucket(bucket).key(key).send(),
            )
            .await
            {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => return ItemResult::Failed(s3_error_message(&err)),
                Err(_) => return ItemResult::Failed("Reading tags timed out.".into()),
            };
            let version_id = current.version_id().map(str::to_string);
            let existing = normalize_tags(
                current
                    .tag_set()
                    .iter()
                    .map(|t| ObjectTag {
                        key: t.key().to_string(),
                        value: t.value().to_string(),
                    })
                    .collect(),
            );
            let remove_set: HashSet<&str> = remove_keys.iter().map(String::as_str).collect();
            let remaining: Vec<ObjectTag> = existing
                .iter()
                .filter(|t| !remove_set.contains(t.key.as_str()))
                .cloned()
                .collect();
            if remaining.len() == existing.len() {
                return ItemResult::Skipped;
            }
            write_tag_set(client, bucket, key, version_id.as_deref(), &remaining).await
        }
    }
}

async fn write_tag_set(
    client: &Client,
    bucket: &str,
    key: &str,
    version_id: Option<&str>,
    tags: &[ObjectTag],
) -> ItemResult {
    if tags.is_empty() {
        match tokio::time::timeout(
            ITEM_TIMEOUT,
            client
                .delete_object_tagging()
                .bucket(bucket)
                .key(key)
                .set_version_id(version_id.map(str::to_string))
                .send(),
        )
        .await
        {
            Ok(Ok(_)) => ItemResult::Succeeded,
            Ok(Err(err)) => ItemResult::Failed(s3_error_message(&err)),
            Err(_) => ItemResult::Failed("Clearing tags timed out.".into()),
        }
    } else {
        let mut sdk_tags = Vec::with_capacity(tags.len());
        for tag in tags {
            match Tag::builder().key(&tag.key).value(&tag.value).build() {
                Ok(t) => sdk_tags.push(t),
                Err(err) => return ItemResult::Failed(format!("Invalid tag '{}': {err}", tag.key)),
            }
        }
        let tagging = match Tagging::builder().set_tag_set(Some(sdk_tags)).build() {
            Ok(t) => t,
            Err(err) => return ItemResult::Failed(format!("Invalid tag set: {err}")),
        };
        match tokio::time::timeout(
            ITEM_TIMEOUT,
            client
                .put_object_tagging()
                .bucket(bucket)
                .key(key)
                .set_version_id(version_id.map(str::to_string))
                .tagging(tagging)
                .send(),
        )
        .await
        {
            Ok(Ok(_)) => ItemResult::Succeeded,
            Ok(Err(err)) => ItemResult::Failed(s3_error_message(&err)),
            Err(_) => ItemResult::Failed("Writing tags timed out.".into()),
        }
    }
}

async fn apply_object_properties_item(
    client: &Client,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    storage_class: Option<&str>,
    metadata_edit: Option<&MetadataBatchEdit>,
) -> ItemResult {
    let head = match tokio::time::timeout(
        ITEM_TIMEOUT,
        client.head_object().bucket(bucket).key(key).send(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => return ItemResult::Failed(s3_error_message(&err)),
        Err(_) => return ItemResult::Failed("HEAD request timed out.".into()),
    };

    let Some(etag) = head.e_tag().map(str::to_string) else {
        return ItemResult::Failed("S3 did not return an ETag for this object.".into());
    };
    let object_size = match head.content_length().and_then(|v| u64::try_from(v).ok()) {
        Some(size) => size,
        None => return ItemResult::Failed("S3 did not return a valid object size.".into()),
    };
    if object_size > MAX_SINGLE_COPY_SIZE {
        return ItemResult::Failed(
            "Skipped: object exceeds the 5 GiB limit for safe in-place property updates.".into(),
        );
    }
    if head.sse_customer_algorithm().is_some() {
        return ItemResult::Failed(
            "Skipped: SSE-C encrypted objects cannot be updated safely without the customer key."
                .into(),
        );
    }
    let archive_state = classify_archive_state(
        head.storage_class().map(|s| s.as_str()),
        head.archive_status().map(|s| s.as_str()),
        head.restore(),
        Utc::now(),
    );
    if let Some(reason) = archive_state.refusal_reason() {
        return ItemResult::Failed(reason);
    }

    // Compute target metadata (preserving supas3-sha256 and stripping e2 internal keys).
    let existing_meta = head.metadata.clone().unwrap_or_default();
    let target_meta_opt = match metadata_edit {
        None => None,
        Some(edit) => {
            let mut next = match edit {
                MetadataBatchEdit::Merge(entries) => {
                    let mut m = existing_meta.clone();
                    for (k, v) in entries {
                        let norm = k.trim().to_ascii_lowercase();
                        m.insert(norm, v.clone());
                    }
                    m
                }
                MetadataBatchEdit::Remove(keys) => {
                    let mut m = existing_meta.clone();
                    for k in keys {
                        let norm = k.trim().to_ascii_lowercase();
                        if !is_protected_metadata_key(&norm) {
                            m.remove(&norm);
                        }
                    }
                    m
                }
                MetadataBatchEdit::Replace(entries) => {
                    let mut m: HashMap<String, String> = entries
                        .iter()
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.clone()))
                        .collect();
                    // Preserve internal content-hash marker if present on the object.
                    if let Some(hash) = existing_meta.get("supas3-sha256") {
                        m.insert("supas3-sha256".to_string(), hash.clone());
                    }
                    m
                }
            };
            // Always strip IDrive e2 internal headers so they are never duplicated.
            next = crate::s3::guard::without_e2_metadata(Some(next)).unwrap_or_default();
            if let Err(err) = validate_metadata_total_bytes(&next) {
                return ItemResult::Failed(err.to_string());
            }
            Some(next)
        }
    };

    let same_type = content_type.is_none_or(|ct| head.content_type() == Some(ct));
    let same_class = storage_class.is_none_or(|sc| {
        normalize_storage_class(head.storage_class().map(|s| s.as_str()))
            == normalize_storage_class(Some(sc))
    });
    let same_meta = target_meta_opt.as_ref().is_none_or(|next| {
        let comparable_existing =
            crate::s3::guard::without_e2_metadata(Some(existing_meta.clone())).unwrap_or_default();
        *next == comparable_existing
    });
    if same_type && same_class && same_meta {
        return ItemResult::Skipped;
    }

    // Strict fail-closed ACL read pinned to head.version_id:
    // ONLY AclDisabled (explicit AccessControlListNotSupported) allows omitting ACL headers;
    // 403 AccessDenied, unverified 501/405, and all other errors abort this item cleanly.
    let acl_headers = match tokio::time::timeout(
        ITEM_TIMEOUT,
        client
            .get_object_acl()
            .bucket(bucket)
            .key(key)
            .set_version_id(head.version_id.clone())
            .send(),
    )
    .await
    {
        Ok(Ok(output)) => match acl_to_preserve(
            &output,
            crate::s3::guard::owner_grant_without_id_is_default(client),
        ) {
            Ok(headers) => headers,
            Err(err) => {
                return ItemResult::Failed(format!("Cannot preserve object ACL safely: {err}"));
            }
        },
        Ok(Err(err)) => match classify_s3_feature_error(&err) {
            S3FeatureErrorKind::AclDisabled => None,
            S3FeatureErrorKind::AccessDenied => {
                return ItemResult::Failed(format!(
                    "Cannot preserve object ACL (access denied): {}",
                    s3_error_message(&err)
                ));
            }
            S3FeatureErrorKind::Unsupported | S3FeatureErrorKind::Other => {
                return ItemResult::Failed(format!(
                    "Cannot verify/preserve object ACL (fail-closed): {}",
                    s3_error_message(&err)
                ));
            }
        },
        Err(_) => return ItemResult::Failed("Reading object ACL timed out.".into()),
    };

    // Strict fail-closed Tags read pinned to head.version_id:
    // Never silently risk dropping existing tags on AccessDenied or unverified 501/405.
    let existing_tags = match tokio::time::timeout(
        ITEM_TIMEOUT,
        client
            .get_object_tagging()
            .bucket(bucket)
            .key(key)
            .set_version_id(head.version_id.clone())
            .send(),
    )
    .await
    {
        Ok(Ok(output)) => output.tag_set().to_vec(),
        Ok(Err(err)) => {
            return ItemResult::Failed(format!(
                "Cannot verify/preserve object tags (fail-closed): {}",
                s3_error_message(&err)
            ));
        }
        Err(_) => return ItemResult::Failed("Reading object tags timed out.".into()),
    };

    let enforces_dest_if_match = Protection::of(client).enforces_if_match(Operation::Copy);
    if !enforces_dest_if_match {
        match tokio::time::timeout(
            ITEM_TIMEOUT,
            crate::s3::guard::before_write(client, bucket, key, Some(&etag), Operation::Copy),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => return ItemResult::Failed(AppError::from(refusal).to_string()),
            Err(_) => return ItemResult::Failed("Pre-write check timed out.".into()),
        }
    }

    let final_content_type = content_type
        .map(str::to_string)
        .or_else(|| head.content_type.clone());
    let final_storage_class = storage_class
        .map(StorageClass::from)
        .or_else(|| head.storage_class.clone());
    let final_metadata =
        target_meta_opt.or_else(|| crate::s3::guard::without_e2_metadata(head.metadata.clone()));
    let copy_src = copy_source(bucket, key, head.version_id());
    let encoded_tags = encode_object_tags(&existing_tags);

    let build_copy = |acl: Option<&CopyAclHeaders>| {
        let mut request = client
            .copy_object()
            .bucket(bucket)
            .key(key)
            .copy_source(&copy_src)
            .set_content_type(final_content_type.clone())
            .metadata_directive(MetadataDirective::Replace)
            .set_copy_source_if_match(Some(etag.clone()))
            .set_cache_control(head.cache_control.clone())
            .set_content_disposition(head.content_disposition.clone())
            .set_content_encoding(head.content_encoding.clone())
            .set_content_language(head.content_language.clone())
            .set_metadata(final_metadata.clone())
            .set_website_redirect_location(head.website_redirect_location.clone())
            .set_storage_class(final_storage_class.clone())
            .set_server_side_encryption(head.server_side_encryption.clone())
            .set_ssekms_key_id(head.ssekms_key_id.clone())
            .set_bucket_key_enabled(head.bucket_key_enabled)
            .set_object_lock_mode(head.object_lock_mode.clone())
            .set_object_lock_retain_until_date(head.object_lock_retain_until_date)
            .set_object_lock_legal_hold_status(head.object_lock_legal_hold_status.clone());

        // Safe tagging directive: use REPLACE + x-amz-tagging only when non-empty;
        // for empty tags use COPY without x-amz-tagging so compatible services never
        // choke on an empty `x-amz-tagging` header.
        if let Some(ref tag_header) = encoded_tags {
            request = request
                .tagging_directive(TaggingDirective::Replace)
                .tagging(tag_header.clone());
        } else {
            request = request.tagging_directive(TaggingDirective::Copy);
        }

        if enforces_dest_if_match {
            request = request.if_match(etag.clone());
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

    let format_copy_err = |error: &aws_sdk_s3::error::SdkError<
        aws_sdk_s3::operation::copy_object::CopyObjectError,
    >| {
        if error
            .raw_response()
            .is_some_and(|r| matches!(r.status().as_u16(), 409 | 412))
        {
            return "Object changed concurrently before copy completed (precondition failed)."
                .to_string();
        }
        if error
            .as_service_error()
            .and_then(|s| s.code())
            .is_some_and(|c| c.eq_ignore_ascii_case("InvalidObjectState"))
        {
            return "Object is in an archive storage class and not currently readable.".to_string();
        }
        s3_error_message(error)
    };

    match tokio::time::timeout(ITEM_TIMEOUT, build_copy(acl_headers.as_ref()).send()).await {
        Ok(Ok(_)) => ItemResult::Succeeded,
        Ok(Err(err))
            if acl_headers.is_some()
                && classify_s3_feature_error(&err) == S3FeatureErrorKind::AclDisabled =>
        {
            match tokio::time::timeout(ITEM_TIMEOUT, build_copy(None).send()).await {
                Ok(Ok(_)) => ItemResult::Succeeded,
                Ok(Err(retry_err)) => ItemResult::Failed(format_copy_err(&retry_err)),
                Err(_) => ItemResult::Failed("CopyObject retry timed out.".into()),
            }
        }
        Ok(Err(err)) => ItemResult::Failed(format_copy_err(&err)),
        Err(_) => ItemResult::Failed("CopyObject timed out.".into()),
    }
}

pub(crate) async fn batch_update_with_client<F>(
    client: Client,
    bucket_name: String,
    keys: Vec<String>,
    edit: BatchPropertyEdit,
    cancel: Arc<AtomicBool>,
    on_progress: F,
) -> Result<BatchPropertyOutcome>
where
    F: Fn(usize, usize) + Send + Sync + 'static,
{
    let edit = validate_batch_inputs(&keys, edit, is_native_aws(&client))?;

    let total = keys.len();
    let keys = Arc::new(keys);
    let edit = Arc::new(edit);
    let on_progress = Arc::new(on_progress);
    let next_index = Arc::new(AtomicUsize::new(0));
    let settled_count = Arc::new(AtomicUsize::new(0));
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let outcome = Arc::new(Mutex::new(BatchPropertyOutcome {
        total,
        ..Default::default()
    }));

    let worker_count = BATCH_CONCURRENCY.min(total);
    let mut workers = Vec::with_capacity(worker_count);

    for _ in 0..worker_count {
        let client = client.clone();
        let bucket = bucket_name.clone();
        let keys = keys.clone();
        let edit = edit.clone();
        let cancel = cancel.clone();
        let next_index = next_index.clone();
        let settled_count = settled_count.clone();
        let saw_cancel = saw_cancel.clone();
        let outcome = outcome.clone();
        let on_progress = on_progress.clone();

        workers.push(async move {
            loop {
                // Stop claiming unstarted items on cancellation; any item already
                // claimed runs to settlement so reported counts stay truthful.
                if cancel.load(Ordering::Acquire) {
                    saw_cancel.store(true, Ordering::Release);
                    break;
                }
                let idx = next_index.fetch_add(1, Ordering::AcqRel);
                if idx >= keys.len() {
                    break;
                }
                let key = &keys[idx];
                let item_result = match edit.as_ref() {
                    BatchPropertyEdit::Tags { mode } => {
                        apply_tags_item(&client, &bucket, key, mode).await
                    }
                    BatchPropertyEdit::ObjectProperties {
                        content_type,
                        storage_class,
                        metadata,
                    } => {
                        apply_object_properties_item(
                            &client,
                            &bucket,
                            key,
                            content_type.as_deref(),
                            storage_class.as_deref(),
                            metadata.as_ref(),
                        )
                        .await
                    }
                };
                {
                    let mut guard = outcome
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match item_result {
                        ItemResult::Succeeded => guard.succeeded += 1,
                        ItemResult::Skipped => guard.skipped += 1,
                        ItemResult::Failed(reason) => guard.failed.push(BatchItemFailure {
                            key: key.clone(),
                            reason,
                        }),
                    }
                }
                let settled = settled_count.fetch_add(1, Ordering::AcqRel) + 1;
                on_progress(settled, total);
            }
        });
    }

    futures::future::join_all(workers).await;

    let mut final_outcome = outcome
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let settled = final_outcome.succeeded + final_outcome.skipped + final_outcome.failed.len();
    final_outcome.cancelled =
        settled < total && (saw_cancel.load(Ordering::Acquire) || cancel.load(Ordering::Acquire));
    final_outcome.failed.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(final_outcome)
}

#[allow(clippy::too_many_arguments)]
pub async fn batch_update_object_properties<F>(
    bucket_name: String,
    bucket_region: Option<String>,
    keys: Vec<String>,
    edit: BatchPropertyEdit,
    expected_profile_id: String,
    cancel: Arc<AtomicBool>,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    on_progress: F,
) -> Result<BatchPropertyOutcome>
where
    F: Fn(usize, usize) + Send + Sync + 'static,
{
    let active_profile = resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    let expected_identity = active_profile.cache_identity();
    let (client, _) =
        resolve_bucket_client(&active_profile, &bucket_name, bucket_region, &s3_state).await?;

    // Double-check profile did not change while acquiring the client.
    let current_profile =
        resolve_active_profile(Some(&expected_profile_id), &profile_state).await?;
    if current_profile.cache_identity() != expected_identity {
        return Err(AppError::ConfigError(
            "The active connection changed before the batch update could start.".to_string(),
        ));
    }

    let outcome =
        batch_update_with_client(client, bucket_name.clone(), keys, edit, cancel, on_progress)
            .await?;

    if outcome.succeeded > 0 {
        invalidate_bucket_cache(&s3_state, &active_profile.id, &bucket_name).await;
    }

    Ok(outcome)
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

    fn ok_acl() -> String {
        response(
            200,
            "",
            "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>",
        )
    }

    #[tokio::test]
    async fn batch_tags_merge_remove_replace_pin_versions_and_never_copy() {
        let tags_a =
            r#"<Tagging><TagSet><Tag><Key>a</Key><Value>1</Value></Tag></TagSet></Tagging>"#;
        let (endpoint, server) = scripted_endpoint(vec![
            // 1. Merge on k1 -> GET tagging (returns ver-1) + PUT tagging?versionId=ver-1
            response(200, "x-amz-version-id: ver-1\r\n", tags_a),
            response(200, "", ""),
            // 2. Replace on k2 -> HEAD (returns ver-2) + PUT tagging?versionId=ver-2
            head_response(200, 10, "ETag: \"e2\"\r\nx-amz-version-id: ver-2\r\n"),
            response(200, "", ""),
        ])
        .await;
        let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

        let res1 = batch_update_with_client(
            client.clone(),
            "b".into(),
            vec!["k1".into()],
            BatchPropertyEdit::Tags {
                mode: TagBatchMode::Merge(vec![ObjectTag {
                    key: "b".into(),
                    value: "2".into(),
                }]),
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(res1.succeeded, 1);
        assert!(res1.failed.is_empty());

        let res2 = batch_update_with_client(
            client,
            "b".into(),
            vec!["k2".into()],
            BatchPropertyEdit::Tags {
                mode: TagBatchMode::Replace(vec![ObjectTag {
                    key: "env".into(),
                    value: "prod".into(),
                }]),
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(res2.succeeded, 1);

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 4);
        assert!(reqs[1].starts_with("PUT ") && reqs[1].contains("versionId=ver-1"));
        assert!(header(&reqs[1], "x-amz-copy-source").is_none());
        assert!(header(&reqs[1], "content-md5").is_some());
        assert!(reqs[3].starts_with("PUT ") && reqs[3].contains("versionId=ver-2"));
    }

    #[tokio::test]
    async fn batch_properties_fail_closed_on_501_and_403_with_not_implemented_text() {
        let head = head_response(200, 10, "ETag: \"e1\"\r\nContent-Type: text/plain\r\n");
        let not_impl = response(
            501,
            "",
            "<Error><Code>NotImplemented</Code><Message>Not implemented</Message></Error>",
        );
        let forbidden_tricky = response(
            403,
            "",
            "<Error><Code>AccessDenied</Code><Message>Operation is not implemented for guest role</Message></Error>",
        );

        // 1. GetObjectAcl returns 501 -> MUST fail closed (no CopyObject sent!)
        let (ep1, srv1) = scripted_endpoint(vec![head.clone(), not_impl.clone()]).await;
        let c1 = test_client(&ep1, Some(WriteGuard::CheckFirst));
        let o1 = batch_update_with_client(
            c1,
            "b".into(),
            vec!["k1".into()],
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("application/json".into()),
                storage_class: None,
                metadata: None,
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(o1.succeeded, 0);
        assert_eq!(o1.failed.len(), 1);
        assert!(o1.failed[0].reason.contains("fail-closed"));
        assert_eq!(srv1.await.unwrap().len(), 2);

        // 2. GetObjectAcl returns 403 whose message mentions "not implemented" -> fail-closed as access denied
        let (ep2, srv2) = scripted_endpoint(vec![head.clone(), forbidden_tricky]).await;
        let c2 = test_client(&ep2, Some(WriteGuard::CheckFirst));
        let o2 = batch_update_with_client(
            c2,
            "b".into(),
            vec!["k1".into()],
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("application/json".into()),
                storage_class: None,
                metadata: None,
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(o2.failed.len(), 1);
        assert!(o2.failed[0].reason.contains("access denied"));
        assert_eq!(srv2.await.unwrap().len(), 2);

        // 3. GetObjectTagging returns 501 -> fail-closed (no CopyObject sent!)
        let (ep3, srv3) = scripted_endpoint(vec![head, ok_acl(), not_impl]).await;
        let c3 = test_client(&ep3, Some(WriteGuard::CheckFirst));
        let o3 = batch_update_with_client(
            c3,
            "b".into(),
            vec!["k1".into()],
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("application/json".into()),
                storage_class: None,
                metadata: None,
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(o3.failed.len(), 1);
        assert!(o3.failed[0].reason.contains("tags"));
        assert_eq!(srv3.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn batch_properties_handles_empty_tags_with_copy_directive_preserves_sha256_and_strips_e2(
    ) {
        let head = head_response(
            200,
            10,
            "ETag: \"e1\"\r\nContent-Type: text/plain\r\nx-amz-meta-supas3-sha256: deadbeef\r\nx-amz-meta-e2iid: 123\r\nx-amz-meta-old: v0\r\n",
        );
        let empty_tags = response(200, "", "<Tagging><TagSet/></Tagging>");
        let copy_ok = response(
            200,
            "",
            "<CopyObjectResult><ETag>\"e1\"</ETag></CopyObjectResult>",
        );

        let (endpoint, server) = scripted_endpoint(vec![head, ok_acl(), empty_tags, copy_ok]).await;
        let client = test_client(&endpoint, None);

        let mut replacement = HashMap::new();
        replacement.insert("Owner".into(), "team".into());
        let outcome = batch_update_with_client(
            client,
            "b".into(),
            vec!["k1".into()],
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("application/json".into()),
                storage_class: Some("STANDARD_IA".into()),
                metadata: Some(MetadataBatchEdit::Replace(replacement)),
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();

        assert_eq!(outcome.succeeded, 1);
        assert!(outcome.failed.is_empty());

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 4);
        let copy = &reqs[3];
        // Empty tags MUST use COPY directive with NO x-amz-tagging header.
        assert_eq!(header(copy, "x-amz-tagging-directive"), Some("COPY"));
        assert_eq!(header(copy, "x-amz-tagging"), None);
        // Native AWS sends destination If-Match alongside CopySourceIfMatch.
        assert_eq!(header(copy, "if-match"), Some("\"e1\""));
        assert_eq!(header(copy, "x-amz-copy-source-if-match"), Some("\"e1\""));
        assert_eq!(header(copy, "x-amz-storage-class"), Some("STANDARD_IA"));
        assert_eq!(header(copy, "x-amz-meta-supas3-sha256"), Some("deadbeef"));
        assert_eq!(header(copy, "x-amz-meta-owner"), Some("team"));
        assert_eq!(header(copy, "x-amz-meta-e2iid"), None);
    }

    #[tokio::test]
    async fn batch_properties_allows_acl_disabled_retry_and_skips_unchanged_and_cancelled() {
        let head = head_response(200, 10, "ETag: \"e1\"\r\nContent-Type: text/plain\r\n");
        let acl_disabled = response(
            400,
            "",
            "<Error><Code>AccessControlListNotSupported</Code><Message>The bucket does not allow ACLs</Message></Error>",
        );
        let nonempty_tags = response(
            200,
            "",
            "<Tagging><TagSet><Tag><Key>k</Key><Value>v</Value></Tag></TagSet></Tagging>",
        );
        let copy_ok = response(
            200,
            "",
            "<CopyObjectResult><ETag>\"e1\"</ETag></CopyObjectResult>",
        );

        // 1. CopyObject rejects grants with AccessControlListNotSupported -> retries cleanly without grants.
        let (ep, srv) = scripted_endpoint(vec![
            head.clone(),
            ok_acl(),
            nonempty_tags,
            acl_disabled,
            copy_ok,
        ])
        .await;
        let client = test_client(&ep, None);
        let res = batch_update_with_client(
            client,
            "b".into(),
            vec!["a.txt".into()],
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("text/markdown".into()),
                storage_class: None,
                metadata: None,
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(res.succeeded, 1);
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 5);
        assert!(header(&reqs[3], "x-amz-grant-full-control").is_some());
        assert!(header(&reqs[4], "x-amz-grant-full-control").is_none());
        assert_eq!(header(&reqs[4], "x-amz-tagging-directive"), Some("REPLACE"));
        assert_eq!(header(&reqs[4], "x-amz-tagging"), Some("k=v"));

        // 2. Unchanged item is counted as skipped without calling ACL/Tags/Copy.
        let (ep2, srv2) = scripted_endpoint(vec![head]).await;
        let c2 = test_client(&ep2, None);
        let skipped = batch_update_with_client(
            c2,
            "b".into(),
            vec!["a.txt".into()],
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("text/plain".into()),
                storage_class: None,
                metadata: None,
            },
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(skipped.skipped, 1);
        assert_eq!(skipped.succeeded, 0);
        assert_eq!(srv2.await.unwrap().len(), 1);

        // 3. Pre-cancelled batch claims zero items and sets cancelled = true.
        let (ep3, _srv3) = scripted_endpoint(vec![]).await;
        let c3 = test_client(&ep3, None);
        let cancelled = batch_update_with_client(
            c3,
            "b".into(),
            vec!["a.txt".into(), "b.txt".into()],
            BatchPropertyEdit::Tags {
                mode: TagBatchMode::Replace(vec![]),
            },
            Arc::new(AtomicBool::new(true)),
            |_, _| {},
        )
        .await
        .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.succeeded, 0);
        assert_eq!(cancelled.skipped, 0);
        assert!(cancelled.failed.is_empty());
    }

    #[test]
    fn validate_batch_inputs_trims_values_rejects_case_dup_metadata_and_non_ascii() {
        let keys = vec!["a.txt".to_string()];
        let cleaned = validate_batch_inputs(
            &keys,
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("  text/plain  ".into()),
                storage_class: Some(" STANDARD_IA ".into()),
                metadata: None,
            },
            false,
        )
        .unwrap();
        assert_eq!(
            cleaned,
            BatchPropertyEdit::ObjectProperties {
                content_type: Some("text/plain".into()),
                storage_class: Some("STANDARD_IA".into()),
                metadata: None,
            }
        );

        let dup_meta = validate_batch_inputs(
            &keys,
            BatchPropertyEdit::ObjectProperties {
                content_type: None,
                storage_class: None,
                metadata: Some(MetadataBatchEdit::Merge(HashMap::from([
                    ("Owner".into(), "a".into()),
                    ("owner".into(), "b".into()),
                ]))),
            },
            false,
        );
        assert!(dup_meta.is_err());

        let non_ascii = validate_batch_inputs(
            &keys,
            BatchPropertyEdit::ObjectProperties {
                content_type: None,
                storage_class: None,
                metadata: Some(MetadataBatchEdit::Merge(HashMap::from([(
                    "owner".into(),
                    "café".into(),
                )]))),
            },
            false,
        );
        assert!(non_ascii.is_err());
    }
}
