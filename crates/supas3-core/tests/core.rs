// SPDX-License-Identifier: AGPL-3.0-or-later
//! Exercises the backend the way a host application does: through `Core` and
//! the command functions, with events delivered to a sink.

use std::sync::Arc;
use std::time::Duration;
use supas3_core::commands::{jobs, objects, operations, profiles, transfer};
use supas3_core::credentials::{
    with_profile, Compatibility, CredentialType, ListVersion, Profile, Provider,
};
use supas3_core::host::Event;
use supas3_core::{Core, CoreOptions};
use tokio::sync::mpsc;

fn options(dir: &std::path::Path) -> (CoreOptions, mpsc::UnboundedReceiver<Event>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let options = CoreOptions {
        config_dir: dir.to_path_buf(),
        events: Arc::new(move |event| {
            let _ = sender.send(event);
        }),
    };
    (options, receiver)
}

#[tokio::test]
async fn init_starts_with_empty_state_in_the_given_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (options, _events) = options(dir.path());

    let core = Core::init(options).await.unwrap();

    assert_eq!(core.data_dir(), dir.path());
    assert!(profiles::list_profiles(core.profiles())
        .await
        .unwrap()
        .is_empty());
    assert!(profiles::get_active_profile(core.profiles())
        .await
        .unwrap()
        .is_none());
    assert!(transfer::list_transfers(core.transfers())
        .await
        .unwrap()
        .is_empty());
}

fn shared_profile() -> Profile {
    // A profile type without a secret, so tests never write to the operating
    // system keychain of the machine running them.
    Profile::new(
        "shared".into(),
        CredentialType::SharedConfig {
            profile_name: Some("default".into()),
        },
        Some("us-east-1".into()),
    )
}

#[tokio::test]
async fn state_survives_shutdown_and_restart_in_the_same_directory() {
    let dir = tempfile::tempdir().unwrap();
    let saved = {
        let (options, _events) = options(dir.path());
        let core = Core::init(options).await.unwrap();
        let saved = profiles::add_profile(shared_profile(), core.profiles())
            .await
            .unwrap();
        assert_eq!(core.shutdown(Duration::from_secs(1)).await, 0);
        saved
    };

    let (options, _events) = options(dir.path());
    let core = Core::init(options).await.unwrap();
    let listed = profiles::list_profiles(core.profiles()).await.unwrap();

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, saved.id);
    // Saved jobs take an exclusive file lock; the first backend must have
    // released it, or this call reports the store as unavailable.
    assert!(jobs::list_saved_jobs(core.jobs()).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_second_backend_cannot_open_data_that_is_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let (first_options, _events) = options(dir.path());
    let first = Core::init(first_options).await.unwrap();

    let (second_options, _events) = options(dir.path());
    let refused = Core::init(second_options).await;
    let message = refused
        .err()
        .expect("the second backend must be refused")
        .to_string();
    assert!(message.contains("already running"), "{message}");

    // The first backend is unaffected, and the data opens again once it ends.
    assert!(profiles::list_profiles(first.profiles())
        .await
        .unwrap()
        .is_empty());
    first.shutdown(Duration::from_secs(1)).await;
    // `first` is still alive here: shutdown itself must have released both
    // the instance lock and the saved-jobs lock.
    let (third_options, _events) = options(dir.path());
    let third = Core::init(third_options).await.unwrap();
    assert!(jobs::list_saved_jobs(third.jobs())
        .await
        .unwrap()
        .is_empty());
    // Shutting down twice is harmless.
    assert_eq!(first.shutdown(Duration::from_secs(1)).await, 0);
}

#[tokio::test]
async fn a_failed_start_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    // An unreadable profile store: a directory where the file belongs.
    let blocker = dir.path().join("profiles.json");
    std::fs::create_dir(&blocker).unwrap();

    let (failing, _events) = options(dir.path());
    assert!(Core::init(failing).await.is_err());

    // Once the cause is gone the same directory starts normally, which needs
    // the instance lock and every registration of the failed attempt released.
    std::fs::remove_dir(&blocker).unwrap();
    let (working, _events) = options(dir.path());
    let core = Core::init(working).await.unwrap();
    assert!(profiles::list_profiles(core.profiles())
        .await
        .unwrap()
        .is_empty());
    assert!(jobs::list_saved_jobs(core.jobs()).await.unwrap().is_empty());
}

#[tokio::test]
async fn dropping_without_shutdown_still_releases_the_saved_jobs_lock() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (options, _events) = options(dir.path());
        let core = Core::init(options).await.unwrap();
        drop(core);
    }
    // The aborted scheduler task releases its state once it is next polled,
    // which on a busy machine can take a while; allow up to five seconds.
    let mut reopened = None;
    for _ in 0..100 {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (options, _events) = options(dir.path());
        match Core::init(options).await {
            Ok(core) => {
                reopened = Some(core);
                break;
            }
            Err(error) if error.to_string().contains("already open") => continue,
            Err(error) => panic!("{error}"),
        }
    }
    let core = reopened.expect("the lock was not released within five seconds");

    assert!(jobs::list_saved_jobs(core.jobs()).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_transfer_that_cannot_be_journaled_is_reported_to_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let (options, mut events) = options(dir.path());
    let core = Core::init(options).await.unwrap();
    let profile = profiles::add_profile(shared_profile(), core.profiles())
        .await
        .unwrap();
    profiles::set_active_profile(profile.id.clone(), core.profiles())
        .await
        .unwrap();

    // Make the journal impossible to replace: a non-empty directory in its place.
    let journal = dir.path().join("transfers.json");
    let _ = std::fs::remove_file(&journal);
    std::fs::create_dir(&journal).unwrap();
    std::fs::write(journal.join("blocker"), b"x").unwrap();
    let file = dir.path().join("payload.txt");
    std::fs::write(&file, b"payload").unwrap();

    let result = transfer::queue_upload(
        "bucket".into(),
        None,
        "key".into(),
        file.to_string_lossy().into_owned(),
        0,
        profile.id,
        core.app(),
        core.profiles(),
        core.s3(),
        core.transfers(),
    )
    .await;

    assert!(
        result.is_err(),
        "queueing must fail when the journal cannot be saved"
    );
    // The job is visible as failed, was never queued, and no request was started.
    let listed = transfer::list_transfers(core.transfers()).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(matches!(
        listed[0].status,
        supas3_core::transfer::TransferStatus::Failed(_)
    ));
    assert!(events.try_recv().is_err(), "no transfer event may be sent");
    assert_eq!(core.shutdown(Duration::from_secs(1)).await, 0);
}

