// SPDX-License-Identifier: AGPL-3.0-or-later
//! Phase 2 transfer engine tests:
//! - Multi-Range concurrent downloads (barrier checkpoints, pause/resume handle
//!   release, fast cancel, Range-200 fallback, IDrive e2 consistency guard, 412).
//! - Streaming cross-connection copy (<= 8 MiB direct PUT, > 8 MiB multipart
//!   streaming under 64 MiB budget, Part 1 & Part 2 Range-200 abort+fallback,
//!   IDrive e2 fallback, > 312 GiB planner boundary).
//! - Configurable staging directory across sync snapshots and fallback staging.

use super::TransferManager;
use crate::credentials::{Addressing, Compatibility, CredentialType, Profile, WriteGuard};
use crate::s3::{S3ClientManager, MULTIPART_UPLOAD_THRESHOLD};
use crate::transfer::download::DownloadDestination;
use crate::transfer::remote::RemoteSource;
use crate::transfer::resume::ResumeState;
use crate::transfer::{TransferJob, TransferStatus, TransferType};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

#[derive(Default)]
struct MockS3State {
    object_bytes: Vec<u8>,
    etag: String,
    version_id: Option<String>,
    content_type: String,
    metadata: Vec<(String, String)>,
    ignore_range: bool,
    ignore_range_after_get: Option<usize>,
    fail_get_with_412_on_range_prefix: Option<String>,
    pause_job_on_get_count: Option<(usize, Arc<TransferManager>, String)>,
    get_count: usize,
    requests: Vec<String>,
    uploaded_single: Option<Vec<u8>>,
    multipart_creates: usize,
    multipart_aborts: usize,
    multipart_completes: usize,
    fail_multipart_aborts: bool,
    multipart_parts: BTreeMap<i32, Vec<u8>>,
}

