// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bounded, paginated management of incomplete / orphan multipart uploads
//! (`ListMultipartUploads`, `ListParts`, and protected batch `AbortMultipartUpload`).
//!
//! Safety invariants:
//! - Always requests `encoding-type=url` and decodes `key` / `next_key_marker`
//!   via `s3::listing::decode_listing_name` while keeping `upload_id` and
//!   `next_upload_id_marker` opaque.
//! - Anti-loop pagination guard stops immediately if a truncated response
//!   contains zero uploads or does not advance `(next_key_marker, next_upload_id_marker)`.
//! - Queries [`crate::transfer::TransferManager::owned_multipart_uploads`] before
//!   both listing and aborting, refusing to abort any upload owned by an active
//!   transfer, an in-flight `CreateMultipartUpload`, or a paused resumable job
//!   (avoiding cross-lock / journal desync; paused jobs are cancelled in Task Center).

use super::context::resolve_selected_bucket_context;
use super::profiles::ProfileState;
use super::transfer::TransferState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::listing::decode_listing_name;
use crate::s3::multipart::OwnedUploadsSnapshot;
use crate::s3::S3State;
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata};
use aws_sdk_s3::types::EncodingType;
use aws_sdk_s3::Client;
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_MPU_MAX_PAGES: u32 = 5;
pub const HARD_MPU_MAX_PAGES: u32 = 10;
pub const MAX_MPU_ITEMS_PER_CALL: usize = 2_000;
const MAX_LIST_PARTS_PAGES: u32 = 10;
const ABORT_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MultipartOwnership {
    None,
    ActiveTransfer { job_id: Option<String> },
    PausedResumable { job_id: String },
}

