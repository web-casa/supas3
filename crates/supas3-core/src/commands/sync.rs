// SPDX-License-Identifier: AGPL-3.0-or-later
use super::{profiles::ProfileState, transfer::TransferState};
use crate::host::{AppHandle, State};
use crate::transfer::controls::{Filters, SyncDirection, SyncOptions};
use crate::{
    error::{AppError, Result},
    s3::S3State,
    transfer::{
        sync::{self, LocalFile},
        sync_download::{self, DownloadPlanItem},
        TransferJob, TransferType,
    },
};
use serde::Serialize;
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Default)]
pub struct SyncPlans(Mutex<HashMap<String, Plan>>);

enum PlanPayload {
    Upload(Vec<LocalFile>),
    Download(Vec<DownloadPlanItem>),
}

struct Plan {
    created: Instant,
    profile: String,
    bucket: String,
    region: Option<String>,
    payload: PlanPayload,
    preview: Preview,
}

#[derive(Clone, Serialize)]
pub struct Entry {
    pub key: String,
    pub size: u64,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct Preview {
    pub id: String,
    pub direction: SyncDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_canonical_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_folder_identity: Option<crate::fsutil::FolderIdentity>,
    pub target_existing_files: usize,
    pub target_has_prior_sync_records: bool,
    pub entries: Vec<Entry>,
    pub new_files: usize,
    pub changed_files: usize,
    pub unverified_files: usize,
    pub unchanged_files: usize,
    /// Files present only on the destination side (remote-only for Upload,
    /// local-only for Download). Never deleted by one-way sync.
    pub other_side_only_files: usize,
    pub transfer_bytes: u64,
    pub filtered_files: usize,
    pub skipped_files: usize,
    pub archived_files: usize,
    pub blocked_entries: usize,
}

async fn selected(state: &ProfileState, expected: &str) -> Result<crate::credentials::Profile> {
    let profile = state
        .read()
        .await
        .get_active_profile()
        .await?
        .ok_or_else(|| AppError::ConfigError("Select a profile".into()))?;
    super::operations::validate_operation_profile(Some(expected), &profile.id)?;
    crate::credentials::ensure_profile_credentials_ready(&profile)?;
    Ok(profile)
}

#[allow(clippy::too_many_arguments)]
pub async fn preview_folder_sync(
    local_path: String,
    bucket_name: String,
    bucket_region: Option<String>,
    prefix: String,
    direction: SyncDirection,
    expected_profile_id: String,
    options: Option<SyncOptions>,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    sync_plans: State<'_, SyncPlans>,
    transfer_state: State<'_, super::transfer::TransferState>,
) -> Result<Preview> {
    let options = options.unwrap_or_default();
    Filters::new(&options)?;
    let profile = selected(profile_state.inner(), &expected_profile_id).await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket_name)?;
    if bucket_name.chars().any(char::is_control) || prefix.chars().any(char::is_control) {
        return Err(AppError::ConfigError(
            "Bucket name and sync prefix must not contain control characters.".into(),
        ));
    }
    if !prefix.is_empty() && !prefix.ends_with('/') {
        return Err(AppError::ConfigError(
            "Sync destination must be a folder prefix".into(),
        ));
    }
    let client = {
        let manager = s3_state.read().await;
        match &bucket_region {
            Some(region) => manager
                .get_client_for_region(&profile, region)
                .await?
                .clone(),
            None => manager.get_client(&profile).await?.clone(),
        }
    };
    let identity = profile.cache_identity();
    let upload_records = transfer_state.sync_records().await;

