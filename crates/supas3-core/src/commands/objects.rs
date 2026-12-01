use crate::commands::profiles::ProfileState;
use crate::error::Result;
use crate::host::State;
use crate::s3::{FolderContent, S3Object, S3State};
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

const MAX_SORTABLE_FOLDER_ITEMS: usize = 100_000;
const MAX_COMPLETE_LIST_REQUESTS: usize = 100;
const MAX_SEARCH_SCANNED_OBJECTS: u64 = 100_000;
const MAX_SEARCH_RESULTS: usize = 10_000;
const MAX_SEARCH_REQUESTS: usize = 100;
const DEFAULT_MAX_TEXT_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TEXT_PREVIEW_BYTES: u64 = 100 * 1024 * 1024;

fn normalized_text_preview_limit(max_bytes: Option<u64>) -> u64 {
    max_bytes
        .unwrap_or(DEFAULT_MAX_TEXT_PREVIEW_BYTES)
        .clamp(1, MAX_TEXT_PREVIEW_BYTES)
}

fn text_preview_size_error(actual_bytes: Option<u64>, max_bytes: u64) -> crate::error::AppError {
    let limit_mib = max_bytes as f64 / 1024.0 / 1024.0;
    let message = if let Some(actual_bytes) = actual_bytes {
        format!(
            "Object is too large to preview as text ({:.2} MiB; configured limit {:.0} MiB). Increase the text preview limit in Settings or download it.",
            actual_bytes as f64 / 1024.0 / 1024.0,
            limit_mib
        )
    } else {
        format!(
            "Object exceeds the configured text preview limit of {:.0} MiB. Increase the limit in Settings or download it.",
            limit_mib
        )
    };

    crate::error::AppError::InvalidContent(message)
}

pub(crate) fn preview_chunk_fits(current_bytes: usize, chunk_bytes: usize, max_bytes: u64) -> bool {
    (chunk_bytes as u64) <= max_bytes.saturating_sub(current_bytes as u64)
}

