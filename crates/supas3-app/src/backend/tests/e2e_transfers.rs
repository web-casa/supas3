use super::{futures_join, futures_lite, test_dir};
use crate::backend::{one_backend_at_a_time, Backend};
use crate::location::Location;

/// Cuts the network in the middle of transfers and checks what the
/// automatic retry does. Needs MinIO behind scripts/cutting-proxy.py:
/// SUPAS3_RELIABILITY_ENDPOINT (the proxy), SUPAS3_RELIABILITY_CONTROL
/// (its control file), SUPAS3_RELIABILITY_ACCESS_KEY and _SECRET_KEY.
#[test]
#[ignore]
fn transfers_recover_from_a_cut_network() {
    use crate::backend::AutoRetry;
    use crate::connection::{Draft, Service};
    use crate::object_actions::ObjectRef;
    use crate::tasks::EventQueue;
    use crate::transfer_plan::plan;
    use supas3_core::transfer::TransferStatus;
    let _serial = one_backend_at_a_time();
    let env = |name: &str| {
        std::env::var(format!("SUPAS3_RELIABILITY_{name}"))
            .unwrap_or_else(|_| panic!("SUPAS3_RELIABILITY_{name} is required"))
    };
    let control = std::path::PathBuf::from(env("CONTROL"));
    let _ = std::fs::remove_file(&control);
    let draft = Draft {
        name: "reliability".into(),
        region: "us-east-1".into(),
        endpoint: env("ENDPOINT"),
        access_key: env("ACCESS_KEY"),
        secret_key: env("SECRET_KEY"),
        ..Draft::new(Service::Generic)
    };
    let config = test_dir("reliability");
    // Large test files go to the home folder: /tmp may be small.
    let work = dirs::home_dir()
        .unwrap()
        .join(format!(".supas3-reliability-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(work.join("up")).unwrap();
    let pattern = |size: usize| -> Vec<u8> { (0..size).map(|i| (i % 251) as u8).collect() };
    std::fs::write(work.join("up/small.bin"), pattern(8 << 20)).unwrap();
    std::fs::write(work.join("up/big.bin"), pattern(150 << 20)).unwrap();
    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let bucket = format!("supas3-reliability-{}", std::process::id());

    let report = futures_lite(async {
        let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
        let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let pid = profile.id.clone();
        steps.push((
            "make a bucket",
            requests
                .create_bucket(pid.clone(), bucket.clone(), "us-east-1".into())
                .await,
        ));
        // Slow enough to be cut in the middle.
        requests
            .set_transfer_limits(crate::settings::TransferSettings {
                concurrency: 4,
                bandwidth_kib: 4096,
                staging_dir: None,
            })
            .await
            .unwrap();
        let status_of = |id: String| {
            let requests = requests.clone();
            async move {
                requests
                    .transfer_job(id)
                    .await
                    .ok()
                    .flatten()
                    .map(|job| job.status)
            }
        };
        let wait_until = |ids: Vec<String>, done: fn(&TransferStatus) -> bool| {
            let requests = requests.clone();
            async move {
                for _ in 0..1500 {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    let mut all = true;
                    for id in &ids {
                        let status = requests
                            .transfer_job(id.clone())
                            .await
                            .ok()
                            .flatten()
                            .map(|job| job.status);
                        all &= status.as_ref().is_some_and(done);
                    }
                    if all {
                        return true;
                    }
                }
                false
            }
        };
        let ended = |status: &TransferStatus| {
            matches!(
                status,
                TransferStatus::Completed | TransferStatus::Failed(_) | TransferStatus::Cancelled
            )
        };

        // Upload two files, and cut the network half way.
        let local = Location::Local(work.join("up"));
        let here = Location::objects(&pid, &bucket, "");
        let rows = requests
            .list(local.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        let before: std::collections::HashSet<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        steps.push((
            "queue two uploads",
            requests
                .execute(plan(&local, &rows, &here).unwrap())
                .await
                .map(|_| ()),
        ));
        let ids: Vec<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .filter(|id| !before.contains(id))
            .collect();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        std::fs::write(&control, "cut").unwrap();
        let failed = wait_until(ids.clone(), ended).await;
        let statuses: Vec<_> = futures_join(ids.iter().map(|id| status_of(id.clone()))).await;
        println!("after the cut: {statuses:?}");
        let all_transient = statuses.iter().all(|status| matches!(status, Some(TransferStatus::Failed(message)) if crate::auto_retry::transient(message)));
        steps.push((
            "both fail, as network failures",
            check(failed && all_transient, format!("{statuses:?}")),
        ));
        std::fs::remove_file(&control).unwrap();

        // Retry on their own, as the app would.
        let mut retried = Vec::new();
        for id in &ids {
            match requests.auto_retry(id.clone()).await {
                Ok(AutoRetry::Queued(new)) => retried.push(new),
                other => steps.push(("a cut upload is retried", Err(format!("{other:?}")))),
            }
        }
        let done = wait_until(retried.clone(), ended).await;
        let statuses: Vec<_> = futures_join(retried.iter().map(|id| status_of(id.clone()))).await;
        steps.push((
            "the retries complete",
            check(
                done && statuses
                    .iter()
                    .all(|s| matches!(s, Some(TransferStatus::Completed))),
                format!("{statuses:?}"),
            ),
        ));
        for (name, size) in [("small.bin", 8u64 << 20), ("big.bin", 150 << 20)] {
            let object = ObjectRef {
                profile_id: pid.clone(),
                bucket: bucket.clone(),
                key: name.into(),
            };
            let found = requests
                .object_properties(object)
                .await
                .map(|m| m.size as u64);
            steps.push((
                "the object has its whole size",
                check(
                    found.as_ref().is_ok_and(|s| *s == size),
                    format!("{name}: {found:?}"),
                ),
            ));
        }
        let left = requests
            .unfinished_uploads(pid.clone(), bucket.clone())
            .await;
        steps.push((
            "no unfinished multipart upload is left",
            check(matches!(left, Ok(0)), format!("{left:?}")),
        ));

        // An upload whose target appears meanwhile is not retried.
        std::fs::create_dir_all(work.join("late")).unwrap();
        std::fs::write(work.join("late/late.txt"), b"mine").unwrap();
        std::fs::write(&control, "cut").unwrap();
        let local_late = Location::Local(work.join("late"));
        let rows = requests
            .list(
                local_late.clone(),
                None,
                true,
                crate::listing::Sort::default(),
            )
            .await
            .unwrap()
            .entries;
        let before: std::collections::HashSet<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        let _ = requests
            .execute(plan(&local_late, &rows, &here).unwrap())
            .await;
        let late: Vec<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .filter(|id| !before.contains(id))
            .collect();
        let _ = wait_until(late.clone(), ended).await;
        std::fs::remove_file(&control).unwrap();
        // Someone else writes it before the retry.
        std::fs::create_dir_all(work.join("other")).unwrap();
        std::fs::write(work.join("other/late.txt"), b"theirs").unwrap();
        let local_other = Location::Local(work.join("other"));
        let rows = requests
            .list(
                local_other.clone(),
                None,
                true,
                crate::listing::Sort::default(),
            )
            .await
            .unwrap()
            .entries;
        let before: std::collections::HashSet<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        let _ = requests
            .execute(plan(&local_other, &rows, &here).unwrap())
            .await;
        let other: Vec<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .filter(|id| !before.contains(id))
            .collect();
        let _ = wait_until(other, ended).await;
        let decided = match late.first() {
            Some(id) => requests.auto_retry(id.clone()).await,
            None => Err("the upload was not queued".into()),
        };
        steps.push((
            "an upload whose target appeared is not retried",
            check(
                matches!(decided, Ok(AutoRetry::MaybeWritten)),
                format!("{decided:?}"),
            ),
        ));

        // A download cut off is retried to the same file.
        std::fs::create_dir_all(work.join("down")).unwrap();
        let local_down = Location::Local(work.join("down"));
        let rows: Vec<_> = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries
            .into_iter()
            .filter(|e| e.name == "big.bin")
            .collect();
        let before: std::collections::HashSet<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        let _ = requests
            .execute(plan(&here, &rows, &local_down).unwrap())
            .await;
        let down: Vec<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .filter(|id| !before.contains(id))
            .collect();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        std::fs::write(&control, "cut").unwrap();
        let _ = wait_until(down.clone(), ended).await;
        std::fs::remove_file(&control).unwrap();
        let mut again = Vec::new();
        for id in &down {
            if let Ok(AutoRetry::Queued(new)) = requests.auto_retry(id.clone()).await {
                again.push(new);
            }
        }
        let done = wait_until(again.clone(), ended).await;
        let size = std::fs::metadata(work.join("down/big.bin")).map(|m| m.len());
        steps.push((
            "a cut download is retried whole",
            check(
                done && !again.is_empty() && size.as_ref().is_ok_and(|s| *s == 150 << 20),
                format!("{again:?} {size:?}"),
            ),
        ));

        // Tidy up.
        let rows = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        if let Ok(deletion) = crate::transfer_plan::plan_deletion(&here, &rows) {
            let _ = requests.delete(deletion).await;
        }
        let _ = requests
            .delete_bucket(pid.clone(), bucket.clone(), bucket.clone())
            .await;
        let _ = requests.delete_profile(pid).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_file(&control);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(&work);
    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Uploads in parts and downloads go on where they stopped: after a cut
/// network, after a pause, and after quitting; and start over when the
/// local file or the object changed. Same setup as the cut-network test;
/// the proxy's byte counts show how much each attempt sent again.
#[test]
#[ignore]
fn transfers_go_on_where_they_stopped() {
    use crate::connection::{Draft, Service};
    use crate::object_actions::ObjectRef;
    use crate::tasks::EventQueue;
    use crate::transfer_plan::{plan, plan_deletion};
    use supas3_core::transfer::resume::ResumeState;
    use supas3_core::transfer::TransferStatus;
    let _serial = one_backend_at_a_time();
    let env = |name: &str| {
        std::env::var(format!("SUPAS3_RELIABILITY_{name}"))
            .unwrap_or_else(|_| panic!("SUPAS3_RELIABILITY_{name} is required"))
    };
    let control = std::path::PathBuf::from(env("CONTROL"));
    let counts = std::path::PathBuf::from(format!("{}.bytes", control.display()));
    let _ = std::fs::remove_file(&control);
    let draft = Draft {
        name: "resume".into(),
        region: "us-east-1".into(),
        endpoint: env("ENDPOINT"),
        access_key: env("ACCESS_KEY"),
        secret_key: env("SECRET_KEY"),
        ..Draft::new(Service::Generic)
    };
    let config = test_dir("resume");
    let work = dirs::home_dir()
        .unwrap()
        .join(format!(".supas3-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    for folder in ["up", "up2", "down", "down2"] {
        std::fs::create_dir_all(work.join(folder)).unwrap();
    }
    const MIB: u64 = 1 << 20;
    let size = 300 * MIB;
    let pattern = |seed: u64| -> Vec<u8> {
        (0..size)
            .map(|i| ((i / 4096 * 7 + i + seed) % 251) as u8)
            .collect()
    };
    std::fs::write(work.join("up/big.bin"), pattern(0)).unwrap();
    std::fs::write(work.join("up2/big.bin"), pattern(1)).unwrap();
    let bucket = format!("supas3-resume-{}", std::process::id());
    // Bytes the proxy passed up and down so far.
    let passed = || -> (u64, u64) {
        std::thread::sleep(std::time::Duration::from_millis(700));
        let text = std::fs::read_to_string(&counts).unwrap_or_default();
        let mut fields = text.split_whitespace().map(|n| n.parse().unwrap_or(0));
        (fields.next().unwrap_or(0), fields.next().unwrap_or(0))
    };
    let mut steps: Vec<(String, Result<(), String>)> = Vec::new();
    let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };

    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let (pid, paused_download, paused_upload) = futures_lite(async {
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let pid = profile.id.clone();
        steps.push((
            "make a bucket".into(),
            requests
                .create_bucket(pid.clone(), bucket.clone(), "us-east-1".into())
                .await,
        ));
        // 128 MiB parts at 32 MiB/s: one part every 4 s.
        requests
            .set_transfer_limits(crate::settings::TransferSettings {
                concurrency: 2,
                bandwidth_kib: 32 * 1024,
                staging_dir: None,
            })
            .await
            .unwrap();
        let job_of = |id: String| {
            let requests = requests.clone();
            async move { requests.transfer_job(id).await.ok().flatten() }
        };
        let wait_for = |id: String, done: fn(&TransferStatus) -> bool| {
            let requests = requests.clone();
            async move {
                for _ in 0..1500 {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    if let Ok(Some(job)) = requests.transfer_job(id.clone()).await {
                        if done(&job.status) {
                            return Some(job);
                        }
                    }
                }
                None
            }
        };
        let ended = |status: &TransferStatus| {
            matches!(
                status,
                TransferStatus::Completed | TransferStatus::Failed(_) | TransferStatus::Cancelled
            )
        };
        let completed = |status: &TransferStatus| *status == TransferStatus::Completed;
        let paused = |status: &TransferStatus| *status == TransferStatus::Paused;
        // Queues a plan and gives the id of the one transfer it added.
        let start = |from: Location, to: Location| {
            let requests = requests.clone();
            async move {
                let before: std::collections::HashSet<String> = requests
                    .transfers()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|job| job.id)
                    .collect();
                let rows = requests
                    .list(from.clone(), None, true, crate::listing::Sort::default())
                    .await
                    .unwrap()
                    .entries
                    .into_iter()
                    .filter(|row| row.name == "big.bin")
                    .collect::<Vec<_>>();
                requests
                    .execute(plan(&from, &rows, &to).unwrap())
                    .await
                    .unwrap();
                requests
                    .transfers()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|job| job.id)
                    .find(|id| !before.contains(id))
                    .unwrap()
            }
        };
        let kept_parts = |job: &Option<supas3_core::transfer::TransferJob>| match job
            .as_ref()
            .and_then(|job| job.resume.clone())
        {
            Some(ResumeState::Upload(upload)) => (upload.parts.len(), upload.done_bytes()),
            _ => (0, 0),
        };
        let kept_bytes = |job: &Option<supas3_core::transfer::TransferJob>| match job
            .as_ref()
            .and_then(|job| job.resume.clone())
        {
            Some(ResumeState::Download(download)) => download.bytes,
            Some(ResumeState::ChunkedDownload(download)) => download.done_bytes(),
            _ => 0,
        };
        let size_of = |key: &str| {
            let (requests, pid, bucket, key) = (
                requests.clone(),
                pid.clone(),
                bucket.clone(),
                key.to_string(),
            );
            async move {
                requests
                    .object_properties(ObjectRef {
                        profile_id: pid,
                        bucket,
                        key,
                    })
                    .await
                    .map(|m| m.size as u64)
            }
        };
        let root = Location::objects(&pid, &bucket, "");
        let a = Location::objects(&pid, &bucket, "a/");
        let b = Location::objects(&pid, &bucket, "b/");

        // 1. An upload cut off after its first part goes on from there.
        let id = start(Location::Local(work.join("up")), a.clone()).await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        std::fs::write(&control, "cut").unwrap();
        let failed = wait_for(id.clone(), ended).await;
        let (parts, kept_up_bytes) = kept_parts(&failed);
        steps.push((
            format!("a cut upload keeps its sent parts ({parts})"),
            check(parts >= 1, format!("{:?}", failed.map(|job| job.status))),
        ));
        std::fs::remove_file(&control).unwrap();
        let (up_before, _) = passed();
        let retried = requests.retry_transfer(id.clone()).await;
        steps.push((
            "the retry goes on under the same id".into(),
            check(retried == Ok(Some(id.clone())), format!("{retried:?}")),
        ));
        let done = wait_for(id.clone(), ended).await;
        let (up_after, _) = passed();
        let sent = (up_after - up_before) / MIB;
        steps.push((
            format!("it completes, sending only the rest ({sent} MiB)"),
            check(
                done.as_ref()
                    .is_some_and(|job| job.status == TransferStatus::Completed)
                    && sent < (size.saturating_sub(kept_up_bytes)) / MIB + 24,
                format!("{:?}", done.map(|job| job.status)),
            ),
        ));
        let found = size_of("a/big.bin").await;
        steps.push((
            "the object is whole".into(),
            check(found == Ok(size), format!("{found:?}")),
        ));

        // 2. Paused, then continued.
        let id = start(Location::Local(work.join("up")), b.clone()).await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        let pause = requests.pause_transfer(id.clone()).await;
        let stopped = wait_for(id.clone(), paused).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let stopped = job_of(id.clone()).await.or(stopped);
        let (parts, kept_up_bytes) = kept_parts(&stopped);
        steps.push((
            format!("a paused upload keeps its parts ({parts})"),
            check(pause == Ok(true) && parts >= 1, format!("{pause:?}")),
        ));
        let (up_before, _) = passed();
        let continued = requests.continue_transfer(id.clone()).await;
        let done = wait_for(id.clone(), ended).await;
        let (up_after, _) = passed();
        let sent = (up_after - up_before) / MIB;
        steps.push((
            format!("continued, it sends only the rest ({sent} MiB)"),
            check(
                continued == Ok(true)
                    && done
                        .as_ref()
                        .is_some_and(|job| job.status == TransferStatus::Completed)
                    && sent < (size.saturating_sub(kept_up_bytes)) / MIB + 24,
                format!("{continued:?} {:?}", done.map(|job| job.status)),
            ),
        ));

        // 3. A local file changed in between: started over.
        let id = start(Location::Local(work.join("up2")), root.clone()).await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        let _ = requests.pause_transfer(id.clone()).await;
        let _ = wait_for(id.clone(), paused).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        std::fs::write(work.join("up2/big.bin"), pattern(2)).unwrap();
        let (up_before, _) = passed();
        let _ = requests.continue_transfer(id.clone()).await;
        let done = wait_for(id.clone(), ended).await;
        let (up_after, _) = passed();
        let sent = (up_after - up_before) / MIB;
        steps.push((
            format!("a changed file is sent whole ({sent} MiB)"),
            check(
                done.as_ref()
                    .is_some_and(|job| job.status == TransferStatus::Completed)
                    && sent >= 300,
                format!("{:?}", done.map(|job| job.status)),
            ),
        ));
        let unfinished = requests
            .unfinished_uploads(pid.clone(), bucket.clone())
            .await;
        steps.push((
            "no unfinished upload is left".into(),
            check(unfinished == Ok(0), format!("{unfinished:?}")),
        ));

        // 4. A download cut off goes on from where it stopped.
        let id = start(a.clone(), Location::Local(work.join("down"))).await;
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        std::fs::write(&control, "cut").unwrap();
        let failed = wait_for(id.clone(), ended).await;
        let kept = kept_bytes(&failed);
        steps.push((
            format!("a cut download keeps its file ({} MiB)", kept / MIB),
            check(kept > 0, format!("{:?}", failed.map(|job| job.status))),
        ));
        std::fs::remove_file(&control).unwrap();
        let (_, down_before) = passed();
        let retried = requests.retry_transfer(id.clone()).await;
        let done = wait_for(id.clone(), ended).await;
        let (_, down_after) = passed();
        let fetched = (down_after - down_before) / MIB;
        steps.push((
            format!("it completes, fetching only the rest ({fetched} MiB)"),
            check(
                retried == Ok(Some(id.clone()))
                    && done
                        .as_ref()
                        .is_some_and(|job| job.status == TransferStatus::Completed)
                    && fetched < (size - kept) / MIB + 10,
                format!("{retried:?} {:?}", done.map(|job| job.status)),
            ),
        ));
        let same = std::fs::read(work.join("down/big.bin")).ok() == Some(pattern(0));
        steps.push((
            "the download is byte for byte the object".into(),
            check(same, String::new()),
        ));

        // 5. Paused while the object is replaced: started over, new content.
        let id = start(root.clone(), Location::Local(work.join("down2"))).await;
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        let _ = requests.pause_transfer(id.clone()).await;
        let stopped = wait_for(id.clone(), paused).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let stopped = job_of(id.clone()).await.or(stopped);
        steps.push((
            "a paused download keeps its file".into(),
            check(kept_bytes(&stopped) > 0, String::new()),
        ));
        let rows: Vec<_> = requests
            .list(root.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries
            .into_iter()
            .filter(|row| row.name == "big.bin")
            .collect();
        let _ = requests.delete(plan_deletion(&root, &rows).unwrap()).await;
        std::fs::write(work.join("up2/big.bin"), pattern(3)).unwrap();
        let replaced = start(Location::Local(work.join("up2")), root.clone()).await;
        let _ = wait_for(replaced, completed).await;
        let _ = requests.continue_transfer(id.clone()).await;
        let done = wait_for(id.clone(), ended).await;
        let fresh = std::fs::read(work.join("down2/big.bin")).ok() == Some(pattern(3));
        steps.push((
            "a replaced object is downloaded afresh".into(),
            check(
                fresh && done.is_some_and(|job| job.status == TransferStatus::Completed),
                String::new(),
            ),
        ));

        // 6. Removing or cancelling a paused transfer lets go of what it kept.
        let id = start(
            Location::Local(work.join("up")),
            Location::objects(&pid, &bucket, "c/"),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        let _ = requests.pause_transfer(id.clone()).await;
        let _ = wait_for(id.clone(), paused).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let cancelled = requests.cancel_transfer(id.clone()).await;
        let unfinished = requests
            .unfinished_uploads(pid.clone(), bucket.clone())
            .await;
        steps.push((
            "cancelling a paused upload aborts its parts".into(),
            check(
                cancelled.is_ok() && unfinished == Ok(0),
                format!("{cancelled:?} {unfinished:?}"),
            ),
        ));
        std::fs::remove_dir_all(work.join("down2")).unwrap();
        std::fs::create_dir_all(work.join("down2")).unwrap();
        let id = start(a.clone(), Location::Local(work.join("down2"))).await;
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        let _ = requests.pause_transfer(id.clone()).await;
        let _ = wait_for(id.clone(), paused).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let removed = requests.cancel_transfer(id.clone()).await;
        let left: Vec<_> = std::fs::read_dir(work.join("down2"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .collect();
        steps.push((
            "cancelling a paused download removes its file".into(),
            check(
                removed.is_ok() && left.is_empty(),
                format!("{removed:?} {left:?}"),
            ),
        ));

        // 7. An upload paused before quitting stays paused; a download
        // running when the app quits is paused. Both go on after the
        // next start.
        let upload = start(
            Location::Local(work.join("up")),
            Location::objects(&pid, &bucket, "d/"),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        let _ = requests.pause_transfer(upload.clone()).await;
        let _ = wait_for(upload.clone(), paused).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let id = start(a.clone(), Location::Local(work.join("down2"))).await;
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        (pid, id, upload)
    });
    // Quitting pauses it.
    drop(requests);
    drop(backend);
    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    futures_lite(async {
        let job = requests
            .transfer_job(paused_download.clone())
            .await
            .ok()
            .flatten();
        let kept = job
            .as_ref()
            .and_then(|job| job.resume.as_ref())
            .is_some_and(|resume| resume.is_download() && resume.done_bytes() > 0);
        steps.push((
            "after quitting, the download is paused and kept its file".into(),
            check(
                kept && job
                    .as_ref()
                    .is_some_and(|job| job.status == TransferStatus::Paused),
                format!("{:?}", job.map(|job| job.status)),
            ),
        ));
        let continued = requests.continue_transfer(paused_download.clone()).await;
        let mut done = None;
        for _ in 0..1500 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let job = requests
                .transfer_job(paused_download.clone())
                .await
                .ok()
                .flatten();
            if job.as_ref().is_some_and(|job| {
                matches!(
                    job.status,
                    TransferStatus::Completed
                        | TransferStatus::Failed(_)
                        | TransferStatus::Cancelled
                )
            }) {
                done = job;
                break;
            }
        }
        let same = std::fs::read(work.join("down2/big.bin")).ok() == Some(pattern(0));
        steps.push((
            "after the next start it goes on and completes".into(),
            check(
                continued == Ok(true)
                    && same
                    && done.is_some_and(|job| job.status == TransferStatus::Completed),
                format!("{continued:?}"),
            ),
        ));
        let job = requests
            .transfer_job(paused_upload.clone())
            .await
            .ok()
            .flatten();
        let parts = matches!(job.as_ref().and_then(|job| job.resume.clone()), Some(ResumeState::Upload(kept)) if !kept.parts.is_empty());
        steps.push((
            "an upload paused before quitting is still paused, with its parts".into(),
            check(
                parts
                    && job
                        .as_ref()
                        .is_some_and(|job| job.status == TransferStatus::Paused),
                format!("{:?}", job.map(|job| job.status)),
            ),
        ));
        let continued = requests.continue_transfer(paused_upload.clone()).await;
        let mut done = None;
        for _ in 0..1500 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let job = requests
                .transfer_job(paused_upload.clone())
                .await
                .ok()
                .flatten();
            if job.as_ref().is_some_and(|job| {
                matches!(
                    job.status,
                    TransferStatus::Completed
                        | TransferStatus::Failed(_)
                        | TransferStatus::Cancelled
                )
            }) {
                done = job;
                break;
            }
        }
        steps.push((
            "and it goes on to the end".into(),
            check(
                continued == Ok(true)
                    && done.is_some_and(|job| job.status == TransferStatus::Completed),
                format!("{continued:?}"),
            ),
        ));
        let root = Location::objects(&pid, &bucket, "");
        for prefix in ["a/", "b/", "c/", "d/", ""] {
            let here = Location::objects(&pid, &bucket, prefix);
            let rows = requests
                .list(here.clone(), None, true, crate::listing::Sort::default())
                .await
                .unwrap_or_default()
                .entries;
            if let Ok(deletion) = plan_deletion(&here, &rows) {
                let _ = requests.delete(deletion).await;
            }
        }
        let _ = root;
        let _ = requests
            .unfinished_uploads(pid.clone(), bucket.clone())
            .await;
        let _ = requests
            .delete_bucket(pid.clone(), bucket.clone(), bucket.clone())
            .await;
        let _ = requests.delete_profile(pid).await;
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(&work);
    for (step, result) in &steps {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = steps.iter().filter(|(_, result)| result.is_err()).collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Pauses and continues an upload in parts and a download on real
/// storage, then compares the download with the original byte for byte.
/// Uses the SUPAS3_PANE1_* variables; run with
/// `SUPAS3_SMOKE_TEST=pause_and_continue` (size: SUPAS3_LARGE_MIB,
/// default 256).
#[test]
#[ignore]
fn pause_and_continue_on_real_storage() {
    use crate::connection::{Draft, Service};
    use crate::tasks::EventQueue;
    use crate::transfer_plan::{plan, plan_deletion};
    use supas3_core::transfer::resume::ResumeState;
    use supas3_core::transfer::TransferStatus;
    let _serial = one_backend_at_a_time();
    let key = |field: &str| {
        let name = format!("SUPAS3_PANE1_{field}");
        std::env::var(&name).unwrap_or_else(|_| panic!("{name} is required"))
    };
    let service = match key("SERVICE").as_str() {
        "oss" => Service::Oss,
        "cos" => Service::Cos,
        "obs" => Service::Obs,
        "e2" => Service::IdriveE2,
        "minio" => Service::Minio,
        _ => Service::Generic,
    };
    let mib: u64 = std::env::var("SUPAS3_LARGE_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256);
    let draft = Draft {
        name: "pause".into(),
        region: key("REGION"),
        endpoint: key("ENDPOINT"),
        access_key: key("ACCESS_KEY"),
        secret_key: key("SECRET_KEY"),
        bucket: key("BUCKET"),
        ..Draft::new(service)
    };
    let config = test_dir("pause");
    let work = dirs::home_dir()
        .unwrap()
        .join(format!(".supas3-pause-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(work.join("up")).unwrap();
    std::fs::create_dir_all(work.join("down")).unwrap();
    let original: Vec<u8> = (0..mib << 20)
        .map(|i| ((i / 4096 * 13 + i) % 251) as u8)
        .collect();
    std::fs::write(work.join("up/paused.bin"), &original).unwrap();
    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-pause/{}/", std::process::id());
    let report = futures_lite(async {
        let mut steps: Vec<(String, Result<(), String>)> = Vec::new();
        let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let pid = profile.id.clone();
        let here = Location::objects(&pid, &draft.bucket, &run);
        // Queues a plan and gives the id of the one transfer it added.
        let start = |from: Location, to: Location| {
            let requests = requests.clone();
            async move {
                let before: std::collections::HashSet<String> = requests
                    .transfers()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|job| job.id)
                    .collect();
                let rows: Vec<_> = requests
                    .list(from.clone(), None, true, crate::listing::Sort::default())
                    .await
                    .unwrap()
                    .entries
                    .into_iter()
                    .filter(|row| row.name == "paused.bin")
                    .collect();
                requests
                    .execute(plan(&from, &rows, &to).unwrap())
                    .await
                    .unwrap();
                requests
                    .transfers()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|job| job.id)
                    .find(|id| !before.contains(id))
                    .unwrap()
            }
        };
        // Waits until `ready` holds for the transfer, printing progress.
        let wait = |id: String, ready: fn(&supas3_core::transfer::TransferJob) -> bool| {
            let requests = requests.clone();
            async move {
                for tick in 0..(4 * 3600) {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    if let Ok(Some(job)) = requests.transfer_job(id.clone()).await {
                        if tick % 120 == 0 {
                            println!(
                                "  {:?} {}/{}",
                                job.status, job.processed_bytes, job.total_bytes
                            );
                        }
                        if ready(&job) {
                            return Some(job);
                        }
                    }
                }
                None
            }
        };
        fn ended(job: &supas3_core::transfer::TransferJob) -> bool {
            matches!(
                job.status,
                TransferStatus::Completed | TransferStatus::Failed(_) | TransferStatus::Cancelled
            )
        }

        // Upload: paused once the first part is in, then continued.
        let id = start(Location::Local(work.join("up")), here.clone()).await;
        let _ = wait(id.clone(), |job| {
            job.processed_bytes > (140 << 20)
                || job.status != TransferStatus::InProgress && job.processed_bytes > 0
        })
        .await;
        let paused = requests.pause_transfer(id.clone()).await;
        let stopped = wait(id.clone(), |job| {
            matches!(job.resume, Some(ResumeState::Upload(_))) || ended(job)
        })
        .await;
        let parts = match stopped.and_then(|job| job.resume) {
            Some(ResumeState::Upload(upload)) => upload.parts.len(),
            _ => 0,
        };
        steps.push((
            format!("pause an upload after its first part ({parts} kept)"),
            check(paused == Ok(true) && parts >= 1, format!("{paused:?}")),
        ));
        let continued = requests.continue_transfer(id.clone()).await;
        let done = wait(id.clone(), ended).await;
        steps.push((
            "continue it to the end".into(),
            check(
                continued == Ok(true)
                    && done
                        .as_ref()
                        .is_some_and(|job| job.status == TransferStatus::Completed),
                format!("{continued:?} {:?}", done.map(|job| job.status)),
            ),
        ));

        // Download: paused part way, then continued.
        let id = start(here.clone(), Location::Local(work.join("down"))).await;
        let _ = wait(id.clone(), |job| {
            job.processed_bytes > (40 << 20) || ended(job)
        })
        .await;
        let paused = requests.pause_transfer(id.clone()).await;
        let stopped = wait(id.clone(), |job| {
            job.resume.as_ref().is_some_and(ResumeState::is_download) || ended(job)
        })
        .await;
        let kept = match stopped.and_then(|job| job.resume) {
            Some(ResumeState::Download(download)) => download.bytes,
            Some(ResumeState::ChunkedDownload(download)) => download.done_bytes(),
            _ => 0,
        };
        steps.push((
            format!("pause a download part way ({} MiB kept)", kept >> 20),
            check(paused == Ok(true) && kept > 0, format!("{paused:?}")),
        ));
        let continued = requests.continue_transfer(id.clone()).await;
        let done = wait(id.clone(), ended).await;
        steps.push((
            "continue it to the end".into(),
            check(
                continued == Ok(true)
                    && done
                        .as_ref()
                        .is_some_and(|job| job.status == TransferStatus::Completed),
                format!("{continued:?} {:?}", done.map(|job| job.status)),
            ),
        ));
        let same =
            std::fs::read(work.join("down/paused.bin")).ok().as_deref() == Some(&original[..]);
        steps.push((
            "the download matches the original byte for byte".into(),
            check(same, String::new()),
        ));

        let rows = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        if let Ok(deletion) = plan_deletion(&here, &rows) {
            let _ = requests.delete(deletion).await;
        }
        let _ = requests.delete_profile(pid).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(&work);
    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// A download whose connection hangs must fail, as a network failure,
/// rather than wait for ever. Same setup as the cut-network test; the
/// proxy's control file holds "stall".
#[test]
#[ignore]
fn a_stalled_download_fails() {
    use crate::connection::{Draft, Service};
    use crate::tasks::EventQueue;
    use crate::transfer_plan::plan;
    use supas3_core::transfer::TransferStatus;
    let _serial = one_backend_at_a_time();
    let env = |name: &str| std::env::var(format!("SUPAS3_RELIABILITY_{name}")).unwrap();
    let control = std::path::PathBuf::from(env("CONTROL"));
    let _ = std::fs::remove_file(&control);
    let draft = Draft {
        name: "stall".into(),
        region: "us-east-1".into(),
        endpoint: env("ENDPOINT"),
        access_key: env("ACCESS_KEY"),
        secret_key: env("SECRET_KEY"),
        ..Draft::new(Service::Generic)
    };
    let config = test_dir("stall");
    let work = dirs::home_dir()
        .unwrap()
        .join(format!(".supas3-stall-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(work.join("up")).unwrap();
    std::fs::create_dir_all(work.join("down")).unwrap();
    std::fs::write(work.join("up/stall.bin"), vec![7u8; 64 << 20]).unwrap();
    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let bucket = format!("supas3-stall-{}", std::process::id());
    let outcome = futures_lite(async {
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let pid = profile.id.clone();
        requests
            .create_bucket(pid.clone(), bucket.clone(), "us-east-1".into())
            .await
            .unwrap();
        let here = Location::objects(&pid, &bucket, "");
        let up = Location::Local(work.join("up"));
        let rows = requests
            .list(up.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        requests
            .execute(plan(&up, &rows, &here).unwrap())
            .await
            .unwrap();
        for _ in 0..300 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if requests.transfers().await.unwrap().iter().all(|job| {
                !matches!(
                    job.status,
                    TransferStatus::Pending | TransferStatus::InProgress
                )
            }) {
                break;
            }
        }
        // Slow, so the download is still running when the stall comes.
        requests
            .set_transfer_limits(crate::settings::TransferSettings {
                concurrency: 2,
                bandwidth_kib: 2048,
                staging_dir: None,
            })
            .await
            .unwrap();
        let down = Location::Local(work.join("down"));
        let rows = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        let before: std::collections::HashSet<String> = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        requests
            .execute(plan(&here, &rows, &down).unwrap())
            .await
            .unwrap();
        let id = requests
            .transfers()
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .find(|id| !before.contains(id))
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        std::fs::write(&control, "stall").unwrap();
        let started = std::time::Instant::now();
        let mut status = None;
        while started.elapsed() < std::time::Duration::from_secs(180) {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            status = requests
                .transfer_job(id.clone())
                .await
                .ok()
                .flatten()
                .map(|job| job.status);
            if !matches!(
                status,
                Some(TransferStatus::Pending | TransferStatus::InProgress)
            ) {
                break;
            }
        }
        let took = started.elapsed();
        std::fs::remove_file(&control).unwrap();
        let rows = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        if let Ok(deletion) = crate::transfer_plan::plan_deletion(&here, &rows) {
            let _ = requests.delete(deletion).await;
        }
        let _ = requests
            .delete_bucket(pid.clone(), bucket.clone(), bucket.clone())
            .await;
        let _ = requests.delete_profile(pid).await;
        (status, took)
    });
    drop(backend);
    let _ = std::fs::remove_file(&control);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(&work);
    println!("after the stall: {:?} in {:?}", outcome.0, outcome.1);
    assert!(
        matches!(&outcome.0, Some(TransferStatus::Failed(message)) if crate::auto_retry::transient(message)),
        "{outcome:?}"
    );
}

/// Moves one large file through a connection: upload, copy within the
/// connection, download, and a byte-for-byte comparison. The size in
/// MiB comes from SUPAS3_LARGE_MIB (1024 at first); above 5 GiB the copy
/// is made in parts. Uses the SUPAS3_PANE1_* variables; run with
/// `SUPAS3_SMOKE_TEST=large_files`.
#[test]
#[ignore]
fn large_files_move_whole() {
    use crate::connection::{Draft, Service};
    use crate::object_actions::ObjectRef;
    use crate::tasks::{EventQueue, Tasks};
    use crate::transfer_plan::{plan, plan_deletion};
    use std::io::{Read, Write};
    use std::time::Instant;
    let _serial = one_backend_at_a_time();
    let key = |field: &str| {
        let name = format!("SUPAS3_PANE1_{field}");
        std::env::var(&name).unwrap_or_else(|_| panic!("{name} is required"))
    };
    let service = match key("SERVICE").as_str() {
        "oss" => Service::Oss,
        "cos" => Service::Cos,
        "obs" => Service::Obs,
        "e2" => Service::IdriveE2,
        "minio" => Service::Minio,
        _ => Service::Generic,
    };
    let mib: u64 = std::env::var("SUPAS3_LARGE_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1024);
    let draft = Draft {
        name: "large".into(),
        region: key("REGION"),
        endpoint: key("ENDPOINT"),
        access_key: key("ACCESS_KEY"),
        secret_key: key("SECRET_KEY"),
        bucket: key("BUCKET"),
        ..Draft::new(service)
    };
    let config = test_dir("large");
    let work = dirs::home_dir()
        .unwrap()
        .join(format!(".supas3-large-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(work.join("up")).unwrap();
    std::fs::create_dir_all(work.join("down")).unwrap();
    // Content that differs along the file, so a misplaced part shows.
    {
        let mut file =
            std::io::BufWriter::new(std::fs::File::create(work.join("up/large.bin")).unwrap());
        let mut block = vec![0u8; 1 << 20];
        for index in 0..mib {
            for (offset, byte) in block.iter_mut().enumerate() {
                *byte = ((offset as u64 * 31 + index * 7) % 251) as u8;
            }
            file.write_all(&block).unwrap();
        }
    }
    let size = mib << 20;
    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-large/{}/", std::process::id());

    let report = futures_lite(async {
        let mut steps: Vec<(String, Result<(), String>)> = Vec::new();
        let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let pid = profile.id.clone();
        let settle = || async {
            let mut tasks = Tasks::default();
            for tick in 0..(12 * 3600) {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if let Ok(jobs) = requests.transfers().await {
                    if tick % 120 == 0 {
                        for job in jobs.iter().filter(|job| {
                            matches!(
                                job.status,
                                supas3_core::transfer::TransferStatus::InProgress
                                    | supas3_core::transfer::TransferStatus::Pending
                            )
                        }) {
                            println!(
                                "  {:?} {} {}/{} {:?}",
                                job.transfer_type,
                                job.key,
                                job.processed_bytes,
                                job.total_bytes,
                                job.phase
                            );
                        }
                    }
                    tasks.merge_snapshot(&jobs);
                    if tasks.counts().active == 0 {
                        let failed: Vec<String> = tasks
                            .list(crate::tasks::TaskFilter::Failed)
                            .iter()
                            .map(|task| format!("{}: {:?}", task.name, task.state))
                            .collect();
                        return if failed.is_empty() {
                            Ok(())
                        } else {
                            Err(failed.join("; "))
                        };
                    }
                }
            }
            Err("transfers did not finish".to_string())
        };
        let size_of = |key: String| {
            let (requests, pid, bucket) = (requests.clone(), pid.clone(), draft.bucket.clone());
            async move {
                requests
                    .object_properties(ObjectRef {
                        profile_id: pid,
                        bucket,
                        key,
                    })
                    .await
                    .map(|m| m.size as u64)
            }
        };

        let here = Location::objects(&pid, &draft.bucket, &run);
        let local = Location::Local(work.join("up"));
        let rows = requests
            .list(local.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        let started = Instant::now();
        let queued = requests
            .execute(plan(&local, &rows, &here).unwrap())
            .await
            .map(|_| ());
        let done = match queued {
            Ok(()) => settle().await,
            Err(error) => Err(error),
        };
        if let Err(error) = &done {
            // Nothing to copy or download: say why and stop here.
            println!("upload failed: {error}");
            steps.push((format!("upload {mib} MiB"), done));
            let _ = requests.delete_profile(pid).await;
            return steps;
        }
        steps.push((
            format!("upload {mib} MiB ({:.0?})", started.elapsed()),
            done,
        ));
        let found = size_of(format!("{run}large.bin")).await;
        steps.push((
            "the upload has the whole size".into(),
            check(matches!(found, Ok(s) if s == size), format!("{found:?}")),
        ));

        // Within the connection: the service copies; in parts above 5 GiB.
        let copies = Location::objects(&pid, &draft.bucket, &format!("{run}copy/"));
        let rows: Vec<_> = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries
            .into_iter()
            .filter(|e| e.name == "large.bin")
            .collect();
        let started = Instant::now();
        let copied = requests.execute(plan(&here, &rows, &copies).unwrap()).await;
        let copied = match copied {
            Ok(outcome) if outcome.failures.is_empty() => settle().await,
            Ok(outcome) => Err(outcome.failures.join("; ")),
            Err(error) => Err(error),
        };
        steps.push((
            format!("copy within the connection ({:.0?})", started.elapsed()),
            copied,
        ));
        let found = size_of(format!("{run}copy/large.bin")).await;
        steps.push((
            "the copy has the whole size".into(),
            check(matches!(found, Ok(s) if s == size), format!("{found:?}")),
        ));

        // Download the copy and compare it with the original.
        let local_down = Location::Local(work.join("down"));
        let rows: Vec<_> = requests
            .list(copies.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        let started = Instant::now();
        let queued = requests
            .execute(plan(&copies, &rows, &local_down).unwrap())
            .await
            .map(|_| ());
        let done = match queued {
            Ok(()) => settle().await,
            Err(error) => Err(error),
        };
        steps.push((format!("download ({:.0?})", started.elapsed()), done));
        let same = (|| -> std::io::Result<bool> {
            let mut left = std::io::BufReader::new(std::fs::File::open(work.join("up/large.bin"))?);
            let mut right =
                std::io::BufReader::new(std::fs::File::open(work.join("down/large.bin"))?);
            let (mut a, mut b) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
            loop {
                let n = left.read(&mut a)?;
                let mut filled = 0;
                while filled < n {
                    let m = right.read(&mut b[filled..n])?;
                    if m == 0 {
                        return Ok(false);
                    }
                    filled += m;
                }
                if n == 0 {
                    return Ok(right.read(&mut b)? == 0);
                }
                if a[..n] != b[..n] {
                    return Ok(false);
                }
            }
        })();
        steps.push((
            "the download matches the original byte for byte".into(),
            check(matches!(same, Ok(true)), format!("{same:?}")),
        ));

        let parent = here.parent().unwrap();
        let rows = requests
            .list(parent.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        let own: Vec<_> = rows
            .into_iter()
            .filter(|e| e.prefix.as_deref() == Some(run.as_str()))
            .collect();
        let deleted = match plan_deletion(&parent, &own) {
            Ok(deletion) => requests.delete(deletion).await.map(|_| ()),
            Err(refusal) => Err(format!("{refusal:?}")),
        };
        steps.push(("delete".into(), deleted));
        let _ = requests.delete_profile(pid).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(&work);
    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Moves on real storage: up, within a bucket, down and across two
/// connections; each original goes only once its copy is checked.
/// Run with `SUPAS3_SMOKE_TEST=moves scripts/smoke-panes.sh <t1> <t2>`.
#[test]
#[ignore = "needs two real connections"]
fn moves_work_end_to_end_on_real_storage() {
    let _serial = one_backend_at_a_time();
    use crate::connection::{Draft, Service};
    use crate::listing::Entry;
    use crate::moves::{Control, Report};
    use crate::transfer_plan::Plan;
    let draft = |pane: u8| {
        let key = |field: &str| {
            let name = format!("SUPAS3_PANE{pane}_{field}");
            std::env::var(&name).unwrap_or_else(|_| panic!("{name} is required"))
        };
        let service = match key("SERVICE").as_str() {
            "oss" => Service::Oss,
            "cos" => Service::Cos,
            "obs" => Service::Obs,
            "e2" => Service::IdriveE2,
            "minio" => Service::Minio,
            _ => Service::Generic,
        };
        Draft {
            name: format!("moves-{pane}"),
            region: key("REGION"),
            endpoint: key("ENDPOINT"),
            access_key: key("ACCESS_KEY"),
            secret_key: key("SECRET_KEY"),
            bucket: key("BUCKET"),
            ..Draft::new(service)
        }
    };
    let (first, second) = (draft(1), draft(2));
    let config = test_dir("moves");
    let work = test_dir("moves-data");
    // Local originals go to a recycle bin inside the test's folder.
    std::env::set_var("XDG_DATA_HOME", work.join("xdg"));
    let queue = std::sync::Arc::new(crate::tasks::EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-moves/{}/", std::process::id());

    struct Go;
    impl Control for Go {
        fn cancelled(&self) -> bool {
            false
        }
        fn progress(&self, _: u64, _: u64) {}
    }
    // Moves run on a thread of their own, as the application's jobs do.
    let move_now = |plan: Plan| -> Report {
        let requests = requests.clone();
        std::thread::spawn(move || crate::moves::run(&plan, &requests, &Go))
            .join()
            .unwrap()
            .unwrap_or_else(|stopped| panic!("{stopped:?}"))
    };
    let sort = crate::listing::Sort::default;
    let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
    let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };

    let one = requests.wait(requests.save_profile(first.to_profile(None), false));
    let two = requests.wait(requests.save_profile(second.to_profile(None), false));
    let (one, two) = (one.unwrap(), two.unwrap());
    let here = Location::objects(&one.id, &first.bucket, &run);
    let there = Location::objects(&two.id, &second.bucket, &run);
    let names = |location: Location| -> Vec<String> {
        let mut names: Vec<String> = requests
            .wait(requests.list(location, None, true, sort()))
            .map(|page| page.entries.into_iter().map(|entry| entry.name).collect())
            .unwrap_or_default();
        names.sort();
        names
    };
    let rows = |location: &Location, wanted: &[&str]| -> Vec<Entry> {
        requests
            .wait(requests.list(location.clone(), None, true, sort()))
            .unwrap()
            .entries
            .into_iter()
            .filter(|entry| wanted.contains(&entry.name.as_str()))
            .collect()
    };

    // Up: a folder with a nested file and an empty folder, and a file.
    let local = Location::Local(work.join("from"));
    std::fs::create_dir_all(work.join("from/site/css")).unwrap();
    std::fs::create_dir_all(work.join("from/site/empty")).unwrap();
    std::fs::write(work.join("from/site/index.html"), b"<p>hi</p>").unwrap();
    std::fs::write(work.join("from/site/css/main.css"), b"p{}").unwrap();
    std::fs::write(work.join("from/solo.txt"), b"solo").unwrap();
    let up = crate::transfer_plan::plan(&local, &rows(&local, &["site", "solo.txt"]), &here);
    let report = move_now(up.unwrap());
    steps.push((
        "move up",
        check(report.kept.is_empty(), format!("{report:?}")),
    ));
    steps.push((
        "local originals are in the bin",
        check(
            !work.join("from/site").exists() && !work.join("from/solo.txt").exists(),
            "still here".into(),
        ),
    ));
    steps.push((
        "objects are there",
        match (names(here.clone()), names(here.child("site"))) {
            (top, site)
                if top == ["site", "solo.txt"] && site == ["css", "empty", "index.html"] =>
            {
                Ok(())
            }
            other => Err(format!("{other:?}")),
        },
    ));

    // Within the connection: the folder into a subfolder.
    requests
        .wait(requests.create_folder(here.clone(), "inner".into()))
        .unwrap();
    let within = crate::transfer_plan::plan(&here, &rows(&here, &["site"]), &here.child("inner"));
    let report = move_now(within.unwrap());
    steps.push((
        "move within",
        check(report.kept.is_empty(), format!("{report:?}")),
    ));
    steps.push((
        "moved within",
        match (
            names(here.clone()),
            names(here.child("inner").child("site")),
        ) {
            (top, site)
                if top == ["inner", "solo.txt"] && site == ["css", "empty", "index.html"] =>
            {
                Ok(())
            }
            other => Err(format!("{other:?}")),
        },
    ));

    // Across connections: the folder to the second connection.
    let inner = here.child("inner");
    let across = crate::transfer_plan::plan(&inner, &rows(&inner, &["site"]), &there);
    let report = move_now(across.unwrap());
    steps.push((
        "move across",
        check(report.kept.is_empty(), format!("{report:?}")),
    ));
    steps.push((
        "moved across",
        match (
            names(inner.clone()),
            names(there.child("site").child("css")),
        ) {
            (left, css) if left.is_empty() && css == ["main.css"] => Ok(()),
            other => Err(format!("{other:?}")),
        },
    ));

    // Down: the file and the folder to this computer.
    let out = Location::Local(work.join("out"));
    std::fs::create_dir_all(work.join("out")).unwrap();
    let down = crate::transfer_plan::plan(&here, &rows(&here, &["solo.txt"]), &out);
    let report = move_now(down.unwrap());
    steps.push((
        "move a file down",
        check(report.kept.is_empty(), format!("{report:?}")),
    ));
    let down = crate::transfer_plan::plan(&there, &rows(&there, &["site"]), &out);
    let report = move_now(down.unwrap());
    steps.push((
        "move a folder down",
        check(report.kept.is_empty(), format!("{report:?}")),
    ));
    steps.push((
        "files arrived",
        check(
            std::fs::read(work.join("out/solo.txt")).ok().as_deref() == Some(&b"solo"[..])
                && std::fs::read(work.join("out/site/css/main.css"))
                    .ok()
                    .as_deref()
                    == Some(&b"p{}"[..])
                && work.join("out/site/empty").is_dir(),
            "missing".into(),
        ),
    ));
    steps.push((
        "storage originals are gone",
        check(
            !names(here.clone()).contains(&"solo.txt".to_string())
                && names(there.clone()).is_empty(),
            format!("{:?} {:?}", names(here.clone()), names(there.clone())),
        ),
    ));

    // Clean up both connections.
    for (location, profile) in [(here, &one), (there, &two)] {
        let parent = location.parent().unwrap();
        let own: Vec<_> = requests
            .wait(requests.list(parent.clone(), None, true, sort()))
            .map(|page| page.entries)
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.prefix.as_deref() == Some(run.as_str()))
            .collect();
        if let Ok(deletion) = crate::transfer_plan::plan_deletion(&parent, &own) {
            let _ = requests.wait(requests.delete(deletion));
        }
        let _ = requests.wait(requests.delete_profile(profile.id.clone()));
    }
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(work);
    for (step, result) in &steps {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = steps.iter().filter(|(_, result)| result.is_err()).collect();
    assert!(failed.is_empty(), "{failed:#?}");
}