    let (preview, payload) = match direction {
        SyncDirection::Upload => {
            let prefix_copy = prefix.clone();
            let local = tokio::task::spawn_blocking(move || {
                sync::scan(&PathBuf::from(local_path), &prefix_copy)
            })
            .await
            .map_err(|e| AppError::IoError(e.to_string()))??;
            let (preview, mut uploads) = compare_options(
                &client,
                &bucket_name,
                &prefix,
                local,
                &options,
                Some((&identity, &upload_records)),
            )
            .await?;
            for file in &mut uploads {
                file.source.profile_identity = identity.clone();
            }
            (preview, PlanPayload::Upload(uploads))
        }
        SyncDirection::Download => {
            let inventory = tokio::task::spawn_blocking(move || {
                sync_download::scan_local_target_folder(&PathBuf::from(local_path), None)
            })
            .await
            .map_err(|e| AppError::IoError(e.to_string()))??;
            let folder_identity = inventory.folder_identity;
            let download_records = transfer_state.download_sync_records().await;
            let has_prior = transfer_state
                .has_download_sync_records_for_folder(&identity, folder_identity, &bucket_name)
                .await;
            let cmp = sync_download::compare_download_options(
                &client,
                &bucket_name,
                &prefix,
                inventory,
                &options,
                &identity,
                &upload_records,
                &download_records,
                has_prior,
            )
            .await?;
            let preview = Preview {
                id: uuid::Uuid::new_v4().to_string(),
                direction: SyncDirection::Download,
                target_canonical_path: Some(
                    cmp.target_canonical_path.to_string_lossy().into_owned(),
                ),
                target_folder_identity: Some(cmp.target_folder_identity),
                target_existing_files: cmp.target_existing_files,
                target_has_prior_sync_records: cmp.target_has_prior_sync_records,
                entries: cmp
                    .entries
                    .into_iter()
                    .map(|e| Entry {
                        key: e.key,
                        size: e.size,
                        action: e.action.as_str().into(),
                        detail: e.detail,
                    })
                    .collect(),
                new_files: cmp.new_files,
                changed_files: cmp.changed_files,
                unverified_files: cmp.unverified_files,
                unchanged_files: cmp.unchanged_files,
                other_side_only_files: cmp.other_side_only_files,
                transfer_bytes: cmp.transfer_bytes,
                filtered_files: cmp.filtered_files,
                skipped_files: cmp.skipped_files,
                archived_files: cmp.archived_files,
                blocked_entries: cmp.blocked_entries,
            };
            (preview, PlanPayload::Download(cmp.items))
        }
    };

    let current = selected(profile_state.inner(), &expected_profile_id).await?;
    if current.cache_identity() != profile.cache_identity() {
        return Err(AppError::ConfigError(
            "Profile settings changed during preview. Preview again.".into(),
        ));
    }

    let mut plans = sync_plans.0.lock().await;
    plans.retain(|_, plan| plan.created.elapsed() < Duration::from_secs(900));
    if plans.len() >= 4 {
        if let Some(oldest) = plans
            .iter()
            .min_by_key(|(_, p)| p.created)
            .map(|(id, _)| id.clone())
        {
            plans.remove(&oldest);
        }
    }
    plans.insert(
        preview.id.clone(),
        Plan {
            created: Instant::now(),
            profile: expected_profile_id,
            bucket: bucket_name,
            region: bucket_region,
            payload,
            preview: preview.clone(),
        },
    );
    Ok(preview)
}

/// Immediately releases a cached preview plan when the sync dialog is closed
/// or cancelled without starting.
pub async fn discard_folder_sync_plan(plan_id: String, sync_plans: State<'_, SyncPlans>) {
    sync_plans.0.lock().await.remove(&plan_id);
}

#[cfg(test)]
async fn compare(
    client: &aws_sdk_s3::Client,
    bucket_name: &str,
    prefix: &str,
    local: Vec<LocalFile>,
) -> Result<(Preview, Vec<LocalFile>)> {
    compare_options(
        client,
        bucket_name,
        prefix,
        local,
        &SyncOptions::default(),
        None,
    )
    .await
}

/// What earlier sync uploads recorded: the connection's settings identity
/// and the ETags by `sync_state::record_key`.
pub(crate) type Recorded<'a> = Option<(&'a str, &'a HashMap<String, String>)>;