impl MultipartOwnership {
    pub fn is_protected(&self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartUploadItem {
    pub key: String,
    pub upload_id: String,
    pub initiated: Option<String>,
    pub initiated_millis: Option<i64>,
    pub storage_class: Option<String>,
    pub ownership: MultipartOwnership,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartUploadsPage {
    pub items: Vec<MultipartUploadItem>,
    pub truncated: bool,
    pub next_key_marker: Option<String>,
    pub next_upload_id_marker: Option<String>,
    pub scanned_pages: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultipartPartsSummary {
    pub part_count: usize,
    pub uploaded_bytes: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbortMultipartTarget {
    pub key: String,
    pub upload_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchAbortFailure {
    pub key: String,
    pub upload_id: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BatchAbortResult {
    pub aborted: usize,
    pub already_gone: usize,
    pub skipped_protected: usize,
    pub failed: Vec<BatchAbortFailure>,
}

fn classify_ownership(
    owned: &OwnedUploadsSnapshot,
    key: &str,
    upload_id: &str,
) -> MultipartOwnership {
    if let Some(job_id) = owned.active_ids.get(upload_id) {
        return MultipartOwnership::ActiveTransfer {
            job_id: job_id.clone(),
        };
    }
    if let Some(job_id) = owned.paused_resumable.get(upload_id) {
        return MultipartOwnership::PausedResumable {
            job_id: job_id.clone(),
        };
    }
    if owned.creating_keys.contains(key) {
        return MultipartOwnership::ActiveTransfer { job_id: None };
    }
    MultipartOwnership::None
}

/// Lists incomplete multipart uploads in `bucket` (optionally filtered by
/// `prefix`) with bounded pagination, URL decoding, and ownership tagging.
#[allow(clippy::too_many_arguments)]
pub async fn list_multipart_uploads(
    bucket: String,
    region: Option<String>,
    prefix: Option<String>,
    key_marker: Option<String>,
    upload_id_marker: Option<String>,
    max_pages: Option<u32>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    transfer_state: State<'_, TransferState>,
) -> Result<MultipartUploadsPage> {
    let ctx = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket,
        region,
        &profile_state,
        &s3_state,
    )
    .await?;
    let owned = transfer_state
        .owned_multipart_uploads(&ctx.profile.id, &bucket)
        .await;
    let max_pages = max_pages.unwrap_or(DEFAULT_MPU_MAX_PAGES);
    list_multipart_uploads_for_provider(
        &ctx.client,
        ctx.profile.compat.provider,
        &bucket,
        prefix.as_deref(),
        key_marker,
        upload_id_marker,
        max_pages,
        &owned,
    )
    .await
}

/// Provider-aware `ListMultipartUploads` helper shared by the MPU Manager and
/// `retry_cleanup`: applies the real-MinIO client-side prefix filter workaround
/// and the `Provider::Generic` one-time fallback consistently on both paths.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn list_multipart_uploads_for_provider(
    client: &Client,
    provider: crate::credentials::Provider,
    bucket: &str,
    prefix: Option<&str>,
    key_marker: Option<String>,
    upload_id_marker: Option<String>,
    max_pages: u32,
    owned: &OwnedUploadsSnapshot,
) -> Result<MultipartUploadsPage> {
    // Empirically verified on real MinIO (RELEASE.2025-04-22): `ListMultipartUploads`
    // only matches `prefix` when it equals the exact object key (prefix="dir/" returns 0).
    // On MinIO, omit server-side `prefix` and filter client-side across bounded pages.
    if provider == crate::credentials::Provider::Minio {
        return list_multipart_uploads_with_client_mode(
            client,
            bucket,
            prefix,
            key_marker,
            upload_id_marker,
            max_pages,
            owned,
            false,
        )
        .await;
    }

    let first_page = key_marker.is_none() && upload_id_marker.is_none();
    let page = list_multipart_uploads_with_client_mode(
        client,
        bucket,
        prefix,
        key_marker,
        upload_id_marker,
        max_pages,
        owned,
        true,
    )
    .await?;

    // If a MinIO server was configured under `Provider::Generic` and a non-empty
    // prefix yielded zero uploads on the first page, fall back once to client-side
    // prefix filtering over bounded unfiltered pagination.
    if first_page
        && provider == crate::credentials::Provider::Generic
        && prefix.is_some_and(|p| !p.trim().is_empty())
        && page.items.is_empty()
    {
        return list_multipart_uploads_with_client_mode(
            client, bucket, prefix, None, None, max_pages, owned, false,
        )
        .await;
    }

    Ok(page)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn list_multipart_uploads_with_client(
    client: &Client,
    bucket: &str,
    prefix: Option<&str>,
    key_marker: Option<String>,
    upload_id_marker: Option<String>,
    max_pages: u32,
    owned: &OwnedUploadsSnapshot,
) -> Result<MultipartUploadsPage> {
    list_multipart_uploads_with_client_mode(
        client,
        bucket,
        prefix,
        key_marker,
        upload_id_marker,
        max_pages,
        owned,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn list_multipart_uploads_with_client_mode(
    client: &Client,
    bucket: &str,
    prefix: Option<&str>,
    mut key_marker: Option<String>,
    mut upload_id_marker: Option<String>,
    max_pages: u32,
    owned: &OwnedUploadsSnapshot,
    send_prefix_to_server: bool,
) -> Result<MultipartUploadsPage> {
    let max_pages = max_pages.clamp(1, HARD_MPU_MAX_PAGES);
    let prefix = prefix.map(str::trim).filter(|p| !p.is_empty());

    let mut items = Vec::new();
    let mut scanned_pages = 0u32;
    let mut truncated = false;

    while scanned_pages < max_pages && items.len() < MAX_MPU_ITEMS_PER_CALL {
        let mut req = client
            .list_multipart_uploads()
            .bucket(bucket)
            .encoding_type(EncodingType::Url)
            .max_uploads(1000);
        if send_prefix_to_server {
            if let Some(p) = prefix {
                req = req.prefix(p);
            }
        }
        if let Some(km) = key_marker.as_deref() {
            req = req.key_marker(km);
        }
        if let Some(um) = upload_id_marker.as_deref() {
            req = req.upload_id_marker(um);
        }

        let output = tokio::time::timeout(REQUEST_TIMEOUT, req.send())
            .await
            .map_err(|_| AppError::S3Error("Listing unfinished uploads timed out.".into()))?
            .map_err(|err| {
                AppError::S3Error(format!(
                    "Could not list unfinished multipart uploads: {}",
                    DisplayErrorContext(&err)
                ))
            })?;

        scanned_pages += 1;
        let url_encoded = output.encoding_type() == Some(&EncodingType::Url);
        let uploads = output.uploads();

        let mut hit_item_cap = false;
        let mut last_raw_decoded_key: Option<String> = None;
        let mut last_raw_upload_id: Option<String> = None;
        for upload in uploads {
            let (Some(raw_key), Some(upload_id)) = (upload.key(), upload.upload_id()) else {
                continue;
            };
            let key = if url_encoded {
                decode_listing_name(raw_key)
            } else {
                raw_key.to_string()
            };
            last_raw_decoded_key = Some(key.clone());
            last_raw_upload_id = Some(upload_id.to_string());
            if let Some(p) = prefix {
                if !key.starts_with(p) {
                    continue;
                }
            }
            if items.len() >= MAX_MPU_ITEMS_PER_CALL {
                hit_item_cap = true;
                break;
            }
            let initiated = upload.initiated().map(|t| t.to_string());
            let initiated_millis = upload.initiated().and_then(|t| t.to_millis().ok());
            let storage_class = upload.storage_class().map(|s| s.as_str().to_string());
            let ownership = classify_ownership(owned, &key, upload_id);

            items.push(MultipartUploadItem {
                key,
                upload_id: upload_id.to_string(),
                initiated,
                initiated_millis,
                storage_class,
                ownership,
            });
        }

        let server_truncated = output.is_truncated().unwrap_or(false);
        if !server_truncated && !hit_item_cap {
            truncated = false;
            key_marker = None;
            upload_id_marker = None;
            break;
        }
        if hit_item_cap {
            truncated = true;
            key_marker = items.last().map(|i| i.key.clone());
            upload_id_marker = items.last().map(|i| i.upload_id.clone());
            break;
        }

        // Decode `next_key_marker` when `encoding-type=url` was used; keep
        // `next_upload_id_marker` opaque (never URL-decode upload IDs).
        let next_key = output
            .next_key_marker()
            .filter(|m| !m.is_empty())
            .map(|m| {
                if url_encoded {
                    decode_listing_name(m)
                } else {
                    m.to_string()
                }
            })
            .or(last_raw_decoded_key);
        let next_uid = output
            .next_upload_id_marker()
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .or(last_raw_upload_id);

        // Anti-loop guard: stop if the page was empty or markers did not advance.
        let stalled = uploads.is_empty()
            || next_key.is_none()
            || (next_key == key_marker && next_uid == upload_id_marker);
        if stalled {
            // Stop to avoid an infinite loop, keep `truncated = true` so callers
            // know the listing may be incomplete, and clear unusable markers.
            key_marker = None;
            upload_id_marker = None;
            truncated = true;
            break;
        }
        key_marker = next_key;
        upload_id_marker = next_uid;
        truncated = true;

        if items.len() >= MAX_MPU_ITEMS_PER_CALL {
            break;
        }
    }

    Ok(MultipartUploadsPage {
        items,
        truncated,
        next_key_marker: if truncated { key_marker } else { None },
        next_upload_id_marker: if truncated { upload_id_marker } else { None },
        scanned_pages,
    })
}

/// Inspects how many parts and bytes have already been uploaded for one
/// incomplete multipart upload (`ListParts`, bounded to 10 pages).
#[allow(clippy::too_many_arguments)]
pub async fn inspect_multipart_upload_parts(
    bucket: String,
    region: Option<String>,
    key: String,
    upload_id: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<MultipartPartsSummary> {
    let ctx = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket,
        region,
        &profile_state,
        &s3_state,
    )
    .await?;
    inspect_multipart_upload_parts_with_client(&ctx.client, &bucket, &key, &upload_id).await
}

pub(crate) async fn inspect_multipart_upload_parts_with_client(
    client: &Client,
    bucket: &str,
    key: &str,
    upload_id: &str,
) -> Result<MultipartPartsSummary> {
    let mut part_count = 0usize;
    let mut uploaded_bytes = 0u64;
    let mut truncated = false;
    let mut marker: Option<String> = None;

    for _ in 0..MAX_LIST_PARTS_PAGES {
        let mut req = client
            .list_parts()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .max_parts(1000);
        if let Some(m) = marker.as_deref() {
            req = req.part_number_marker(m);
        }
        let output = tokio::time::timeout(REQUEST_TIMEOUT, req.send())
            .await
            .map_err(|_| AppError::S3Error("Listing uploaded parts timed out.".into()))?
            .map_err(|err| {
                let status = err.raw_response().map(|r| r.status().as_u16());
                if err.code() == Some("NoSuchUpload") || status == Some(404) {
                    AppError::ConfigError(
                        "This multipart upload no longer exists on the server.".into(),
                    )
                } else {
                    AppError::S3Error(format!(
                        "Could not inspect multipart parts: {}",
                        DisplayErrorContext(&err)
                    ))
                }
            })?;

        let parts = output.parts();
        part_count = part_count.saturating_add(parts.len());
        for part in parts {
            if let Some(size) = part.size().and_then(|s| u64::try_from(s).ok()) {
                uploaded_bytes = uploaded_bytes.saturating_add(size);
            }
        }

        if !output.is_truncated().unwrap_or(false) {
            truncated = false;
            break;
        }
        let next = output
            .next_part_number_marker()
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != "0")
            .map(str::to_string);
        if parts.is_empty() || next.is_none() || next == marker {
            // COS / e2 quirks: empty page or marker "0" indicates end of parts.
            truncated = false;
            break;
        }
        marker = next;
        truncated = true;
    }

    Ok(MultipartPartsSummary {
        part_count,
        uploaded_bytes,
        truncated,
    })
}

/// Aborts selected incomplete multipart uploads with bounded concurrency,
/// per-request timeout, 404 idempotency, and strict refusal for any upload
/// currently owned by an active or paused resumable transfer.
#[allow(clippy::too_many_arguments)]
pub async fn abort_multipart_uploads(
    bucket: String,
    region: Option<String>,
    targets: Vec<AbortMultipartTarget>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    transfer_state: State<'_, TransferState>,
) -> Result<BatchAbortResult> {
    if targets.is_empty() {
        return Ok(BatchAbortResult::default());
    }
    let ctx = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket,
        region,
        &profile_state,
        &s3_state,
    )
    .await?;
    let owned = transfer_state
        .owned_multipart_uploads(&ctx.profile.id, &bucket)
        .await;
    let live_registry = Some((transfer_state.upload_registry(), ctx.profile.id.clone()));
    Ok(abort_multipart_uploads_with_client_checked(
        &ctx.client,
        &bucket,
        targets,
        &owned,
        live_registry,
    )
    .await)
}

#[cfg(test)]
pub(crate) async fn abort_multipart_uploads_with_client(
    client: &Client,
    bucket: &str,
    targets: Vec<AbortMultipartTarget>,
    owned: &OwnedUploadsSnapshot,
) -> BatchAbortResult {
    abort_multipart_uploads_with_client_checked(client, bucket, targets, owned, None).await
}

pub(crate) async fn abort_multipart_uploads_with_client_checked(
    client: &Client,
    bucket: &str,
    targets: Vec<AbortMultipartTarget>,
    owned: &OwnedUploadsSnapshot,
    live_registry: Option<(
        std::sync::Arc<crate::s3::multipart::ActiveUploadRegistry>,
        String,
    )>,
) -> BatchAbortResult {
    let mut result = BatchAbortResult::default();
    let mut eligible = Vec::new();
    for target in targets {
        if owned.is_protected(&target.key, &target.upload_id) {
            result.skipped_protected += 1;
        } else {
            eligible.push(target);
        }
    }

    enum OneOutcome {
        Aborted,
        AlreadyGone,
        SkippedProtected,
        Failed(BatchAbortFailure),
    }

    let outcomes = stream::iter(eligible)
        .map(|target| {
            let client = client.clone();
            let bucket = bucket.to_string();
            let live_registry = live_registry.clone();
            async move {
                // Re-check live registry immediately before issuing the network
                // abort to eliminate the TOCTOU window for uploads started after
                // the initial snapshot.
                if let Some((registry, profile_id)) = &live_registry {
                    if registry.is_active_or_creating(
                        profile_id,
                        &bucket,
                        &target.key,
                        &target.upload_id,
                    ) {
                        return OneOutcome::SkippedProtected;
                    }
                }
                let req = client
                    .abort_multipart_upload()
                    .bucket(&bucket)
                    .key(&target.key)
                    .upload_id(&target.upload_id)
                    .send();
                match tokio::time::timeout(REQUEST_TIMEOUT, req).await {
                    Ok(Ok(_)) => OneOutcome::Aborted,
                    Ok(Err(err))
                        if err.code() == Some("NoSuchUpload")
                            || err
                                .raw_response()
                                .is_some_and(|r| r.status().as_u16() == 404) =>
                    {
                        OneOutcome::AlreadyGone
                    }
                    Ok(Err(err)) => OneOutcome::Failed(BatchAbortFailure {
                        key: target.key,
                        upload_id: target.upload_id,
                        error: DisplayErrorContext(&err).to_string(),
                    }),
                    Err(_) => OneOutcome::Failed(BatchAbortFailure {
                        key: target.key,
                        upload_id: target.upload_id,
                        error: "Abort request timed out after 30 seconds.".into(),
                    }),
                }
            }
        })
        .buffer_unordered(ABORT_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

    for outcome in outcomes {
        match outcome {
            OneOutcome::Aborted => result.aborted += 1,
            OneOutcome::AlreadyGone => result.already_gone += 1,
            OneOutcome::SkippedProtected => result.skipped_protected += 1,
            OneOutcome::Failed(failure) => result.failed.push(failure),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{response, scripted_client};

    #[tokio::test]
    async fn list_multipart_uploads_paginates_decodes_url_keys_and_tags_ownership() {
        let page1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListMultipartUploadsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Bucket>b</Bucket>
  <EncodingType>url</EncodingType>
  <IsTruncated>true</IsTruncated>
  <NextKeyMarker>dir%2Fhello+world.bin</NextKeyMarker>
  <NextUploadIdMarker>u-1+opaque%2F</NextUploadIdMarker>
  <Upload>
    <Key>dir%2Fhello+world.bin</Key>
    <UploadId>u-1+opaque%2F</UploadId>
    <StorageClass>STANDARD</StorageClass>
    <Initiated>2026-01-01T00:00:00.000Z</Initiated>
  </Upload>
</ListMultipartUploadsResult>"#;
        let page2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListMultipartUploadsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Bucket>b</Bucket>
  <EncodingType>url</EncodingType>
  <IsTruncated>false</IsTruncated>
  <Upload>
    <Key>paused%20file.tar</Key>
    <UploadId>u-paused</UploadId>
    <Initiated>2026-01-02T00:00:00.000Z</Initiated>
  </Upload>
  <Upload>
    <Key>orphan.bin</Key>
    <UploadId>u-orphan</UploadId>
    <Initiated>2026-01-03T00:00:00.000Z</Initiated>
  </Upload>
</ListMultipartUploadsResult>"#;

        let (client, server) =
            scripted_client(vec![response(200, "", page1), response(200, "", page2)]).await;

        let mut owned = OwnedUploadsSnapshot::default();
        owned
            .active_ids
            .insert("u-1+opaque%2F".into(), Some("job-active".into()));
        owned
            .paused_resumable
            .insert("u-paused".into(), "job-paused".into());

        let page = list_multipart_uploads_with_client(&client, "b", None, None, None, 5, &owned)
            .await
            .unwrap();
        assert!(!page.truncated);
        assert_eq!(page.scanned_pages, 2);
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.items[0].key, "dir/hello world.bin");
        assert_eq!(page.items[0].upload_id, "u-1+opaque%2F");
        assert_eq!(
            page.items[0].ownership,
            MultipartOwnership::ActiveTransfer {
                job_id: Some("job-active".into())
            }
        );
        assert_eq!(page.items[1].key, "paused file.tar");
        assert_eq!(
            page.items[1].ownership,
            MultipartOwnership::PausedResumable {
                job_id: "job-paused".into()
            }
        );
        assert_eq!(page.items[2].ownership, MultipartOwnership::None);

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("encoding-type=url"));
        // Decoded key marker re-encoded cleanly by SDK; upload-id-marker kept opaque
        assert!(requests[1].contains("key-marker=dir%2Fhello%20world.bin"));
    }

    #[tokio::test]
    async fn list_multipart_uploads_stops_on_stalled_markers() {
        let stalled_page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListMultipartUploadsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Bucket>b</Bucket>
  <IsTruncated>true</IsTruncated>
  <NextKeyMarker>same-key</NextKeyMarker>
  <NextUploadIdMarker>same-uid</NextUploadIdMarker>
  <Upload>
    <Key>same-key</Key>
    <UploadId>same-uid</UploadId>
  </Upload>
</ListMultipartUploadsResult>"#;

        let (client, server) = scripted_client(vec![
            response(200, "", stalled_page),
            response(200, "", stalled_page),
        ])
        .await;
        let page = list_multipart_uploads_with_client(
            &client,
            "b",
            None,
            None,
            None,
            5,
            &OwnedUploadsSnapshot::default(),
        )
        .await
        .unwrap();
        assert!(page.truncated);
        assert_eq!(page.scanned_pages, 2);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn abort_multipart_uploads_protects_active_paused_and_creating_and_handles_404() {
        let (client, server) = scripted_client(vec![
            response(204, "", ""),
            response(
                404,
                "",
                "<Error><Code>NoSuchUpload</Code><Message>Gone</Message></Error>",
            ),
        ])
        .await;

        let mut owned = OwnedUploadsSnapshot::default();
        owned.active_ids.insert("u-active".into(), None);
        owned
            .paused_resumable
            .insert("u-paused".into(), "job-2".into());
        owned.creating_keys.insert("in-create.bin".into());

        let result = abort_multipart_uploads_with_client(
            &client,
            "b",
            vec![
                AbortMultipartTarget {
                    key: "active.bin".into(),
                    upload_id: "u-active".into(),
                },
                AbortMultipartTarget {
                    key: "paused.bin".into(),
                    upload_id: "u-paused".into(),
                },
                AbortMultipartTarget {
                    key: "in-create.bin".into(),
                    upload_id: "u-raced".into(),
                },
                AbortMultipartTarget {
                    key: "orphan1.bin".into(),
                    upload_id: "u-orphan1".into(),
                },
                AbortMultipartTarget {
                    key: "orphan2.bin".into(),
                    upload_id: "u-orphan2".into(),
                },
            ],
            &owned,
        )
        .await;

        assert_eq!(result.skipped_protected, 3);
        assert_eq!(result.aborted, 1);
        assert_eq!(result.already_gone, 1);
        assert!(result.failed.is_empty());
        assert_eq!(server.await.unwrap().len(), 2);
    }
}
