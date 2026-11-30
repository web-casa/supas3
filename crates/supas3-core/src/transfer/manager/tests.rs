#[tokio::test]
#[ignore = "requires a disposable MinIO endpoint"]
async fn bandwidth_real_endpoint_upload_download_and_multipart_cancellation() {
    let profile = Profile::new(
        "controls-test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: std::env::var("SUPAS3_CONTROLS_TEST_ENDPOINT")
                .expect("disposable endpoint required"),
            access_key_id: "versiontest".into(),
            secret_access_key: "version-test-only".into(),
        },
        Some("us-east-1".into()),
    );
    let sdk = crate::s3::client::load_sdk_config(&profile, None)
        .await
        .unwrap();
    let client = crate::s3::client::client_from_sdk_config(&sdk, &profile);
    let bucket = format!("supas3-controls-test-{}", uuid::Uuid::new_v4().simple());
    client.create_bucket().bucket(&bucket).send().await.unwrap();
    for (size, rate) in [
        (0u64, 65536),
        (256 * 1024, 65536),
        (129 * 1024 * 1024, 16 * 1024 * 1024),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source");
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();
        let manager = TransferManager::new();
        let mut job = TransferJob::new(
            TransferType::Upload,
            profile.id.clone(),
            bucket.clone(),
            Some("us-east-1".into()),
            format!("file-{size}"),
            path,
            size,
        );
        job.status = TransferStatus::InProgress;
        job.bandwidth_limit = Some(rate);
        manager.add_job(job.clone()).await;
        let start = std::time::Instant::now();
        manager
            .upload_file(&client, &job, "application/octet-stream")
            .await
            .unwrap();
        assert!(start.elapsed().as_secs_f64() >= size as f64 / rate as f64);
        let target = root.path().join("download");
        let mut download = TransferJob::new(
            TransferType::Download,
            profile.id.clone(),
            bucket.clone(),
            Some("us-east-1".into()),
            job.key.clone(),
            target.clone(),
            size,
        );
        download.status = TransferStatus::InProgress;
        download.bandwidth_limit = Some(rate);
        download.download_destination = Some(Arc::new(
            crate::transfer::download::DownloadDestination::from_path(&target, false).unwrap(),
        ));
        manager.add_job(download.clone()).await;
        let start = std::time::Instant::now();
        manager
            .execute_job(
                &download,
                Arc::new(tokio::sync::RwLock::new(crate::s3::S3ClientManager::new())),
                &profile,
            )
            .await
            .unwrap();
        assert!(start.elapsed().as_secs_f64() >= size as f64 / rate as f64);
        let content = std::fs::read(&target).unwrap();
        assert_eq!(content.len() as u64, size);
        assert!(content.iter().all(|byte| *byte == 0));
        client
            .delete_object()
            .bucket(&bucket)
            .key(&job.key)
            .send()
            .await
            .unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("cancel-source");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(129 * 1024 * 1024)
        .unwrap();
    let manager = TransferManager::new();
    let mut job = TransferJob::new(
        TransferType::Upload,
        profile.id.clone(),
        bucket.clone(),
        None,
        "cancelled".into(),
        path,
        129 * 1024 * 1024,
    );
    job.status = TransferStatus::InProgress;
    job.bandwidth_limit = Some(65536);
    manager.add_job(job.clone()).await;
    let upload = manager.upload_file(&client, &job, "application/octet-stream");
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        manager.cancel_job(&job.id).await;
    };
    let (result, _) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(upload, cancel)
    })
    .await
    .expect("cancel must not wait for the throttled multipart part");
    assert!(result.is_err());
    assert!(client
        .list_multipart_uploads()
        .bucket(&bucket)
        .send()
        .await
        .unwrap()
        .uploads()
        .is_empty());
    assert!(client
        .list_objects_v2()
        .bucket(&bucket)
        .send()
        .await
        .unwrap()
        .contents()
        .is_empty());
    client.delete_bucket().bucket(&bucket).send().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn bandwidth_is_captured_per_job_and_retained_on_retry() {
    let manager = TransferManager::new();
    manager.set_bandwidth_limit(65536).unwrap();
    let job = test_job(TransferStatus::Failed("network".into()));
    manager.add_job(job.clone()).await;
    manager.set_bandwidth_limit(0).unwrap();
    let id = manager.retry_job(&job.id).await.unwrap();
    let mut retry = manager.get_job(&id).await.unwrap();
    assert_eq!(retry.bandwidth_limit, Some(65536));
    retry.status = TransferStatus::InProgress;
    manager.add_job(retry.clone()).await;
    let start = tokio::time::Instant::now();
    manager.pace_download(&retry, 16384).await.unwrap();
    assert!(start.elapsed() >= Duration::from_millis(250));
    manager.cancel_job(&id).await;
    assert!(manager.pace_download(&retry, 16384).await.is_err());
    assert!(manager.set_bandwidth_limit(1).is_err());
    assert!(super::upload_timeout_for(128 * 1024 * 1024, 65536) > Duration::from_secs(2048));
}
#[tokio::test]
#[ignore = "requires a disposable versioned S3-compatible endpoint"]
async fn version_restore_real_endpoint_preserves_history_and_rejects_stale_guards() {
    use aws_sdk_s3::{
        primitives::ByteStream,
        types::{BucketVersioningStatus, VersioningConfiguration},
    };
    let profile = Profile::new(
        "version-test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: std::env::var("SUPAS3_VERSION_TEST_ENDPOINT")
                .expect("disposable endpoint required"),
            access_key_id: "versiontest".into(),
            secret_access_key: "version-test-only".into(),
        },
        Some("us-east-1".into()),
    );
    let sdk = crate::s3::client::load_sdk_config(&profile, None)
        .await
        .unwrap();
    let client = crate::s3::client::client_from_sdk_config(&sdk, &profile);
    let bucket = format!("supas3-version-test-{}", uuid::Uuid::new_v4().simple());
    client.create_bucket().bucket(&bucket).send().await.unwrap();
    client
        .put_bucket_versioning()
        .bucket(&bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .unwrap();
    for size in [0u64, 5, 129 * 1024 * 1024] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("old");
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();
        let key = format!("nested/{size}");
        let old = client
            .put_object()
            .bucket(&bucket)
            .key(&key)
            .content_type("application/x-version-test")
            .metadata("owner", "old")
            .body(ByteStream::from_path(&path).await.unwrap())
            .send()
            .await
            .unwrap()
            .version_id()
            .unwrap()
            .to_owned();
        let mut current = client
            .put_object()
            .bucket(&bucket)
            .key(&key)
            .tagging("keep=current")
            .body(ByteStream::from_static(b"current"))
            .send()
            .await
            .unwrap()
            .version_id()
            .unwrap()
            .to_owned();
        for deleted in [false, true] {
            if deleted {
                current = client
                    .delete_object()
                    .bucket(&bucket)
                    .key(&key)
                    .send()
                    .await
                    .unwrap()
                    .version_id()
                    .unwrap()
                    .to_owned();
            }
            let (guard, etag, length) = crate::commands::versions::prepare_restore(
                &client, &bucket, &key, &old, &current, true,
            )
            .await
            .unwrap();
            assert_eq!(guard.deleted, deleted);
            let manager = TransferManager::new();
            let mut job = remote_job();
            job.bucket = bucket.clone();
            job.key = key.clone();
            job.total_bytes = length * 2;
            job.restore_guard = Some(guard);
            let source = job.remote_source.as_mut().unwrap();
            source.bucket = bucket.clone();
            source.key = key.clone();
            source.etag = etag;
            source.size = length;
            source.version_id = Some(old.clone());
            manager.add_job(job.clone()).await;
            manager
                .execute_remote_copy(&client, &client, &job)
                .await
                .unwrap();
            let mut restored = client
                .get_object()
                .bucket(&bucket)
                .key(&key)
                .send()
                .await
                .unwrap();
            assert_ne!(restored.version_id(), Some(current.as_str()));
            assert_eq!(restored.content_length(), Some(size as i64));
            assert_eq!(restored.content_type(), Some("application/x-version-test"));
            assert_eq!(restored.metadata().unwrap().get("owner").unwrap(), "old");
            let mut received = 0u64;
            while let Some(chunk) = restored.body.try_next().await.unwrap() {
                received += chunk.len() as u64;
                assert!(chunk.iter().all(|b| *b == 0));
            }
            assert_eq!(received, size);
            if !deleted {
                let tags = client
                    .get_object_tagging()
                    .bucket(&bucket)
                    .key(&key)
                    .send()
                    .await
                    .unwrap();
                assert!(tags
                    .tag_set()
                    .iter()
                    .any(|t| t.key() == "keep" && t.value() == "current"));
            }
            assert!(manager
                .execute_remote_copy(&client, &client, &job)
                .await
                .is_err());
            let history = client
                .list_object_versions()
                .bucket(&bucket)
                .prefix(&key)
                .send()
                .await
                .unwrap();
            assert!(history
                .versions()
                .iter()
                .any(|v| v.version_id() == Some(old.as_str())));
            if deleted {
                assert!(history
                    .delete_markers()
                    .iter()
                    .any(|v| v.version_id() == Some(current.as_str())));
            } else {
                assert!(history
                    .versions()
                    .iter()
                    .any(|v| v.version_id() == Some(current.as_str())));
            }
            assert!(client
                .list_multipart_uploads()
                .bucket(&bucket)
                .send()
                .await
                .unwrap()
                .uploads()
                .is_empty());
        }
    }
    let history = client
        .list_object_versions()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    for (key, id) in history
        .versions()
        .iter()
        .map(|v| (v.key().unwrap(), v.version_id().unwrap()))
        .chain(
            history
                .delete_markers()
                .iter()
                .map(|v| (v.key().unwrap(), v.version_id().unwrap())),
        )
    {
        client
            .delete_object()
            .bucket(&bucket)
            .key(key)
            .version_id(id)
            .send()
            .await
            .unwrap();
    }
    client.delete_bucket().bucket(&bucket).send().await.unwrap();
}