struct MockS3Server {
    endpoint: String,
    state: Arc<Mutex<MockS3State>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockS3Server {
    async fn start(initial: MockS3State) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(initial));
        let server_state = state.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let state = server_state.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break pos + 4;
                                }
                            }
                        }
                    };
                    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let first_line = header_text.lines().next().unwrap_or("").to_string();
                    let mut headers_lc = BTreeMap::new();
                    for line in header_text.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            headers_lc.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let content_len: usize = headers_lc
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let mut body = buf[header_end..].to_vec();
                    while body.len() < content_len {
                        let mut chunk = vec![0u8; (content_len - body.len()).min(65536)];
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => body.extend_from_slice(&chunk[..n]),
                        }
                    }
                    body.truncate(content_len);

                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let target = parts.next().unwrap_or("");

                    let pause_action = {
                        let mut st = state.lock().unwrap();
                        let range_hdr = headers_lc.get("range").cloned().unwrap_or_default();
                        let if_match_hdr = headers_lc.get("if-match").cloned().unwrap_or_default();
                        st.requests.push(format!(
                            "{method} {target} range={range_hdr} if-match={if_match_hdr}"
                        ));
                        if method == "GET" {
                            st.get_count += 1;
                            let count = st.get_count;
                            st.pause_job_on_get_count
                                .as_ref()
                                .filter(|(trigger, _, _)| *trigger == count)
                                .map(|(_, mgr, id)| (mgr.clone(), id.clone()))
                        } else {
                            None
                        }
                    };

                    if let Some((mgr, id)) = pause_action {
                        mgr.pause_job(&id).await;
                    }

                    let (status_line, resp_headers, resp_body): (&str, String, Vec<u8>) = {
                        let mut st = state.lock().unwrap();
                        if method == "HEAD" {
                            if st.etag.is_empty() && st.object_bytes.is_empty() {
                                ("HTTP/1.1 404 Not Found", String::new(), Vec::new())
                            } else {
                                let mut h = format!(
                                    "ETag: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Type: {}\r\n",
                                    st.etag,
                                    st.object_bytes.len(),
                                    st.content_type
                                );
                                if let Some(v) = &st.version_id {
                                    h.push_str(&format!("x-amz-version-id: {v}\r\n"));
                                }
                                for (k, v) in &st.metadata {
                                    h.push_str(&format!("x-amz-meta-{k}: {v}\r\n"));
                                }
                                ("HTTP/1.1 200 OK", h, Vec::new())
                            }
                        } else if method == "GET" {
                            if let Some(if_match) = headers_lc.get("if-match") {
                                if !crate::s3::same_etag(if_match, &st.etag) {
                                    (
                                        "HTTP/1.1 412 Precondition Failed",
                                        "Content-Type: application/xml\r\n".into(),
                                        b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(),
                                    )
                                } else {
                                    serve_get(&mut st, &headers_lc)
                                }
                            } else {
                                serve_get(&mut st, &headers_lc)
                            }
                        } else if method == "POST" && target.contains("uploads") {
                            st.multipart_creates += 1;
                            let xml = "<InitiateMultipartUploadResult><UploadId>u-mock-1</UploadId></InitiateMultipartUploadResult>";
                            (
                                "HTTP/1.1 200 OK",
                                "Content-Type: application/xml\r\n".into(),
                                xml.as_bytes().to_vec(),
                            )
                        } else if method == "PUT" && target.contains("partNumber=") {
                            let part_num = target
                                .split("partNumber=")
                                .nth(1)
                                .and_then(|s| s.split('&').next())
                                .and_then(|s| s.parse::<i32>().ok())
                                .unwrap_or(1);
                            st.multipart_parts.insert(part_num, body);
                            (
                                "HTTP/1.1 200 OK",
                                format!("ETag: \"part-{part_num}\"\r\n"),
                                Vec::new(),
                            )
                        } else if method == "POST" && target.contains("uploadId=") {
                            st.multipart_completes += 1;
                            let xml = "<CompleteMultipartUploadResult><ETag>\"mp-final\"</ETag></CompleteMultipartUploadResult>";
                            (
                                "HTTP/1.1 200 OK",
                                "Content-Type: application/xml\r\n".into(),
                                xml.as_bytes().to_vec(),
                            )
                        } else if method == "DELETE" && target.contains("uploadId=") {
                            st.multipart_aborts += 1;
                            if st.fail_multipart_aborts {
                                let xml = "<Error><Code>InternalError</Code><Message>abort failed</Message></Error>";
                                (
                                    "HTTP/1.1 500 Internal Server Error",
                                    "Content-Type: application/xml\r\n".into(),
                                    xml.as_bytes().to_vec(),
                                )
                            } else {
                                ("HTTP/1.1 204 No Content", String::new(), Vec::new())
                            }
                        } else if method == "PUT" {
                            st.uploaded_single = Some(body);
                            (
                                "HTTP/1.1 200 OK",
                                "ETag: \"single-final\"\r\n".into(),
                                Vec::new(),
                            )
                        } else {
                            ("HTTP/1.1 404 Not Found", String::new(), Vec::new())
                        }
                    };

                    let has_content_len = resp_headers
                        .to_ascii_lowercase()
                        .contains("content-length:");
                    let header_bytes = if has_content_len {
                        format!("{status_line}\r\n{resp_headers}Connection: close\r\n\r\n")
                    } else {
                        format!(
                            "{status_line}\r\n{resp_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                            resp_body.len()
                        )
                    };
                    let _ = stream.write_all(header_bytes.as_bytes()).await;
                    if method != "HEAD" && !resp_body.is_empty() {
                        let _ = stream.write_all(&resp_body).await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            endpoint: format!("http://{addr}"),
            state,
            handle,
        }
    }

    fn profile(&self, write_guard: WriteGuard) -> Profile {
        let mut profile = Profile::new(
            "mock".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: self.endpoint.clone(),
                access_key_id: "TEST".into(),
                secret_access_key: "test-secret".into(),
            },
            Some("us-east-1".into()),
        );
        profile.compat = Compatibility {
            addressing: Addressing::Path,
            write_guard,
            ..Default::default()
        };
        profile
    }

    async fn client(&self, write_guard: WriteGuard) -> aws_sdk_s3::Client {
        let profile = self.profile(write_guard);
        let sdk = crate::s3::client::load_sdk_config(&profile, None)
            .await
            .unwrap();
        crate::s3::client::client_from_sdk_config(&sdk, &profile)
    }

    fn reassembled_multipart(&self) -> Vec<u8> {
        let st = self.state.lock().unwrap();
        let mut out = Vec::new();
        for data in st.multipart_parts.values() {
            out.extend_from_slice(data);
        }
        out
    }
}

fn serve_get(
    st: &mut MockS3State,
    headers_lc: &BTreeMap<String, String>,
) -> (&'static str, String, Vec<u8>) {
    let range_hdr = headers_lc.get("range").map(String::as_str);
    if let (Some(prefix), Some(range)) =
        (st.fail_get_with_412_on_range_prefix.as_deref(), range_hdr)
    {
        if range.starts_with(prefix) {
            return (
                "HTTP/1.1 412 Precondition Failed",
                "Content-Type: application/xml\r\n".into(),
                b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(),
            );
        }
    }

    let ignore_now = st.ignore_range
        || st
            .ignore_range_after_get
            .is_some_and(|after| st.get_count > after);
    let mut base_headers = format!("ETag: {}\r\nContent-Type: {}\r\n", st.etag, st.content_type);
    if let Some(v) = &st.version_id {
        base_headers.push_str(&format!("x-amz-version-id: {v}\r\n"));
    }
    for (k, v) in &st.metadata {
        base_headers.push_str(&format!("x-amz-meta-{k}: {v}\r\n"));
    }

    if let (false, Some(range)) = (ignore_now, range_hdr) {
        if let Some(spec) = range.strip_prefix("bytes=") {
            if let Some((start_s, end_s)) = spec.split_once('-') {
                let start: usize = start_s.parse().unwrap_or(0);
                let total = st.object_bytes.len();
                let end: usize = if end_s.is_empty() {
                    total.saturating_sub(1)
                } else {
                    end_s
                        .parse()
                        .unwrap_or(total.saturating_sub(1))
                        .min(total.saturating_sub(1))
                };
                if start <= end && end < total {
                    let slice = st.object_bytes[start..=end].to_vec();
                    base_headers
                        .push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
                    return ("HTTP/1.1 206 Partial Content", base_headers, slice);
                }
            }
        }
    }

    ("HTTP/1.1 200 OK", base_headers, st.object_bytes.clone())
}

