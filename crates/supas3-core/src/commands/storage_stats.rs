// SPDX-License-Identifier: AGPL-3.0-or-later
//! O(1)-memory, cancellable streaming storage usage analytics for any bucket or
//! prefix, compatible with ListObjectsV2, ListObjectsV1 (OBS), and BucketDomain.

use super::context::resolve_selected_bucket_context;
use super::operations::normalize_storage_class;
use super::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::listing::decode_listing_name;
use crate::s3::{S3Object, S3State};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::types::EncodingType;
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PAGE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_STATS_MAX_PAGES: u32 = 500;
pub const HARD_STATS_MAX_PAGES: u32 = 2_000;
pub const MAX_STATS_OBJECTS: u64 = 500_000;
const TOP_LARGEST_LIMIT: usize = 20;
/// Bounds server-controlled storage-class map cardinality against hostile endpoints.
const MAX_DISTINCT_STORAGE_CLASSES: usize = 32;
const OVERFLOW_STORAGE_CLASS: &str = "OTHER";
const PROGRESS_THROTTLE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageClassBreakdown {
    pub storage_class: String,
    pub object_count: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StorageUsageProgress {
    pub scanned_pages: u32,
    pub object_count: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageUsageSummary {
    pub bucket: String,
    pub prefix: String,
    pub object_count: u64,
    pub total_bytes: u64,
    pub scanned_pages: u32,
    pub truncated: bool,
    pub cancelled: bool,
    pub by_storage_class: Vec<StorageClassBreakdown>,
    pub largest_objects: Vec<S3Object>,
}

#[derive(Clone, Eq, PartialEq)]
struct RankedObject {
    size: u64,
    key: String,
    last_modified: Option<String>,
    storage_class: Option<String>,
}

impl Ord for RankedObject {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.size
            .cmp(&other.size)
            .then_with(|| other.key.cmp(&self.key))
    }
}

impl PartialOrd for RankedObject {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Shared single-slot latest-value progress channel (zero unbounded backpressure).
pub type SharedStatsProgress = Arc<Mutex<Option<StorageUsageProgress>>>;

/// Streams bucket or prefix object listings in bounded memory, aggregating
/// object count, total bytes, storage-class distribution, and Top-20 largest
/// objects.
#[allow(clippy::too_many_arguments)]
pub async fn analyze_prefix_storage_cancellable(
    bucket: String,
    region: Option<String>,
    prefix: Option<String>,
    max_pages: Option<u32>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    cancel: Arc<AtomicBool>,
    progress_slot: Option<SharedStatsProgress>,
) -> Result<StorageUsageSummary> {
    if cancel.load(Ordering::Acquire) {
        return Ok(StorageUsageSummary {
            bucket,
            prefix: prefix.unwrap_or_default(),
            object_count: 0,
            total_bytes: 0,
            scanned_pages: 0,
            truncated: false,
            cancelled: true,
            by_storage_class: Vec::new(),
            largest_objects: Vec::new(),
        });
    }

    let ctx = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket,
        region,
        &profile_state,
        &s3_state,
    )
    .await?;
    let prefix_str = prefix.unwrap_or_default();
    let max_pages = max_pages
        .unwrap_or(DEFAULT_STATS_MAX_PAGES)
        .clamp(1, HARD_STATS_MAX_PAGES);

    // Region-discovery retry on page 0 only (skipping AccessDenied / NoSuchBucket
    // and never re-scanning after one or more pages already succeeded).
    match analyze_prefix_storage_with_client(
        &ctx.client,
        &bucket,
        &prefix_str,
        max_pages,
        MAX_STATS_OBJECTS,
        &cancel,
        progress_slot.as_ref(),
    )
    .await
    {
        Ok(summary) => Ok(summary),
        Err(first_err)
            if !cancel.load(Ordering::Acquire)
                && is_page_zero_retryable_region_error(&first_err) =>
        {
            let detected_region = {
                let retry_client = {
                    let s3 = s3_state.read().await;
                    s3.get_client(&ctx.profile).await?.clone()
                };
                crate::s3::get_bucket_region(&retry_client, &bucket)
                    .await
                    .ok()
            };
            if let Some(new_region) =
                detected_region.filter(|r| ctx.region.as_deref() != Some(r.as_str()))
            {
                let new_client = {
                    let s3 = s3_state.read().await;
                    s3.set_bucket_region(&ctx.profile, &bucket, new_region.clone());
                    s3.get_client_for_region(&ctx.profile, &new_region).await?
                };
                analyze_prefix_storage_with_client(
                    &new_client,
                    &bucket,
                    &prefix_str,
                    max_pages,
                    MAX_STATS_OBJECTS,
                    &cancel,
                    progress_slot.as_ref(),
                )
                .await
            } else {
                Err(first_err)
            }
        }
        Err(err) => Err(err),
    }
}

fn is_page_zero_retryable_region_error(err: &AppError) -> bool {
    let msg = err.to_string();
    // Only retry when page 0 failed (never after pages were already scanned).
    if !msg.contains("after 0 page(s):") {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    !(lower.contains("accessdenied")
        || lower.contains("access denied")
        || lower.contains("nosuchbucket")
        || lower.contains("invalidaccesskeyid")
        || lower.contains("signaturedoesnotmatch"))
}

pub(crate) async fn analyze_prefix_storage_with_client(
    client: &Client,
    bucket: &str,
    prefix: &str,
    max_pages: u32,
    max_objects: u64,
    cancel: &Arc<AtomicBool>,
    progress_slot: Option<&SharedStatsProgress>,
) -> Result<StorageUsageSummary> {
    let mut object_count = 0u64;
    let mut total_bytes = 0u64;
    let mut scanned_pages = 0u32;
    let mut truncated = false;
    let mut cancelled = false;
    let mut continuation_token: Option<String> = None;
    let mut class_totals: HashMap<String, (u64, u64)> = HashMap::new();
    let mut largest_heap: BinaryHeap<Reverse<RankedObject>> =
        BinaryHeap::with_capacity(TOP_LARGEST_LIMIT + 1);
    let mut last_progress_push = Instant::now() - PROGRESS_THROTTLE;

    let publish_progress =
        |slot: Option<&SharedStatsProgress>, pages: u32, count: u64, bytes: u64| {
            if let Some(slot) = slot {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(StorageUsageProgress {
                        scanned_pages: pages,
                        object_count: count,
                        total_bytes: bytes,
                    });
                }
            }
        };

    loop {
        if cancel.load(Ordering::Acquire) {
            cancelled = true;
            break;
        }
        if scanned_pages >= max_pages || object_count >= max_objects {
            truncated = true;
            break;
        }

        let mut req = client
            .list_objects_v2()
            .bucket(bucket)
            .encoding_type(EncodingType::Url)
            .max_keys(1000);
        if !prefix.is_empty() {
            req = req.prefix(prefix);
        }
        if let Some(token) = continuation_token.as_deref() {
            req = req.continuation_token(token);
        }

        let send_fut = tokio::time::timeout(PAGE_TIMEOUT, crate::s3::listing::send(client, req));
        let cancel_wait = async {
            while !cancel.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let output = tokio::select! {
            biased;
            _ = cancel_wait => {
                cancelled = true;
                break;
            }
            res = send_fut => res
                .map_err(|_| AppError::S3Error("Storage analysis page request timed out.".into()))?
                .map_err(|err| {
                    AppError::S3Error(format!(
                        "Storage analysis failed after {} page(s): {}",
                        scanned_pages,
                        DisplayErrorContext(&err)
                    ))
                })?,
        };

        scanned_pages += 1;
        let url_encoded = output.encoding_type() == Some(&EncodingType::Url);

        for obj in output.contents() {
            if cancel.load(Ordering::Acquire) {
                cancelled = true;
                break;
            }
            if object_count >= max_objects {
                truncated = true;
                break;
            }
            let Some(raw_key) = obj.key() else {
                continue;
            };
            let key = if url_encoded {
                decode_listing_name(raw_key)
            } else {
                raw_key.to_string()
            };
            let size = obj.size().and_then(|s| u64::try_from(s).ok()).unwrap_or(0);
            let raw_class = obj.storage_class().map(|s| s.as_str());
            let class_name = normalize_storage_class(raw_class);

            object_count = object_count.saturating_add(1);
            total_bytes = total_bytes.saturating_add(size);

            // Bound distinct storage classes to prevent memory growth on hostile endpoints.
            let target_key = if class_totals.contains_key(class_name)
                || class_totals.len() < MAX_DISTINCT_STORAGE_CLASSES
            {
                class_name.to_string()
            } else {
                OVERFLOW_STORAGE_CLASS.to_string()
            };
            let entry = class_totals.entry(target_key).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = entry.1.saturating_add(size);

            let ranked = RankedObject {
                size,
                key,
                last_modified: obj.last_modified().map(|d| d.to_string()),
                storage_class: raw_class.map(str::to_string),
            };
            if largest_heap.len() < TOP_LARGEST_LIMIT {
                largest_heap.push(Reverse(ranked));
            } else if let Some(smallest_top) = largest_heap.peek() {
                if ranked.size > smallest_top.0.size {
                    largest_heap.pop();
                    largest_heap.push(Reverse(ranked));
                }
            }
        }

        if cancelled {
            break;
        }

        if last_progress_push.elapsed() >= PROGRESS_THROTTLE {
            publish_progress(progress_slot, scanned_pages, object_count, total_bytes);
            last_progress_push = Instant::now();
        }

        if truncated {
            break;
        }

        let server_truncated = output.is_truncated().unwrap_or(false);
        if !server_truncated {
            break;
        }
        let next_token = output
            .next_continuation_token()
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if next_token.is_none() || next_token == continuation_token {
            // V1 listing on a page with no advancing marker or empty page: stop and flag truncated.
            truncated = true;
            break;
        }
        continuation_token = next_token;
    }

    publish_progress(progress_slot, scanned_pages, object_count, total_bytes);

    let mut by_storage_class: Vec<StorageClassBreakdown> = class_totals
        .into_iter()
        .map(|(storage_class, (count, bytes))| StorageClassBreakdown {
            storage_class,
            object_count: count,
            total_bytes: bytes,
        })
        .collect();
    by_storage_class.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.storage_class.cmp(&b.storage_class))
    });

    let mut largest_objects: Vec<S3Object> = largest_heap
        .into_iter()
        .map(|Reverse(item)| S3Object {
            key: item.key,
            last_modified: item.last_modified,
            size: i64::try_from(item.size).unwrap_or(i64::MAX),
            storage_class: item.storage_class,
        })
        .collect();
    largest_objects.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.key.cmp(&b.key)));

    Ok(StorageUsageSummary {
        bucket: bucket.to_string(),
        prefix: prefix.to_string(),
        object_count,
        total_bytes,
        scanned_pages,
        truncated,
        cancelled,
        by_storage_class,
        largest_objects,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{response, scripted_client};

    #[tokio::test]
    async fn aggregates_across_pages_tracks_top_largest_and_bounds_storage_classes() {
        let mut page1_contents = String::new();
        for i in 0..40u64 {
            let class = format!("CLASS_{i}");
            let size = (i + 1) * 100;
            page1_contents.push_str(&format!(
                "<Contents><Key>dir%2Ffile+{i}.bin</Key><Size>{size}</Size><StorageClass>{class}</StorageClass></Contents>"
            ));
        }
        let page1 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>b</Name>
  <EncodingType>url</EncodingType>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>tok-2</NextContinuationToken>
  {page1_contents}
</ListBucketResult>"#
        );
        let page2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>b</Name>
  <EncodingType>url</EncodingType>
  <IsTruncated>false</IsTruncated>
  <Contents><Key>huge.iso</Key><Size>999999</Size><StorageClass>GLACIER</StorageClass></Contents>
</ListBucketResult>"#;

        let (client, _server) =
            scripted_client(vec![response(200, "", &page1), response(200, "", page2)]).await;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(None));

        let summary = analyze_prefix_storage_with_client(
            &client,
            "b",
            "dir/",
            10,
            MAX_STATS_OBJECTS,
            &cancel,
            Some(&progress),
        )
        .await
        .unwrap();

        assert_eq!(summary.object_count, 41);
        assert_eq!(summary.scanned_pages, 2);
        assert!(!summary.truncated);
        assert!(!summary.cancelled);
        // 32 distinct classes + 1 OTHER overflow bucket
        assert!(summary.by_storage_class.len() <= MAX_DISTINCT_STORAGE_CLASSES + 1);
        assert!(summary
            .by_storage_class
            .iter()
            .any(|c| c.storage_class == OVERFLOW_STORAGE_CLASS));
        assert_eq!(summary.largest_objects.len(), TOP_LARGEST_LIMIT);
        assert_eq!(summary.largest_objects[0].key, "huge.iso");
        assert_eq!(summary.largest_objects[0].size, 999_999);
        assert_eq!(summary.largest_objects[1].key, "dir/file 39.bin");
        assert_eq!(progress.lock().unwrap().unwrap().object_count, 41);
    }

    #[tokio::test]
    async fn honors_cancellation_and_truncation_cap() {
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>b</Name>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>next-tok</NextContinuationToken>
  <Contents><Key>a</Key><Size>10</Size></Contents>
  <Contents><Key>b</Key><Size>20</Size></Contents>
</ListBucketResult>"#;

        let (client, _server) = scripted_client(vec![response(200, "", page)]).await;
        let cancel = Arc::new(AtomicBool::new(false));
        let summary = analyze_prefix_storage_with_client(&client, "b", "", 1, 100, &cancel, None)
            .await
            .unwrap();
        assert!(summary.truncated);
        assert_eq!(summary.object_count, 2);

        // Pre-cancelled returns immediately with zero S3 calls.
        let (client2, server2) = scripted_client(vec![]).await;
        let cancel2 = Arc::new(AtomicBool::new(true));
        let cancelled =
            analyze_prefix_storage_with_client(&client2, "b", "", 5, 100, &cancel2, None)
                .await
                .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.object_count, 0);
        assert!(server2.await.unwrap().is_empty());
    }
}