#[tokio::test]
#[ignore = "requires two disposable S3-compatible endpoints"]
async fn cross_profile_real_endpoints_round_trip_and_conflicts() {
    use aws_sdk_s3::primitives::ByteStream;
    let source_endpoint =
        std::env::var("SUPAS3_COPY_SOURCE_ENDPOINT").expect("source endpoint required");
    let destination_endpoint =
        std::env::var("SUPAS3_COPY_DESTINATION_ENDPOINT").expect("destination endpoint required");
    let mut clients = Vec::new();
    for (endpoint, user, secret) in [
        (source_endpoint, "copysource", "copy-source-test-only"),
        (
            destination_endpoint,
            "copydestination",
            "copy-destination-test-only",
        ),
    ] {
        let profile = Profile::new(
            "copy-test".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint,
                access_key_id: user.into(),
                secret_access_key: secret.into(),
            },
            Some("us-east-1".into()),
        );
        let sdk = crate::s3::client::load_sdk_config(&profile, None)
            .await
            .unwrap();
        clients.push(crate::s3::client::client_from_sdk_config(&sdk, &profile));
    }
    let source = &clients[0];
    let destination = &clients[1];
    let bucket = format!("supas3-copy-test-{}", uuid::Uuid::new_v4().simple());
    for client in &clients {
        client.create_bucket().bucket(&bucket).send().await.unwrap();
    }
    for size in [0u64, 5, 129 * 1024 * 1024] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source");
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();
        let key = format!("nested/{size}");
        source
            .put_object()
            .bucket(&bucket)
            .key(&key)
            .content_type("application/x-copy-test")
            .metadata("owner", "original")
            .body(ByteStream::from_path(&path).await.unwrap())
            .send()
            .await
            .unwrap();
        let head = source
            .head_object()
            .bucket(&bucket)
            .key(&key)
            .send()
            .await
            .unwrap();
        let (etag, length) = crate::transfer::remote::validate_head(&head).unwrap();
        let manager = TransferManager::new();
        let mut job = remote_job();
        job.bucket = bucket.clone();
        job.key = key.clone();
        job.total_bytes = length * 2;
        let remote = job.remote_source.as_mut().unwrap();
        remote.bucket = bucket.clone();
        remote.key = key.clone();
        remote.etag = etag.clone();
        remote.size = length;
        manager.add_job(job.clone()).await;
        let (temporary, attributes) = crate::transfer::remote::stage(
            source,
            job.remote_source.as_ref().unwrap(),
            &job,
            &manager,
        )
        .await
        .unwrap();
        job.local_path = temporary.path().to_string_lossy().into_owned();
        manager
            .upload_prepared(
                destination,
                &job,
                "application/octet-stream",
                Some(&attributes),
            )
            .await
            .unwrap();
        let copied = destination
            .head_object()
            .bucket(&bucket)
            .key(&key)
            .send()
            .await
            .unwrap();
        assert_eq!(copied.content_length(), Some(size as i64));
        assert_eq!(copied.content_type(), Some("application/x-copy-test"));
        assert_eq!(copied.metadata().unwrap().get("owner").unwrap(), "original");
        // A concurrent/existing destination is never overwritten, including multipart.
        assert!(manager
            .upload_prepared(
                destination,
                &job,
                "application/octet-stream",
                Some(&attributes)
            )
            .await
            .is_err());
        assert!(destination
            .list_multipart_uploads()
            .bucket(&bucket)
            .send()
            .await
            .unwrap()
            .uploads()
            .is_empty());
        assert_eq!(
            destination
                .head_object()
                .bucket(&bucket)
                .key(&key)
                .send()
                .await
                .unwrap()
                .e_tag(),
            copied.e_tag()
        );
        source
            .put_object()
            .bucket(&bucket)
            .key(&key)
            .body(ByteStream::from_static(b"changed"))
            .send()
            .await
            .unwrap();
        assert!(crate::transfer::remote::stage(
            source,
            job.remote_source.as_ref().unwrap(),
            &job,
            &manager
        )
        .await
        .is_err());
        for client in &clients {
            client
                .delete_object()
                .bucket(&bucket)
                .key(&key)
                .send()
                .await
                .unwrap();
        }
    }
    for client in &clients {
        client.delete_bucket().bucket(&bucket).send().await.unwrap();
    }
}
fn remote_job() -> crate::transfer::TransferJob {
    let mut job = test_job(crate::transfer::TransferStatus::InProgress);
    job.total_bytes = 10;
    job.remote_source = Some(crate::transfer::remote::RemoteSource {
        profile_id: "source".into(),
        profile_identity: "source:1".into(),
        destination_identity: "destination:1".into(),
        bucket: "source-bucket".into(),
        region: "us-east-1".into(),
        key: "file".into(),
        etag: "\"source-etag\"".into(),
        version_id: None,
        size: 5,
        current_session: true,
    });
    job
}

#[tokio::test]
async fn cross_profile_staging_and_upload_use_independent_clients_and_portable_metadata() {
    use crate::commands::test_s3::{response, scripted_client};
    let (source, source_server) = scripted_client(vec![response(200, "ETag: \"source-etag\"\r\nContent-Type: text/plain\r\nCache-Control: max-age=60\r\nx-amz-meta-owner: test\r\nx-amz-server-side-encryption: AES256\r\n", "hello")]).await;
    let (destination, destination_server) =
        scripted_client(vec![response(200, "ETag: \"new\"\r\n", "")]).await;
    let manager = TransferManager::new();
    let mut job = remote_job();
    manager.add_job(job.clone()).await;
    let (temporary, attributes) = crate::transfer::remote::stage(
        &source,
        job.remote_source.as_ref().unwrap(),
        &job,
        &manager,
    )
    .await
    .unwrap();
    let path = temporary.path().to_owned();
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
    assert_eq!(job.progress.lock().unwrap().position, 5);
    job.local_path = path.to_string_lossy().into_owned();
    manager
        .upload_prepared(
            &destination,
            &job,
            "application/octet-stream",
            Some(&attributes),
        )
        .await
        .unwrap();
    assert_eq!(job.progress.lock().unwrap().position, 10);
    let reads = source_server.await.unwrap();
    assert!(reads[0].starts_with("GET /source-bucket/file"));
    assert!(reads[0].contains("if-match: \"source-etag\""));
    let writes = destination_server.await.unwrap();
    assert!(writes[0].starts_with("PUT "));
    for header in [
        "if-none-match: *",
        "content-type: text/plain",
        "cache-control: max-age=60",
        "x-amz-meta-owner: test",
    ] {
        assert!(writes[0].contains(header), "{header}");
    }
    assert!(!writes[0].contains("x-amz-server-side-encryption"));
    assert!(!writes[0].contains("x-amz-acl"));
    drop(temporary);
    assert!(!path.exists());
}