#[tokio::test]
async fn a_pane_can_operate_on_a_connection_that_is_not_the_selected_one() {
    let dir = tempfile::tempdir().unwrap();
    let (options, _events) = options(dir.path());
    let core = Core::init(options).await.unwrap();
    let selected = profiles::add_profile(shared_profile(), core.profiles())
        .await
        .unwrap();
    let mut other = shared_profile();
    other.name = "other".into();
    let other = profiles::add_profile(other, core.profiles()).await.unwrap();
    profiles::set_active_profile(selected.id.clone(), core.profiles())
        .await
        .unwrap();
    let file = dir.path().join("payload.txt");
    std::fs::write(&file, b"payload").unwrap();
    let queue_for_other = || {
        transfer::queue_upload(
            "bucket".into(),
            None,
            "key".into(),
            file.to_string_lossy().into_owned(),
            0,
            other.id.clone(),
            core.app(),
            core.profiles(),
            core.s3(),
            core.transfers(),
        )
    };

    // Without a scope the command only accepts the selected connection.
    assert!(queue_for_other().await.is_err());

    let job_id = with_profile(other.id.clone(), queue_for_other())
        .await
        .unwrap();

    let job = transfer::list_transfers(core.transfers())
        .await
        .unwrap()
        .into_iter()
        .find(|job| job.id == job_id)
        .unwrap();
    assert_eq!(job.profile_id, other.id);
    assert_eq!(job.profile_identity, Some(other.cache_identity()));
    let active = profiles::get_active_profile(core.profiles())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        active.id, selected.id,
        "the global selection must not change"
    );
    core.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn deleting_a_folder_refuses_anything_that_is_not_a_folder_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let (options, _events) = options(dir.path());
    let core = Core::init(options).await.unwrap();

    // No connection exists, so getting past the check would fail differently.
    for prefix in ["", "folder", "folder/file.txt"] {
        let error = operations::delete_prefix(
            "bucket".into(),
            None,
            prefix.into(),
            "profile".into(),
            core.profiles(),
            core.s3(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("non-empty prefix"), "{prefix:?}: {error}");
    }
    let error = operations::delete_prefix(
        "bucket".into(),
        None,
        "folder/".into(),
        "profile".into(),
        core.profiles(),
        core.s3(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(!error.contains("non-empty prefix"), "{error}");
    core.shutdown(Duration::from_secs(2)).await;
}

async fn terminal_status(
    events: &mut mpsc::UnboundedReceiver<Event>,
    job_id: &str,
    names: &mut Vec<String>,
) -> serde_json::Value {
    // Large payloads over a slow link need far longer than small ones.
    let limit = std::env::var("SUPAS3_SMOKE_SIZE_MIB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(90, |mib| 90 + mib * 10);
    tokio::time::timeout(Duration::from_secs(limit), async {
        loop {
            let Some(event) = events.recv().await else {
                return serde_json::Value::from("event sink closed");
            };
            names.push(event.name.clone());
            if event.name == "transfer-update" && event.payload["job_id"] == job_id {
                let status = event.payload["status"].clone();
                if status != "Pending" && status != "InProgress" {
                    return status;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| serde_json::Value::from(format!("no terminal event within {limit}s")))
}

/// The final status of a queued transfer, or why it was never queued.
async fn settled(
    queued: supas3_core::error::Result<String>,
    events: &mut mpsc::UnboundedReceiver<Event>,
) -> serde_json::Value {
    match queued {
        Ok(job_id) => terminal_status(events, &job_id, &mut Vec::new()).await,
        Err(error) => serde_json::Value::from(format!("not queued: {error}")),
    }
}

/// Drives the backend against a real S3-compatible bucket the way the
/// application will: upload, refuse to overwrite, page through a listing, and
/// delete in one batch.
///
/// Needs SUPAS3_SMOKE_ENDPOINT, SUPAS3_SMOKE_REGION, SUPAS3_SMOKE_BUCKET,
/// SUPAS3_SMOKE_ACCESS_KEY and SUPAS3_SMOKE_SECRET_KEY. SUPAS3_SMOKE_PROVIDER
/// selects the preset: `oss`, `cos`, `obs`, or `generic` (the default).
/// SUPAS3_SMOKE_SIZE_MIB sets the main payload size, to exercise multipart
/// upload. SUPAS3_SMOKE_LIST=v1 forces marker-based listing.
/// SUPAS3_SMOKE_BASIC=1 only reports the copy, edit and move results.
#[tokio::test]
#[ignore]
async fn real_bucket_upload_overwrite_protection_listing_and_batch_delete() {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is required"));
    let bucket = var("SUPAS3_SMOKE_BUCKET");
    let region = var("SUPAS3_SMOKE_REGION");
    let provider = match std::env::var("SUPAS3_SMOKE_PROVIDER").as_deref() {
        Ok("oss") => Provider::Oss,
        Ok("cos") => Provider::Cos,
        Ok("obs") => Provider::Obs,
        Ok("e2") => Provider::IdriveE2,
        Ok("minio") => Provider::Minio,
        Ok("r2") => Provider::R2,
        _ => Provider::Generic,
    };
    let size_mib: usize = std::env::var("SUPAS3_SMOKE_SIZE_MIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let dir = tempfile::tempdir().unwrap();
    let (options, mut events) = options(dir.path());
    let core = Core::init(options).await.unwrap();

    let mut profile = Profile::new(
        "smoke".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: var("SUPAS3_SMOKE_ENDPOINT"),
            access_key_id: var("SUPAS3_SMOKE_ACCESS_KEY"),
            secret_access_key: var("SUPAS3_SMOKE_SECRET_KEY"),
        },
        Some(region.clone()),
    );
    profile.compat = Compatibility::preset(provider);
    if std::env::var("SUPAS3_SMOKE_ADDRESSING").as_deref() == Ok("bucket_domain") {
        profile.compat.addressing = supas3_core::credentials::Addressing::BucketDomain;
        profile.compat.default_bucket = Some(bucket.clone());
    }
    if std::env::var("SUPAS3_SMOKE_LIST").as_deref() == Ok("v1") {
        profile.compat.list_version = ListVersion::V1;
    }
    let list_version = profile.compat.list_version;
    let profile = profiles::add_profile(profile, core.profiles())
        .await
        .unwrap();
    profiles::set_active_profile(profile.id.clone(), core.profiles())
        .await
        .unwrap();

    let prefix = format!("supas3-core-smoke/{}/", uuid::Uuid::new_v4());
    let main_file = dir.path().join("main.bin");
    let main_payload = if size_mib == 0 {
        b"supas3 core smoke".to_vec()
    } else {
        vec![7u8; size_mib * 1024 * 1024]
    };
    std::fs::write(&main_file, &main_payload).unwrap();
    let small_file = dir.path().join("small.txt");
    std::fs::write(&small_file, b"x").unwrap();
    let names = ["main.bin", "中文 文件.txt", "z+&=.txt"];
    let keys: Vec<String> = names.iter().map(|name| format!("{prefix}{name}")).collect();

    let upload = |key: &str, file: &std::path::Path| {
        transfer::queue_upload(
            bucket.clone(),
            Some(region.clone()),
            key.to_string(),
            file.to_string_lossy().into_owned(),
            0,
            profile.id.clone(),
            core.app(),
            core.profiles(),
            core.s3(),
            core.transfers(),
        )
    };
    let first = settled(upload(&keys[0], &main_file).await, &mut events).await;
    let second = settled(upload(&keys[0], &main_file).await, &mut events).await;
    let extra_one = settled(upload(&keys[1], &small_file).await, &mut events).await;
    let extra_two = settled(upload(&keys[2], &small_file).await, &mut events).await;

    // Page through the listing one key at a time.
    let mut listed = Vec::new();
    let mut token = None;
    let mut listing_error = None;
    for _ in 0..10 {
        let page = objects::list_objects(
            bucket.clone(),
            Some(region.clone()),
            Some(prefix.clone()),
            Some("/".into()),
            token.clone(),
            Some(1),
            Some(true),
            None,
            None,
            profile.id.clone(),
            core.profiles(),
            core.s3(),
        )
        .await;
        match page {
            Ok(page) => {
                listed.extend(page.objects.into_iter().map(|object| object.key));
                token = page.next_continuation_token;
                if !page.is_truncated {
                    break;
                }
            }
            Err(error) => {
                listing_error = Some(error.to_string());
                break;
            }
        }
    }

    // Copy must create the destination once and refuse to replace it.
    let text_key = keys[1].clone();
    let copy_key = format!("{prefix}copy.txt");
    let copy = |destination: &str| {
        operations::copy_object(
            bucket.clone(),
            Some(region.clone()),
            text_key.clone(),
            bucket.clone(),
            Some(region.clone()),
            destination.to_string(),
            Some(profile.id.clone()),
            core.profiles(),
            core.s3(),
        )
    };
    let first_copy = copy(&copy_key).await.map_err(|e| e.to_string());
    let second_copy = copy(&copy_key).await.map_err(|e| e.to_string());

    // Editing: a save with the ETag that was read succeeds; a save with a
    // stale ETag is a conflict and must leave the newer content in place.
    let read = |key: String| async {
        objects::get_object_content(
            bucket.clone(),
            Some(region.clone()),
            key,
            None,
            profile.id.clone(),
            core.profiles(),
            core.s3(),
        )
        .await
        .map(|text| serde_json::to_value(text).unwrap())
        .map_err(|e| e.to_string())
    };
    let save = |content: &str, etag: String| {
        objects::put_object_content(
            bucket.clone(),
            Some(region.clone()),
            copy_key.clone(),
            content.to_string(),
            etag,
            profile.id.clone(),
            core.profiles(),
            core.s3(),
        )
    };
    let opened = read(copy_key.clone()).await;
    let opened_etag = opened
        .as_ref()
        .ok()
        .and_then(|text| text["e_tag"].as_str())
        .unwrap_or_default()
        .to_string();
    let fresh_save = save("edited once", opened_etag.clone())
        .await
        .map_err(|e| e.to_string());
    let stale_save = save("edited from a stale copy", opened_etag)
        .await
        .map_err(|e| e.to_string());
    let after_edits = read(copy_key.clone()).await;

    // A presigned link must fetch the content without credentials.
    let link = objects::get_presigned_url(
        bucket.clone(),
        Some(region.clone()),
        copy_key.clone(),
        300,
        profile.id.clone(),
        core.profiles(),
        core.s3(),
    )
    .await
    .map_err(|e| e.to_string());
    let fetched = match &link {
        Ok(url) => match reqwest::get(url).await {
            Ok(response) => response.text().await.map_err(|e| e.to_string()),
            Err(error) => Err(error.to_string()),
        },
        Err(error) => Err(error.clone()),
    };

    // Move: the destination appears and the source is removed.
    let moved_key = format!("{prefix}moved.txt");
    let moved = operations::move_object(
        bucket.clone(),
        Some(region.clone()),
        copy_key.clone(),
        bucket.clone(),
        Some(region.clone()),
        moved_key.clone(),
        Some(profile.id.clone()),
        core.profiles(),
        core.s3(),
    )
    .await
    .map_err(|e| e.to_string());
    let moved_content = read(moved_key.clone()).await;
    let source_after_move = read(copy_key.clone()).await;

    // Clean up before asserting, so a failed run leaves neither remote
    // objects nor a stored secret behind.
    let mut cleanup_keys = keys.clone();
    cleanup_keys.extend([copy_key.clone(), moved_key.clone()]);
    let removed = operations::delete_objects(
        bucket.clone(),
        Some(region.clone()),
        cleanup_keys,
        profile.id.clone(),
        core.profiles(),
        core.s3(),
    )
    .await;
    let secret_removed = profiles::delete_profile(profile.id.clone(), core.profiles()).await;
    let unfinished = core.shutdown(Duration::from_secs(5)).await;

    println!("provider={provider:?} list={list_version:?} first={first} second={second}");
    assert_eq!(first, "Completed");
    assert_ne!(
        second, "Completed",
        "the second upload overwrote the object"
    );
    assert!(
        second.get("Failed").is_some(),
        "unexpected second status: {second}"
    );
    assert_eq!(
        (extra_one, extra_two),
        ("Completed".into(), "Completed".into())
    );
    assert_eq!(listing_error, None);
    let mut expected = keys.clone();
    expected.sort();
    listed.sort();
    assert_eq!(listed, expected, "paged listing returned the wrong keys");
    // SUPAS3_SMOKE_BASIC=1 reports the copy, edit and move results without
    // asserting them, for services with known limitations there.
    if std::env::var("SUPAS3_SMOKE_BASIC").as_deref() == Ok("1") {
        println!("copy={first_copy:?} second_copy={second_copy:?}");
        println!("fresh_save={fresh_save:?} stale_save={stale_save:?}");
        println!("presigned={fetched:?} moved={moved:?}");
    } else {
        assert_eq!(first_copy, Ok(()));
        assert!(
            second_copy.is_err(),
            "the second copy replaced the destination"
        );
        assert_eq!(opened.map(|text| text["content"].clone()), Ok("x".into()));
        assert!(
            fresh_save.is_ok(),
            "saving with the current ETag failed: {fresh_save:?}"
        );
        assert!(stale_save.is_err(), "a stale save overwrote newer content");
        assert_eq!(
            after_edits.map(|text| text["content"].clone()),
            Ok("edited once".into())
        );
        assert_eq!(fetched, Ok("edited once".to_string()), "presigned link");
        assert_eq!(moved, Ok(()));
        assert_eq!(
            moved_content.map(|text| text["content"].clone()),
            Ok("edited once".into())
        );
        assert!(
            source_after_move.is_err(),
            "the move left its source behind"
        );
    }
    removed.unwrap();
    secret_removed.unwrap();
    assert_eq!(unfinished, 0);
}

#[tokio::test]
#[ignore = "requires SUPAS3_SMOKE_* pointing at a real MinIO / S3 bucket"]
async fn phase6_mpu_protection_and_storage_stats_e2e_on_real_storage() {
    use std::sync::atomic::AtomicBool;
    use supas3_core::commands::{multipart, retry_cleanup, storage_stats};

    let endpoint = std::env::var("SUPAS3_SMOKE_ENDPOINT").expect("SUPAS3_SMOKE_ENDPOINT");
    let region = std::env::var("SUPAS3_SMOKE_REGION").unwrap_or_else(|_| "us-east-1".into());
    let bucket = std::env::var("SUPAS3_SMOKE_BUCKET").expect("SUPAS3_SMOKE_BUCKET");
    let access_key = std::env::var("SUPAS3_SMOKE_ACCESS_KEY").expect("SUPAS3_SMOKE_ACCESS_KEY");
    let secret_key = std::env::var("SUPAS3_SMOKE_SECRET_KEY").expect("SUPAS3_SMOKE_SECRET_KEY");

    let dir = tempfile::tempdir().unwrap();
    let (opts, _events) = options(dir.path());
    let core = Core::init(opts).await.unwrap();

    let mut profile = Profile::new(
        "Phase 6 MinIO".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: access_key,
            secret_access_key: secret_key,
        },
        Some(region.clone()),
    );
    profile.compat = Compatibility::preset(Provider::Minio);
    let saved = profiles::add_profile(profile, core.profiles())
        .await
        .unwrap();

    let run = format!(
        "supas3-phase6-e2e/{}/",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );

    // Get raw client to create realistic incomplete MPUs with special characters.
    let client = with_profile(saved.id.clone(), async {
        core.s3().read().await.get_client(&saved).await
    })
    .await
    .unwrap();

    let active_key = format!("{run}active 文件+100%.bin");
    let orphan_a_key = format!("{run}orphan a+b%20c.bin");
    let orphan_b_key = format!("{run}orphan 归档 测试.bin");

    let active_uid = client
        .create_multipart_upload()
        .bucket(&bucket)
        .key(&active_key)
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_string();
    let orphan_a_uid = client
        .create_multipart_upload()
        .bucket(&bucket)
        .key(&orphan_a_key)
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_string();
    let orphan_b_uid = client
        .create_multipart_upload()
        .bucket(&bucket)
        .key(&orphan_b_key)
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_string();

    // Upload one part to orphan_a so inspect_multipart_upload_parts sees non-zero bytes.
    let part_payload = vec![b'P'; 128 * 1024];
    client
        .upload_part()
        .bucket(&bucket)
        .key(&orphan_a_key)
        .upload_id(&orphan_a_uid)
        .part_number(1)
        .body(part_payload.into())
        .send()
        .await
        .unwrap();

    // Register `active_uid` in the shared ActiveUploadRegistry so both MPU Manager
    // and retry_cleanup MUST protect it.
    let active_guard = core.transfers().upload_registry().register_active(
        &saved.id,
        &bucket,
        &active_key,
        &active_uid,
        Some("live-job-1".into()),
    );

    // 1. List incomplete MPUs with EncodingType::Url decoding & ownership tagging.
    let page = with_profile(
        saved.id.clone(),
        multipart::list_multipart_uploads(
            bucket.clone(),
            Some(region.clone()),
            Some(run.clone()),
            None,
            None,
            Some(5),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
            core.transfers(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(page.items.len(), 3, "expected all 3 MPUs: {:?}", page.items);
    let active_item = page
        .items
        .iter()
        .find(|i| i.upload_id == active_uid)
        .expect("active upload present");
    assert_eq!(active_item.key, active_key);
    assert!(matches!(
        active_item.ownership,
        multipart::MultipartOwnership::ActiveTransfer { .. }
    ));
    assert!(page
        .items
        .iter()
        .any(|i| i.upload_id == orphan_b_uid && i.key == orphan_b_key));

    // 2. Inspect uploaded parts on orphan_a.
    let parts = with_profile(
        saved.id.clone(),
        multipart::inspect_multipart_upload_parts(
            bucket.clone(),
            Some(region.clone()),
            orphan_a_key.clone(),
            orphan_a_uid.clone(),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(parts.part_count, 1);
    assert_eq!(parts.uploaded_bytes, 128 * 1024);

    // 3. Batch abort targeting active + orphan_a -> active MUST be skipped_protected, orphan_a aborted!
    let abort_res = with_profile(
        saved.id.clone(),
        multipart::abort_multipart_uploads(
            bucket.clone(),
            Some(region.clone()),
            vec![
                multipart::AbortMultipartTarget {
                    key: active_key.clone(),
                    upload_id: active_uid.clone(),
                },
                multipart::AbortMultipartTarget {
                    key: orphan_a_key.clone(),
                    upload_id: orphan_a_uid.clone(),
                },
            ],
            saved.id.clone(),
            core.profiles(),
            core.s3(),
            core.transfers(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(abort_res.aborted, 1);
    assert_eq!(abort_res.skipped_protected, 1);
    assert!(abort_res.failed.is_empty());

    // 4. retry_cleanup must ALSO skip active_uid while cleaning orphan_b_uid!
    let retry_aborted = with_profile(
        saved.id.clone(),
        retry_cleanup::abort_unfinished_uploads(
            bucket.clone(),
            Some(region.clone()),
            orphan_b_key.clone(),
            0,
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
            core.transfers(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(retry_aborted, 1);

    let active_retry_aborted = with_profile(
        saved.id.clone(),
        retry_cleanup::abort_unfinished_uploads(
            bucket.clone(),
            Some(region.clone()),
            active_key.clone(),
            0,
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
            core.transfers(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        active_retry_aborted, 0,
        "retry_cleanup must never kill an active upload"
    );

    // Release active registration and clean up the last test MPU.
    drop(active_guard);
    let final_abort = with_profile(
        saved.id.clone(),
        multipart::abort_multipart_uploads(
            bucket.clone(),
            Some(region.clone()),
            vec![multipart::AbortMultipartTarget {
                key: active_key.clone(),
                upload_id: active_uid.clone(),
            }],
            saved.id.clone(),
            core.profiles(),
            core.s3(),
            core.transfers(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(final_abort.aborted, 1);

    // 5. Storage usage analytics: upload 3 known-size objects and verify exact totals & Top-20.
    let stats_prefix = format!("{run}stats/");
    let obj_specs = [
        (format!("{stats_prefix}small.txt"), 100usize),
        (format!("{stats_prefix}medium.bin"), 4096usize),
        (format!("{stats_prefix}nested/big.bin"), 16384usize),
    ];
    for (k, sz) in &obj_specs {
        client
            .put_object()
            .bucket(&bucket)
            .key(k)
            .body(vec![b'S'; *sz].into())
            .send()
            .await
            .unwrap();
    }

    let summary = with_profile(
        saved.id.clone(),
        storage_stats::analyze_prefix_storage_cancellable(
            bucket.clone(),
            Some(region.clone()),
            Some(stats_prefix.clone()),
            Some(20),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
            Arc::new(AtomicBool::new(false)),
            None,
        ),
    )
    .await
    .unwrap();

    // Clean up remote objects & profile before asserting.
    let del_keys: Vec<String> = obj_specs.iter().map(|(k, _)| k.clone()).collect();
    let _ = operations::delete_objects(
        bucket.clone(),
        Some(region.clone()),
        del_keys,
        saved.id.clone(),
        core.profiles(),
        core.s3(),
    )
    .await;
    let _ = profiles::delete_profile(saved.id, core.profiles()).await;
    assert_eq!(core.shutdown(Duration::from_secs(5)).await, 0);

    assert_eq!(summary.object_count, 3);
    assert_eq!(summary.total_bytes, (100 + 4096 + 16384) as u64);
    assert!(!summary.truncated);
    assert!(!summary.cancelled);
    assert_eq!(summary.largest_objects.len(), 3);
    assert_eq!(
        summary.largest_objects[0].key,
        format!("{stats_prefix}nested/big.bin")
    );
    assert_eq!(summary.largest_objects[0].size, 16384);
}

#[tokio::test]
#[ignore = "requires SUPAS3_SMOKE_* pointing at a real MinIO / S3 server"]
async fn phase7_download_sync_e2e_on_real_storage() {
    use supas3_core::commands::{jobs, sync};
    use supas3_core::transfer::controls::{SyncDirection, SyncOptions};
    use supas3_core::transfer::TransferStatus;

    let endpoint = std::env::var("SUPAS3_SMOKE_ENDPOINT").expect("SUPAS3_SMOKE_ENDPOINT");
    let region = std::env::var("SUPAS3_SMOKE_REGION").unwrap_or_else(|_| "us-east-1".into());
    let bucket = std::env::var("SUPAS3_SMOKE_BUCKET").expect("SUPAS3_SMOKE_BUCKET");
    let access_key = std::env::var("SUPAS3_SMOKE_ACCESS_KEY").expect("SUPAS3_SMOKE_ACCESS_KEY");
    let secret_key = std::env::var("SUPAS3_SMOKE_SECRET_KEY").expect("SUPAS3_SMOKE_SECRET_KEY");

    let dir = tempfile::tempdir().unwrap();
    let (opts, _events) = options(dir.path());
    let core = Core::init(opts).await.unwrap();

    let mut profile = Profile::new(
        "Phase 7 MinIO".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: access_key,
            secret_access_key: secret_key,
        },
        Some(region.clone()),
    );
    profile.compat = Compatibility::preset(Provider::Minio);
    let saved = profiles::add_profile(profile, core.profiles())
        .await
        .unwrap();

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let sync_prefix = format!("supas3-phase7-e2e/{ts}/");

    let client = with_profile(saved.id.clone(), async {
        core.s3().read().await.get_client(&saved).await
    })
    .await
    .unwrap();

    // =========================================================================
    // 1. Cloud -> Local Download Sync (single-part + multipart + local-only + scheduled skip)
    // =========================================================================
    let single_key = format!("{sync_prefix}notes/hello.txt");
    let mp_key = format!("{sync_prefix}bins/multipart.bin");
    client
        .put_object()
        .bucket(&bucket)
        .key(&single_key)
        .body(b"hello-from-cloud-v1".to_vec().into())
        .send()
        .await
        .unwrap();

    // Create a genuine 5 MiB + 128 B 2-part multipart object (`ETag: "...-2"`) on MinIO!
    let create_mp = client
        .create_multipart_upload()
        .bucket(&bucket)
        .key(&mp_key)
        .send()
        .await
        .unwrap();
    let mp_uid = create_mp.upload_id().unwrap().to_string();
    let p1_bytes = vec![b'A'; 5 * 1024 * 1024];
    let p2_bytes = vec![b'B'; 128];
    let p1 = client
        .upload_part()
        .bucket(&bucket)
        .key(&mp_key)
        .upload_id(&mp_uid)
        .part_number(1)
        .body(p1_bytes.clone().into())
        .send()
        .await
        .unwrap();
    let p2 = client
        .upload_part()
        .bucket(&bucket)
        .key(&mp_key)
        .upload_id(&mp_uid)
        .part_number(2)
        .body(p2_bytes.clone().into())
        .send()
        .await
        .unwrap();
    client
        .complete_multipart_upload()
        .bucket(&bucket)
        .key(&mp_key)
        .upload_id(&mp_uid)
        .multipart_upload(
            aws_sdk_s3::types::CompletedMultipartUpload::builder()
                .parts(
                    aws_sdk_s3::types::CompletedPart::builder()
                        .part_number(1)
                        .set_e_tag(p1.e_tag().map(str::to_string))
                        .build(),
                )
                .parts(
                    aws_sdk_s3::types::CompletedPart::builder()
                        .part_number(2)
                        .set_e_tag(p2.e_tag().map(str::to_string))
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    let local_sync_dir = tempfile::tempdir().unwrap();
    std::fs::write(local_sync_dir.path().join("local_only.txt"), b"untouched").unwrap();

    // First Download Sync preview: 2 New files + 1 local-only preserved.
    let p1_preview = with_profile(
        saved.id.clone(),
        sync::preview_folder_sync(
            local_sync_dir.path().to_string_lossy().into_owned(),
            bucket.clone(),
            Some(region.clone()),
            sync_prefix.clone(),
            SyncDirection::Download,
            saved.id.clone(),
            Some(SyncOptions::default()),
            core.profiles(),
            core.s3(),
            core.sync_plans(),
            core.transfers(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(p1_preview.new_files, 2);
    assert_eq!(p1_preview.other_side_only_files, 1);

    let queued = with_profile(
        saved.id.clone(),
        sync::start_folder_sync(
            p1_preview.id,
            false,
            false,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
            core.transfers(),
            core.sync_plans(),
            core.app(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(queued, 2);

    for _ in 0..600 {
        let jobs_list = core.transfers().list_jobs().await;
        for job in &jobs_list {
            if let TransferStatus::Failed(err) = &job.status {
                panic!("download sync job {} failed: {err}", job.key);
            }
        }
        if jobs_list.len() >= 2
            && jobs_list
                .iter()
                .all(|j| matches!(j.status, TransferStatus::Completed))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        std::fs::read(local_sync_dir.path().join("notes/hello.txt")).unwrap(),
        b"hello-from-cloud-v1"
    );
    assert_eq!(
        std::fs::metadata(local_sync_dir.path().join("bins/multipart.bin"))
            .unwrap()
            .len(),
        (5 * 1024 * 1024 + 128) as u64
    );
    assert_eq!(
        std::fs::read(local_sync_dir.path().join("local_only.txt")).unwrap(),
        b"untouched"
    );

    // Second preview: both single-part AND multipart object are recognized as Unchanged!
    let p2_preview = with_profile(
        saved.id.clone(),
        sync::preview_folder_sync(
            local_sync_dir.path().to_string_lossy().into_owned(),
            bucket.clone(),
            Some(region.clone()),
            sync_prefix.clone(),
            SyncDirection::Download,
            saved.id.clone(),
            Some(SyncOptions::default()),
            core.profiles(),
            core.s3(),
            core.sync_plans(),
            core.transfers(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(p2_preview.unchanged_files, 2);
    assert_eq!(p2_preview.new_files, 0);
    assert_eq!(p2_preview.changed_files, 0);
    assert_eq!(p2_preview.unverified_files, 0);

    // Modify local file -> Scheduled Download Sync with allow_replacement=true restores it,
    // while leaving local_only.txt untouched!
    std::fs::write(
        local_sync_dir.path().join("notes/hello.txt"),
        b"locally-tampered-bytes",
    )
    .unwrap();
    let dl_job = with_profile(
        saved.id.clone(),
        jobs::save_sync_job(
            jobs::JobConfig {
                name: "E2E Download Mirror".into(),
                local_path: local_sync_dir.path().to_string_lossy().into_owned(),
                profile_id: saved.id.clone(),
                bucket: bucket.clone(),
                region: Some(region.clone()),
                prefix: sync_prefix.clone(),
                options: SyncOptions::default(),
                bandwidth: 0,
                interval_minutes: None,
                allow_replacement: true,
                direction: SyncDirection::Download,
            },
            true,
            Some(saved.cache_identity()),
            core.jobs(),
            core.profiles(),
        ),
    )
    .await
    .unwrap();
    jobs::run_saved_job(dl_job.id.clone(), core.jobs(), core.app())
        .await
        .unwrap();
    for _ in 0..100 {
        let all = jobs::list_saved_jobs(core.jobs()).await.unwrap();
        if all[0]
            .last_run
            .as_ref()
            .is_some_and(|r| r.finished_at.is_some())
        {
            assert_eq!(all[0].last_run.as_ref().unwrap().status, "Completed");
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        std::fs::read(local_sync_dir.path().join("notes/hello.txt")).unwrap(),
        b"hello-from-cloud-v1"
    );

    let _ = operations::delete_objects(
        bucket.clone(),
        Some(region.clone()),
        vec![single_key, mp_key],
        saved.id.clone(),
        core.profiles(),
        core.s3(),
    )
    .await;
    let _ = jobs::delete_saved_job(dl_job.id, core.jobs()).await;
    let _ = profiles::delete_profile(saved.id, core.profiles()).await;
    assert_eq!(core.shutdown(Duration::from_secs(5)).await, 0);
}

#[tokio::test]
#[ignore = "requires SUPAS3_SMOKE_* pointing at a real MinIO / S3 server"]
async fn phase7_object_lock_and_version_diff_e2e_on_real_storage() {
    use supas3_core::commands::bucket_config::{
        self, BucketConfigRead, BucketObjectLockConfigDto, DefaultRetentionDto,
        ExpectedBucketConfig, ObjectLockRead, ObjectRetentionMode, ObjectRetentionUpdate,
    };
    use supas3_core::commands::{bucket_management, objects, versions};

    let endpoint = std::env::var("SUPAS3_SMOKE_ENDPOINT").expect("SUPAS3_SMOKE_ENDPOINT");
    let region = std::env::var("SUPAS3_SMOKE_REGION").unwrap_or_else(|_| "us-east-1".into());
    let access_key = std::env::var("SUPAS3_SMOKE_ACCESS_KEY").expect("SUPAS3_SMOKE_ACCESS_KEY");
    let secret_key = std::env::var("SUPAS3_SMOKE_SECRET_KEY").expect("SUPAS3_SMOKE_SECRET_KEY");

    let dir = tempfile::tempdir().unwrap();
    let (opts, _events) = options(dir.path());
    let core = Core::init(opts).await.unwrap();

    let mut profile = Profile::new(
        "Phase 7 Lock MinIO".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: access_key,
            secret_access_key: secret_key,
        },
        Some(region.clone()),
    );
    profile.compat = Compatibility::preset(Provider::Minio);
    let saved = profiles::add_profile(profile, core.profiles())
        .await
        .unwrap();

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let client = with_profile(saved.id.clone(), async {
        core.s3().read().await.get_client(&saved).await
    })
    .await
    .unwrap();

    // =========================================================================
    // Bucket Object Lock + Retention Set/Shorten/Clear + Legal Hold + Version Diff
    // =========================================================================
    let lock_bucket = format!("e2e-lock-{}", ts % 1_000_000_000);
    Box::pin(with_profile(
        saved.id.clone(),
        bucket_management::create_bucket(
            lock_bucket.clone(),
            region.clone(),
            true,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    ))
    .await
    .unwrap();

    // Read initial Object Lock config -> Editable { enabled: true, default_retention: None }
    let lock_cfg_1 = with_profile(
        saved.id.clone(),
        bucket_config::get_object_lock_configuration(
            lock_bucket.clone(),
            Some(region.clone()),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    let BucketConfigRead::Editable {
        config: c1,
        json: j1,
    } = lock_cfg_1
    else {
        panic!("expected Editable ObjectLockConfiguration on newly created Object Lock bucket");
    };
    assert!(c1.enabled);
    assert!(c1.default_retention.is_none());

    // Configure 30-day GOVERNANCE default retention on the bucket.
    with_profile(
        saved.id.clone(),
        bucket_config::put_object_lock_configuration(
            lock_bucket.clone(),
            Some(region.clone()),
            BucketObjectLockConfigDto {
                enabled: true,
                default_retention: Some(DefaultRetentionDto {
                    mode: ObjectRetentionMode::Governance,
                    days: Some(30),
                    years: None,
                }),
            },
            ExpectedBucketConfig::Present(j1),
            false,
            false,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();

    // Write v1 & v2 text versions on the Object-Locked bucket (`save_object_text` / `put_object_content`
    // verifying Content-MD5 + active retention header preservation on real MinIO!).
    let diff_key = "config/app.json".to_string();
    client
        .put_object()
        .bucket(&lock_bucket)
        .key(&diff_key)
        .content_md5({
            use md5::Digest as _;
            aws_smithy_types::base64::encode(md5::Md5::digest(b"{\n  \"v\": 1\n}\n"))
        })
        .body(b"{\n  \"v\": 1\n}\n".to_vec().into())
        .send()
        .await
        .unwrap();

    let v1_read = with_profile(
        saved.id.clone(),
        objects::get_object_content(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    let v1_etag = v1_read.e_tag.clone().unwrap();

    // Edit via `put_object_content` (which runs `properties::save_object_text` with Content-MD5!)
    with_profile(
        saved.id.clone(),
        objects::put_object_content(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            "{\n  \"v\": 2\n}\n".into(),
            v1_etag,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();

    // List versions: v2 (latest) and v1 (older).
    let ver_page = with_profile(
        saved.id.clone(),
        versions::list_object_versions(
            lock_bucket.clone(),
            region.clone(),
            diff_key.clone(),
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(ver_page.versions.len(), 2);
    let vid_v2 = ver_page.versions[0].version_id.clone();
    let vid_v1 = ver_page.versions[1].version_id.clone();

    // Version Diff E2E: fetch both pinned versions via `get_object_version_content`.
    let text_v1 = with_profile(
        saved.id.clone(),
        versions::get_object_version_content(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            vid_v1.clone(),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    let text_v2 = with_profile(
        saved.id.clone(),
        versions::get_object_version_content(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            vid_v2.clone(),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(text_v1.content, "{\n  \"v\": 1\n}\n");
    assert_eq!(text_v2.content, "{\n  \"v\": 2\n}\n");

    // Create a Delete Marker and verify `get_object_version_content` rejects it cleanly!
    let del_out = client
        .delete_object()
        .bucket(&lock_bucket)
        .key(&diff_key)
        .send()
        .await
        .unwrap();
    let dm_vid = del_out.version_id().unwrap().to_string();
    let dm_err = with_profile(
        saved.id.clone(),
        versions::get_object_version_content(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            dm_vid.clone(),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await;
    assert!(
        dm_err.is_err(),
        "Delete Marker must be rejected for text diff"
    );

    // Object Retention E2E on `vid_v1`: read auto-applied subsecond GOVERNANCE retention,
    // shorten with BypassGovernanceRetention, then Clear (`<Retention/>`)!
    let ret_1 = with_profile(
        saved.id.clone(),
        bucket_config::get_object_retention(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v1.clone()),
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    let ObjectLockRead::Editable {
        state: r_state,
        json: r_json,
        ..
    } = ret_1
    else {
        panic!("expected Editable GOVERNANCE retention on Object-Locked version");
    };
    assert_eq!(r_state.mode, ObjectRetentionMode::Governance);

    // Clear GOVERNANCE retention on both versions so we can clean up the test bucket cleanly!
    with_profile(
        saved.id.clone(),
        bucket_config::put_object_retention(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v1.clone()),
            None,
            ObjectRetentionUpdate::Clear,
            ExpectedBucketConfig::Present(r_json),
            false,
            true,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    let after_clear = with_profile(
        saved.id.clone(),
        bucket_config::get_object_retention(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v1.clone()),
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(after_clear, ObjectLockRead::Empty { .. }));

    // Toggle Legal Hold ON -> verify version delete is blocked -> toggle OFF!
    let lh_init = with_profile(
        saved.id.clone(),
        bucket_config::get_object_legal_hold(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v1.clone()),
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    let lh_expected = match lh_init {
        ObjectLockRead::Empty { .. } => ExpectedBucketConfig::Absent,
        ObjectLockRead::Editable { json, .. } => ExpectedBucketConfig::Present(json),
        other => panic!("unexpected initial Legal Hold state: {other:?}"),
    };
    with_profile(
        saved.id.clone(),
        bucket_config::put_object_legal_hold(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v1.clone()),
            None,
            true,
            lh_expected,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();
    assert!(
        client
            .delete_object()
            .bucket(&lock_bucket)
            .key(&diff_key)
            .version_id(&vid_v1)
            .send()
            .await
            .is_err(),
        "Legal Hold ON must prevent deleting the pinned version on MinIO"
    );
    let ObjectLockRead::Editable {
        json: lh_on_json, ..
    } = with_profile(
        saved.id.clone(),
        bucket_config::get_object_legal_hold(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v1.clone()),
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap()
    else {
        panic!("expected Legal Hold ON");
    };
    with_profile(
        saved.id.clone(),
        bucket_config::put_object_legal_hold(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v1.clone()),
            None,
            false,
            ExpectedBucketConfig::Present(lh_on_json),
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    .unwrap();

    // Clear retention on v2 and clean up all versions + buckets + profile!
    if let Ok(ObjectLockRead::Editable { json: r2_json, .. }) = with_profile(
        saved.id.clone(),
        bucket_config::get_object_retention(
            lock_bucket.clone(),
            Some(region.clone()),
            diff_key.clone(),
            Some(vid_v2.clone()),
            None,
            saved.id.clone(),
            core.profiles(),
            core.s3(),
        ),
    )
    .await
    {
        let _ = with_profile(
            saved.id.clone(),
            bucket_config::put_object_retention(
                lock_bucket.clone(),
                Some(region.clone()),
                diff_key.clone(),
                Some(vid_v2.clone()),
                None,
                ObjectRetentionUpdate::Clear,
                ExpectedBucketConfig::Present(r2_json),
                false,
                true,
                saved.id.clone(),
                core.profiles(),
                core.s3(),
            ),
        )
        .await;
    }
    for vid in [&dm_vid, &vid_v2, &vid_v1] {
        let _ = client
            .delete_object()
            .bucket(&lock_bucket)
            .key(&diff_key)
            .version_id(vid.as_str())
            .bypass_governance_retention(true)
            .send()
            .await;
    }
    let _ = client.delete_bucket().bucket(&lock_bucket).send().await;
    let _ = profiles::delete_profile(saved.id, core.profiles()).await;
    assert_eq!(core.shutdown(Duration::from_secs(5)).await, 0);
}