pub(crate) async fn compare_options(
    client: &aws_sdk_s3::Client,
    bucket_name: &str,
    prefix: &str,
    local: Vec<LocalFile>,
    options: &SyncOptions,
    recorded: Recorded<'_>,
) -> Result<(Preview, Vec<LocalFile>)> {
    let filters = Filters::new(options)?;
    let remote = crate::s3::listing::list_recursive(client, bucket_name, prefix).await?;
    let mut remote: HashMap<_, _> = remote
        .into_iter()
        .filter_map(|o| o.key.clone().map(|key| (key, o)))
        .collect();
    let mut preview = Preview {
        id: uuid::Uuid::new_v4().to_string(),
        direction: SyncDirection::Upload,
        target_canonical_path: None,
        target_folder_identity: None,
        target_existing_files: 0,
        target_has_prior_sync_records: false,
        entries: vec![],
        new_files: 0,
        changed_files: 0,
        unverified_files: 0,
        unchanged_files: 0,
        other_side_only_files: 0,
        transfer_bytes: 0,
        filtered_files: 0,
        skipped_files: 0,
        archived_files: 0,
        blocked_entries: 0,
    };
    let mut uploads = vec![];
    // An overall timeout bounds HEAD requests as well as the LIST scan. No writes occur.
    tokio::time::timeout(Duration::from_secs(120), async {
        for mut file in local {
            let exists = remote.remove(&file.key).is_some();
            if !filters.accepts(
                file.key
                    .strip_prefix(prefix)
                    .ok_or_else(|| AppError::ConfigError("File outside sync prefix".into()))?,
            ) {
                preview.filtered_files += 1;
                preview.entries.push(Entry {
                    key: file.key,
                    size: file.source.size,
                    action: "Filtered".into(),
                    detail: None,
                });
                continue;
            }
            if exists && options.skip_existing {
                preview.skipped_files += 1;
                preview.entries.push(Entry {
                    key: file.key,
                    size: file.source.size,
                    action: "Skipped".into(),
                    detail: None,
                });
                continue;
            }
            let action = if exists {
                let head = client
                    .head_object()
                    .bucket(bucket_name)
                    .key(&file.key)
                    .send()
                    .await
                    .map_err(|e| AppError::S3Error(format!("Cannot compare {}: {e}", file.key)))?;
                let etag = head.e_tag().filter(|e| !e.is_empty()).ok_or_else(|| {
                    AppError::S3Error(
                        "Destination has no ETag; safe replacement is unavailable".into(),
                    )
                })?;
                file.source.expected_etag = Some(etag.into());
                let uploaded_unchanged = recorded.is_some_and(|(identity, records)| {
                    crate::transfer::sync_state::uploaded_unchanged(
                        &head,
                        file.source.size,
                        &file.source.sha256,
                        records.get(&crate::transfer::sync_state::record_key(
                            identity,
                            bucket_name,
                            &file.key,
                        )),
                    )
                });
                if sync::unchanged(&file, &head) || uploaded_unchanged {
                    preview.unchanged_files += 1;
                    "Unchanged"
                } else if head.content_length() != Some(file.source.size as i64)
                    || (head
                        .e_tag()
                        .is_some_and(|e| e.trim_matches('"').len() == 32)
                        && matches!(
                            head.server_side_encryption().map(|s| s.as_str()),
                            None | Some("AES256")
                        ))
                {
                    preview.changed_files += 1;
                    "Changed"
                } else {
                    preview.unverified_files += 1;
                    "Unverified"
                }
            } else {
                preview.new_files += 1;
                "New"
            };
            preview.entries.push(Entry {
                key: file.key.clone(),
                size: file.source.size,
                action: action.into(),
                detail: None,
            });
            if action != "Unchanged" {
                preview.transfer_bytes += file.source.size;
                uploads.push(file);
            }
        }
        Ok::<(), AppError>(())
    })
    .await
    .map_err(|_| AppError::S3Error("Comparison timed out. Choose a smaller folder.".into()))??;
    preview.other_side_only_files = remote
        .values()
        .filter(|o| !o.key().unwrap_or("").ends_with('/'))
        .count();
    Ok((preview, uploads))
}