#[tokio::test]
async fn restore_download_requires_the_selected_version_even_with_matching_etag() {
    use crate::commands::test_s3::{response, scripted_client};
    for returned in ["old+version", "different-version"] {
        let (client, server) = scripted_client(vec![response(
            200,
            &format!("ETag: \"source-etag\"\r\nx-amz-version-id: {returned}\r\n"),
            "hello",
        )])
        .await;
        let manager = TransferManager::new();
        let mut job = remote_job();
        job.remote_source.as_mut().unwrap().version_id = Some("old+version".into());
        manager.add_job(job.clone()).await;
        let result = crate::transfer::remote::stage(
            &client,
            job.remote_source.as_ref().unwrap(),
            &job,
            &manager,
        )
        .await;
        assert_eq!(result.is_ok(), returned == "old+version");
        let requests = server.await.unwrap();
        assert!(requests[0].contains("versionId=old%2Bversion"));
        assert!(requests[0].contains("if-match: \"source-etag\""));
    }
}

#[tokio::test]
async fn cross_profile_source_changes_and_cancellation_prevent_staging() {
    use crate::commands::test_s3::{response, scripted_client};
    for (status, headers, content, cancelled) in [
        (
            412,
            "",
            "<Error><Code>PreconditionFailed</Code></Error>",
            false,
        ),
        (200, "ETag: \"changed\"\r\n", "hello", false),
        (200, "ETag: \"source-etag\"\r\n", "short", true),
        (200, "ETag: \"source-etag\"\r\n", "too long", false),
    ] {
        let responses = if cancelled {
            Vec::new()
        } else {
            vec![response(status, headers, content)]
        };
        let (source, server) = scripted_client(responses).await;
        let manager = TransferManager::new();
        let mut job = remote_job();
        if cancelled {
            job.status = crate::transfer::TransferStatus::Cancelled;
        }
        manager.add_job(job.clone()).await;
        assert!(crate::transfer::remote::stage(
            &source,
            job.remote_source.as_ref().unwrap(),
            &job,
            &manager
        )
        .await
        .is_err());
        assert_eq!(server.await.unwrap().len(), usize::from(!cancelled));
    }
}

#[tokio::test]
async fn cross_profile_retry_retains_source_and_recovered_jobs_require_fresh_copy() {
    let manager = TransferManager::new();
    let mut job = remote_job();
    job.status = crate::transfer::TransferStatus::Failed("network".into());
    job.remote_source.as_mut().unwrap().version_id = Some("older-version".into());
    job.restore_guard = Some(crate::s3::versions::RestoreGuard {
        current_version: "confirmed-current".into(),
        current_etag: Some("\"current\"".into()),
        deleted: false,
    });
    manager.add_job(job.clone()).await;
    let id = manager.retry_job(&job.id).await.unwrap();
    let retry = manager.get_job(&id).await.unwrap();
    assert_eq!(
        retry.remote_source.as_ref().unwrap().version_id.as_deref(),
        Some("older-version")
    );
    assert_eq!(
        retry.restore_guard.as_ref().unwrap().current_version,
        "confirmed-current"
    );
    assert_eq!(retry.destination_etag(), Some("\"current\""));
    assert_eq!(
        retry.remote_source.as_ref().unwrap().etag,
        "\"source-etag\""
    );
    assert_eq!(retry.total_bytes, 10);
    let recovered: crate::transfer::TransferJob =
        serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
    assert!(!recovered.remote_source.as_ref().unwrap().current_session);
    manager.add_job(recovered.clone()).await;
    assert!(manager.retry_job(&recovered.id).await.is_none());
}

#[tokio::test]
async fn sync_retry_retains_snapshot_and_conditional_write_guards() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), b"hello").unwrap();
    let mut job = test_job(crate::transfer::TransferStatus::Failed("network".into()));
    let mut source = crate::transfer::sync::scan(root.path(), "")
        .unwrap()
        .remove(0)
        .source;
    source.expected_etag = Some("original".into());
    job.sync_source = Some(source);
    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    let id = manager.retry_job(&job.id).await.unwrap();
    let retry = manager.get_job(&id).await.unwrap().sync_source.unwrap();
    assert_eq!(retry.expected_etag.as_deref(), Some("original"));
    assert_eq!(retry.sha256, job.sync_source.unwrap().sha256);
}
use super::{Client, RwLock, S3ClientManager, TransferManager};

#[tokio::test]
async fn interrupted_jobs_are_recovered_without_restarting_writes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("transfers.json");
    let manager = TransferManager::new();
    manager.configure_journal(path.clone()).await.unwrap();
    let job = TransferJob::new(
        TransferType::Upload,
        "profile".into(),
        "bucket".into(),
        None,
        "key".into(),
        "/unused".into(),
        10,
    );
    let id = job.id.clone();
    manager.add_job(job).await;
    let restarted = TransferManager::new();
    restarted.configure_journal(path).await.unwrap();
    assert!(matches!(
        restarted.get_job(&id).await.unwrap().status,
        TransferStatus::Failed(_)
    ));
    assert!(restarted.queue.lock().await.is_empty());
}

#[tokio::test]
async fn corrupt_recovery_journal_is_preserved_without_blocking_startup() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("transfers.json");
    std::fs::write(&path, "broken").unwrap();
    let manager = TransferManager::new();
    manager.configure_journal(path).await.unwrap();
    assert!(manager.list_jobs().await.is_empty());
    let backup = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("transfers.invalid-")
        })
        .unwrap();
    assert_eq!(std::fs::read_to_string(backup).unwrap(), "broken");
}

#[tokio::test]
async fn a_journal_that_stops_saving_later_is_reported() {
    let root = tempfile::tempdir().unwrap();
    let manager = TransferManager::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_seen = seen.clone();
    manager
        .set_app_handle(crate::host::AppHandle::new(Arc::new(move |event| {
            sink_seen.lock().unwrap().push(event)
        })))
        .await;
    let journal = root.path().join("transfers.json");
    *manager.journal.lock().await = Some(journal.clone());
    let job = test_job(TransferStatus::Completed);
    manager.try_add_jobs(vec![job.clone()]).await.unwrap();
    // The journal cannot be replaced any more: a folder in its place.
    std::fs::remove_file(&journal).unwrap();
    std::fs::create_dir(&journal).unwrap();
    std::fs::write(journal.join("blocker"), b"x").unwrap();
    assert!(manager.remove_job(&job.id).await);
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|event| event.name == "transfer-journal-error"),
        "{:?}",
        seen.iter().map(|event| &event.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn failed_journal_commit_never_enqueues_work() {
    let root = tempfile::tempdir().unwrap();
    let blocker = root.path().join("not-a-directory");
    std::fs::write(&blocker, b"file").unwrap();
    let manager = TransferManager::new();
    *manager.journal.lock().await = Some(blocker.join("transfers.json"));
    let job = test_job(TransferStatus::Pending);
    manager.add_jobs(vec![job.clone()]).await;
    assert!(manager.queue.lock().await.is_empty());
    assert!(matches!(
        manager.get_job(&job.id).await.unwrap().status,
        TransferStatus::Failed(_)
    ));
}
use crate::credentials::{CredentialType, Profile};
use crate::transfer::{TransferJob, TransferStatus, TransferType};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn upload_timeouts_cover_small_and_large_payloads_without_overflow() {
    assert_eq!(super::transfer_timeout_for(0), Duration::from_secs(60));
    assert_eq!(
        super::transfer_timeout_for(10 * 1024 * 1024),
        Duration::from_secs(103)
    );
    assert_eq!(
        super::transfer_timeout_for(u64::MAX),
        Duration::from_secs(1800)
    );
}

#[tokio::test]
async fn sync_replacement_is_conditional_and_preserves_attributes() {
    use crate::commands::test_s3::{response, scripted_client};
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file.txt"), b"hello").unwrap();
    let mut source = crate::transfer::sync::scan(root.path(), "")
        .unwrap()
        .remove(0)
        .source;
    source.expected_etag = Some("\"old\"".into());
    let mut job = TransferJob::new(
        TransferType::Upload,
        "p".into(),
        "bucket".into(),
        None,
        "file.txt".into(),
        root.path().join("file.txt"),
        5,
    );
    job.sync_source = Some(source);
    let acl = "<AccessControlPolicy><Owner><ID>owner</ID></Owner><AccessControlList><Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant></AccessControlList></AccessControlPolicy>";
    let tags = "<Tagging><TagSet><Tag><Key>team</Key><Value>docs</Value></Tag></TagSet></Tagging>";
    for (status, disabled_acl) in [(200, false), (412, false), (200, true)] {
        let mut responses = vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nETag: \"old\"\r\nContent-Type: text/plain\r\nCache-Control: max-age=60\r\nx-amz-meta-owner: original\r\nConnection: close\r\n\r\n".into(),
            response(200,"",acl), response(200,"",tags), response(status,"", if status == 412 { "<Error><Code>PreconditionFailed</Code></Error>" } else { "" })
        ];
        if disabled_acl {
            responses.insert(
                3,
                response(
                    400,
                    "",
                    "<Error><Code>AccessControlListNotSupported</Code></Error>",
                ),
            );
        }
        let (client, server) = scripted_client(responses).await;
        let manager = TransferManager::new();
        assert_eq!(
            manager
                .upload_file(&client, &job, "application/octet-stream")
                .await
                .is_ok(),
            status == 200
        );
        let requests = server.await.unwrap();
        let put = requests.last().unwrap().to_lowercase();
        assert!(put.starts_with("put "));
        assert!(put.contains("if-match: \"old\""));
        assert!(!put.contains("if-none-match"));
        for header in [
            "content-type: text/plain",
            "cache-control: max-age=60",
            "x-amz-meta-owner: original",
            "x-amz-tagging: team=docs",
        ] {
            assert!(put.contains(header), "missing {header}");
        }
        assert_eq!(
            put.contains("x-amz-grant-full-control: id=\"owner\""),
            !disabled_acl
        );
        // AWS SDK may wrap the payload with aws-chunked checksum trailers.
        assert!(put.contains("hello"));
    }
}