fn deterministic_bytes(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8)
        .collect()
}

fn make_download_job(profile: &Profile, target: &std::path::Path, size: u64) -> TransferJob {
    let mut job = TransferJob::new(
        TransferType::Download,
        profile.id.clone(),
        "bucket".into(),
        Some("us-east-1".into()),
        "large.bin".into(),
        target.to_path_buf(),
        size,
    );
    job.status = TransferStatus::InProgress;
    job.resumable = true;
    job.download_destination = Some(Arc::new(
        DownloadDestination::from_path(target, false).unwrap(),
    ));
    job
}

#[tokio::test]
async fn multi_range_download_completes_across_barrier_checkpoints_with_if_match() {
    let payload = deterministic_bytes(192 * 1024); // 12 chunks of 16 KiB -> crosses 8-chunk barrier
    let server = MockS3Server::start(MockS3State {
        object_bytes: payload.clone(),
        etag: "\"etag-192k\"".into(),
        content_type: "application/octet-stream".into(),
        ..Default::default()
    })
    .await;
    let profile = server.profile(WriteGuard::Conditional);
    let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("downloaded.bin");
    let manager = TransferManager::new();
    manager.set_multi_range_threshold(64 * 1024); // chunk_size = 16 KiB -> 12 chunks

    let job = make_download_job(&profile, &target, payload.len() as u64);
    manager.add_job(job.clone()).await;
    manager
        .execute_job(&job, s3, &profile)
        .await
        .expect("chunked download succeeds");

    assert_eq!(std::fs::read(&target).unwrap(), payload);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let saved = manager.get_job(&job.id).await.unwrap();
    assert_eq!(saved.status, TransferStatus::Completed);
    assert!(saved.resume.is_none());

    let requests = server.state.lock().unwrap().requests.clone();
    assert!(requests[0].starts_with("HEAD /bucket/large.bin"));
    let range_gets: Vec<_> = requests
        .iter()
        .filter(|r| r.starts_with("GET ") && r.contains("range=bytes="))
        .collect();
    assert_eq!(range_gets.len(), 12);
    assert!(range_gets
        .iter()
        .all(|r| r.contains("if-match=\"etag-192k\"")));
}

