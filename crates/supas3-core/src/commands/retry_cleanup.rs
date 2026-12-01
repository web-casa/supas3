// SPDX-License-Identifier: AGPL-3.0-or-later
//! What a retry of a cut-off transfer needs to know and tidy first: whether
//! the target object is there now, and multipart uploads the earlier
//! attempt left unfinished.

use super::bucket_management::selected_client;
use super::multipart::{
    abort_multipart_uploads_with_client_checked, list_multipart_uploads_for_provider,
    AbortMultipartTarget,
};
use super::profiles::ProfileState;
use super::transfer::TransferState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata};
use std::time::Duration;

/// How much earlier than the transfer an upload may have been started and
/// still be counted as its own: the service's clock is not this one's.
const CLOCK_MARGIN_MILLIS: i64 = 60_000;
const RETRY_CLEANUP_MAX_PAGES: u32 = 10;

/// The ETag of `key` now (empty when the service gives none), or `None`
/// when there is no such object.
pub async fn object_etag(
    bucket: String,
    region: Option<String>,
    key: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<Option<String>> {
    let (profile, client, _) = selected_client(
        &expected_profile_id,
        region.as_deref(),
        &profile_state,
        &s3_state,
    )
    .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        client.head_object().bucket(&bucket).key(&key).send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Checking the target timed out.".into()))?;
    match response {
        Ok(head) => Ok(Some(head.e_tag().unwrap_or_default().to_string())),
        Err(error)
            if error
                .raw_response()
                .is_some_and(|r| r.status().as_u16() == 404) =>
        {
            Ok(None)
        }
        Err(error) => Err(AppError::S3Error(format!(
            "Could not check the target: {}",
            DisplayErrorContext(&error)
        ))),
    }
}

/// Aborts the unfinished multipart uploads of exactly `key` (every key
/// when it is empty) that were started since `since_millis` (the
/// transfer's creation), give or take the clock margin, except `keep` (the
/// one the transfer kept to go on with) and ANY upload currently owned by
/// an active or paused resumable transfer in [`TransferManager`].
///
/// Uses bounded paginated `ListMultipartUploads` with `encoding-type=url`
/// decoding and bounded-concurrency idempotent aborts. Returns how many
/// uploads were aborted.
#[allow(clippy::too_many_arguments)]
pub async fn abort_unfinished_uploads(
    bucket: String,
    region: Option<String>,
    key: String,
    since_millis: i64,
    keep: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    transfer_state: State<'_, TransferState>,
) -> Result<usize> {
    let (profile, client, _) = selected_client(
        &expected_profile_id,
        region.as_deref(),
        &profile_state,
        &s3_state,
    )
    .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;

    let prefix = (!key.is_empty()).then_some(key.as_str());
    let live_registry = Some((transfer_state.upload_registry(), profile.id.clone()));
    let mut key_marker = None;
    let mut upload_id_marker = None;
    let mut total_aborted = 0usize;

    for _ in 0..RETRY_CLEANUP_MAX_PAGES {
        // Refresh ownership snapshot on every page to prevent TOCTOU across pages.
        let owned = transfer_state
            .owned_multipart_uploads(&profile.id, &bucket)
            .await;
        let page = list_multipart_uploads_for_provider(
            &client,
            profile.compat.provider,
            &bucket,
            prefix,
            key_marker.clone(),
            upload_id_marker.clone(),
            1,
            &owned,
        )
        .await?;

        let targets: Vec<AbortMultipartTarget> = page
            .items
            .into_iter()
            .filter(|item| {
                let started = item.initiated_millis.unwrap_or(i64::MIN);
                let exact_key_ok = key.is_empty() || item.key == key;
                let time_ok = since_millis == 0 || started >= since_millis - CLOCK_MARGIN_MILLIS;
                let not_kept = keep.as_deref() != Some(item.upload_id.as_str());
                let not_owned = !item.ownership.is_protected();
                exact_key_ok && time_ok && not_kept && not_owned
            })
            .map(|item| AbortMultipartTarget {
                key: item.key,
                upload_id: item.upload_id,
            })
            .collect();

        if !targets.is_empty() {
            // Re-snapshot immediately before aborting so transfers started during
            // listing are also protected.
            let fresh_owned = transfer_state
                .owned_multipart_uploads(&profile.id, &bucket)
                .await;
            let outcome = abort_multipart_uploads_with_client_checked(
                &client,
                &bucket,
                targets,
                &fresh_owned,
                live_registry.clone(),
            )
            .await;
            total_aborted = total_aborted.saturating_add(outcome.aborted);
            if let Some(first_failure) = outcome.failed.first() {
                return Err(AppError::S3Error(format!(
                    "Could not abort an unfinished upload: {}",
                    first_failure.error
                )));
            }
        }

        if !page.truncated {
            break;
        }
        let next_km = page.next_key_marker;
        let next_um = page.next_upload_id_marker;
        if next_km.is_none() || (next_km == key_marker && next_um == upload_id_marker) {
            break;
        }
        key_marker = next_km;
        upload_id_marker = next_um;
    }

    Ok(total_aborted)
}

/// Aborts one unfinished multipart upload, one a stopped transfer kept.
/// One the service no longer has counts as aborted.
#[allow(clippy::too_many_arguments)]
pub async fn abort_upload(
    bucket: String,
    region: Option<String>,
    key: String,
    upload_id: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let (profile, client, _) = selected_client(
        &expected_profile_id,
        region.as_deref(),
        &profile_state,
        &s3_state,
    )
    .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;
    let answer = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .abort_multipart_upload()
            .bucket(&bucket)
            .key(&key)
            .upload_id(&upload_id)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Aborting the kept upload timed out.".into()))?;
    match answer {
        Ok(_) => Ok(()),
        Err(error)
            if error.code() == Some("NoSuchUpload")
                || error
                    .raw_response()
                    .is_some_and(|r| r.status().as_u16() == 404) =>
        {
            Ok(())
        }
        Err(error) => Err(AppError::S3Error(format!(
            "Could not abort the kept upload: {}",
            DisplayErrorContext(&error)
        ))),
    }
}