#[tokio::test]
async fn ordinary_upload_remains_create_only_and_changed_sync_source_never_writes() {
    use crate::commands::test_s3::{response, scripted_client};
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), b"hello").unwrap();
    let mut job = TransferJob::new(
        TransferType::Upload,
        "p".into(),
        "bucket".into(),
        None,
        "file".into(),
        root.path().join("file"),
        5,
    );
    let (client, server) = scripted_client(vec![response(200, "", "")]).await;
    TransferManager::new()
        .upload_file(&client, &job, "text/plain")
        .await
        .unwrap();
    assert!(server.await.unwrap()[0]
        .to_lowercase()
        .contains("if-none-match: *"));
    job.sync_source = Some(
        crate::transfer::sync::scan(root.path(), "")
            .unwrap()
            .remove(0)
            .source,
    );
    std::fs::write(root.path().join("file"), b"changed").unwrap();
    assert!(TransferManager::new()
        .upload_file(&client, &job, "text/plain")
        .await
        .unwrap_err()
        .to_string()
        .contains("changed since preview"));
}

#[tokio::test]
async fn multipart_sync_conflict_aborts_without_unconditional_completion() {
    use crate::commands::test_s3::{response, scripted_client};
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), b"hello").unwrap();
    let mut source = crate::transfer::sync::scan(root.path(), "")
        .unwrap()
        .remove(0)
        .source;
    source.expected_etag = Some("\"old\"".into());
    let mut job = TransferJob::new(
        TransferType::Upload,
        "p".into(),
        "bucket".into(),
        None,
        "file".into(),
        root.path().join("file"),
        5,
    );
    job.sync_source = Some(source);
    job.status = TransferStatus::InProgress;
    let (client,server) = scripted_client(vec![
        response(200,"","<InitiateMultipartUploadResult><UploadId>id</UploadId></InitiateMultipartUploadResult>"),
        response(200,"ETag: \"part\"\r\n",""),
        response(412,"","<Error><Code>PreconditionFailed</Code></Error>"),
        response(204,"","")
    ]).await;
    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    assert!(manager
        .multipart_upload_file(&client, &job, "text/plain", 5, None, None)
        .await
        .is_err());
    let requests = server.await.unwrap();
    assert!(requests[2].to_lowercase().contains("if-match: \"old\""));
    assert!(!requests[2].to_lowercase().contains("if-none-match"));
    assert!(requests[3].starts_with("DELETE ") && requests[3].contains("uploadId=id"));
}

#[tokio::test]
async fn multipart_restore_rechecks_versioning_and_aborts_before_completion() {
    use crate::commands::test_s3::{response, scripted_client};
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file"), b"hello").unwrap();
    let mut job = remote_job();
    job.local_path = root.path().join("file").to_string_lossy().into_owned();
    job.restore_guard = Some(crate::s3::versions::RestoreGuard {
        current_version: "confirmed-current".into(),
        current_etag: Some("\"current\"".into()),
        deleted: false,
    });
    let (client, server) = scripted_client(vec![
        response(200, "", "<InitiateMultipartUploadResult><UploadId>id</UploadId></InitiateMultipartUploadResult>"),
        response(200, "ETag: \"part\"\r\n", ""),
        response(200, "", "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>"),
        response(204, "", ""),
    ]).await;
    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    assert!(manager
        .multipart_upload_file(&client, &job, "text/plain", 5, None, None)
        .await
        .is_err());
    let requests = server.await.unwrap();
    assert!(requests[2].starts_with("GET ") && requests[2].contains("versioning"));
    assert!(requests[3].starts_with("DELETE ") && requests[3].contains("uploadId=id"));
}

#[tokio::test]
async fn stalled_download_releases_its_partial_file() {
    let (endpoint, received, server) = crate::commands::test_s3::stalled_endpoint(
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndo",
    )
    .await;
    let profile = Profile::new(
        "test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: "TEST".into(),
            secret_access_key: "test-secret".into(),
        },
        Some("us-east-1".into()),
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("result.txt");
    let mut job = test_job(TransferStatus::InProgress);
    job.profile_id = profile.id.clone();
    job.local_path = path.to_string_lossy().into_owned();
    job.download_destination = Some(Arc::new(
        crate::transfer::download::DownloadDestination::from_path(&path, false).unwrap(),
    ));
    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    let task = tokio::spawn(async move {
        manager
            .execute_job(
                &job,
                Arc::new(RwLock::new(S3ClientManager::new())),
                &profile,
            )
            .await
    });
    received.await.unwrap();
    tokio::time::pause();
    let result = task.await.unwrap();
    tokio::time::resume();
    server.abort();
    assert!(result.is_err());
    assert!(!path.exists());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn failed_upload_retains_the_provider_error() {
    let (client, server) =
        crate::commands::test_s3::scripted_client(vec![crate::commands::test_s3::response(
            403,
            "",
            "<Error><Code>AccessDenied</Code><Message>Uploads are disabled</Message></Error>",
        )])
        .await;
    let client = Client::from_conf(
        client
            .config()
            .to_builder()
            .request_checksum_calculation(
                aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired,
            )
            .build(),
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("input.txt");
    std::fs::write(&path, b"test").unwrap();
    let mut job = test_job(TransferStatus::InProgress);
    job.local_path = path.to_string_lossy().into_owned();
    let error = TransferManager::new()
        .upload_file(&client, &job, "text/plain")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("AccessDenied"));
    assert!(error.to_string().contains("Uploads are disabled"));
    assert_eq!(server.await.unwrap().len(), 1);
}

#[tokio::test]
async fn retried_download_retains_its_destination_and_profile() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("result.txt");
    let destination =
        Arc::new(crate::transfer::download::DownloadDestination::from_path(&path, false).unwrap());
    let mut job = TransferJob::new(
        TransferType::Download,
        "profile-a".into(),
        "bucket".into(),
        Some("region".into()),
        "folder/result.txt".into(),
        path.clone(),
        4,
    )
    .with_group("group".into(), "folder".into());
    job.download_destination = Some(destination);
    job.status = TransferStatus::Failed("Connection lost".into());
    job.processed_bytes = 2;
    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    let retry_id = manager.retry_job(&job.id).await.unwrap();
    let retry = manager.get_job(&retry_id).await.unwrap();
    assert_ne!(retry_id, job.id);
    assert_eq!(retry.profile_id, "profile-a");
    assert_eq!(retry.parent_group_id, job.parent_group_id);
    assert_eq!(retry.group_name, job.group_name);
    assert_eq!(retry.status, TransferStatus::Pending);
    assert_eq!(retry.processed_bytes, 0);
    assert!(matches!(
        manager.get_job(&job.id).await.unwrap().status,
        TransferStatus::Failed(_)
    ));
    let mut pending = retry
        .download_destination
        .expect("A retry must retain the selected download directory")
        .begin()
        .unwrap();
    pending.write_all(b"done").await.unwrap();
    pending.finish_writing().await.unwrap();
    pending.commit().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"done");
}

fn test_job(status: TransferStatus) -> TransferJob {
    let mut job = TransferJob::new(
        TransferType::Download,
        "profile-a".into(),
        "bucket".into(),
        None,
        "file.txt".into(),
        PathBuf::from("file.txt"),
        10,
    );
    job.status = status;
    job
}

#[tokio::test]
async fn a_retry_keeps_the_connection_revision_of_the_original_transfer() {
    let manager = TransferManager::new();
    let job = test_job(TransferStatus::Failed("offline".into())).pinned_to("revision-1".into());
    manager
        .jobs
        .write()
        .await
        .insert(job.id.clone(), job.clone());

    let retried = manager
        .retry_job(&job.id)
        .await
        .expect("a failed job can be retried");

    let retried = manager.get_job(&retried).await.unwrap();
    assert_eq!(retried.profile_identity.as_deref(), Some("revision-1"));
}