#[tokio::test]
async fn multi_range_download_pauses_releases_handle_and_resumes_without_redownloading() {
    let payload = deterministic_bytes(160 * 1024); // 10 chunks of 16 KiB
    let manager = Arc::new(TransferManager::new());
    manager.set_multi_range_threshold(64 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("resumed.bin");

    let server = MockS3Server::start(MockS3State {
        object_bytes: payload.clone(),
        etag: "\"etag-160k\"".into(),
        content_type: "application/octet-stream".into(),
        ..Default::default()
    })
    .await;
    let profile = server.profile(WriteGuard::Conditional);
    let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
    let job = make_download_job(&profile, &target, payload.len() as u64);
    manager.add_job(job.clone()).await;

    // Trigger a pause right as the 5th GET arrives so chunk 0..3 complete cleanly.
    server.state.lock().unwrap().pause_job_on_get_count =
        Some((5, manager.clone(), job.id.clone()));

    let err = manager.execute_job(&job, s3.clone(), &profile).await;
    assert!(err.is_err(), "paused attempt exits with error");

    let paused = manager.get_job(&job.id).await.unwrap();
    assert_eq!(paused.status, TransferStatus::Paused);
    let kept = match paused.resume.clone() {
        Some(ResumeState::ChunkedDownload(k)) => k,
        other => panic!("expected ChunkedDownload resume state, got {other:?}"),
    };
    assert!(kept.is_valid());
    assert!(!kept.completed_chunks.is_empty());
    assert!(kept.completed_chunks.len() < 10);

    // Verify writer actor closed the OS file handle and synced exact FileIdentity.
    let part_path = dir.path().join(&kept.temporary_name);
    assert_eq!(
        crate::fsutil::FileIdentity::of(&part_path).unwrap(),
        kept.file
    );

    // Clear pause trigger and record request count before resume.
    let completed_before = kept.completed_chunks.clone();
    {
        let mut st = server.state.lock().unwrap();
        st.pause_job_on_get_count = None;
        st.requests.clear();
    }

    assert!(manager.continue_job(&job.id, None).await);
    // Simulate dispatcher claiming Pending -> InProgress.
    let resumed_job = {
        let mut j = manager.get_job(&job.id).await.unwrap();
        j.status = TransferStatus::InProgress;
        manager.add_job(j.clone()).await;
        j
    };
    manager
        .execute_job(&resumed_job, s3, &profile)
        .await
        .expect("resumed chunked download completes");

    assert_eq!(std::fs::read(&target).unwrap(), payload);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let resume_requests = server.state.lock().unwrap().requests.clone();
    // Completed chunks must never be requested again on resume.
    for done_idx in &completed_before {
        let offset = u64::from(*done_idx) * 16 * 1024;
        let needle = format!("range=bytes={offset}-");
        assert!(
            !resume_requests.iter().any(|r| r.contains(&needle)),
            "completed chunk {done_idx} was re-downloaded: {resume_requests:?}"
        );
    }
}

#[tokio::test]
async fn multi_range_guards_idrive_e2_handles_range_200_and_cleans_up_on_412() {
    let payload = deterministic_bytes(96 * 1024); // 6 chunks of 16 KiB

    // 1. IDrive e2 without version_id must stay single-stream (zero Range requests).
    let server = MockS3Server::start(MockS3State {
        object_bytes: payload.clone(),
        etag: "\"etag-e2\"".into(),
        content_type: "application/octet-stream".into(),
        ..Default::default()
    })
    .await;
    let e2_profile = server.profile(WriteGuard::IdriveE2);
    let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("e2.bin");
    let manager = TransferManager::new();
    manager.set_multi_range_threshold(64 * 1024);
    let job = make_download_job(&e2_profile, &target, payload.len() as u64);
    manager.add_job(job.clone()).await;
    manager
        .execute_job(&job, s3.clone(), &e2_profile)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), payload);
    assert!(
        server
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| !r.contains("range=bytes=")),
        "IDrive e2 without version_id must never splice multi-range reads"
    );

    // 2. IDrive e2 WITH explicit version_id IS allowed to use multi-range.
    server.state.lock().unwrap().version_id = Some("v42".into());
    server.state.lock().unwrap().requests.clear();
    let target_v = dir.path().join("e2-versioned.bin");
    let mut v_job = make_download_job(&e2_profile, &target_v, payload.len() as u64);
    v_job.version_id = Some("v42".into());
    manager.add_job(v_job.clone()).await;
    manager
        .execute_job(&v_job, s3.clone(), &e2_profile)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&target_v).unwrap(), payload);
    assert!(
        server
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| r.contains("range=bytes=0-")),
        "pinned version_id is immutable and may use multi-range"
    );

    // 3. Server ignoring Range on chunk 0 (returning 200 OK) reuses stream seamlessly.
    let server_200 = MockS3Server::start(MockS3State {
        object_bytes: payload.clone(),
        etag: "\"etag-200\"".into(),
        content_type: "application/octet-stream".into(),
        ignore_range: true,
        ..Default::default()
    })
    .await;
    let p200 = server_200.profile(WriteGuard::Conditional);
    let target_200 = dir.path().join("fallback200.bin");
    let j200 = make_download_job(&p200, &target_200, payload.len() as u64);
    manager.add_job(j200.clone()).await;
    manager.execute_job(&j200, s3.clone(), &p200).await.unwrap();
    assert_eq!(std::fs::read(&target_200).unwrap(), payload);
    // Only 1 HEAD + 1 GET (the reused chunk-0 200 OK response).
    assert_eq!(server_200.state.lock().unwrap().requests.len(), 2);

    // 4. Mid-transfer 412 aborts cleanly and deletes the temporary .part file.
    let server_412 = MockS3Server::start(MockS3State {
        object_bytes: payload.clone(),
        etag: "\"etag-412\"".into(),
        content_type: "application/octet-stream".into(),
        fail_get_with_412_on_range_prefix: Some("bytes=32768-".into()),
        ..Default::default()
    })
    .await;
    let p412 = server_412.profile(WriteGuard::Conditional);
    let dir_412 = tempfile::tempdir().unwrap();
    let target_412 = dir_412.path().join("replaced.bin");
    let j412 = make_download_job(&p412, &target_412, payload.len() as u64);
    manager.add_job(j412.clone()).await;
    assert!(manager.execute_job(&j412, s3, &p412).await.is_err());
    assert!(!target_412.exists());
    assert_eq!(
        std::fs::read_dir(dir_412.path()).unwrap().count(),
        0,
        "412 mid-transfer must leave zero .part files behind"
    );
}