pub(crate) fn is_likely_binary_text_mismatch(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }

    let mut control_count = 0usize;
    for &byte in bytes {
        if byte == 0 {
            return true;
        }

        if byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t' | 0x0c) {
            control_count += 1;
        }
    }

    control_count.saturating_mul(100) > bytes.len().saturating_mul(5)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ListObjectsResult {
    pub objects: Vec<S3Object>,
    pub common_prefixes: Vec<String>,
    pub next_continuation_token: Option<String>,
    pub is_truncated: bool,
    pub prefix: String,
    pub bucket_region: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SearchObjectsResult {
    pub objects: Vec<S3Object>,
    pub scanned_objects: u64,
    pub is_truncated: bool,
}

fn normalize_sort_field(sort_field: Option<String>) -> Option<String> {
    match sort_field.as_deref() {
        Some("name") | Some("size") | Some("date") | Some("class") => sort_field,
        _ => None,
    }
}

fn normalize_sort_direction(sort_direction: Option<String>) -> String {
    match sort_direction.as_deref() {
        Some("desc") => "desc".to_string(),
        _ => "asc".to_string(),
    }
}

fn paginate_folder_content(
    content: &FolderContent,
    prefix: String,
    bucket_region: Option<String>,
    continuation_token: Option<String>,
    max_keys: Option<i32>,
) -> Result<ListObjectsResult> {
    let expired = || {
        crate::error::AppError::ConfigError(
            "This listing has changed. Refresh the folder to continue.".to_string(),
        )
    };
    let offset = match continuation_token {
        Some(token) => {
            let (generation, offset) = token.split_once(':').ok_or_else(expired)?;
            if generation != content.generation {
                return Err(expired());
            }
            offset.parse::<usize>().map_err(|_| expired())?
        }
        None => 0,
    };
    if offset > content.objects.len() {
        return Err(expired());
    }
    let max = max_keys.unwrap_or(1000).max(1) as usize;
    let end = offset.saturating_add(max).min(content.objects.len());
    let next_token = if end < content.objects.len() {
        Some(format!("{}:{end}", content.generation))
    } else {
        None
    };

    Ok(ListObjectsResult {
        objects: content.objects[offset..end].to_vec(),
        common_prefixes: if offset == 0 {
            content.common_prefixes.clone()
        } else {
            Vec::new()
        },
        next_continuation_token: next_token.clone(),
        is_truncated: next_token.is_some(),
        prefix,
        bucket_region,
    })
}

async fn list_complete_folder_content(
    client: &Client,
    bucket_name: &str,
    prefix: &str,
    delimiter: &str,
) -> Result<FolderContent> {
    let mut objects = Vec::new();
    let mut common_prefixes = Vec::new();
    let mut seen_prefixes = HashSet::new();
    let mut continuation_token: Option<String> = None;
    let mut request_count = 0usize;

    loop {
        if request_count >= MAX_COMPLETE_LIST_REQUESTS {
            return Err(crate::error::AppError::ConfigError(format!(
                "This folder requires more than {} S3 LIST requests for complete-result sorting. Use name ascending or narrow the prefix.",
                MAX_COMPLETE_LIST_REQUESTS
            )));
        }

        let mut request = client
            .list_objects_v2()
            .bucket(bucket_name)
            .prefix(prefix)
            .max_keys(1000);

        if !delimiter.is_empty() {
            request = request.delimiter(delimiter);
        }

        if let Some(token) = &continuation_token {
            request = request.continuation_token(token);
        }

        let output = crate::s3::listing::send(client, request)
            .await
            .map_err(|err| crate::error::AppError::S3Error(err.to_string()))?;
        request_count += 1;

        for obj in output.contents() {
            let key = obj.key().unwrap_or_default();
            let size = obj.size().unwrap_or(0);
            if !delimiter.is_empty() && key.ends_with('/') && size == 0 {
                continue;
            }

            objects.push(S3Object {
                key: key.to_string(),
                last_modified: obj.last_modified().map(|d| d.to_string()),
                size,
                storage_class: obj.storage_class().map(|s| s.as_str().to_string()),
            });
        }

        for common_prefix in output.common_prefixes() {
            let prefix = common_prefix.prefix().unwrap_or_default().to_string();
            if seen_prefixes.insert(prefix.clone()) {
                common_prefixes.push(prefix);
            }
        }

        if objects.len().saturating_add(common_prefixes.len()) > MAX_SORTABLE_FOLDER_ITEMS {
            return Err(crate::error::AppError::ConfigError(format!(
                "This folder exceeds the {}-item safety limit for complete-result sorting. Use name ascending or narrow the prefix.",
                MAX_SORTABLE_FOLDER_ITEMS
            )));
        }

        if output.is_truncated().unwrap_or(false) {
            continuation_token = Some(
                output
                    .next_continuation_token()
                    .ok_or_else(|| {
                        crate::error::AppError::S3Error(
                            "S3 returned a truncated sorted listing without a continuation token"
                                .to_string(),
                        )
                    })?
                    .to_string(),
            );
        } else {
            break;
        }
    }

    Ok(FolderContent {
        generation: uuid::Uuid::new_v4().to_string(),
        objects,
        common_prefixes,
    })
}

fn sort_folder_content(content: &mut FolderContent, sort_field: &str, sort_direction: &str) {
    content.common_prefixes.sort();
    if sort_direction == "desc" {
        content.common_prefixes.reverse();
    }

    content.objects.sort_by(|a, b| {
        let ordering = match sort_field {
            "size" => a.size.cmp(&b.size).then_with(|| a.key.cmp(&b.key)),
            "date" => a
                .last_modified
                .cmp(&b.last_modified)
                .then_with(|| a.key.cmp(&b.key)),
            "class" => a
                .storage_class
                .cmp(&b.storage_class)
                .then_with(|| a.key.cmp(&b.key)),
            _ => a.key.cmp(&b.key),
        };

        if sort_direction == "desc" {
            ordering.reverse()
        } else {
            ordering
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub async fn list_objects(
    bucket_name: String,
    bucket_region: Option<String>,
    prefix: Option<String>,
    delimiter: Option<String>,
    continuation_token: Option<String>,
    max_keys: Option<i32>,
    bypass_cache: Option<bool>,
    sort_field: Option<String>,
    sort_direction: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ListObjectsResult> {
    let prefix_str = prefix.clone().unwrap_or_default();
    let delimiter_str = delimiter.unwrap_or_else(|| "/".to_string());
    let requested_bucket_region = bucket_region.clone();
    let sort_field = normalize_sort_field(sort_field);
    let sort_direction = normalize_sort_direction(sort_direction);
    let uses_complete_sort = sort_field
        .as_deref()
        .map(|field| field != "name" || sort_direction == "desc")
        .unwrap_or(false)
        && !delimiter_str.is_empty();

    // Get active profile
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&active_profile) {
        s3_state.read().await.invalidate_profile(&active_profile.id);
        return Err(err);
    }
    crate::s3::client::ensure_bucket_allowed(&active_profile, &bucket_name)?;

    // 1. Try Read Lock first for Cache (highly concurrent)
    {
        let s3_manager = s3_state.read().await;
        let cached_bucket_region = s3_manager
            .get_bucket_region(&active_profile, &bucket_name)
            .or(requested_bucket_region.clone());
        if uses_complete_sort && !bypass_cache.unwrap_or(false) {
            if let Some(field) = sort_field.as_deref() {
                if let Some(content) = s3_manager.get_sorted_folder_content(
                    &active_profile.cache_identity(),
                    &bucket_name,
                    &prefix_str,
                    field,
                    &sort_direction,
                ) {
                    return paginate_folder_content(
                        &content,
                        prefix_str,
                        cached_bucket_region,
                        continuation_token,
                        max_keys,
                    );
                }
            }
        }
    }

    if uses_complete_sort && continuation_token.is_some() {
        return Err(crate::error::AppError::ConfigError(
            "This listing has expired. Refresh the folder to continue.".to_string(),
        ));
    }

    // If bypassing cache, we should invalidate the existing cache for this bucket
    if bypass_cache.unwrap_or(false) {
        let s3_manager = s3_state.read().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
    }

    let folder_cache_gen = s3_state.read().await.folder_cache_generation();

    // Check cache for bucket region first
    let mut resolved_bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let client = {
        let s3_manager = s3_state.read().await;
        if let Some(ref region) = resolved_bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
        } else {
            s3_manager.get_client(&active_profile).await?
        }
    };

    if uses_complete_sort {
        let field = sort_field.clone().unwrap_or_else(|| "name".to_string());
        let mut content =
            match list_complete_folder_content(&client, &bucket_name, &prefix_str, &delimiter_str)
                .await
            {
                Ok(content) => content,
                Err(err) => {
                    if matches!(&err, crate::error::AppError::ConfigError(_)) {
                        return Err(err);
                    }

                    log::warn!(
                        "Sorted list_objects failed, attempting region discovery: {}",
                        err
                    );
                    let reg_gen = s3_state.read().await.region_generation(&active_profile.id);
                    let detected_region = {
                        let retry_client = {
                            let s3_manager = s3_state.read().await;
                            s3_manager.get_client(&active_profile).await?
                        };
                        crate::s3::get_bucket_region(&retry_client, &bucket_name)
                            .await
                            .ok()
                    };

                    if let Some(new_region) = detected_region {
                        let new_client = {
                            let s3_manager = s3_state.read().await;
                            s3_manager.set_bucket_region_if_current(
                                &active_profile,
                                &bucket_name,
                                new_region.clone(),
                                reg_gen,
                            );
                            s3_manager
                                .get_client_for_region(&active_profile, &new_region)
                                .await?
                        };
                        resolved_bucket_region = Some(new_region);
                        list_complete_folder_content(
                            &new_client,
                            &bucket_name,
                            &prefix_str,
                            &delimiter_str,
                        )
                        .await?
                    } else {
                        return Err(err);
                    }
                }
            };

        sort_folder_content(&mut content, &field, &sort_direction);
        let content = std::sync::Arc::new(content);

        {
            let s3_manager = s3_state.read().await;
            s3_manager.set_sorted_folder_content_if_current(
                folder_cache_gen,
                &active_profile.cache_identity(),
                &bucket_name,
                &prefix_str,
                &field,
                &sort_direction,
                content.clone(),
            );
        }

        return paginate_folder_content(
            &content,
            prefix_str,
            resolved_bucket_region.or(requested_bucket_region),
            continuation_token,
            max_keys,
        );
    }

    // 3. Perform network IO outside of locks, including retry logic
    let mut request = client
        .list_objects_v2()
        .bucket(&bucket_name)
        .prefix(&prefix_str);

    // Only set delimiter if it's non-empty - empty/omitted delimiter returns ALL nested objects (recursive)
    if !delimiter_str.is_empty() {
        request = request.delimiter(&delimiter_str);
    }

    if let Some(token) = &continuation_token {
        request = request.continuation_token(token);
    }
    if let Some(max) = max_keys {
        request = request.max_keys(max);
    }

    let result = crate::s3::listing::send(&client, request).await;

    // Handle the result, implementing retry logic on error
    let output = match result {
        Ok(out) => out,
        Err(err) => {
            log::warn!("Initial list_objects failed: {}", err);
            // Attempt to detect region and retry
            let detected_region = {
                // ... (Region detection logic remains the same, we trust get_bucket_region works on any client usually)
                let retry_client = {
                    let s3_manager = s3_state.read().await;
                    // Use default region client to ask about location
                    // We don't need write lock just to get a client that might already exist
                    // Wait, get_client requires &mut Self. Okay, we need write lock.
                    drop(s3_manager);
                    let s3_manager = s3_state.read().await;
                    s3_manager.get_client(&active_profile).await?.clone()
                };

                match crate::s3::get_bucket_region(&retry_client, &bucket_name).await {
                    Ok(region) => {
                        log::info!(
                            "Detected correct region for bucket '{}': {}",
                            bucket_name,
                            region
                        );
                        Some(region)
                    }
                    Err(e) => {
                        log::error!("Failed to detect bucket region: {}", e);
                        None
                    }
                }
            };

            if let Some(new_region) = detected_region {
                // Get NEW client for this region
                let new_client = {
                    let s3_manager = s3_state.read().await;
                    s3_manager
                        .get_client_for_region(&active_profile, &new_region)
                        .await?
                        .clone()
                };

                // Retry request
                let mut retry_req = new_client
                    .list_objects_v2()
                    .bucket(&bucket_name)
                    .prefix(&prefix_str);

                // Only set delimiter if it's non-empty
                if !delimiter_str.is_empty() {
                    retry_req = retry_req.delimiter(&delimiter_str);
                }

                if let Some(token) = &continuation_token {
                    retry_req = retry_req.continuation_token(token);
                }
                if let Some(max) = max_keys {
                    retry_req = retry_req.max_keys(max);
                }

                // Update the region we will return and use for fallback
                resolved_bucket_region = Some(new_region.clone());

                // Cache the discovered region for future requests
                {
                    let s3_manager = s3_state.read().await;
                    s3_manager.set_bucket_region(&active_profile, &bucket_name, new_region);
                }

                crate::s3::listing::send(&new_client, retry_req)
                    .await
                    .map_err(|e| {
                        crate::error::AppError::S3Error(format!(
                            "Retry failed: {}",
                            aws_sdk_s3::error::DisplayErrorContext(&e)
                        ))
                    })?
            } else {
                // The full context names the service's error code; plain
                // Display says only "service error".
                return Err(crate::error::AppError::S3Error(
                    aws_sdk_s3::error::DisplayErrorContext(&err).to_string(),
                ));
            }
        }
    };

    // Map objects, filtering out folder markers (zero-byte objects ending with /)
    let mut objects: Vec<S3Object> = output
        .contents()
        .iter()
        .filter(|obj| {
            let key = obj.key().unwrap_or_default();
            let size = obj.size().unwrap_or(0);

            // Exclude folder markers (zero-byte objects ending with '/') ONLY if we are using a delimiter (structured view).
            // In recursive view (no delimiter), we want ALL markers so they can be managed/deleted.
            let is_folder_marker = !delimiter_str.is_empty() && key.ends_with('/') && size == 0;
            !is_folder_marker
        })
        .map(|obj| S3Object {
            key: obj.key().unwrap_or_default().to_string(),
            last_modified: obj.last_modified().map(|d| d.to_string()),
            size: obj.size().unwrap_or(0),
            storage_class: obj.storage_class().map(|s| s.as_str().to_string()),
        })
        .collect();

    // Map common prefixes (folders)
    let common_prefixes: Vec<String> = output
        .common_prefixes()
        .iter()
        .map(|cp| cp.prefix().unwrap_or_default().to_string())
        .collect();

    // Fallback: If empty, try HeadObject to see if it's a direct file reference
    // We strip the trailing slash because some systems/users append it accidentally to files
    if objects.is_empty()
        && common_prefixes.is_empty()
        && !prefix_str.is_empty()
        && !prefix_str.ends_with('/')
    {
        let clean_key = prefix_str.trim_end_matches('/').to_string();
        if !clean_key.is_empty() {
            let client = {
                let s3_manager = s3_state.read().await;
                if let Some(ref region) = resolved_bucket_region {
                    s3_manager
                        .get_client_for_region(&active_profile, region)
                        .await?
                        .clone()
                } else {
                    s3_manager.get_client(&active_profile).await?.clone()
                }
            };

            if let Ok(head_output) = client
                .head_object()
                .bucket(&bucket_name)
                .key(&clean_key)
                .send()
                .await
            {
                objects.push(S3Object {
                    key: clean_key,
                    last_modified: head_output.last_modified().map(|d| d.to_string()),
                    size: head_output.content_length().unwrap_or(0),
                    storage_class: head_output.storage_class().map(|s| s.as_str().to_string()),
                });
            }
        }
    }

    Ok(ListObjectsResult {
        objects,
        common_prefixes,
        next_continuation_token: output.next_continuation_token().map(|s| s.to_string()),
        is_truncated: output.is_truncated().unwrap_or(false),
        prefix: prefix_str,
        bucket_region: resolved_bucket_region.or(requested_bucket_region),
    })
}

pub async fn search_objects(
    bucket_name: String,
    bucket_region: Option<String>,
    prefix: Option<String>,
    query: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<SearchObjectsResult> {
    search_objects_cancellable(
        bucket_name,
        bucket_region,
        prefix,
        query,
        expected_profile_id,
        profile_state,
        s3_state,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn search_objects_cancellable(
    bucket_name: String,
    bucket_region: Option<String>,
    prefix: Option<String>,
    query: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<SearchObjectsResult> {
    use std::sync::atomic::Ordering;

    if cancel.load(Ordering::Acquire) {
        return Err(crate::error::AppError::IoError("Search cancelled.".into()));
    }
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&active_profile) {
        s3_state.read().await.invalidate_profile(&active_profile.id);
        return Err(err);
    }
    crate::s3::client::ensure_bucket_allowed(&active_profile, &bucket_name)?;

    let prefix_str = prefix.unwrap_or_default();
    let query_lower = query.to_lowercase();

    // Check cache for bucket region first
    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let mut client = {
        let s3_manager = s3_state.read().await;
        if let Some(ref region) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    let mut objects = Vec::new();
    let mut continuation_token = None;
    let mut calls = 0;
    let mut scanned_objects = 0u64;
    let mut is_truncated = false;

    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(crate::error::AppError::IoError("Search cancelled.".into()));
        }
        let mut req = client
            .list_objects_v2()
            .bucket(&bucket_name)
            .prefix(&prefix_str)
            .max_keys(1000); // Respect prefix context

        if let Some(ref token) = continuation_token {
            req = req.continuation_token(token);
        }

        let result = crate::s3::listing::send(&client, req).await;
        if cancel.load(Ordering::Acquire) {
            return Err(crate::error::AppError::IoError("Search cancelled.".into()));
        }

        // implement region detection and retry on error
        let output = match result {
            Ok(out) => out,
            Err(err) => {
                log::warn!("Search list_objects failed: {}", err);
                if calls > 0 {
                    return Err(crate::error::AppError::S3Error(format!(
                        "Search failed after reading {} S3 pages: {}",
                        calls, err
                    )));
                }

                // Attempt to detect region and retry (only if this is the first call)
                let detected_region = {
                    let retry_client = {
                        let s3_manager = s3_state.read().await;
                        s3_manager.get_client(&active_profile).await?.clone()
                    };
                    crate::s3::get_bucket_region(&retry_client, &bucket_name)
                        .await
                        .ok()
                };

                if let Some(new_region) = detected_region {
                    let new_client = {
                        let s3_manager = s3_state.read().await;
                        s3_manager.set_bucket_region(
                            &active_profile,
                            &bucket_name,
                            new_region.clone(),
                        );
                        s3_manager
                            .get_client_for_region(&active_profile, &new_region)
                            .await?
                            .clone()
                    };
                    client = new_client.clone();

                    let mut retry_req = new_client
                        .list_objects_v2()
                        .bucket(&bucket_name)
                        .prefix(&prefix_str)
                        .max_keys(1000);

                    if let Some(token) = &continuation_token {
                        retry_req = retry_req.continuation_token(token);
                    }

                    crate::s3::listing::send(&new_client, retry_req)
                        .await
                        .map_err(|e| {
                            crate::error::AppError::S3Error(format!("Search retry failed: {}", e))
                        })?
                } else {
                    return Err(crate::error::AppError::S3Error(err.to_string()));
                }
            }
        };

        calls += 1;

        for obj in output.contents() {
            if scanned_objects >= MAX_SEARCH_SCANNED_OBJECTS {
                is_truncated = true;
                break;
            }
            scanned_objects += 1;

            let key = obj.key().unwrap_or_default();
            let size = obj.size().unwrap_or(0);
            // Skip folder markers (zero-byte objects ending with /)
            if key.ends_with('/') && size == 0 {
                continue;
            }
            // Match below the place searched, not the place itself.
            let below = key.strip_prefix(prefix_str.as_str()).unwrap_or(key);
            if below.to_lowercase().contains(&query_lower) {
                objects.push(S3Object {
                    key: key.to_string(),
                    size,
                    last_modified: obj.last_modified().map(|d| d.to_string()),
                    storage_class: obj.storage_class().map(|s| s.as_str().to_string()),
                });

                if objects.len() >= MAX_SEARCH_RESULTS {
                    is_truncated = true;
                    break;
                }
            }
        }

        if output.is_truncated().unwrap_or(false) && calls >= MAX_SEARCH_REQUESTS {
            is_truncated = true;
        }

        if is_truncated {
            log::warn!(
                "Deep search in bucket '{}' stopped at safety limits ({} scanned, {} results)",
                bucket_name,
                scanned_objects,
                objects.len()
            );
            break;
        }

        if !output.is_truncated().unwrap_or(false) {
            break;
        }
        continuation_token = Some(
            output
                .next_continuation_token()
                .ok_or_else(|| {
                    crate::error::AppError::S3Error(
                        "S3 returned a truncated search listing without a continuation token"
                            .to_string(),
                    )
                })?
                .to_string(),
        );
    }

    Ok(SearchObjectsResult {
        objects,
        scanned_objects,
        is_truncated,
    })
}

/// Maximum number of objects permitted in a single batch presign request.
pub const MAX_PRESIGN_BATCH: usize = 1_000;
/// Maximum SigV4 presigned URL lifetime (7 days).
pub const MAX_PRESIGN_EXPIRES_SECS: u64 = 7 * 24 * 3600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchPresignedItem {
    pub key: String,
    pub url: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchPresignedResult {
    pub items: Vec<BatchPresignedItem>,
    /// RFC 3339 expiry timestamp of the actual credential snapshot used to sign,
    /// when the credentials provider reports one.
    pub credentials_expires_at: Option<String>,
    /// True when the credential snapshot expires sooner than the requested `expires_in`.
    pub expires_before_requested: bool,
    /// True when signing stopped early because the caller's cancellation token fired.
    pub cancelled: bool,
}

fn validate_presign_inputs(keys: &[String], expires_in: u64) -> Result<()> {
    if keys.is_empty() {
        return Err(crate::error::AppError::ConfigError(
            "Select at least one object to create signed links.".into(),
        ));
    }
    if keys.len() > MAX_PRESIGN_BATCH {
        return Err(crate::error::AppError::ConfigError(format!(
            "At most {MAX_PRESIGN_BATCH} objects can be signed in one batch (got {}).",
            keys.len()
        )));
    }
    if expires_in == 0 || expires_in > MAX_PRESIGN_EXPIRES_SECS {
        return Err(crate::error::AppError::ConfigError(format!(
            "Signed link expiry must be between 1 second and {} days.",
            MAX_PRESIGN_EXPIRES_SECS / 86_400
        )));
    }
    for key in keys {
        if key.is_empty() || key.ends_with('/') {
            return Err(crate::error::AppError::ConfigError(format!(
                "Signed links can only be created for object files, not folder key '{key}'."
            )));
        }
    }
    Ok(())
}

async fn presign_batch_with_snapshot(
    base_client: &Client,
    credentials_provider: Option<&aws_credential_types::provider::SharedCredentialsProvider>,
    bucket_name: &str,
    keys: &[String],
    expires_in: u64,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<BatchPresignedResult> {
    use aws_credential_types::provider::ProvideCredentials as _;
    use aws_sdk_s3::presigning::PresigningConfig;
    use std::time::{Duration, SystemTime};

    let start_time = SystemTime::now();
    let requested_lifetime = Duration::from_secs(expires_in);

    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Ok(BatchPresignedResult {
            items: Vec::new(),
            credentials_expires_at: None,
            expires_before_requested: false,
            cancelled: true,
        });
    }

    let (signing_client, credentials_expires_at, expires_before_requested) = if let Some(provider) =
        credentials_provider
    {
        let snapshot = provider.provide_credentials().await.map_err(|err| {
            crate::error::AppError::S3Error(format!(
                "Could not resolve credentials for signing: {err}"
            ))
        })?;
        let (expires_at, expires_early) = match snapshot.expiry() {
            Some(expiry) if expiry <= start_time => {
                return Err(crate::error::AppError::ConfigError(
                        "Your credentials have expired. Refresh or sign in again before creating signed links."
                            .into(),
                    ));
            }
            Some(expiry) => {
                let expires_early = start_time
                    .checked_add(requested_lifetime)
                    .is_none_or(|deadline| expiry < deadline);
                let formatted = chrono::DateTime::<chrono::Utc>::from(expiry).to_rfc3339();
                (Some(formatted), expires_early)
            }
            None => (None, false),
        };
        // Pin every signature in the batch to this single immutable credential
        // snapshot so mid-batch credential rotation cannot split expiry or signer identity.
        // Disable identity caching on the ephemeral signing client so we never leak
        // one-shot partitions into `base_client`'s shared `LazyIdentityCache`.
        let pinned_config = base_client
            .config()
            .to_builder()
            .credentials_provider(snapshot)
            .identity_cache(aws_sdk_s3::config::IdentityCache::no_cache())
            .build();
        (Client::from_conf(pinned_config), expires_at, expires_early)
    } else {
        (base_client.clone(), None, false)
    };

    let presigning_config = PresigningConfig::builder()
        .start_time(start_time)
        .expires_in(requested_lifetime)
        .build()
        .map_err(|err| crate::error::AppError::ConfigError(err.to_string()))?;

    let mut items = Vec::with_capacity(keys.len());
    let mut cancelled = false;

    for key in keys {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            cancelled = true;
            break;
        }
        let mut get_obj_builder = signing_client
            .get_object()
            .bucket(bucket_name)
            .key(key)
            .response_content_disposition("inline");

        if key.to_ascii_lowercase().ends_with(".pdf") {
            get_obj_builder = get_obj_builder.response_content_type("application/pdf");
        }

        match get_obj_builder.presigned(presigning_config.clone()).await {
            Ok(req) => items.push(BatchPresignedItem {
                key: key.clone(),
                url: Some(req.uri().to_string()),
                error: None,
            }),
            Err(err) => items.push(BatchPresignedItem {
                key: key.clone(),
                url: None,
                error: Some(err.to_string()),
            }),
        }
    }

    Ok(BatchPresignedResult {
        items,
        credentials_expires_at,
        expires_before_requested,
        cancelled,
    })
}

/// Deterministically generates presigned GET URLs for `1..=1,000` objects using
/// a single resolved bucket region, a single credential snapshot, and a single
/// signing start timestamp.
#[allow(clippy::too_many_arguments)]
pub async fn get_presigned_urls_batch(
    bucket_name: String,
    bucket_region: Option<String>,
    keys: Vec<String>,
    expires_in: u64,
    expected_profile_id: String,
    cancel: Option<Arc<AtomicBool>>,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BatchPresignedResult> {
    validate_presign_inputs(&keys, expires_in)?;
    if cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return Ok(BatchPresignedResult {
            items: Vec::new(),
            credentials_expires_at: None,
            expires_before_requested: false,
            cancelled: true,
        });
    }

    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&active_profile) {
        s3_state.read().await.invalidate_profile(&active_profile.id);
        return Err(err);
    }
    crate::s3::client::ensure_bucket_allowed(&active_profile, &bucket_name)?;

    let mut resolved_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or_else(|| bucket_region.filter(|r| !r.trim().is_empty()));

    // Determine effective client & whether this endpoint is native AWS (respecting
    // profile, environment, and shared AWS config custom endpoints).
    let (base_client, credentials_provider) = if let Some(ref region) = resolved_region {
        let s3_manager = s3_state.read().await;
        s3_manager
            .get_client_with_provider_for_region(&active_profile, region)
            .await?
    } else {
        let (default_client, default_provider, observed_gen) = {
            let s3_manager = s3_state.read().await;
            let gen = s3_manager.region_generation(&active_profile.id);
            let (client, provider) = s3_manager.get_client_with_provider(&active_profile).await?;
            (client, provider, gen)
        };

        if crate::s3::guard::is_native_aws(&default_client) {
            if cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                return Ok(BatchPresignedResult {
                    items: Vec::new(),
                    credentials_expires_at: None,
                    expires_before_requested: false,
                    cancelled: true,
                });
            }
            if let Ok(detected) = crate::s3::get_bucket_region(&default_client, &bucket_name).await
            {
                if !detected.trim().is_empty() {
                    let s3_manager = s3_state.read().await;
                    s3_manager.set_bucket_region_if_current(
                        &active_profile,
                        &bucket_name,
                        detected.clone(),
                        observed_gen,
                    );
                    resolved_region = Some(detected.clone());
                    s3_manager
                        .get_client_with_provider_for_region(&active_profile, &detected)
                        .await?
                } else {
                    (default_client, default_provider)
                }
            } else {
                (default_client, default_provider)
            }
        } else {
            (default_client, default_provider)
        }
    };
    let _ = resolved_region;

    presign_batch_with_snapshot(
        &base_client,
        credentials_provider.as_ref(),
        &bucket_name,
        &keys,
        expires_in,
        cancel.as_ref(),
    )
    .await
}

pub async fn get_presigned_url(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    expires_in: u64,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<String> {
    let result = get_presigned_urls_batch(
        bucket_name,
        bucket_region,
        vec![key],
        expires_in,
        expected_profile_id,
        None,
        profile_state,
        s3_state,
    )
    .await?;
    let Some(item) = result.items.into_iter().next() else {
        return Err(crate::error::AppError::S3Error(
            "Presigning produced no URL.".into(),
        ));
    };
    match item.url {
        Some(url) => Ok(url),
        None => Err(crate::error::AppError::S3Error(
            item.error
                .unwrap_or_else(|| "Could not generate signed URL.".into()),
        )),
    }
}

#[derive(Serialize)]
pub struct ObjectText {
    pub content: String,
    pub e_tag: Option<String>,
    pub profile_id: String,
}

pub async fn get_object_content(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    max_bytes: Option<u64>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectText> {
    let max_bytes = normalized_text_preview_limit(max_bytes);
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&active_profile) {
        s3_state.read().await.invalidate_profile(&active_profile.id);
        return Err(err);
    }
    crate::s3::client::ensure_bucket_allowed(&active_profile, &bucket_name)?;

    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let client = {
        let s3_manager = s3_state.read().await;
        if let Some(ref region) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    let result = client
        .get_object()
        .bucket(&bucket_name)
        .key(&key)
        .send()
        .await;

    let response = match result {
        Ok(res) => res,
        Err(err) => {
            if let Some(archive_err) = super::operations::classify_archive_read_error(&err) {
                return Err(archive_err);
            }
            log::warn!(
                "get_object_content failed, attempting region discovery: {}",
                err
            );
            let detected_region = {
                let retry_client = {
                    let s3_manager = s3_state.read().await;
                    s3_manager.get_client(&active_profile).await?.clone()
                };
                crate::s3::get_bucket_region(&retry_client, &bucket_name)
                    .await
                    .ok()
            };

            if let Some(new_region) = detected_region {
                let new_client = {
                    let s3_manager = s3_state.read().await;
                    s3_manager.set_bucket_region(&active_profile, &bucket_name, new_region.clone());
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
                        if let Some(archive_err) =
                            super::operations::classify_archive_read_error(&e)
                        {
                            return archive_err;
                        }
                        crate::error::AppError::S3Error(format!("Retry get content failed: {}", e))
                    })?
            } else {
                return Err(crate::error::AppError::S3Error(format!(
                    "{}",
                    aws_sdk_s3::error::DisplayErrorContext(&err)
                )));
            }
        }
    };

    let content_length = response
        .content_length()
        .and_then(|length| u64::try_from(length).ok());
    if content_length.is_some_and(|length| length > max_bytes) {
        return Err(text_preview_size_error(content_length, max_bytes));
    }

    let initial_capacity = content_length
        .unwrap_or(0)
        .min(max_bytes)
        .try_into()
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_capacity);
    let e_tag = response.e_tag.clone();
    let mut body = response.body;

    while let Some(chunk) = body
        .try_next()
        .await
        .map_err(|e| crate::error::AppError::S3Error(e.to_string()))?
    {
        if !preview_chunk_fits(bytes.len(), chunk.len(), max_bytes) {
            return Err(text_preview_size_error(None, max_bytes));
        }
        bytes.extend_from_slice(&chunk);
    }

    if is_likely_binary_text_mismatch(&bytes) {
        return Err(crate::error::AppError::InvalidContent(
            "This object appears to contain binary data and cannot be edited safely in the text editor. Download it to inspect locally.".to_string(),
        ));
    }

    let content = String::from_utf8(bytes).map_err(|_| {
        crate::error::AppError::InvalidContent(
            "This object is not readable as UTF-8 text. Download it to inspect locally."
                .to_string(),
        )
    })?;
    Ok(ObjectText {
        content,
        e_tag,
        profile_id: active_profile.id,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn put_object_content(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    content: String,
    expected_etag: String,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<Option<String>> {
    let profile_manager = profile_state.read().await;
    let active_profile = profile_manager
        .get_active_profile()
        .await?
        .ok_or_else(|| crate::error::AppError::ProfileNotFound("No active profile".into()))?;
    drop(profile_manager);
    super::operations::validate_operation_profile(Some(&expected_profile_id), &active_profile.id)?;
    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&active_profile) {
        s3_state.read().await.invalidate_profile(&active_profile.id);
        return Err(err);
    }
    crate::s3::client::ensure_bucket_allowed(&active_profile, &bucket_name)?;

    let bucket_region = {
        let s3_manager = s3_state.read().await;
        s3_manager.get_bucket_region(&active_profile, &bucket_name)
    }
    .or(bucket_region);

    let client = {
        let s3_manager = s3_state.read().await;
        if let Some(ref region) = bucket_region {
            s3_manager
                .get_client_for_region(&active_profile, region)
                .await?
                .clone()
        } else {
            s3_manager.get_client(&active_profile).await?.clone()
        }
    };

    let result =
        super::operations::save_object_text(&client, &bucket_name, &key, content, &expected_etag)
            .await;

    {
        let s3_manager = s3_state.read().await;
        s3_manager.remove_bucket_cache(&active_profile.id, &bucket_name);
    }

    result
}

#[cfg(test)]
mod preview_tests {
    use super::{
        normalized_text_preview_limit, preview_chunk_fits, DEFAULT_MAX_TEXT_PREVIEW_BYTES,
        MAX_TEXT_PREVIEW_BYTES,
    };

    #[test]
    fn text_preview_limit_has_a_safe_default_and_upper_bound() {
        assert_eq!(
            normalized_text_preview_limit(None),
            DEFAULT_MAX_TEXT_PREVIEW_BYTES
        );
        assert_eq!(normalized_text_preview_limit(Some(0)), 1);
        assert_eq!(
            normalized_text_preview_limit(Some(MAX_TEXT_PREVIEW_BYTES + 1)),
            MAX_TEXT_PREVIEW_BYTES
        );
    }

    #[test]
    fn streamed_preview_never_crosses_the_configured_limit() {
        assert!(preview_chunk_fits(6, 4, 10));
        assert!(!preview_chunk_fits(6, 5, 10));
        assert!(!preview_chunk_fits(usize::MAX, 1, 10));
    }
}

#[cfg(test)]
mod pagination_tests {
    use super::*;

    fn content(count: usize) -> FolderContent {
        FolderContent {
            generation: "snapshot".to_string(),
            objects: (0..count)
                .map(|index| S3Object {
                    key: index.to_string(),
                    size: 0,
                    last_modified: None,
                    storage_class: None,
                })
                .collect(),
            common_prefixes: vec!["folder/".to_string()],
        }
    }

    #[test]
    fn sorted_pages_preserve_objects_and_only_return_folders_once() {
        let content = content(3);
        let first = paginate_folder_content(&content, String::new(), None, None, Some(2)).unwrap();
        assert_eq!(first.objects.len(), 2);
        assert_eq!(first.common_prefixes.len(), 1);
        let last = paginate_folder_content(
            &content,
            String::new(),
            None,
            first.next_continuation_token,
            Some(2),
        )
        .unwrap();
        assert_eq!(last.objects[0].key, "2");
        assert!(last.common_prefixes.is_empty());
        assert!(!last.is_truncated);
    }

    #[test]
    fn stale_and_malformed_sorted_cursors_return_errors() {
        for token in [
            "1000",
            "old:1",
            "snapshot:no",
            "snapshot:1000",
            "snapshot:18446744073709551615",
        ] {
            assert!(paginate_folder_content(
                &content(999),
                String::new(),
                None,
                Some(token.to_string()),
                None
            )
            .is_err());
        }
        let empty = paginate_folder_content(&content(0), String::new(), None, None, None).unwrap();
        assert!(empty.objects.is_empty());
        assert!(!empty.is_truncated);
    }

    #[tokio::test]
    async fn search_objects_cancellable_stops_immediately_when_cancelled() {
        use crate::credentials::{CredentialType, Profile, ProfileManager};
        use crate::s3::S3ClientManager;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use tokio::sync::RwLock;

        let root = tempfile::tempdir().unwrap();
        let mut profiles = ProfileManager::new(root.path().join("profiles"), true).unwrap();
        let profile = profiles
            .add_profile(Profile::new(
                "Test".into(),
                CredentialType::CustomEndpoint {
                    endpoint_url: "http://127.0.0.1:1".into(),
                    access_key_id: "AK".into(),
                    secret_access_key: "SK".into(),
                },
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();
        let profiles = Arc::new(RwLock::new(profiles));
        let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
        let cancel = Arc::new(AtomicBool::new(true));
        assert!(cancel.load(Ordering::Acquire));

        let err = crate::credentials::with_profile(
            profile.id.clone(),
            search_objects_cancellable(
                "bucket".into(),
                None,
                None,
                "report".into(),
                profile.id.clone(),
                State::new(&profiles),
                State::new(&s3),
                cancel,
            ),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
    }

    #[tokio::test]
    async fn batch_presign_validates_bounds_folder_keys_and_expiry() {
        assert!(validate_presign_inputs(&[], 60).is_err());
        assert!(validate_presign_inputs(&["a.txt".into()], 0).is_err());
        assert!(validate_presign_inputs(&["a.txt".into()], MAX_PRESIGN_EXPIRES_SECS + 1).is_err());
        assert!(validate_presign_inputs(&["dir/".into()], 60).is_err());
        assert!(validate_presign_inputs(&["".into()], 60).is_err());
        let too_many: Vec<String> = (0..=MAX_PRESIGN_BATCH).map(|i| format!("k{i}")).collect();
        assert!(validate_presign_inputs(&too_many, 60).is_err());
        assert!(
            validate_presign_inputs(&too_many[..MAX_PRESIGN_BATCH], MAX_PRESIGN_EXPIRES_SECS)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn batch_presign_resolves_rotating_credentials_once_and_checks_expiry() {
        use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
        use aws_credential_types::Credentials;
        use std::sync::atomic::AtomicUsize;
        use std::time::{Duration, SystemTime};

        #[derive(Debug)]
        struct RotatingProvider {
            calls: Arc<AtomicUsize>,
            expiry: Option<SystemTime>,
        }

        impl ProvideCredentials for RotatingProvider {
            fn provide_credentials<'a>(
                &'a self,
            ) -> aws_credential_types::provider::future::ProvideCredentials<'a>
            where
                Self: 'a,
            {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                let creds = Credentials::new(
                    format!("AKIA_ROTATED_{n}"),
                    format!("SECRET_{n}"),
                    Some("TOKEN".into()),
                    self.expiry,
                    "rotating-test",
                );
                aws_credential_types::provider::future::ProvideCredentials::ready(Ok(creds))
            }
        }

        let base_client = Client::from_conf(
            aws_sdk_s3::config::Builder::new()
                .behavior_version_latest()
                .region(aws_sdk_s3::config::Region::new("us-east-1"))
                .endpoint_url("https://s3.us-east-1.amazonaws.com")
                .force_path_style(true)
                .build(),
        );

        // 1. Rotating provider called ONCE; all URLs share exact credential & timestamp; early expiry flagged.
        let calls = Arc::new(AtomicUsize::new(0));
        let soon_expiry = SystemTime::now() + Duration::from_secs(600);
        let provider = SharedCredentialsProvider::new(RotatingProvider {
            calls: calls.clone(),
            expiry: Some(soon_expiry),
        });
        let keys = vec!["a.txt".into(), "b.pdf".into(), "c.bin".into()];
        let res = presign_batch_with_snapshot(
            &base_client,
            Some(&provider),
            "my-bucket",
            &keys,
            3600,
            None,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(res.expires_before_requested);
        assert!(res.credentials_expires_at.is_some());
        assert!(!res.cancelled);
        assert_eq!(res.items.len(), 3);
        let mut dates = std::collections::HashSet::new();
        for item in &res.items {
            let url = item.url.as_deref().unwrap();
            assert!(
                url.contains("AKIA_ROTATED_1"),
                "all keys must use first snapshot: {url}"
            );
            let parsed = url::Url::parse(url).unwrap();
            let amz_date = parsed
                .query_pairs()
                .find(|(k, _)| k == "X-Amz-Date")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            dates.insert(amz_date);
        }
        assert_eq!(
            dates.len(),
            1,
            "all URLs in a batch must share one start_time"
        );
        assert!(res.items[1]
            .url
            .as_deref()
            .unwrap()
            .contains("response-content-type=application%2Fpdf"));

        // 2. Expired credentials rejected immediately.
        let expired_provider = SharedCredentialsProvider::new(RotatingProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            expiry: Some(SystemTime::now() - Duration::from_secs(10)),
        });
        let err = presign_batch_with_snapshot(
            &base_client,
            Some(&expired_provider),
            "my-bucket",
            &keys,
            300,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("expired"), "{err}");

        // 3. Unknown expiry (None) succeeds with credentials_expires_at = None.
        let unknown_provider = SharedCredentialsProvider::new(RotatingProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            expiry: None,
        });
        let unknown = presign_batch_with_snapshot(
            &base_client,
            Some(&unknown_provider),
            "my-bucket",
            &keys[..1],
            300,
            None,
        )
        .await
        .unwrap();
        assert_eq!(unknown.credentials_expires_at, None);
        assert!(!unknown.expires_before_requested);

        // 4. Cancellation stops signing before emitting remaining items.
        let cancel = Arc::new(AtomicBool::new(true));
        let stopped = presign_batch_with_snapshot(
            &base_client,
            Some(&unknown_provider),
            "my-bucket",
            &keys,
            300,
            Some(&cancel),
        )
        .await
        .unwrap();
        assert!(stopped.cancelled);
        assert!(stopped.items.is_empty());
    }

    #[tokio::test]
    async fn batch_presign_bucket_domain_rewrites_path_rejects_other_bucket_and_serves_http_get() {
        use crate::commands::test_s3::{response, scripted_endpoint};
        use crate::credentials::{Addressing, CredentialType, Profile, ProfileManager, WriteGuard};
        use crate::s3::guard::{BucketDomainInterceptor, WriteGuardInterceptor};
        use crate::s3::S3ClientManager;
        use aws_credential_types::provider::SharedCredentialsProvider;
        use aws_credential_types::Credentials;
        use tokio::sync::RwLock;

        // Scripted HTTP server expects ONE real HTTP GET for the presigned URL!
        let (endpoint, server) = scripted_endpoint(vec![response(
            200,
            "Content-Type: text/plain\r\n",
            "hello-domain",
        )])
        .await;

        let mut profile = Profile::new(
            "domain-presign".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint.clone(),
                access_key_id: "AKIA".into(),
                secret_access_key: "SECRET".into(),
            },
            Some("cn-hangzhou".into()),
        );
        profile.compat.addressing = Addressing::BucketDomain;
        profile.compat.default_bucket = Some("bound-bucket".into());
        profile.compat.write_guard = WriteGuard::OssForbidOverwrite;

        let root = tempfile::tempdir().unwrap();
        let mut profiles = ProfileManager::new(root.path().join("profiles"), true).unwrap();
        let saved = profiles.add_profile(profile).await.unwrap();
        profiles.set_active_profile(&saved.id).await.unwrap();
        let profile_state = Arc::new(RwLock::new(profiles));

        let creds = Credentials::new("AKIA", "SECRET", None, None, "test");
        let provider = SharedCredentialsProvider::new(creds.clone());
        let client = Client::from_conf(
            aws_sdk_s3::config::Builder::new()
                .behavior_version_latest()
                .region(aws_sdk_s3::config::Region::new("cn-hangzhou"))
                .credentials_provider(creds)
                .endpoint_url(&endpoint)
                .force_path_style(true)
                .interceptor(WriteGuardInterceptor::new(WriteGuard::OssForbidOverwrite))
                .interceptor(BucketDomainInterceptor::new("bound-bucket"))
                .build(),
        );
        let manager = S3ClientManager::new();
        manager.insert_test_client_with_provider(&saved, "cn-hangzhou", client, provider);
        let s3_state = Arc::new(RwLock::new(manager));

        // 1. Out-of-bound bucket rejected before any signing or network access.
        let denied = get_presigned_urls_batch(
            "other-bucket".into(),
            None,
            vec!["a.txt".into()],
            300,
            saved.id.clone(),
            None,
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap_err();
        assert!(denied.to_string().contains("bound to bucket"), "{denied}");

        // 2. Bound bucket signs without AWS region probe and strips `/bound-bucket`.
        let batch = get_presigned_urls_batch(
            "bound-bucket".into(),
            None,
            vec!["dir/hello.txt".into()],
            300,
            saved.id.clone(),
            None,
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap();
        assert_eq!(batch.items.len(), 1);
        let url = batch.items[0].url.as_deref().unwrap();
        let parsed = url::Url::parse(url).unwrap();
        assert_eq!(parsed.path(), "/dir/hello.txt");
        assert!(parsed.query().unwrap_or("").contains("X-Amz-Signature="));

        // 3. Perform an actual HTTP GET using the generated presigned URL.
        let http_res = reqwest::get(url).await.unwrap();
        assert_eq!(http_res.status().as_u16(), 200);
        assert_eq!(http_res.text().await.unwrap(), "hello-domain");

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].starts_with("GET /dir/hello.txt?"));
    }
}