#[tokio::test]
async fn a_transfer_is_refused_when_its_connection_was_edited_after_queueing() {
    let manager = TransferManager::new();
    let s3 = Arc::new(RwLock::new(crate::s3::S3ClientManager::new()));
    let mut profile = crate::credentials::Profile::new(
        "a".into(),
        crate::credentials::CredentialType::Environment,
        Some("us-east-1".into()),
    );
    let job = test_job(TransferStatus::InProgress).pinned_to(profile.cache_identity());

    // An edit changes the profile's revision.
    profile.updated_at = Some(chrono::Utc::now() + chrono::Duration::seconds(1));
    let refused = manager.execute_job(&job, s3, &profile).await;

    let message = refused.unwrap_err().to_string();
    assert!(
        message.contains("edited after this transfer was queued"),
        "{message}"
    );
}

#[tokio::test]
async fn terminal_jobs_clear_speed_and_ignore_late_progress() {
    for status in [
        TransferStatus::Completed,
        TransferStatus::Failed("offline".into()),
        TransferStatus::Cancelled,
    ] {
        let manager = TransferManager::new();
        let mut job = test_job(TransferStatus::InProgress);
        job.bytes_per_second = 1024.0;
        manager.add_job(job.clone()).await;
        if status == TransferStatus::Cancelled {
            manager.cancel_job(&job.id).await;
        } else {
            manager.update_job_status(&job.id, status.clone()).await;
        }
        manager.update_job_progress(&job.id, 5).await;
        let saved = manager.get_job(&job.id).await.unwrap();
        assert_eq!(saved.status, status);
        assert_eq!(saved.bytes_per_second, 0.0);
        assert_eq!(saved.processed_bytes, 0);
    }
}

#[tokio::test]
async fn cancelling_pending_work_keeps_history_and_removes_it_from_the_queue() {
    let manager = TransferManager::new();
    let job = test_job(TransferStatus::Pending);
    manager.add_job(job.clone()).await;
    assert!(manager.cancel_job(&job.id).await);
    assert_eq!(
        manager.get_job(&job.id).await.unwrap().status,
        TransferStatus::Cancelled
    );
    assert!(!manager.queue.lock().await.contains(&job.id));
    assert!(!manager.cancel_job(&job.id).await);
    assert!(!manager.cancel_job("missing").await);
}

#[tokio::test]
async fn cancelling_active_downloads_aborts_the_task_and_releases_capacity() {
    let manager = TransferManager::new();
    let job = test_job(TransferStatus::InProgress);
    manager.add_job(job.clone()).await;
    let slot = manager.acquire_slot().await;
    let task = tokio::spawn(async move {
        let _slot = slot;
        std::future::pending::<()>().await;
    });
    manager
        .abort_handles
        .write()
        .await
        .insert(job.id.clone(), (1, task.abort_handle()));
    assert!(manager.cancel_job(&job.id).await);
    assert!(tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap_err()
        .is_cancelled());
    assert_eq!(
        manager
            .active_count
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
}

#[tokio::test]
async fn clearing_history_retains_pending_and_active_transfers() {
    let manager = TransferManager::new();
    let pending = test_job(TransferStatus::Pending);
    let active = test_job(TransferStatus::InProgress);
    for job in [
        pending.clone(),
        active.clone(),
        test_job(TransferStatus::Completed),
        test_job(TransferStatus::Failed("offline".into())),
        test_job(TransferStatus::Cancelled),
    ] {
        manager.add_job(job).await;
    }
    assert_eq!(manager.clear_completed().await, 3);
    let jobs = manager.list_jobs().await;
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().any(|job| job.id == pending.id));
    assert!(jobs.iter().any(|job| job.id == active.id));
    assert_eq!(manager.clear_completed().await, 0);
}

#[tokio::test]
async fn clear_completed_preserves_paused_and_resumable_failed_transfers() {
    let manager = TransferManager::new();
    let paused = test_job(TransferStatus::Paused);
    let mut kept_failed = test_job(TransferStatus::Failed("offline".into()));
    kept_failed.resume = Some(super::super::resume::ResumeState::Upload(
        super::super::resume::UploadResume {
            upload_id: "u1".into(),
            part_size: 8 * 1024 * 1024,
            parts: vec![],
            file: crate::fsutil::FileIdentity {
                size: 1,
                modified_nanos: 1,
                changed_nanos: 1,
                volume: 1,
                index: 1,
            },
        },
    ));
    let plain_failed = test_job(TransferStatus::Failed("offline".into()));
    for job in [paused.clone(), kept_failed.clone(), plain_failed] {
        manager.add_job(job).await;
    }
    assert_eq!(manager.clear_completed().await, 1);
    let remaining: Vec<_> = manager
        .list_jobs()
        .await
        .into_iter()
        .map(|job| job.id)
        .collect();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.contains(&paused.id));
    assert!(remaining.contains(&kept_failed.id));
}

#[tokio::test]
async fn retry_refuses_active_and_completed_work() {
    let manager = TransferManager::new();
    for status in [
        TransferStatus::Pending,
        TransferStatus::InProgress,
        TransferStatus::Completed,
    ] {
        let job = test_job(status);
        manager.add_job(job.clone()).await;
        assert!(manager.retry_job(&job.id).await.is_none());
    }
    assert!(manager.retry_job("missing").await.is_none());
    assert_eq!(manager.list_jobs().await.len(), 3);
}

#[tokio::test]
async fn removing_pending_work_removes_both_its_queue_entry_and_history() {
    let manager = TransferManager::new();
    let job = test_job(TransferStatus::Pending);
    manager.add_job(job.clone()).await;
    assert!(manager.remove_job(&job.id).await);
    assert!(manager.get_job(&job.id).await.is_none());
    assert!(!manager.queue.lock().await.contains(&job.id));
    assert!(!manager.remove_job(&job.id).await);
}