#[tokio::test]
async fn streaming_cross_copy_forwards_in_memory_and_aborts_mpu_before_staging_fallback() {
    // 1. Small object (<= 8 MiB): zero disk staging, single PUT, portable metadata.
    let small_payload = deterministic_bytes(64 * 1024);
    let src_small = MockS3Server::start(MockS3State {
        object_bytes: small_payload.clone(),
        etag: "\"src-small\"".into(),
        content_type: "text/plain".into(),
        metadata: vec![
            ("note".into(), "kept".into()),
            ("e2iid".into(), "drop".into()),
        ],
        ..Default::default()
    })
    .await;
    let dst_small = MockS3Server::start(MockS3State::default()).await;
    let staging = tempfile::tempdir().unwrap();
    let manager = TransferManager::new();
    manager
        .set_staging_dir(Some(staging.path().to_path_buf()))
        .unwrap();

    let make_remote = |size: u64, etag: &str| {
        let mut job = TransferJob::new(
            TransferType::Upload,
            "dst".into(),
            "dst-bucket".into(),
            Some("us-east-1".into()),
            "copied.bin".into(),
            PathBuf::new(),
            size,
        );
        job.status = TransferStatus::InProgress;
        job.remote_source = Some(RemoteSource {
            profile_id: "src".into(),
            profile_identity: "src:1".into(),
            destination_identity: "dst:1".into(),
            bucket: "src-bucket".into(),
            region: "us-east-1".into(),
            key: "obj.bin".into(),
            etag: etag.into(),
            version_id: None,
            size,
            current_session: true,
        });
        job
    };

    let job_small = make_remote(small_payload.len() as u64, "\"src-small\"");
    manager.add_job(job_small.clone()).await;
    manager
        .execute_remote_copy(
            &src_small.client(WriteGuard::Conditional).await,
            &dst_small.client(WriteGuard::Conditional).await,
            &job_small,
        )
        .await
        .unwrap();
    assert_eq!(
        dst_small.state.lock().unwrap().uploaded_single.as_deref(),
        Some(small_payload.as_slice())
    );
    assert_eq!(dst_small.state.lock().unwrap().multipart_creates, 0);
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
    let saved_small = manager.get_job(&job_small.id).await.unwrap();
    assert_eq!(saved_small.total_bytes, small_payload.len() as u64);
    assert_eq!(saved_small.processed_bytes, small_payload.len() as u64);

    // 2. Large object (10 MiB > 8 MiB): real 2-part (8 MiB + 2 MiB) in-memory streaming.
    let large_payload = deterministic_bytes(10 * 1024 * 1024);
    let src_large = MockS3Server::start(MockS3State {
        object_bytes: large_payload.clone(),
        etag: "\"src-10m\"".into(),
        content_type: "application/octet-stream".into(),
        ..Default::default()
    })
    .await;
    let dst_large = MockS3Server::start(MockS3State::default()).await;
    let job_large = make_remote(large_payload.len() as u64, "\"src-10m\"");
    manager.add_job(job_large.clone()).await;
    manager
        .execute_remote_copy(
            &src_large.client(WriteGuard::Conditional).await,
            &dst_large.client(WriteGuard::Conditional).await,
            &job_large,
        )
        .await
        .unwrap();
    assert_eq!(dst_large.state.lock().unwrap().multipart_creates, 1);
    assert_eq!(dst_large.state.lock().unwrap().multipart_completes, 1);
    assert_eq!(dst_large.state.lock().unwrap().multipart_aborts, 0);
    assert_eq!(dst_large.reassembled_multipart(), large_payload);
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);

    // 3. Part 1 ignores Range (returns 200 OK): 0 MPU created on probe, falls back to staging_dir.
    let src_200_p1 = MockS3Server::start(MockS3State {
        object_bytes: large_payload.clone(),
        etag: "\"src-p1-200\"".into(),
        content_type: "application/octet-stream".into(),
        ignore_range: true,
        ..Default::default()
    })
    .await;
    let dst_200_p1 = MockS3Server::start(MockS3State::default()).await;
    let job_p1 = make_remote(large_payload.len() as u64, "\"src-p1-200\"");
    manager.add_job(job_p1.clone()).await;
    manager
        .execute_remote_copy(
            &src_200_p1.client(WriteGuard::Conditional).await,
            &dst_200_p1.client(WriteGuard::Conditional).await,
            &job_p1,
        )
        .await
        .unwrap();
    // Staged 10 MiB < 32 MiB MULTIPART_UPLOAD_THRESHOLD -> uploaded via single PUT, 0 MPU aborts.
    assert_eq!(dst_200_p1.state.lock().unwrap().multipart_creates, 0);
    assert_eq!(dst_200_p1.state.lock().unwrap().multipart_aborts, 0);
    assert_eq!(
        dst_200_p1.state.lock().unwrap().uploaded_single.as_deref(),
        Some(large_payload.as_slice())
    );
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);

    // 4. Part 2 ignores Range (returns 200 OK after MPU started): must abort MPU before fallback.
    let src_200_p2 = MockS3Server::start(MockS3State {
        object_bytes: large_payload.clone(),
        etag: "\"src-p2-200\"".into(),
        content_type: "application/octet-stream".into(),
        ignore_range_after_get: Some(1),
        ..Default::default()
    })
    .await;
    let dst_200_p2 = MockS3Server::start(MockS3State::default()).await;
    let job_p2 = make_remote(large_payload.len() as u64, "\"src-p2-200\"");
    manager.add_job(job_p2.clone()).await;
    manager
        .execute_remote_copy(
            &src_200_p2.client(WriteGuard::Conditional).await,
            &dst_200_p2.client(WriteGuard::Conditional).await,
            &job_p2,
        )
        .await
        .unwrap();
    assert_eq!(dst_200_p2.state.lock().unwrap().multipart_creates, 1);
    assert_eq!(
        dst_200_p2.state.lock().unwrap().multipart_aborts,
        1,
        "Part 2 Range-200 fallback must explicitly abort the destination MPU first"
    );
    assert_eq!(
        dst_200_p2.state.lock().unwrap().uploaded_single.as_deref(),
        Some(large_payload.as_slice())
    );
    assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);

    // 5. Planner boundary: object > 312 GiB (part_size > 32 MiB) falls back immediately without HTTP.
    let huge_size: u64 = 400 * 1024 * 1024 * 1024;
    let huge_plan = crate::s3::plan_multipart_upload(huge_size).unwrap();
    assert!(huge_plan.part_size > super::STREAMING_MAX_PART_SIZE);
    let huge_job = make_remote(huge_size, "\"huge\"");
    manager.add_job(huge_job.clone()).await;
    let outcome = manager
        .try_stream_remote_copy(
            &src_small.client(WriteGuard::Conditional).await,
            &dst_small.client(WriteGuard::Conditional).await,
            huge_job.remote_source.as_ref().unwrap(),
            &huge_job,
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        super::stream_copy::StreamCopyOutcome::FallbackToStaging(None)
    ));

    // 6. IDrive e2 source (> 8 MiB, no version_id) falls back without multi-range reads.
    let e2_outcome = manager
        .try_stream_remote_copy(
            &src_large.client(WriteGuard::IdriveE2).await,
            &dst_large.client(WriteGuard::Conditional).await,
            job_large.remote_source.as_ref().unwrap(),
            &job_large,
        )
        .await
        .unwrap();
    assert!(matches!(
        e2_outcome,
        super::stream_copy::StreamCopyOutcome::FallbackToStaging(None)
    ));
    let _ = MULTIPART_UPLOAD_THRESHOLD;
}