#[allow(clippy::too_many_arguments)]
pub async fn start_folder_sync(
    plan_id: String,
    replace_existing: bool,
    ack_skip_archived: bool,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
    transfer_state: State<'_, TransferState>,
    sync_plans: State<'_, SyncPlans>,
    app_handle: AppHandle,
) -> Result<usize> {
    let profile = selected(profile_state.inner(), &expected_profile_id).await?;
    let mut plans = sync_plans.0.lock().await;
    let plan = take_plan(
        &mut plans,
        &plan_id,
        &expected_profile_id,
        replace_existing,
        ack_skip_archived,
    )?;
    drop(plans);
    crate::s3::client::ensure_bucket_allowed(&profile, &plan.bucket)?;
    let jobs: Vec<_> = match plan.payload {
        PlanPayload::Upload(files) => files
            .into_iter()
            .map(|file| {
                let mut job = TransferJob::new(
                    TransferType::Upload,
                    plan.profile.clone(),
                    plan.bucket.clone(),
                    plan.region.clone(),
                    file.key,
                    file.source.root.join(&file.source.relative),
                    file.source.size,
                )
                .with_group(plan_id.clone(), "Folder sync".into());
                job.sync_source = Some(file.source);
                job
            })
            .collect(),
        PlanPayload::Download(items) => {
            if let Some(first) = items.first() {
                transfer_state
                    .try_cleanup_download_sync_orphans(
                        first.source.root.clone(),
                        first.source.folder_identity,
                    )
                    .await;
            }
            items
                .into_iter()
                .map(|item| {
                    let local_path = item.source.root.join(&item.source.relative);
                    let mut job = TransferJob::new(
                        TransferType::Download,
                        plan.profile.clone(),
                        plan.bucket.clone(),
                        plan.region.clone(),
                        item.key,
                        local_path,
                        item.size,
                    )
                    .with_group(plan_id.clone(), "Download sync".into());
                    job.version_id = item.source.expected_version_id.clone();
                    job.download_sync = Some(item.source);
                    job
                })
                .collect()
        }
    };
    let count = jobs.len();
    let ids: Vec<_> = jobs.iter().map(|job| job.id.clone()).collect();
    transfer_state.set_app_handle(app_handle).await;
    transfer_state.try_add_jobs(jobs).await?;
    for id in ids {
        if let Some(job) = transfer_state.get_job(&id).await {
            if let crate::transfer::TransferStatus::Failed(error) = job.status {
                return Err(AppError::IoError(format!(
                    "Sync could not be queued: {error}"
                )));
            }
        }
    }
    let transfers = transfer_state.inner().clone();
    let profiles = profile_state.inner().clone();
    let s3 = s3_state.inner().clone();
    crate::host::async_runtime::spawn(async move {
        transfers.process_queue(s3, profiles).await;
    });
    Ok(count)
}