#[tokio::test]
async fn transfer_slots_follow_concurrency_changes_without_stalling() {
    let manager = TransferManager::new();
    manager.set_max_concurrency(1);
    let first = manager.acquire_slot().await;
    let second = manager.acquire_slot();
    tokio::pin!(second);
    assert!(futures::poll!(second.as_mut()).is_pending());
    manager.set_max_concurrency(2);
    let second = tokio::time::timeout(Duration::from_secs(1), second)
        .await
        .unwrap();
    manager.set_max_concurrency(1);
    let third = manager.acquire_slot();
    tokio::pin!(third);
    assert!(futures::poll!(third.as_mut()).is_pending());
    drop(second);
    assert!(futures::poll!(third.as_mut()).is_pending());
    drop(first);
    tokio::time::timeout(Duration::from_secs(1), third)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn released_slots_allow_all_waiting_transfers_to_finish() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let manager = Arc::new(TransferManager::new());
    manager.set_max_concurrency(3);
    let peak = Arc::new(AtomicUsize::new(0));
    let tasks = (0..200)
        .map(|_| {
            let manager = manager.clone();
            let peak = peak.clone();
            tokio::spawn(async move {
                let _slot = manager.acquire_slot().await;
                peak.fetch_max(
                    manager.active_count.load(Ordering::Acquire),
                    Ordering::AcqRel,
                );
                tokio::task::yield_now().await;
            })
        })
        .collect::<Vec<_>>();
    let results = tokio::time::timeout(Duration::from_secs(5), futures::future::join_all(tasks))
        .await
        .unwrap();
    assert!(results.into_iter().all(|result| result.is_ok()));
    assert!(peak.load(Ordering::Acquire) <= 3);
    assert_eq!(manager.active_count.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn url_import_retry_retains_guards_and_recovery_requires_fresh_source() {
    let manager = TransferManager::new();
    let mut job = test_job(TransferStatus::Failed("interrupted".into()));
    job.url_import = Some(crate::transfer::url_import::UrlSource {
        url: "https://example.com/file?session=private".into(),
        headers: std::collections::BTreeMap::from([("Authorization".into(), "secret".into())]),
        expected_etag: Some("\"approved\"".into()),
        max_bytes: 100,
        max_attempts: 4,
        ..Default::default()
    });
    manager.add_job(job.clone()).await;
    let retry = manager.retry_job(&job.id).await.unwrap();
    let retried = manager.get_job(&retry).await.unwrap();
    let source = retried.url_import.as_ref().unwrap();
    assert_eq!(source.url, job.url_import.as_ref().unwrap().url);
    assert_eq!(source.headers.get("Authorization").unwrap(), "secret");
    assert_eq!(source.expected_etag.as_deref(), Some("\"approved\""));
    assert_eq!(source.max_attempts, 4);
    assert_eq!(retried.key, job.key);
    let mut recovered: TransferJob =
        serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
    recovered.id = "recovered-url-test".into();
    manager.add_job(recovered.clone()).await;
    assert!(manager.retry_job(&recovered.id).await.is_none());
}

#[tokio::test]
#[ignore = "requires a disposable S3-compatible endpoint and public internet"]
async fn url_import_real_http_to_s3_round_trip_and_conflict() {
    use sha2::{Digest, Sha256};
    let profile = Profile::new(
        "url-import-test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: std::env::var("SUPAS3_URL_TEST_ENDPOINT")
                .expect("disposable endpoint required"),
            access_key_id: "minioadmin".into(),
            secret_access_key: "minioadmin".into(),
        },
        Some("us-east-1".into()),
    );
    let sdk = crate::s3::client::load_sdk_config(&profile, None)
        .await
        .unwrap();
    let client = crate::s3::client::client_from_sdk_config(&sdk, &profile);
    let bucket = format!("supas3-url-test-{}", uuid::Uuid::new_v4().simple());
    client.create_bucket().bucket(&bucket).send().await.unwrap();
    let manager = TransferManager::new();
    let mut job = test_job(TransferStatus::InProgress);
    job.bucket = bucket.clone();
    job.key = "imports/example.html".into();
    job.total_bytes = 0;
    job.url_import = Some(crate::transfer::url_import::UrlSource {
        url: "https://example.com/".into(),
        max_bytes: 1024 * 1024,
        max_attempts: 2,
        ..Default::default()
    });
    manager.add_job(job.clone()).await;
    let temp = crate::transfer::url_import::stage(job.url_import.as_ref().unwrap(), &job, &manager)
        .await
        .unwrap();
    let bytes = std::fs::read(temp.path()).unwrap();
    assert!(!bytes.is_empty());
    job.local_path = temp.path().to_string_lossy().into_owned();
    job.total_bytes = bytes.len() as u64;
    manager
        .upload_prepared(&client, &job, "text/html", None)
        .await
        .unwrap();
    let downloaded = client
        .get_object()
        .bucket(&bucket)
        .key(&job.key)
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(Sha256::digest(&bytes), Sha256::digest(&downloaded));
    // The same job cannot overwrite an existing destination without approval.
    assert!(manager
        .upload_prepared(&client, &job, "text/html", None)
        .await
        .is_err());
    let path = temp.path().to_owned();
    drop(temp);
    assert!(!path.exists());
    // Exercise the actual queued-job dispatcher as well as its staging helpers.
    let root = tempfile::tempdir().unwrap();
    let profiles = Arc::new(RwLock::new(
        crate::credentials::ProfileManager::new(root.path().into(), true).unwrap(),
    ));
    let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
    let mut queued = job.clone();
    queued.id = uuid::Uuid::new_v4().to_string();
    queued.key = "imports/queued-example.html".into();
    queued.local_path.clear();
    queued.total_bytes = 0;
    queued.url_import.as_mut().unwrap().profile_identity = profile.cache_identity();
    queued.url_import.as_mut().unwrap().sha256 = Some(format!("{:x}", Sha256::digest(&bytes)));
    manager.add_job(queued.clone()).await;
    manager
        .execute_queued_job(&queued, s3, &profile, profiles)
        .await
        .unwrap();
    let current = manager.get_job(&queued.id).await.unwrap();
    assert_eq!(current.total_bytes, bytes.len() as u64);
    assert_eq!(current.phase.as_deref(), Some("Uploading to S3"));
    let actual = client
        .get_object()
        .bucket(&bucket)
        .key(&queued.key)
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(actual.as_ref(), bytes.as_slice());
    client
        .delete_object()
        .bucket(&bucket)
        .key(&queued.key)
        .send()
        .await
        .unwrap();
    client
        .delete_object()
        .bucket(&bucket)
        .key(&job.key)
        .send()
        .await
        .unwrap();
    client.delete_bucket().bucket(&bucket).send().await.unwrap();
}

/// Run with SUPAS3_S3_TEST_ENDPOINT=http://127.0.0.1:<port> against MinIO.
#[tokio::test]
#[ignore = "requires a disposable S3-compatible endpoint"]
async fn folder_sync_round_trips_and_rejects_conflicts() {
    use aws_sdk_s3::primitives::ByteStream;
    let endpoint = std::env::var("SUPAS3_S3_TEST_ENDPOINT").expect("test endpoint required");
    let profile = Profile::new(
        "sync-test".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: "minioadmin".into(),
            secret_access_key: "minioadmin".into(),
        },
        Some("us-east-1".into()),
    );
    let sdk = crate::s3::client::load_sdk_config(&profile, None)
        .await
        .unwrap();
    let client = crate::s3::client::client_from_sdk_config(&sdk, &profile);
    let bucket = format!("supas3-sync-test-{}", uuid::Uuid::new_v4().simple());
    client.create_bucket().bucket(&bucket).send().await.unwrap();
    for size in [0, 5, 129 * 1024 * 1024] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();
        client
            .put_object()
            .bucket(&bucket)
            .key("file")
            .body(ByteStream::from_static(b"old"))
            .content_type("text/plain")
            .metadata("owner", "original")
            .tagging("team=docs")
            .send()
            .await
            .unwrap();
        let old = client
            .head_object()
            .bucket(&bucket)
            .key("file")
            .send()
            .await
            .unwrap();
        let mut source = crate::transfer::sync::scan(root.path(), "")
            .unwrap()
            .remove(0)
            .source;
        source.expected_etag = old.e_tag.clone();
        let mut job = TransferJob::new(
            TransferType::Upload,
            profile.id.clone(),
            bucket.clone(),
            profile.region.clone(),
            "file".into(),
            path,
            size,
        );
        job.sync_source = Some(source);
        job.status = TransferStatus::InProgress;
        let manager = TransferManager::new();
        manager.add_job(job.clone()).await;
        manager
            .upload_file(&client, &job, "application/octet-stream")
            .await
            .unwrap();
        let head = client
            .head_object()
            .bucket(&bucket)
            .key("file")
            .send()
            .await
            .unwrap();
        assert_eq!(head.content_length(), Some(size as i64));
        assert_eq!(head.content_type(), Some("text/plain"));
        assert_eq!(
            head.metadata().unwrap().get("owner").map(String::as_str),
            Some("original")
        );
        assert_eq!(
            client
                .get_object_tagging()
                .bucket(&bucket)
                .key("file")
                .send()
                .await
                .unwrap()
                .tag_set()[0]
                .value(),
            "docs"
        );
        // Replaying the accepted preview cannot overwrite the now-different object.
        assert!(manager
            .upload_file(&client, &job, "text/plain")
            .await
            .is_err());
        let after = client
            .head_object()
            .bucket(&bucket)
            .key("file")
            .send()
            .await
            .unwrap();
        assert_eq!(head.e_tag(), after.e_tag());
        let pending = client
            .list_multipart_uploads()
            .bucket(&bucket)
            .send()
            .await
            .unwrap();
        assert!(pending.uploads().is_empty());
    }
    client
        .delete_object()
        .bucket(&bucket)
        .key("file")
        .send()
        .await
        .unwrap();
    client.delete_bucket().bucket(&bucket).send().await.unwrap();
}