#[test]
fn custom_staging_dir_is_used_for_sync_snapshots() {
    let source_dir = tempfile::tempdir().unwrap();
    let staging_dir = tempfile::tempdir().unwrap();
    let file_path = source_dir.path().join("data.txt");
    std::fs::write(&file_path, b"snapshot payload").unwrap();

    use sha2::{Digest as _, Sha256};
    let digest = format!("{:x}", Sha256::digest(b"snapshot payload"));
    let source = crate::transfer::sync::SyncSource {
        profile_identity: "p:1".into(),
        root: source_dir.path().to_path_buf(),
        folder_identity: None,
        relative: PathBuf::from("data.txt"),
        size: 16,
        sha256: digest,
        expected_etag: None,
        current_session: true,
    };
    let expected_dir = crate::transfer::staging::validate_staging_dir(staging_dir.path()).unwrap();
    let snapshot = crate::transfer::sync::snapshot_in(&source, Some(staging_dir.path())).unwrap();
    assert_eq!(snapshot.path().parent(), Some(expected_dir.as_path()));
    assert_eq!(std::fs::read(snapshot.path()).unwrap(), b"snapshot payload");
    drop(snapshot);
    assert_eq!(std::fs::read_dir(staging_dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn multi_range_resume_restarts_fresh_on_412_and_cancel_leaves_zero_part_files() {
    let payload_v1 = deterministic_bytes(160 * 1024);
    let payload_v2: Vec<u8> = payload_v1.iter().map(|b| b ^ 0x55).collect();
    let manager = Arc::new(TransferManager::new());
    manager.set_multi_range_threshold(64 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("changed-on-resume.bin");

    let server = MockS3Server::start(MockS3State {
        object_bytes: payload_v1.clone(),
        etag: "\"etag-v1\"".into(),
        content_type: "application/octet-stream".into(),
        ..Default::default()
    })
    .await;
    let profile = server.profile(WriteGuard::Conditional);
    let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
    let job = make_download_job(&profile, &target, payload_v1.len() as u64);
    manager.add_job(job.clone()).await;
    server.state.lock().unwrap().pause_job_on_get_count =
        Some((5, manager.clone(), job.id.clone()));

    assert!(manager
        .execute_job(&job, s3.clone(), &profile)
        .await
        .is_err());
    assert!(matches!(
        manager.get_job(&job.id).await.and_then(|j| j.resume),
        Some(ResumeState::ChunkedDownload(_))
    ));

    // Remote object is replaced while paused; resuming hits 412 and cleanly restarts with v2.
    {
        let mut st = server.state.lock().unwrap();
        st.pause_job_on_get_count = None;
        st.object_bytes = payload_v2.clone();
        st.etag = "\"etag-v2\"".into();
    }
    assert!(manager.continue_job(&job.id, None).await);
    let resumed_job = {
        let mut j = manager.get_job(&job.id).await.unwrap();
        j.status = TransferStatus::InProgress;
        manager.add_job(j.clone()).await;
        j
    };
    manager
        .execute_job(&resumed_job, s3.clone(), &profile)
        .await
        .expect("412 during resume restarts fresh and downloads v2");
    assert_eq!(std::fs::read(&target).unwrap(), payload_v2);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    // Cooperative cancel on a chunked download cleans up all temporary files.
    let cancel_dir = tempfile::tempdir().unwrap();
    let cancel_target = cancel_dir.path().join("cancelled.bin");
    let cancel_job = make_download_job(&profile, &cancel_target, payload_v2.len() as u64);
    manager.add_job(cancel_job.clone()).await;
    assert!(manager.requires_cooperative_stop(&cancel_job));
    assert!(manager.cancel_job(&cancel_job.id).await);
    assert!(manager
        .execute_job(&cancel_job, s3, &profile)
        .await
        .is_err());
    assert!(!cancel_target.exists());
    assert_eq!(std::fs::read_dir(cancel_dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn streaming_copy_multi_job_contention_does_not_deadlock() {
    // 10 MiB objects -> 8 MiB part 1 + 2 MiB part 2.
    // Tight 16 MiB global memory budget + 1-concurrency part-slot pool (8 slots)
    // with 4 concurrent jobs ensures prefetched Part 1 buffers fill the entire
    // memory budget while workers contend on both pools simultaneously.
    let payload_len = 10 * 1024 * 1024;
    let payload = deterministic_bytes(payload_len);
    let manager = Arc::new(TransferManager::with_streaming_memory_budget_kib(16 * 1024));
    manager.set_max_concurrency(1);

    let mut handles = Vec::new();
    let mut dst_servers = Vec::new();
    for idx in 0..4usize {
        let src = MockS3Server::start(MockS3State {
            object_bytes: payload.clone(),
            etag: format!("\"src-contention-{idx}\""),
            content_type: "application/octet-stream".into(),
            ..Default::default()
        })
        .await;
        let dst = MockS3Server::start(MockS3State::default()).await;
        let mut job = TransferJob::new(
            TransferType::Upload,
            "dst-p".into(),
            "dst-b".into(),
            None,
            format!("copied-{idx}.bin"),
            PathBuf::new(),
            payload_len as u64,
        );
        job.status = TransferStatus::InProgress;
        job.remote_source = Some(RemoteSource {
            profile_id: "src-p".into(),
            profile_identity: "src:1".into(),
            destination_identity: "dst:1".into(),
            bucket: "src-b".into(),
            region: "us-east-1".into(),
            key: format!("src-{idx}.bin"),
            version_id: None,
            etag: format!("\"src-contention-{idx}\""),
            size: payload_len as u64,
            current_session: true,
        });
        manager.add_job(job.clone()).await;

        let mgr = manager.clone();
        let src_client = src.client(WriteGuard::Conditional).await;
        let dst_client = dst.client(WriteGuard::Conditional).await;
        let dst_state = dst.state.clone();
        dst_servers.push((src, dst, dst_state));
        handles.push(tokio::spawn(async move {
            mgr.execute_remote_copy(&src_client, &dst_client, &job)
                .await
        }));
    }

    let results = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        futures::future::join_all(handles),
    )
    .await
    .expect("concurrent streaming copies must not deadlock across memory budget and part slots");

    for (idx, res) in results.into_iter().enumerate() {
        res.unwrap()
            .unwrap_or_else(|err| panic!("job {idx} failed: {err}"));
        let st = dst_servers[idx].2.lock().unwrap();
        assert_eq!(st.multipart_completes, 1);
        let mut assembled = Vec::new();
        for bytes in st.multipart_parts.values() {
            assembled.extend_from_slice(bytes);
        }
        assert_eq!(assembled, payload);
    }
}

#[tokio::test]
async fn streaming_copy_range_ignored_fails_instead_of_silently_falling_back_when_abort_fails() {
    let payload = deterministic_bytes(10 * 1024 * 1024);
    let manager = Arc::new(TransferManager::new());
    let src = MockS3Server::start(MockS3State {
        object_bytes: payload.clone(),
        etag: "\"src-abort-fail\"".into(),
        content_type: "application/octet-stream".into(),
        ignore_range_after_get: Some(1),
        ..Default::default()
    })
    .await;
    let dst = MockS3Server::start(MockS3State {
        fail_multipart_aborts: true,
        ..Default::default()
    })
    .await;

    let mut job = TransferJob::new(
        TransferType::Upload,
        "dst-p".into(),
        "dst-b".into(),
        None,
        "dst-fail-abort.bin".into(),
        PathBuf::new(),
        payload.len() as u64,
    );
    job.status = TransferStatus::InProgress;
    job.remote_source = Some(RemoteSource {
        profile_id: "src-p".into(),
        profile_identity: "src:1".into(),
        destination_identity: "dst:1".into(),
        bucket: "src-b".into(),
        region: "us-east-1".into(),
        key: "src.bin".into(),
        version_id: None,
        etag: "\"src-abort-fail\"".into(),
        size: payload.len() as u64,
        current_session: true,
    });
    manager.add_job(job.clone()).await;

    let err = manager
        .execute_remote_copy(
            &src.client(WriteGuard::Conditional).await,
            &dst.client(WriteGuard::Conditional).await,
            &job,
        )
        .await
        .expect_err("failed MPU abort after Range-200 must surface an error");
    assert!(err.to_string().contains("aborting"));
    let st = dst.state.lock().unwrap();
    assert_eq!(st.multipart_creates, 1);
    assert!(st.multipart_aborts >= 2);
    assert!(
        st.uploaded_single.is_none(),
        "must not silently fall back to staged upload while MPU abort failed"
    );
}

#[tokio::test]
async fn chunked_download_recovers_from_periodic_barrier_checkpoint_after_simulated_crash() {
    use sha2::Digest as _;
    use std::io::{Seek as _, SeekFrom, Write as _};

    // 10 chunks * 16 KiB = 160 KiB.
    let payload = deterministic_bytes(160 * 1024);
    let manager = Arc::new(TransferManager::new());
    manager.set_multi_range_threshold(64 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("crash-recovered.bin");

    // Pre-create a `.part` file representing periodic barrier checkpoint after chunks 0..=7,
    // followed by a partial dirty write to chunk 8 that advances mtime/ctime before a crash.
    let dest = DownloadDestination::from_path(&target, false).unwrap();
    let (mut file, mut committer) = dest.begin_chunked(payload.len() as u64).unwrap();
    let temp_name = committer.temporary_name().to_string();
    let mut hashes = BTreeMap::new();
    for idx in 0u32..8 {
        let offset = u64::from(idx) * 16 * 1024;
        let slice = &payload[offset as usize..(offset as usize + 16 * 1024)];
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(slice).unwrap();
        let hex: String = sha2::Sha256::digest(slice)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        hashes.insert(idx, hex);
    }
    file.sync_data().unwrap();
    let barrier_id = crate::fsutil::FileIdentity::of_file(&file).unwrap();

    // Simulate dirty in-flight write into chunk 8 after the barrier, advancing mtime/ctime.
    std::thread::sleep(std::time::Duration::from_millis(15));
    file.seek(SeekFrom::Start(8 * 16 * 1024)).unwrap();
    file.write_all(&[0xFF; 4096]).unwrap();
    file.sync_data().unwrap();
    committer.mark_kept();
    drop(file);
    drop(committer);

    let server = MockS3Server::start(MockS3State {
        object_bytes: payload.clone(),
        etag: "\"crash-etag\"".into(),
        content_type: "application/octet-stream".into(),
        ..Default::default()
    })
    .await;
    let profile = server.profile(WriteGuard::Conditional);
    let s3 = Arc::new(RwLock::new(S3ClientManager::new()));
    let mut job = make_download_job(&profile, &target, payload.len() as u64);
    job.resume = Some(ResumeState::ChunkedDownload(
        crate::transfer::resume::ChunkedDownloadResume {
            folder: dir.path().to_path_buf(),
            temporary_name: temp_name,
            total: payload.len() as u64,
            chunk_size: 16 * 1024,
            etag: "\"crash-etag\"".into(),
            version_id: None,
            completed_chunks: (0..8).collect(),
            file: barrier_id,
            clean_shutdown: false,
            chunk_hashes: hashes,
        },
    ));
    manager.add_job(job.clone()).await;

    manager
        .execute_job(&job, s3, &profile)
        .await
        .expect("crash checkpoint should recover verified chunks and fetch only chunks 8..=9");
    assert_eq!(std::fs::read(&target).unwrap(), payload);
    assert_eq!(
        server.state.lock().unwrap().get_count,
        2,
        "only the 2 uncompleted chunks (8 and 9) should have been fetched"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn committing_job_refuses_concurrent_cancel_pause_and_remove() {
    let manager = Arc::new(TransferManager::new());
    let mut job = TransferJob::new(
        TransferType::Download,
        "p".into(),
        "b".into(),
        None,
        "k".into(),
        PathBuf::from("/tmp/committing.bin"),
        1024,
    );
    job.status = TransferStatus::InProgress;
    job.resumable = true;
    job.committing = true;
    let id = job.id.clone();
    manager.add_job(job).await;

    assert!(!manager.cancel_job(&id).await);
    assert!(!manager.pause_job(&id).await);
    assert!(!manager.remove_job(&id).await);
    assert!(
        manager
            .take_stopped_resume(&id, std::time::Duration::from_millis(50))
            .await
            .is_err(),
        "active/committing transfer must refuse releasing kept resume data"
    );
    assert_eq!(
        manager.get_job(&id).await.map(|j| j.status),
        Some(TransferStatus::InProgress)
    );
}