fn take_plan(
    plans: &mut HashMap<String, Plan>,
    plan_id: &str,
    expected_profile_id: &str,
    replace_existing: bool,
    ack_skip_archived: bool,
) -> Result<Plan> {
    let plan = plans.get(plan_id).ok_or_else(|| {
        AppError::ConfigError("Preview expired or was already used. Preview again.".into())
    })?;
    if plan.profile != expected_profile_id || plan.created.elapsed() >= Duration::from_secs(900) {
        return Err(AppError::ConfigError(
            "Profile changed or preview expired. Preview again.".into(),
        ));
    }
    if plan.preview.blocked_entries > 0 {
        return Err(AppError::ConfigError(format!(
            "Cannot start sync while {} blocked path(s) remain. Exclude or resolve them first.",
            plan.preview.blocked_entries
        )));
    }
    if plan.preview.archived_files > 0 && !ack_skip_archived {
        return Err(AppError::ConfigError(
            "Confirm skipping archived objects before starting download sync.".into(),
        ));
    }
    if !replace_existing && (plan.preview.changed_files + plan.preview.unverified_files > 0) {
        let msg = if plan.preview.direction.is_download() {
            "Confirm replacement of existing local files before syncing."
        } else {
            "Confirm replacement of existing objects before syncing."
        };
        return Err(AppError::ConfigError(msg.into()));
    }
    Ok(plans.remove(plan_id).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{response, scripted_client};

    #[tokio::test]
    async fn filters_and_skip_existing_never_head_or_queue_excluded_objects() {
        let root = tempfile::tempdir().unwrap();
        for name in ["new.txt", "existing.txt", "excluded.txt", "image.png"] {
            std::fs::write(root.path().join(name), b"hello").unwrap();
        }
        let local = sync::scan(root.path(), "dest/").unwrap();
        let (client, server) = scripted_client(vec![response(200, "", "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>dest/existing.txt</Key></Contents><Contents><Key>dest/excluded.txt</Key></Contents><Contents><Key>dest/remote.txt</Key></Contents></ListBucketResult>")]).await;
        let options = SyncOptions {
            include: vec!["**/*.txt".into()],
            exclude: vec!["excluded.txt".into()],
            skip_existing: true,
        };
        let (preview, jobs) = compare_options(&client, "bucket", "dest/", local, &options, None)
            .await
            .unwrap();
        assert_eq!(
            (
                preview.new_files,
                preview.filtered_files,
                preview.skipped_files,
                preview.other_side_only_files
            ),
            (1, 2, 1, 1)
        );
        assert_eq!(preview.transfer_bytes, 5);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].key, "dest/new.txt");
        assert!(jobs[0].source.expected_etag.is_none());
        let plan = Plan {
            created: Instant::now(),
            profile: "a".into(),
            bucket: "bucket".into(),
            region: None,
            payload: PlanPayload::Upload(jobs),
            preview,
        };
        let mut plans = HashMap::from([("plan".into(), plan)]);
        assert!(take_plan(&mut plans, "plan", "a", false, false).is_ok());
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET "));
    }

    #[test]
    fn plans_require_profile_confirmation_freshness_block_and_archive_gates_and_are_single_use() {
        let make_preview = |blocked: usize, archived: usize, changed: usize| Preview {
            id: "plan".into(),
            direction: SyncDirection::Download,
            target_canonical_path: None,
            target_folder_identity: None,
            target_existing_files: 0,
            target_has_prior_sync_records: false,
            entries: vec![],
            new_files: 1,
            changed_files: changed,
            unverified_files: 0,
            unchanged_files: 0,
            other_side_only_files: 0,
            transfer_bytes: 0,
            filtered_files: 0,
            skipped_files: 0,
            archived_files: archived,
            blocked_entries: blocked,
        };
        // Blocked entries must fail closed even when both flags are true.
        let mut blocked_plans = HashMap::from([(
            "plan".into(),
            Plan {
                created: Instant::now(),
                profile: "a".into(),
                bucket: "bucket".into(),
                region: None,
                payload: PlanPayload::Download(vec![]),
                preview: make_preview(1, 0, 0),
            },
        )]);
        assert!(take_plan(&mut blocked_plans, "plan", "a", true, true).is_err());

        // Archived entries require explicit ack_skip_archived.
        let mut archived_plans = HashMap::from([(
            "plan".into(),
            Plan {
                created: Instant::now(),
                profile: "a".into(),
                bucket: "bucket".into(),
                region: None,
                payload: PlanPayload::Download(vec![]),
                preview: make_preview(0, 2, 0),
            },
        )]);
        assert!(take_plan(&mut archived_plans, "plan", "a", true, false).is_err());
        assert!(take_plan(&mut archived_plans, "plan", "a", true, true).is_ok());

        let plan = Plan {
            created: Instant::now(),
            profile: "a".into(),
            bucket: "bucket".into(),
            region: None,
            payload: PlanPayload::Upload(vec![]),
            preview: make_preview(0, 0, 1),
        };
        let mut plans = HashMap::from([("plan".into(), plan)]);
        assert!(take_plan(&mut plans, "plan", "b", true, false).is_err());
        assert!(take_plan(&mut plans, "plan", "a", false, false).is_err());
        if let Some(stale) = Instant::now().checked_sub(Duration::from_secs(901)) {
            plans.get_mut("plan").unwrap().created = stale;
            assert!(take_plan(&mut plans, "plan", "a", true, false).is_err());
        }
        plans.get_mut("plan").unwrap().created = Instant::now();
        assert!(take_plan(&mut plans, "plan", "a", true, false).is_ok());
        assert!(take_plan(&mut plans, "plan", "a", true, false).is_err());
    }

    #[tokio::test]
    async fn preview_is_read_only_and_keeps_remote_only_objects() {
        let root = tempfile::tempdir().unwrap();
        for name in ["changed", "new", "same", "unknown"] {
            std::fs::write(root.path().join(name), b"hello").unwrap();
        }
        let local = sync::scan(root.path(), "dest/").unwrap();
        let listing = "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>dest/changed</Key></Contents><Contents><Key>dest/same</Key></Contents><Contents><Key>dest/unknown</Key></Contents><Contents><Key>dest/keep</Key></Contents></ListBucketResult>";
        let head = |etag: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
            )
        };
        let (client, server) = scripted_client(vec![
            response(200, "", listing),
            head("\"00000000000000000000000000000000\""),
            head("\"5d41402abc4b2a76b9719d911017c592\""),
            head("\"multipart-2\""),
        ])
        .await;
        let (preview, jobs) = compare(&client, "bucket", "dest/", local).await.unwrap();
        assert_eq!(
            (
                preview.new_files,
                preview.changed_files,
                preview.unchanged_files,
                preview.unverified_files,
                preview.other_side_only_files
            ),
            (1, 1, 1, 1, 1)
        );
        assert_eq!(preview.transfer_bytes, 15);
        assert_eq!(jobs.len(), 3);
        let requests = server.await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.starts_with("GET ") || r.starts_with("HEAD ")));
    }

    #[tokio::test]
    async fn failed_listing_never_produces_a_plan() {
        let (client, server) = scripted_client(vec![response(
            403,
            "",
            "<Error><Code>AccessDenied</Code></Error>",
        )])
        .await;
        assert!(compare(&client, "bucket", "", vec![]).await.is_err());
        assert_eq!(server.await.unwrap().len(), 1);
    }
}