/// Run with SUPAS3_S3_TEST_ENDPOINT=http://127.0.0.1:<port> against MinIO.
/// The sparse 129 MiB source crosses the production multipart threshold
/// and the default 128 MiB part size.
#[tokio::test]
#[ignore = "requires an S3-compatible integration-test endpoint"]
async fn multipart_upload_round_trips_against_s3_endpoint() {
    let endpoint = std::env::var("SUPAS3_S3_TEST_ENDPOINT")
        .expect("SUPAS3_S3_TEST_ENDPOINT must identify the test S3 endpoint");
    let access_key =
        std::env::var("SUPAS3_S3_TEST_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".into());
    let secret_key =
        std::env::var("SUPAS3_S3_TEST_SECRET_KEY").unwrap_or_else(|_| "minioadmin".into());
    let profile = Profile::new(
        "multipart-integration".to_string(),
        CredentialType::CustomEndpoint {
            endpoint_url: endpoint,
            access_key_id: access_key,
            secret_access_key: secret_key,
        },
        Some("us-east-1".to_string()),
    );
    let sdk_config = crate::s3::client::load_sdk_config(&profile, None)
        .await
        .unwrap();
    let client = crate::s3::client::client_from_sdk_config(&sdk_config, &profile);
    let bucket = format!("supas3-multipart-test-{}", uuid::Uuid::new_v4().simple());
    client
        .create_bucket()
        .bucket(&bucket)
        .send()
        .await
        .expect("test bucket should be created");

    let path: PathBuf = std::env::temp_dir().join(format!(
        "supas3-multipart-{}.bin",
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

    let manager = Arc::new(TransferManager::new());
    let job = TransferJob::new(
        TransferType::Upload,
        profile.id.clone(),
        bucket.clone(),
        profile.region.clone(),
        "large/test.bin".to_string(),
        path.clone(),
        size,
    );
    manager.add_job(job.clone()).await;
    manager
        .update_job_status(&job.id, TransferStatus::InProgress)
        .await;
    manager
        .upload_file(&client, &job, "application/octet-stream")
        .await
        .expect("multipart upload should complete");

    let head = client
        .head_object()
        .bucket(&bucket)
        .key(&job.key)
        .send()
        .await
        .expect("uploaded object should be readable");
    assert_eq!(head.content_length(), Some(size as i64));
    assert_eq!(head.content_type(), Some("application/octet-stream"));
    assert!(head.e_tag().is_some_and(|e_tag| e_tag.contains('-')));

    let incomplete = client
        .list_multipart_uploads()
        .bucket(&bucket)
        .send()
        .await
        .expect("multipart uploads should be listable");
    assert!(incomplete.uploads().is_empty());

    let cancel_path: PathBuf = std::env::temp_dir().join(format!(
        "supas3-multipart-cancel-{}.bin",
        uuid::Uuid::new_v4().simple()
    ));
    let cancel_file = tokio::fs::File::create(&cancel_path)
        .await
        .expect("sparse cancellation file should be created");
    let cancel_size = 2 * 1024 * 1024 * 1024;
    cancel_file
        .set_len(cancel_size)
        .await
        .expect("sparse cancellation file should be sized");
    drop(cancel_file);
    let cancel_job = TransferJob::new(
        TransferType::Upload,
        profile.id.clone(),
        bucket.clone(),
        profile.region.clone(),
        "large/cancelled.bin".to_string(),
        cancel_path.clone(),
        cancel_size,
    );
    manager.add_job(cancel_job.clone()).await;
    manager
        .update_job_status(&cancel_job.id, TransferStatus::InProgress)
        .await;

    let upload_task = {
        let task_manager = manager.clone();
        let task_client = client.clone();
        let task_job = cancel_job.clone();
        tokio::spawn(async move {
            task_manager
                .multipart_upload_file(
                    &task_client,
                    &task_job,
                    "application/octet-stream",
                    cancel_size,
                    None,
                    None,
                )
                .await
        })
    };

    let mut upload_started = false;
    for _ in 0..100 {
        let active = client
            .list_multipart_uploads()
            .bucket(&bucket)
            .send()
            .await
            .expect("multipart uploads should be listable");
        if !active.uploads().is_empty() {
            upload_started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(upload_started, "test multipart upload should start");
    assert!(manager.cancel_job(&cancel_job.id).await);
    let cancelled = tokio::time::timeout(Duration::from_secs(30), upload_task)
        .await
        .expect("cancelled multipart upload should finish cleanup")
        .expect("multipart task should not panic");
    assert!(cancelled.is_err());
    let incomplete = client
        .list_multipart_uploads()
        .bucket(&bucket)
        .send()
        .await
        .expect("multipart uploads should be listable after cancellation");
    assert!(incomplete.uploads().is_empty());
    assert!(client
        .head_object()
        .bucket(&bucket)
        .key(&cancel_job.key)
        .send()
        .await
        .is_err());

    client
        .delete_object()
        .bucket(&bucket)
        .key(&job.key)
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
    tokio::fs::remove_file(cancel_path)
        .await
        .expect("sparse cancellation file should be deleted");
}

#[tokio::test]
async fn debounced_journal_flushes_linearizably_and_recovers_after_write_error() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("transfers.json");
    let manager = TransferManager::new();
    manager.configure_journal(path.clone()).await.unwrap();

    let job = test_job(TransferStatus::InProgress);
    let id = job.id.clone();
    manager.try_add_jobs(vec![job]).await.unwrap();

    // Schedule a debounced status transition and flush explicitly.
    manager
        .update_job_status(&id, TransferStatus::Completed)
        .await;
    manager.flush_journal().await.unwrap();

    let persisted: Vec<TransferJob> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].status, TransferStatus::Completed);

    // Simulate a write failure during a mutation; dirty state must remain
    // until the filesystem issue clears so a later flush persists it.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("blocker"), b"x").unwrap();
    assert!(manager.remove_job(&id).await);
    assert!(manager.flush_journal().await.is_err());

    std::fs::remove_dir_all(&path).unwrap();
    manager.flush_journal().await.unwrap();
    let after_retry: Vec<TransferJob> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(after_retry.is_empty());

    manager.stop_background_flushers().await;
}

#[tokio::test]
async fn concurrent_multipart_upload_completes_sorted_parts_and_retains_resume_on_unreachable_list_parts(
) {
    use crate::commands::test_s3::{response, scripted_client};
    let root = tempfile::tempdir().unwrap();
    let file_path = root.path().join("big.bin");
    // 32 MiB file splits into 4 x 8 MiB parts under the new adaptive plan.
    let file = std::fs::File::create(&file_path).unwrap();
    file.set_len(32 * 1024 * 1024).unwrap();
    drop(file);
    let identity = crate::fsutil::FileIdentity::of(&file_path).unwrap();

    // 1. Unreachable ListParts must NOT erase the persisted upload_id.
    let mut job = TransferJob::new(
        TransferType::Upload,
        "p".into(),
        "bucket".into(),
        None,
        "big.bin".into(),
        file_path.clone(),
        32 * 1024 * 1024,
    );
    job.status = TransferStatus::InProgress;
    job.resumable = true;
    job.resume = Some(super::super::resume::ResumeState::Upload(
        super::super::resume::UploadResume {
            upload_id: "kept-u1".into(),
            part_size: 8 * 1024 * 1024,
            file: identity,
            parts: vec![super::super::resume::DonePart {
                number: 1,
                etag: "\"p1\"".into(),
                length: 8 * 1024 * 1024,
            }],
        },
    ));
    let (unreachable_client, server) = scripted_client(vec![response(
        503,
        "",
        "<Error><Code>SlowDown</Code></Error>",
    )])
    .await;
    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    assert!(manager
        .multipart_upload_file(
            &unreachable_client,
            &job,
            "application/octet-stream",
            32 * 1024 * 1024,
            None,
            None,
        )
        .await
        .is_err());
    server.await.unwrap();
    // Resume record must still be intact after an unreachable ListParts!
    let still_kept = manager.get_job(&job.id).await.unwrap().resume;
    assert!(matches!(
        still_kept,
        Some(super::super::resume::ResumeState::Upload(ref u)) if u.upload_id == "kept-u1"
    ));

    // 2. Resuming with part 1 confirmed uploads parts 2..=4 concurrently and
    //    completes with parts 1..=4 sorted, clearing `resume` on success.
    let (resume_client, server) = scripted_client(vec![
        response(
            200,
            "",
            "<ListPartsResult><IsTruncated>false</IsTruncated><Part><PartNumber>1</PartNumber><ETag>\"p1\"</ETag><Size>8388608</Size></Part></ListPartsResult>",
        ),
        response(200, "ETag: \"p-a\"\r\n", ""),
        response(200, "ETag: \"p-b\"\r\n", ""),
        response(200, "ETag: \"p-c\"\r\n", ""),
        response(
            200,
            "",
            "<CompleteMultipartUploadResult><ETag>\"final-4\"</ETag></CompleteMultipartUploadResult>",
        ),
    ])
    .await;
    manager
        .multipart_upload_file(
            &resume_client,
            &job,
            "application/octet-stream",
            32 * 1024 * 1024,
            None,
            None,
        )
        .await
        .unwrap();
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[0].starts_with("GET ") && requests[0].contains("uploadId=kept-u1"));
    let complete = requests.last().unwrap();
    assert!(complete.starts_with("POST ") && complete.contains("uploadId=kept-u1"));
    let p1 = complete.find("<PartNumber>1</PartNumber>").unwrap();
    let p2 = complete.find("<PartNumber>2</PartNumber>").unwrap();
    let p3 = complete.find("<PartNumber>3</PartNumber>").unwrap();
    let p4 = complete.find("<PartNumber>4</PartNumber>").unwrap();
    assert!(p1 < p2 && p2 < p3 && p3 < p4);
    assert!(manager.get_job(&job.id).await.unwrap().resume.is_none());
}

#[tokio::test]
async fn server_side_restore_uses_copy_object_preserving_current_acl_and_historical_metadata() {
    use crate::commands::test_s3::{response, scripted_client};
    use crate::s3::versions::RestoreGuard;
    use crate::transfer::remote::RemoteSource;

    let identity = "p1:fp1".to_string();
    let mut job = TransferJob::new(
        TransferType::Upload,
        "p1".into(),
        "bucket".into(),
        Some("us-east-1".into()),
        "docs/report.txt".into(),
        PathBuf::new(),
        10,
    );
    job.status = TransferStatus::InProgress;
    job.remote_source = Some(RemoteSource {
        profile_id: "p1".into(),
        profile_identity: identity.clone(),
        destination_identity: identity,
        bucket: "bucket".into(),
        region: "us-east-1".into(),
        key: "docs/report.txt".into(),
        version_id: Some("v1".into()),
        etag: "\"e-v1\"".into(),
        size: 5,
        current_session: true,
    });
    job.restore_guard = Some(RestoreGuard {
        current_version: "v2".into(),
        current_etag: Some("\"e-v2\"".into()),
        deleted: false,
    });

    let versioning_xml =
        "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
    let list_versions_xml = "<ListVersionsResult><IsTruncated>false</IsTruncated>\
        <Version><Key>docs/report.txt</Key><VersionId>v2</VersionId><IsLatest>true</IsLatest><ETag>&quot;e-v2&quot;</ETag><Size>7</Size></Version>\
        <Version><Key>docs/report.txt</Key><VersionId>v1</VersionId><IsLatest>false</IsLatest><ETag>&quot;e-v1&quot;</ETag><Size>5</Size></Version>\
        </ListVersionsResult>";
    let acl_xml = "<AccessControlPolicy><Owner><ID>owner-1</ID></Owner><AccessControlList>\
        <Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"CanonicalUser\"><ID>owner-1</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant>\
        <Grant><Grantee xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"Group\"><URI>http://acs.amazonaws.com/groups/global/AllUsers</URI></Grantee><Permission>READ</Permission></Grant>\
        </AccessControlList></AccessControlPolicy>";
    let tagging_xml =
        "<Tagging><TagSet><Tag><Key>env</Key><Value>prod</Value></Tag></TagSet></Tagging>";

    let head_response = |extra_headers: &str| {
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{extra_headers}\r\n")
    };
    let (client, server) = scripted_client(vec![
        // 1. validate_restore -> GetBucketVersioning + ListObjectVersions
        response(200, "", versioning_xml),
        response(200, "", list_versions_xml),
        // 2. historical HEAD ?versionId=v1
        head_response(
            "ETag: \"e-v1\"\r\nContent-Length: 5\r\nContent-Type: text/plain\r\nx-amz-version-id: v1\r\nx-amz-meta-note: old\r\nx-amz-meta-supas3-sha256: deadbeef\r\n",
        ),
        // 3. current attributes: HEAD + GET ?acl + GET ?tagging
        head_response(
            "ETag: \"e-v2\"\r\nContent-Length: 7\r\nContent-Type: application/json\r\nx-amz-version-id: v2\r\nx-amz-storage-class: STANDARD_IA\r\n",
        ),
        response(200, "", acl_xml),
        response(200, "", tagging_xml),
        // 4. CopyObject (no GET object body!)
        response(
            200,
            "",
            "<CopyObjectResult><ETag>\"e-v3\"</ETag></CopyObjectResult>",
        ),
    ])
    .await;

    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    manager
        .execute_remote_copy(&client, &client, &job)
        .await
        .unwrap();
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 7);
    let copy_req = requests.last().unwrap().to_ascii_lowercase();
    assert!(copy_req.starts_with("put /bucket/docs/report.txt"));
    assert!(copy_req.contains("x-amz-copy-source: bucket/docs%2freport.txt?versionid=v1"));
    assert!(copy_req.contains("x-amz-copy-source-if-match: \"e-v1\""));
    assert!(copy_req.contains("if-match: \"e-v2\""));
    assert!(copy_req.contains("x-amz-metadata-directive: replace"));
    assert!(copy_req.contains("content-type: text/plain"));
    assert!(copy_req.contains("x-amz-meta-note: old"));
    assert!(!copy_req.contains("supas3-sha256"));
    assert!(copy_req.contains("x-amz-storage-class: standard_ia"));
    assert!(copy_req.contains("x-amz-tagging: env=prod"));
    assert!(copy_req.contains("x-amz-tagging-directive: replace"));
    assert!(copy_req.contains("x-amz-grant-read:"));

    let saved = manager.get_job(&job.id).await.unwrap();
    assert_eq!(saved.result_etag.as_deref(), Some("\"e-v3\""));
    assert_eq!(saved.total_bytes, 5);
    assert_eq!(saved.processed_bytes, 5);
}

#[tokio::test]
async fn server_side_restore_falls_back_only_on_not_implemented_and_never_on_precondition_failed() {
    use crate::commands::test_s3::{response, scripted_client};
    use crate::s3::versions::RestoreGuard;
    use crate::transfer::remote::RemoteSource;

    let make_job = || {
        let identity = "p1:fp1".to_string();
        let mut job = TransferJob::new(
            TransferType::Upload,
            "p1".into(),
            "bucket".into(),
            Some("us-east-1".into()),
            "a.txt".into(),
            PathBuf::new(),
            10,
        );
        job.status = TransferStatus::InProgress;
        job.remote_source = Some(RemoteSource {
            profile_id: "p1".into(),
            profile_identity: identity.clone(),
            destination_identity: identity,
            bucket: "bucket".into(),
            region: "us-east-1".into(),
            key: "a.txt".into(),
            version_id: Some("v1".into()),
            etag: "\"e1\"".into(),
            size: 5,
            current_session: true,
        });
        job.restore_guard = Some(RestoreGuard {
            current_version: "dm1".into(),
            current_etag: None,
            deleted: true,
        });
        job
    };

    let versioning_xml =
        "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
    let list_deleted_xml = "<ListVersionsResult><IsTruncated>false</IsTruncated>\
        <DeleteMarker><Key>a.txt</Key><VersionId>dm1</VersionId><IsLatest>true</IsLatest></DeleteMarker>\
        <Version><Key>a.txt</Key><VersionId>v1</VersionId><IsLatest>false</IsLatest><ETag>&quot;e1&quot;</ETag><Size>5</Size></Version>\
        </ListVersionsResult>";

    let head_response = |extra_headers: &str| {
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{extra_headers}\r\n")
    };

    // 1. 412 PreconditionFailed must fail immediately without staging fallback.
    let job = make_job();
    let (client, server) = scripted_client(vec![
        response(200, "", versioning_xml),
        response(200, "", list_deleted_xml),
        head_response(
            "ETag: \"e1\"\r\nContent-Length: 5\r\nContent-Type: text/plain\r\nx-amz-version-id: v1\r\n",
        ),
        response(
            412,
            "",
            "<Error><Code>PreconditionFailed</Code><Message>changed</Message></Error>",
        ),
    ])
    .await;
    let manager = TransferManager::new();
    manager.add_job(job.clone()).await;
    assert!(manager
        .execute_remote_copy(&client, &client, &job)
        .await
        .is_err());
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 4);

    // 2. 501 NotImplemented re-validates restore and falls back to staged GET + PUT.
    let job = make_job();
    let (client, server) = scripted_client(vec![
        // Server-side attempt
        response(200, "", versioning_xml),
        response(200, "", list_deleted_xml),
        head_response(
            "ETag: \"e1\"\r\nContent-Length: 5\r\nContent-Type: text/plain\r\nx-amz-version-id: v1\r\n",
        ),
        response(
            501,
            "",
            "<Error><Code>NotImplemented</Code><Message>copy version unsupported</Message></Error>",
        ),
        // Fallback: validate_restore -> stage GET ?versionId=v1 -> validate_restore -> PUT
        response(200, "", versioning_xml),
        response(200, "", list_deleted_xml),
        response(
            200,
            "ETag: \"e1\"\r\nContent-Type: text/plain\r\nx-amz-version-id: v1\r\n",
            "hello",
        ),
        response(200, "", versioning_xml),
        response(200, "", list_deleted_xml),
        response(200, "ETag: \"e-restored\"\r\n", ""),
    ])
    .await;
    manager.add_job(job.clone()).await;
    manager
        .execute_remote_copy(&client, &client, &job)
        .await
        .unwrap();
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 10);
    assert!(requests[6].starts_with("GET /bucket/a.txt") && requests[6].contains("versionId=v1"));
    assert!(requests[9].starts_with("PUT /bucket/a.txt"));
}
