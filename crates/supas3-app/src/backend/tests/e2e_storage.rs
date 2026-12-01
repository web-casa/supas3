use super::{futures_lite, ignore_events, test_dir};
use crate::backend::listing::list_local;
use crate::backend::{one_backend_at_a_time, Backend};
use crate::location::Location;

/// Pages through `supas3-demo/many/` on two real connections at the same
/// time, the way the two panes do, and checks neither disturbs the other.
///
/// Needs demo data (`supas3-probe --seed`) and, for N in 1 and 2,
/// SUPAS3_PANE{N}_SERVICE (oss, cos, obs or generic), _ENDPOINT, _REGION,
/// _BUCKET, _ACCESS_KEY and _SECRET_KEY.
#[test]
#[ignore]
fn two_connections_page_at_the_same_time_without_interfering() {
    let _serial = one_backend_at_a_time();
    use crate::connection::{Draft, Service};
    let var = |name: String| std::env::var(&name).unwrap_or_else(|_| panic!("{name} is required"));
    let draft = |pane: u8| {
        let key = |field: &str| var(format!("SUPAS3_PANE{pane}_{field}"));
        let service = match key("SERVICE").as_str() {
            "oss" => Service::Oss,
            "cos" => Service::Cos,
            "obs" => Service::Obs,
            "e2" => Service::IdriveE2,
            _ => Service::Generic,
        };
        Draft {
            name: format!("pane {pane}"),
            region: key("REGION"),
            endpoint: key("ENDPOINT"),
            access_key: key("ACCESS_KEY"),
            secret_key: key("SECRET_KEY"),
            bucket: key("BUCKET"),
            ..Draft::new(service)
        }
    };
    let dir = test_dir("pair");
    let backend = Backend::start(dir.clone(), ignore_events()).unwrap();
    let requests = backend.requests().unwrap();

    let outcome = futures_lite(async {
        let mut locations = Vec::new();
        for pane in [1, 2] {
            let draft = draft(pane);
            assert!(
                draft.problems(false).is_empty(),
                "{:?}",
                draft.problems(false)
            );
            let checked = requests.check_profile(draft.to_profile(None)).await;
            assert!(checked.is_ok(), "pane {pane} connection test: {checked:?}");
            let saved = requests
                .save_profile(draft.to_profile(None), false)
                .await
                .unwrap();
            locations.push(Location::objects(
                &saved.id,
                &draft.bucket,
                "supas3-demo/many/",
            ));
        }
        let page_through = |location: Location| {
            let requests = requests.clone();
            async move {
                let (mut names, mut token, mut pages) = (Vec::new(), None, 0);
                loop {
                    let page = requests
                        .list(
                            location.clone(),
                            token,
                            pages == 0,
                            crate::listing::Sort::default(),
                        )
                        .await?;
                    pages += 1;
                    names.extend(page.entries.into_iter().map(|entry| entry.name));
                    token = page.next_token;
                    if token.is_none() {
                        return Ok::<_, String>((names, pages));
                    }
                    if pages > 10 {
                        return Err("the listing did not end within 10 pages".to_string());
                    }
                }
            }
        };
        let (first, second) = tokio::join!(
            page_through(locations[0].clone()),
            page_through(locations[1].clone())
        );
        // Remove the stored secrets before reporting.
        for location in &locations {
            let _ = requests
                .delete_profile(location.profile_id().unwrap().to_string())
                .await;
        }
        (first, second)
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(dir);

    for (pane, result) in [(1, outcome.0), (2, outcome.1)] {
        let (names, pages) = result.unwrap_or_else(|error| panic!("pane {pane}: {error}"));
        println!("pane {pane}: {} objects in {pages} pages", names.len());
        assert!(pages >= 2, "pane {pane} should need more than one page");
        // `supas3-probe --seed 620` writes exactly these names.
        let expected: Vec<String> = (0..620).map(|i| format!("item-{i:04}.txt")).collect();
        assert_eq!(
            names, expected,
            "pane {pane} rows are complete and in order"
        );
    }
}

/// Runs every kind of copy plan and a deletion against real storage, the
/// way the panes do: upload a file and a folder, download them back, copy
/// within one connection, copy across two, then delete everything.
///
/// Uses the same SUPAS3_PANE{1,2}_* variables as the paging test.
#[test]
#[ignore]
fn copy_plans_and_deletion_work_end_to_end_on_real_storage() {
    let _serial = one_backend_at_a_time();
    use crate::connection::{Draft, Service};
    use crate::listing::{Entry, EntryKind};
    use crate::tasks::{EventQueue, Tasks};
    use crate::transfer_plan::{plan, plan_deletion};
    let var = |name: String| std::env::var(&name).unwrap_or_else(|_| panic!("{name} is required"));
    let draft = |pane: u8| {
        let key = |field: &str| var(format!("SUPAS3_PANE{pane}_{field}"));
        let service = match key("SERVICE").as_str() {
            "oss" => Service::Oss,
            "cos" => Service::Cos,
            "obs" => Service::Obs,
            "e2" => Service::IdriveE2,
            _ => Service::Generic,
        };
        Draft {
            name: format!("pane {pane}"),
            region: key("REGION"),
            endpoint: key("ENDPOINT"),
            access_key: key("ACCESS_KEY"),
            secret_key: key("SECRET_KEY"),
            bucket: key("BUCKET"),
            ..Draft::new(service)
        }
    };
    let config = test_dir("plans");
    let work = test_dir("plans-data");
    std::fs::create_dir_all(work.join("in/sub")).unwrap();
    std::fs::write(work.join("in/a.txt"), b"alpha").unwrap();
    std::fs::write(work.join("in/sub/b.txt"), b"beta").unwrap();
    std::fs::create_dir_all(work.join("out")).unwrap();

    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-test/{}/", std::process::id());

    let report = futures_lite(async {
        let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
        let (first, second) = (draft(1), draft(2));
        let one = requests
            .save_profile(first.to_profile(None), false)
            .await
            .unwrap();
        let two = requests
            .save_profile(second.to_profile(None), false)
            .await
            .unwrap();
        let here = Location::objects(&one.id, &first.bucket, &run);
        let there = Location::objects(&two.id, &second.bucket, &run);
        let local_in = Location::Local(work.join("in"));
        let local_out = Location::Local(work.join("out"));

        // Waits until no transfer is waiting or running, then reports failures.
        let settle = || async {
            let mut tasks = Tasks::default();
            for _ in 0..600 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                tasks.merge_snapshot(&requests.transfers().await?);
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
            Err("transfers did not finish within two minutes".to_string())
        };
        let names = |location: Location| async {
            let page = requests
                .list(location, None, true, crate::listing::Sort::default())
                .await?;
            let mut names: Vec<String> = page.entries.into_iter().map(|entry| entry.name).collect();
            names.sort();
            Ok::<_, String>(names)
        };
        let expect = |found: Result<Vec<String>, String>, wanted: &[&str]| match found {
            Ok(found) if found == wanted => Ok(()),
            Ok(found) => Err(format!("found {found:?}, wanted {wanted:?}")),
            Err(error) => Err(error),
        };
        let local_rows = |location: Location| async {
            requests
                .list(location, None, true, crate::listing::Sort::default())
                .await
                .map(|page| page.entries)
        };

        // 1. Upload a file and a folder.
        let selection = local_rows(local_in.clone()).await.unwrap();
        let uploaded = requests
            .execute(plan(&local_in, &selection, &here).unwrap())
            .await;
        steps.push(("queue upload", uploaded.clone().map(|_| ())));
        steps.push(("upload finishes", settle().await));
        steps.push((
            "uploaded listing",
            expect(names(here.clone()).await, &["a.txt", "sub"]),
        ));
        steps.push((
            "uploaded folder listing",
            expect(names(here.child("sub")).await, &["b.txt"]),
        ));

        // 2. Download both back.
        let remote_rows = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        let downloaded = requests
            .execute(plan(&here, &remote_rows, &local_out).unwrap())
            .await;
        steps.push(("queue download", downloaded.map(|_| ())));
        steps.push(("download finishes", settle().await));
        let read = |path: &str| std::fs::read(work.join(path)).map_err(|e| e.to_string());
        steps.push((
            "downloaded contents",
            match (read("out/a.txt"), read("out/sub/b.txt")) {
                (Ok(a), Ok(b)) if a == b"alpha" && b == b"beta" => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        // 3. Copy within the connection, into a new folder.
        let file_only: Vec<Entry> = remote_rows
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .cloned()
            .collect();
        let copied = requests
            .execute(plan(&here, &file_only, &here.child("copy")).unwrap())
            .await;
        steps.push((
            "copy within",
            match copied {
                Ok(outcome) if outcome.copied == 1 && outcome.failures.is_empty() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        steps.push((
            "copied listing",
            expect(names(here.child("copy")).await, &["a.txt"]),
        ));

        // 4. Copy across connections, through this computer.
        let across = requests
            .execute(plan(&here, &file_only, &there).unwrap())
            .await;
        steps.push((
            "queue copy across",
            match across {
                Ok(outcome) if outcome.queued == 1 && outcome.failures.is_empty() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        steps.push(("copy across finishes", settle().await));
        steps.push((
            "copied-across listing",
            expect(names(there.clone()).await, &["a.txt"]),
        ));

        // 5. Delete everything this run created, as folders from their parents.
        for (label, location) in [("delete on first", &here), ("delete on second", &there)] {
            let parent = location.parent().unwrap();
            let rows = requests
                .list(parent.clone(), None, true, crate::listing::Sort::default())
                .await
                .unwrap_or_default()
                .entries;
            let own: Vec<Entry> = rows
                .into_iter()
                .filter(|entry| entry.prefix.as_deref() == Some(run.as_str()))
                .collect();
            let deleted = match plan_deletion(&parent, &own) {
                Ok(deletion) => requests.delete(deletion).await.map(|_| ()),
                Err(refusal) => Err(format!("{refusal:?}")),
            };
            steps.push((label, deleted));
            steps.push((
                "deleted listing is empty",
                expect(names(location.clone()).await, &[]),
            ));
        }
        for id in [one.id, two.id] {
            let _ = requests.delete_profile(id).await;
        }
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(work);

    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Runs what the object dialogs do against real storage: read and save
/// text, refuse a stale save, read an image, make links and fetch through
/// the signed one, list versions, and sync a folder twice.
///
/// Uses the SUPAS3_PANE1_* variables of the paging test.
#[test]
#[ignore]
fn object_actions_work_end_to_end_on_real_storage() {
    let _serial = one_backend_at_a_time();
    use crate::connection::{Draft, Service};
    use crate::listing::Entry;
    use crate::object_actions::{sync_pair, FileRef, ObjectRef, SyncFilters};
    use crate::tasks::{EventQueue, Tasks};
    use crate::transfer_plan::{plan, plan_deletion};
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
    let draft = Draft {
        name: "objects".into(),
        region: key("REGION"),
        endpoint: key("ENDPOINT"),
        access_key: key("ACCESS_KEY"),
        secret_key: key("SECRET_KEY"),
        bucket: key("BUCKET"),
        ..Draft::new(service)
    };
    // The smallest PNG: one transparent pixel.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let config = test_dir("objects");
    let work = test_dir("objects-data");
    std::fs::create_dir_all(work.join("in")).unwrap();
    std::fs::write(work.join("in/notes.md"), "first 文本\n").unwrap();
    std::fs::write(work.join("in/dot.png"), PNG).unwrap();
    std::fs::create_dir_all(work.join("site/css")).unwrap();
    std::fs::write(work.join("site/index.html"), b"<p>one</p>").unwrap();
    std::fs::write(work.join("site/css/main.css"), b"p{}").unwrap();

    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-objects/{}/", std::process::id());

    let report = futures_lite(async {
        let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let here = Location::objects(&profile.id, &draft.bucket, &run);
        let local_in = Location::Local(work.join("in"));
        let object = |name: &str| ObjectRef {
            profile_id: profile.id.clone(),
            bucket: draft.bucket.clone(),
            key: format!("{run}{name}"),
        };
        let settle = || async {
            let mut tasks = Tasks::default();
            for _ in 0..600 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                tasks.merge_snapshot(&requests.transfers().await?);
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
            Err("transfers did not finish within two minutes".to_string())
        };
        let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };

        let selection = requests
            .list(
                local_in.clone(),
                None,
                true,
                crate::listing::Sort::default(),
            )
            .await
            .unwrap()
            .entries;
        let uploaded = requests
            .execute(plan(&local_in, &selection, &here).unwrap())
            .await;
        steps.push(("queue upload", uploaded.map(|_| ())));
        steps.push(("upload finishes", settle().await));

        let traits = requests.write_traits(profile.id.clone()).await;
        steps.push((
            "the client is known to use a custom endpoint",
            match traits {
                Ok(traits) if traits.custom_endpoint && !traits.refuses_changed_saves => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        // Text: read, save, read again, and refuse a save with an old tag.
        let notes = FileRef::Remote(object("notes.md"));
        let first = requests.read_text(notes.clone()).await;
        steps.push((
            "read text",
            match &first {
                Ok(text) if text.content == "first 文本\n" && text.etag.is_some() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        let old_tag = first.ok().and_then(|text| text.etag).unwrap_or_default();
        let saved = requests
            .save_text(object("notes.md"), "second 文本\n".into(), old_tag.clone())
            .await;
        steps.push(("save text", saved.clone().map(|_| ())));
        let again = requests.read_text(notes.clone()).await;
        steps.push((
            "saved text is read back",
            match &again {
                Ok(text) if text.content == "second 文本\n" => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        let stale = requests
            .save_text(object("notes.md"), "third\n".into(), old_tag)
            .await;
        steps.push((
            "a save with an old tag is refused",
            check(stale.is_err(), format!("{stale:?}")),
        ));
        let kept = requests.read_text(notes).await;
        steps.push((
            "the refused save changed nothing",
            match &kept {
                Ok(text) if text.content == "second 文本\n" => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        let local_text = requests
            .read_text(FileRef::Local(work.join("in/notes.md")))
            .await;
        steps.push((
            "read local text",
            match &local_text {
                Ok(text) if text.content == "first 文本\n" && text.etag.is_none() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        // Image bytes, remote and local.
        let image = requests
            .read_image(FileRef::Remote(object("dot.png")))
            .await;
        steps.push((
            "read image",
            check(image.as_deref() == Ok(PNG), "bytes differ".into()),
        ));
        let local_image = requests
            .read_image(FileRef::Local(work.join("in/dot.png")))
            .await;
        steps.push((
            "read local image",
            check(local_image.as_deref() == Ok(PNG), "bytes differ".into()),
        ));

        // Links: the signed one must fetch the content without credentials.
        let signed = requests.signed_link(object("notes.md"), 3600).await;
        let fetched = match &signed {
            Ok(link) => std::process::Command::new("curl")
                .args(["-fsS", "--max-time", "30", link])
                .output()
                .map_err(|error| error.to_string())
                .and_then(|output| {
                    if output.stdout == "second 文本\n".as_bytes() {
                        Ok(())
                    } else {
                        Err(format!(
                            "status {:?}, {} bytes",
                            output.status.code(),
                            output.stdout.len()
                        ))
                    }
                }),
            Err(error) => Err(error.clone()),
        };
        steps.push(("signed link fetches the content", fetched));
        let plain = requests.plain_link(object("notes.md")).await;
        steps.push((
            "plain address",
            match &plain {
                Ok(link) if link.starts_with("http") && link.ends_with("notes.md") => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        // Versions: a list with the current version, or a clear refusal
        // from a service without versioning.
        let history = requests.versions(object("notes.md"), None).await;
        steps.push((
            "version history",
            match &history {
                Ok(history) => {
                    println!(
                        "versioning {:?}, {} versions",
                        history.versioning,
                        history.versions.len()
                    );
                    check(
                        history.versions.iter().any(|version| version.is_latest),
                        "no current version listed".into(),
                    )
                }
                Err(error)
                    if ["NotImplemented", "501", "AccessDenied"]
                        .iter()
                        .any(|refusal| error.contains(refusal)) =>
                {
                    println!("versions unsupported: {error}");
                    Ok(())
                }
                Err(error) => Err(error.clone()),
            },
        ));

        // One version: the current one downloads with its content, and
        // the current data version is never deleted.
        if let Ok(history) = &history {
            if let Some(current) = history.versions.iter().find(|version| version.is_latest) {
                let path = work.join("notes-version.md");
                let queued = requests
                    .download_version(
                        object("notes.md"),
                        current.version_id.clone(),
                        path.clone(),
                        current.size.unwrap_or(0),
                    )
                    .await;
                steps.push(("queue version download", queued.map(|_| ())));
                steps.push(("version download finishes", settle().await));
                steps.push((
                    "version content",
                    check(
                        std::fs::read(&path).ok().as_deref() == Some("second 文本\n".as_bytes()),
                        format!("{:?}", std::fs::read(&path)),
                    ),
                ));
                let refused = requests
                    .delete_version(
                        object("notes.md"),
                        current.version_id.clone(),
                        supas3_core::commands::version_ops::SeenCurrent {
                            version_id: current.version_id.clone(),
                            etag: current.etag.clone(),
                            is_delete_marker: current.is_delete_marker,
                        },
                        false,
                    )
                    .await;
                steps.push((
                    "current data version is not deleted",
                    check(refused.is_err(), format!("{refused:?}")),
                ));
            }
        }

        let properties = requests.object_properties(object("notes.md")).await;
        steps.push((
            "object properties",
            match &properties {
                Ok(metadata) if metadata.size == "second 文本\n".len() as i64 => Ok(()),
                other => Err(format!("{:?}", other.as_ref().map(|m| m.size))),
            },
        ));

        // Filters: excluding the stylesheets leaves one new file.
        let site_folder = crate::listing::Entry {
            name: "site".into(),
            kind: crate::listing::EntryKind::Folder,
            size: None,
            modified: None,
            prefix: None,
        };
        let filtered = requests
            .compare_for_sync(
                sync_pair(&Location::Local(work.clone()), Some(&site_folder), &here).unwrap(),
                SyncFilters {
                    exclude: vec!["**/*.css".into()],
                    ..Default::default()
                },
            )
            .await;
        steps.push((
            "an exclusion leaves files out of the comparison",
            match &filtered {
                Ok(preview) if preview.new_files == 1 && preview.filtered_files == 1 => Ok(()),
                Ok(preview) => Err(format!(
                    "new {}, filtered {}",
                    preview.new_files, preview.filtered_files
                )),
                Err(error) => Err(error.clone()),
            },
        ));
        let rejected = requests
            .compare_for_sync(
                sync_pair(&Location::Local(work.clone()), Some(&site_folder), &here).unwrap(),
                SyncFilters {
                    include: vec!["/absolute/**".into()],
                    ..Default::default()
                },
            )
            .await;
        steps.push((
            "an invalid pattern is refused",
            check(
                rejected.is_err(),
                format!("{:?}", rejected.map(|p| p.new_files)),
            ),
        ));

        // Sync: everything is new, then nothing is, then one file changed.
        let target = here.child("site");
        let pair = sync_pair(&Location::Local(work.clone()), Some(&site_folder), &here).unwrap();
        let compared = requests
            .compare_for_sync(
                pair.clone(),
                SyncFilters {
                    skip_existing: false,
                    ..Default::default()
                },
            )
            .await;
        steps.push((
            "first comparison finds two new files",
            match &compared {
                Ok(preview) if preview.new_files == 2 && preview.changed_files == 0 => Ok(()),
                Ok(preview) => Err(format!(
                    "new {}, changed {}",
                    preview.new_files, preview.changed_files
                )),
                Err(error) => Err(error.clone()),
            },
        ));
        if let Ok(preview) = compared {
            let started = requests
                .start_sync(profile.id.clone(), preview.id.clone(), false, false)
                .await;
            steps.push((
                "sync queues two uploads",
                check(started == Ok(2), format!("{started:?}")),
            ));
            steps.push(("sync finishes", settle().await));
            let reused = requests
                .start_sync(profile.id.clone(), preview.id, false, false)
                .await;
            steps.push((
                "a plan cannot be used twice",
                check(reused.is_err(), format!("{reused:?}")),
            ));
        }
        let synced = requests
            .list(
                target.child("css"),
                None,
                true,
                crate::listing::Sort::default(),
            )
            .await;
        steps.push((
            "synced files keep their folders",
            match synced {
                Ok(page) if page.entries.len() == 1 && page.entries[0].name == "main.css" => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        let second = requests
            .compare_for_sync(
                pair.clone(),
                SyncFilters {
                    skip_existing: false,
                    ..Default::default()
                },
            )
            .await;
        steps.push((
            "second comparison finds nothing to upload",
            match &second {
                Ok(preview)
                    if preview.new_files == 0
                        && preview.changed_files + preview.unverified_files == 0
                        && preview.unchanged_files == 2 =>
                {
                    Ok(())
                }
                Ok(preview) => Err(format!(
                    "new {}, changed {}, unverified {}, unchanged {}",
                    preview.new_files,
                    preview.changed_files,
                    preview.unverified_files,
                    preview.unchanged_files
                )),
                Err(error) => Err(error.clone()),
            },
        ));
        std::fs::write(work.join("site/index.html"), b"<p>two, longer</p>").unwrap();
        let third = requests
            .compare_for_sync(
                pair.clone(),
                SyncFilters {
                    skip_existing: false,
                    ..Default::default()
                },
            )
            .await;
        steps.push((
            "a changed file is found",
            match &third {
                Ok(preview) if preview.changed_files + preview.unverified_files == 1 => Ok(()),
                Ok(preview) => Err(format!(
                    "changed {}, unverified {}",
                    preview.changed_files, preview.unverified_files
                )),
                Err(error) => Err(error.clone()),
            },
        ));
        if let Ok(preview) = third {
            let refused = requests
                .start_sync(profile.id.clone(), preview.id.clone(), false, false)
                .await;
            steps.push((
                "replacing without agreement is refused",
                check(refused.is_err(), format!("{refused:?}")),
            ));
            let agreed = requests
                .start_sync(profile.id.clone(), preview.id, true, false)
                .await;
            steps.push((
                "replacing with agreement is queued",
                check(agreed == Ok(1), format!("{agreed:?}")),
            ));
            steps.push(("replacement finishes", settle().await));
            let replaced = requests
                .read_text(FileRef::Remote(object("site/index.html")))
                .await;
            steps.push((
                "the object holds the new content",
                match &replaced {
                    Ok(text) if text.content == "<p>two, longer</p>" => Ok(()),
                    other => Err(format!("{other:?}")),
                },
            ));
        }
        let skipping = requests
            .compare_for_sync(
                pair,
                SyncFilters {
                    skip_existing: true,
                    ..Default::default()
                },
            )
            .await;
        steps.push((
            "skipping existing files uploads nothing",
            match &skipping {
                Ok(preview) if preview.skipped_files == 2 && preview.new_files == 0 => Ok(()),
                Ok(preview) => Err(format!(
                    "skipped {}, new {}",
                    preview.skipped_files, preview.new_files
                )),
                Err(error) => Err(error.clone()),
            },
        ));

        // Remove what this run created.
        let parent = here.parent().unwrap();
        let rows = requests
            .list(parent.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        let own: Vec<Entry> = rows
            .into_iter()
            .filter(|entry| entry.prefix.as_deref() == Some(run.as_str()))
            .collect();
        let deleted = match plan_deletion(&parent, &own) {
            Ok(deletion) => requests.delete(deletion).await.map(|_| ()),
            Err(refusal) => Err(format!("{refusal:?}")),
        };
        steps.push(("delete", deleted));
        let _ = requests.delete_profile(profile.id).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(work);

    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Times what a pane does with a very large folder: listing it on this
/// computer, sorting and filtering the rows. Run in release:
/// `cargo test --release -p supas3-app large_folders -- --ignored --nocapture`.
#[test]
#[ignore]
fn large_folders_are_listed_sorted_and_filtered_in_time() {
    use crate::entries_table::EntriesDelegate;
    use crate::listing::{sort_entries, Sort, SortField};
    use std::time::Instant;
    const COUNT: usize = 100_000;
    let dir = test_dir("large-folder");
    std::fs::create_dir_all(&dir).unwrap();
    for index in 0..COUNT {
        std::fs::write(dir.join(format!("file-{index:06}.txt")), b"x").unwrap();
    }
    let started = Instant::now();
    let page = list_local(&dir).unwrap();
    let listed = started.elapsed();
    assert_eq!(page.entries.len(), COUNT);

    let mut entries = page.entries.clone();
    let mut sorted = Vec::new();
    for field in [SortField::Name, SortField::Size, SortField::Modified] {
        let started = Instant::now();
        sort_entries(
            &mut entries,
            Sort {
                field,
                descending: true,
            },
        );
        sorted.push((field, started.elapsed()));
    }

    let mut table = EntriesDelegate::new(
        gpui_kit::px(16.),
        Location::Local(dir.clone()),
        |_, _, _| {},
    );
    table.append(entries);
    let mut filtered = Vec::new();
    for filter in ["f", "fi", "file-0", "file-09", "file-099", "file-0999", ""] {
        let started = Instant::now();
        table.set_filter(filter);
        filtered.push((filter, table.shown_count().0, started.elapsed()));
    }
    let _ = std::fs::remove_dir_all(&dir);

    println!(
        "{} logical CPUs; {COUNT} files listed in {listed:?}",
        std::thread::available_parallelism().map_or(0, |n| n.get())
    );
    for (field, took) in &sorted {
        println!("sorted by {field:?} in {took:?}");
    }
    for (filter, shown, took) in &filtered {
        println!("filter {filter:?}: {shown} rows in {took:?}");
    }
    // The plan's limits, for a release build: a filter keystroke under
    // 50 ms, a sort under 300 ms.
    if !cfg!(debug_assertions) {
        assert!(filtered.iter().all(|(_, _, took)| took.as_millis() < 50));
        assert!(sorted.iter().all(|(_, took)| took.as_millis() < 300));
    }
}

/// Makes a temporary bucket, turns versioning on, and goes through what
/// versions offer: history, restore, download and delete of one version;
/// then its policy, pausing versioning, emptying it and deleting it.
/// Needs credentials that may create buckets (COS here, or MinIO); run
/// with `SUPAS3_SMOKE_TEST=buckets_and_versions`.
#[test]
#[ignore]
fn buckets_and_versions_work_end_to_end_on_real_storage() {
    use crate::connection::{Draft, Service};
    use crate::object_actions::{FileRef, ObjectRef};
    use crate::tasks::{EventQueue, Tasks};
    use crate::transfer_plan::{plan, plan_deletion};
    use supas3_core::commands::bucket_admin::Versioning;
    use supas3_core::commands::version_ops::SeenCurrent;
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
    let suffix = format!("{:08x}", std::process::id() ^ 0x5a5a);
    let existing = key("BUCKET");
    let temp = match service {
        Service::Cos => format!(
            "supas3-test-{suffix}-{}",
            existing.rsplit('-').next().unwrap_or_default()
        ),
        _ => format!("supas3-test-{suffix}"),
    };
    let draft = Draft {
        name: "buckets".into(),
        region: key("REGION"),
        endpoint: key("ENDPOINT"),
        access_key: key("ACCESS_KEY"),
        secret_key: key("SECRET_KEY"),
        ..Draft::new(service)
    };
    let config = test_dir("buckets");
    let work = test_dir("buckets-data");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("v.txt"), "one").unwrap();
    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();

    let report = futures_lite(async {
        let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
        let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let pid = profile.id.clone();
        let settle = || async {
            let mut tasks = Tasks::default();
            for _ in 0..300 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if let Ok(jobs) = requests.transfers().await {
                    tasks.merge_snapshot(&jobs);
                    if tasks.counts().active == 0 {
                        return tasks
                            .list(crate::tasks::TaskFilter::Failed)
                            .iter()
                            .map(|task| format!("{}: {:?}", task.name, task.state))
                            .collect::<Vec<_>>();
                    }
                }
            }
            vec!["transfers did not finish".to_string()]
        };

        let made = requests
            .create_bucket(pid.clone(), temp.clone(), draft.region.clone())
            .await;
        if let Err(error) = &made {
            // Credentials kept to one bucket: what can be read of it.
            let denied = error.contains("AccessDenied")
                || error.contains("403")
                || error.contains("forbidden");
            println!(
                "creating a bucket: {}",
                error.chars().take(160).collect::<String>()
            );
            let versioning = requests
                .bucket_versioning(pid.clone(), existing.clone())
                .await;
            let policy = requests.bucket_policy(pid.clone(), existing.clone()).await;
            println!(
                "existing bucket: versioning {:?}; policy {:?}",
                versioning
                    .as_ref()
                    .map_err(|e| e.chars().take(160).collect::<String>()),
                policy
                    .as_ref()
                    .map(|p| p.is_some())
                    .map_err(|e| e.chars().take(160).collect::<String>())
            );
            steps.push(("a refusal to create says so", check(denied, error.clone())));
            steps.push((
                "the existing bucket's versioning reads",
                versioning.map(|_| ()),
            ));
            let _ = requests.delete_profile(pid).await;
            return steps;
        }
        steps.push(("create a bucket", made));
        let versioning = requests.bucket_versioning(pid.clone(), temp.clone()).await;
        steps.push((
            "a new bucket keeps no versions",
            check(
                matches!(versioning, Ok(Versioning::Off)),
                format!("{versioning:?}"),
            ),
        ));
        steps.push((
            "turn versioning on",
            requests
                .set_bucket_versioning(pid.clone(), temp.clone(), true)
                .await,
        ));
        let versioning = requests.bucket_versioning(pid.clone(), temp.clone()).await;
        steps.push((
            "it reads as on",
            check(
                matches!(versioning, Ok(Versioning::Enabled)),
                format!("{versioning:?}"),
            ),
        ));

        // Three versions: written, rewritten, deleted.
        let here = Location::objects(&pid, &temp, "");
        let local = Location::Local(work.clone());
        let rows = requests
            .list(local.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        steps.push((
            "upload",
            requests
                .execute(plan(&local, &rows, &here).unwrap())
                .await
                .map(|_| ()),
        ));
        let failed = settle().await;
        steps.push((
            "the upload finishes",
            check(failed.is_empty(), failed.join("; ")),
        ));
        let object = ObjectRef {
            profile_id: pid.clone(),
            bucket: temp.clone(),
            key: "v.txt".into(),
        };
        let first = requests.read_text(FileRef::Remote(object.clone())).await;
        let etag = first
            .as_ref()
            .ok()
            .and_then(|text| text.etag.clone())
            .unwrap_or_default();
        steps.push((
            "rewrite",
            requests
                .save_text(object.clone(), "two".into(), etag)
                .await
                .map(|_| ()),
        ));
        let rows = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        let removed = match plan_deletion(&here, &rows) {
            Ok(deletion) => requests.delete(deletion).await.map(|_| ()),
            Err(refusal) => Err(format!("{refusal:?}")),
        };
        steps.push(("delete, leaving a delete marker", removed));
        let history = requests.versions(object.clone(), None).await;
        let versions = history
            .as_ref()
            .map(|h| h.versions.clone())
            .unwrap_or_default();
        steps.push((
            "the history holds two versions and a delete marker",
            check(
                versions.len() == 3
                    && versions.iter().filter(|v| v.is_delete_marker).count() == 1
                    && versions.iter().any(|v| v.is_latest && v.is_delete_marker),
                format!("{versions:?}"),
            ),
        ));
        // The order is not promised; the two data versions are told
        // apart by their ETags, the MD5 of "one" and of "two".
        let marker = versions.iter().find(|v| v.is_delete_marker).cloned();
        let with_md5 = |md5: &str| {
            versions
                .iter()
                .find(|v| {
                    v.etag
                        .as_deref()
                        .is_some_and(|e| e.trim_matches('"').eq_ignore_ascii_case(md5))
                })
                .cloned()
        };
        let one = with_md5("f97c5d29941bfb1b2fdab0874906ab82");
        let two = with_md5("b8a9f715dbb64fd5c56e7783c6820a61");

        // Restore the first version over the delete marker.
        if let (Some(one), Some(marker)) = (one.clone(), marker.clone()) {
            steps.push((
                "restore the first version",
                requests
                    .restore_version(
                        object.clone(),
                        one.version_id.clone(),
                        marker.version_id.clone(),
                    )
                    .await
                    .map(|_| ()),
            ));
            let failed = settle().await;
            steps.push((
                "the restore finishes",
                check(failed.is_empty(), failed.join("; ")),
            ));
            let text = requests.read_text(FileRef::Remote(object.clone())).await;
            steps.push((
                "the first version is current again",
                check(
                    matches!(&text, Ok(t) if t.content == "one"),
                    format!("{:?}", text.map(|t| t.content)),
                ),
            ));
        } else {
            steps.push(("the versions were told apart", Err(format!("{versions:?}"))));
        }

        // Download the second version.
        if let Some(two) = two.clone() {
            let path = work.join("two.txt");
            steps.push((
                "download the second version",
                requests
                    .download_version(object.clone(), two.version_id.clone(), path.clone(), 3)
                    .await
                    .map(|_| ()),
            ));
            let failed = settle().await;
            steps.push((
                "the download finishes",
                check(failed.is_empty(), failed.join("; ")),
            ));
            let content = std::fs::read_to_string(&path);
            steps.push((
                "it holds the second version",
                check(
                    matches!(&content, Ok(c) if c == "two"),
                    format!("{content:?}"),
                ),
            ));
        }

        // Delete the second version for good.
        let current_of = |history: &Result<supas3_core::s3::versions::History, String>| {
            history
                .as_ref()
                .ok()
                .and_then(|h| h.versions.iter().find(|v| v.is_latest).cloned())
        };
        let history = requests.versions(object.clone(), None).await;
        if let (Some(two), Some(current)) = (two.clone(), current_of(&history)) {
            let seen = SeenCurrent {
                version_id: current.version_id.clone(),
                etag: current.etag.clone(),
                is_delete_marker: current.is_delete_marker,
            };
            steps.push((
                "delete the second version",
                requests
                    .delete_version(object.clone(), two.version_id.clone(), seen, false)
                    .await,
            ));
            let after = requests.versions(object.clone(), None).await;
            let gone = after
                .as_ref()
                .is_ok_and(|h| h.versions.iter().all(|v| v.version_id != two.version_id));
            steps.push((
                "it is gone from the history",
                check(gone, format!("{:?}", after.map(|h| h.versions))),
            ));
        }

        // Policy: none at first; set, read back, remove.
        let none = requests.bucket_policy(pid.clone(), temp.clone()).await;
        steps.push((
            "a new bucket has no policy",
            check(matches!(none, Ok(None)), format!("{none:?}")),
        ));
        let principal = if service == Service::Cos {
            r#"{"qcs":["qcs::cam::anyone:anyone"]}"#
        } else {
            r#"{"AWS":["*"]}"#
        };
        let resource = if service == Service::Cos {
            format!(
                "qcs::cos:{}:uid/{}:{temp}/public/*",
                draft.region,
                existing.rsplit('-').next().unwrap_or_default()
            )
        } else {
            format!("arn:aws:s3:::{temp}/public/*")
        };
        let policy = format!(
            r#"{{"Version":"2012-10-17","Statement":[{{"Effect":"Allow","Principal":{principal},"Action":["name/cos:GetObject","s3:GetObject"],"Resource":["{resource}"]}}]}}"#
        );
        // COS writes its own form: "version": "2.0" and cos actions.
        let policy = if service == Service::Cos {
            policy
                .replace(r#""s3:GetObject""#, r#""name/cos:HeadObject""#)
                .replace(r#""Version":"2012-10-17""#, r#""version":"2.0""#)
        } else {
            policy.replace(r#""name/cos:GetObject","#, "")
        };
        let saved = requests
            .put_bucket_policy(pid.clone(), temp.clone(), Some(policy), None)
            .await;
        println!("setting a policy: {saved:?}");
        steps.push(("set a policy", saved));
        let read = requests.bucket_policy(pid.clone(), temp.clone()).await;
        steps.push((
            "it reads back",
            check(matches!(&read, Ok(Some(_))), format!("{read:?}")),
        ));
        if let Ok(Some(current)) = read {
            steps.push((
                "remove it",
                requests
                    .put_bucket_policy(pid.clone(), temp.clone(), None, Some(current))
                    .await,
            ));
        }

        steps.push((
            "pause versioning",
            requests
                .set_bucket_versioning(pid.clone(), temp.clone(), false)
                .await,
        ));
        let versioning = requests.bucket_versioning(pid.clone(), temp.clone()).await;
        steps.push((
            "it reads as paused",
            check(
                matches!(versioning, Ok(Versioning::Suspended)),
                format!("{versioning:?}"),
            ),
        ));

        // Empty the bucket through the app's own paths: delete the
        // object, then every version that is not current, then the
        // markers.
        let rows = requests
            .list(here.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        if !rows.is_empty() {
            if let Ok(deletion) = plan_deletion(&here, &rows) {
                let _ = requests.delete(deletion).await;
            }
        }
        for _ in 0..10 {
            let history = requests.versions(object.clone(), None).await;
            let Ok(history) = history else { break };
            if history.versions.is_empty() {
                break;
            }
            let current = history.versions.iter().find(|v| v.is_latest).cloned();
            let seen = current.as_ref().map(|c| SeenCurrent {
                version_id: c.version_id.clone(),
                etag: c.etag.clone(),
                is_delete_marker: c.is_delete_marker,
            });
            // Data versions first; the markers, current one last.
            let mut order: Vec<_> = history.versions.clone();
            order.sort_by_key(|v| (v.is_latest, v.is_delete_marker));
            for version in order {
                if let Some(seen) = seen.clone() {
                    let _ = requests
                        .delete_version(
                            object.clone(),
                            version.version_id.clone(),
                            seen,
                            version.is_delete_marker,
                        )
                        .await;
                }
            }
        }
        let deleted = requests
            .delete_bucket(pid.clone(), temp.clone(), temp.clone())
            .await;
        steps.push(("delete the emptied bucket", deleted));
        let _ = requests.delete_profile(pid).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(work);
    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Changes an object's Content-Type and access on real storage the way
/// the details panel does. Uses the SUPAS3_PANE1_* variables of the
/// paging test; run with `SUPAS3_SMOKE_TEST=properties`.
#[test]
#[ignore]
fn properties_work_end_to_end_on_real_storage() {
    let _serial = one_backend_at_a_time();
    use crate::connection::{Draft, Service};
    use crate::object_actions::{access_of, Access, FileRef, Grant, ObjectRef};
    use crate::tasks::{EventQueue, Tasks};
    use crate::transfer_plan::{plan, plan_deletion};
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
    let draft = Draft {
        name: "properties".into(),
        region: key("REGION"),
        endpoint: key("ENDPOINT"),
        access_key: key("ACCESS_KEY"),
        secret_key: key("SECRET_KEY"),
        bucket: key("BUCKET"),
        ..Draft::new(service)
    };
    let config = test_dir("properties");
    let work = test_dir("properties-data");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("page.txt"), "# 标题\n").unwrap();

    let queue = std::sync::Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-properties/{}/", std::process::id());

    let report = futures_lite(async {
        let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let here = Location::objects(&profile.id, &draft.bucket, &run);
        let local = Location::Local(work.clone());
        let object = ObjectRef {
            profile_id: profile.id.clone(),
            bucket: draft.bucket.clone(),
            key: format!("{run}page.txt"),
        };
        let access = |permissions: &supas3_core::commands::operations::ObjectPermissions| {
            let grants: Vec<Grant> = permissions
                .grants
                .iter()
                .map(|grant| Grant {
                    grantee_type: grant.grantee_type.as_deref(),
                    id: grant.id.as_deref(),
                    uri: grant.uri.as_deref(),
                    permission: grant.permission.as_deref(),
                })
                .collect();
            access_of(permissions.owner_id.as_deref(), &grants, true)
        };

        let rows = requests
            .list(local.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        let uploaded = requests.execute(plan(&local, &rows, &here).unwrap()).await;
        steps.push(("queue upload", uploaded.map(|_| ())));
        let mut tasks = Tasks::default();
        let mut settled = Err("the upload did not finish".to_string());
        for _ in 0..300 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if let Ok(jobs) = requests.transfers().await {
                tasks.merge_snapshot(&jobs);
                if tasks.counts().active == 0 {
                    settled = Ok(());
                    break;
                }
            }
        }
        steps.push(("upload finishes", settled));

        // Access first, so the Content-Type change has grants to keep.
        let read = requests.object_permissions(object.clone()).await;
        // e2 refuses changes to object ACLs; the panel only shows them.
        let supported =
            matches!(&read, Ok(p) if p.status == "available") && service != Service::IdriveE2;
        steps.push((
            "the ACL is read",
            match &read {
                Ok(p) if p.status == "unsupported" => {
                    println!("object ACLs are not supported here");
                    Ok(())
                }
                Ok(p) if p.status == "available" && access(p) == Access::Private => Ok(()),
                Ok(p) => Err(format!("{} {:?}", p.status, access(p))),
                Err(error) => Err(error.clone()),
            },
        ));
        // What the object's access should read as from here on.
        let mut expected = Access::Private;
        if supported {
            let made_public = requests
                .set_object_access(object.clone(), Access::PublicRead)
                .await;
            match made_public {
                // A bucket that blocks public access (Alibaba Cloud OSS
                // turns this on for new buckets) or MinIO (which does not
                // implement canned public-read object ACLs) refuses cleanly.
                Err(error)
                    if error.contains("public object acl is not allowed")
                        || (service == Service::Minio && error.contains("NotImplemented")) =>
                {
                    println!("this bucket refuses public-read object ACLs: {error}");
                    steps.push(("make public is refused by the bucket", Ok(())));
                }
                made_public => {
                    expected = Access::PublicRead;
                    steps.push(("make public", made_public));
                }
            }
            let read = requests.object_permissions(object.clone()).await;
            steps.push((
                "it reads as expected",
                match &read {
                    Ok(p) if access(p) == expected => Ok(()),
                    Ok(p) => Err(format!("{:?}", access(p))),
                    Err(error) => Err(error.clone()),
                },
            ));
        }

        let before = requests.object_properties(object.clone()).await;
        let etag = before
            .as_ref()
            .ok()
            .and_then(|metadata| metadata.e_tag.clone())
            .unwrap_or_default();
        steps.push((
            "properties are read",
            match &before {
                Ok(metadata) if !etag.is_empty() => {
                    println!("Content-Type was {:?}", metadata.content_type);
                    Ok(())
                }
                other => Err(format!("{:?}", other.as_ref().map(|m| &m.e_tag))),
            },
        ));
        let changed = requests
            .set_content_type(object.clone(), "text/markdown".into(), etag.clone())
            .await;
        steps.push(("change Content-Type", changed));
        let after = requests.object_properties(object.clone()).await;
        steps.push((
            "the new type is read back",
            match &after {
                Ok(metadata) if metadata.content_type.as_deref() == Some("text/markdown") => Ok(()),
                other => Err(format!("{:?}", other.as_ref().map(|m| &m.content_type))),
            },
        ));
        let text = requests.read_text(FileRef::Remote(object.clone())).await;
        steps.push((
            "the content is unchanged",
            match &text {
                Ok(text) if text.content == "# 标题\n" => Ok(()),
                other => Err(format!("{:?}", other.as_ref().map(|t| &t.content))),
            },
        ));
        // The copy keeps the content, and with it a content-derived ETag;
        // a change to the content is what makes the old one stale.
        let current = requests
            .object_properties(object.clone())
            .await
            .ok()
            .and_then(|metadata| metadata.e_tag)
            .unwrap_or_default();
        let rewritten = requests
            .save_text(object.clone(), "# 新标题\n".into(), current)
            .await;
        steps.push(("rewrite the content", rewritten.map(|_| ())));
        let stale = requests
            .set_content_type(object.clone(), "text/plain".into(), etag)
            .await;
        steps.push((
            "a change on content seen earlier is refused",
            match &stale {
                Err(error) if error.contains("changed") => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        let kept = requests.object_properties(object.clone()).await;
        steps.push((
            "the refused change left the type",
            match &kept {
                // Saving text keeps the object's type.
                Ok(metadata)
                    if metadata.content_type.as_deref() != Some("text/plain")
                        && metadata.content_type.is_some() =>
                {
                    Ok(())
                }
                other => Err(format!("{:?}", other.as_ref().map(|m| &m.content_type))),
            },
        ));
        // User metadata: entries written by another tool, kept as they
        // are when other entries are edited.
        let seen_of = |metadata: &supas3_core::commands::operations::ObjectMetadata| {
            supas3_core::commands::operations::SeenProperties {
                etag: metadata.e_tag.clone().unwrap_or_default(),
                content_type: metadata.content_type.clone(),
                metadata: metadata.user_metadata.clone(),
                storage_class: metadata.storage_class.clone(),
                last_modified: metadata.last_modified.clone(),
            }
        };
        let before = requests.object_properties(object.clone()).await;
        let foreign: std::collections::HashMap<String, String> =
            [("old_key", "1"), ("note", "caf\u{e9}")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        let written = match &before {
            Ok(metadata) => {
                let mut wanted = metadata.user_metadata.clone();
                wanted.extend(foreign.clone());
                requests
                    .set_metadata(object.clone(), wanted, seen_of(metadata))
                    .await
            }
            Err(error) => Err(error.clone()),
        };
        println!("writing a non-ASCII value directly: {written:?}");
        if written.is_err() {
            // Write the ASCII entry alone, so editing around it is tested.
            if let Ok(metadata) = requests.object_properties(object.clone()).await {
                let mut wanted = metadata.user_metadata.clone();
                wanted.insert("old_key".into(), "1".into());
                let alone = requests
                    .set_metadata(object.clone(), wanted, seen_of(&metadata))
                    .await;
                // OSS and COS refuse such names (the signature does not
                // match); nothing is written then.
                println!("writing an entry named with an underscore: {alone:?}");
            }
        }
        let shown = requests.object_properties(object.clone()).await;
        println!(
            "metadata read back: {:?}",
            shown.as_ref().map(|m| &m.user_metadata)
        );
        let edited = match &shown {
            Ok(metadata) => {
                let mut rows: Vec<(String, String)> = metadata
                    .user_metadata
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                rows.push(("Owner".into(), "ops".into()));
                match crate::object_actions::metadata_to_save(
                    &rows,
                    &metadata.user_metadata,
                    service == Service::IdriveE2,
                ) {
                    Ok(wanted) => {
                        requests
                            .set_metadata(object.clone(), wanted, seen_of(metadata))
                            .await
                    }
                    Err(problem) => Err(format!("{problem:?}")),
                }
            }
            Err(error) => Err(error.clone()),
        };
        steps.push(("edit metadata", edited));
        let after = requests.object_properties(object.clone()).await;
        steps.push((
            "the edit kept the other entries, the type and the content",
            match (&after, &shown) {
                (Ok(after), Ok(shown)) => {
                    let kept = shown
                        .user_metadata
                        .iter()
                        .filter(|(key, _)| !matches!(key.as_str(), "e2iid" | "erid"))
                        .all(|(key, value)| after.user_metadata.get(key) == Some(value));
                    if kept
                        && after.user_metadata.get("owner").map(String::as_str) == Some("ops")
                        && after.content_type == shown.content_type
                        && after.e_tag == shown.e_tag
                    {
                        Ok(())
                    } else {
                        Err(format!(
                            "{:?} -> {:?}",
                            shown.user_metadata, after.user_metadata
                        ))
                    }
                }
                (Err(error), _) | (_, Err(error)) => Err(error.clone()),
            },
        ));
        let stale = match &shown {
            Ok(metadata) => {
                requests
                    .set_metadata(object.clone(), Default::default(), seen_of(metadata))
                    .await
            }
            Err(error) => Err(error.clone()),
        };
        steps.push((
            "an edit of properties seen earlier is refused",
            match &stale {
                Err(error) if error.contains("changed since") => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        if supported {
            let read = requests.object_permissions(object.clone()).await;
            steps.push((
                "the change kept the grants",
                match &read {
                    Ok(p) if access(p) == expected => Ok(()),
                    Ok(p) => Err(format!("{:?}", access(p))),
                    Err(error) => Err(error.clone()),
                },
            ));
            let made_private = requests
                .set_object_access(object.clone(), Access::Private)
                .await;
            steps.push(("make private", made_private));
            let read = requests.object_permissions(object.clone()).await;
            steps.push((
                "it reads as private",
                match &read {
                    Ok(p) if access(p) == Access::Private => Ok(()),
                    Ok(p) => Err(format!("{:?}", access(p))),
                    Err(error) => Err(error.clone()),
                },
            ));
        }

        // Import from a web address: the object's own signed link.
        let link = requests.signed_link(object.clone(), 600).await;
        let import = |name: &str| {
            let link = link.clone();
            let (requests, profile_id, bucket, run) = (
                &requests,
                profile.id.clone(),
                draft.bucket.clone(),
                run.clone(),
            );
            let name = name.to_string();
            async move {
                let link = link?;
                requests
                    .import_urls(profile_id, bucket, run, vec![(link, name)], 1 << 20)
                    .await
            }
        };
        let settle = || async {
            let mut tasks = Tasks::default();
            for _ in 0..300 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if let Ok(jobs) = requests.transfers().await {
                    tasks.merge_snapshot(&jobs);
                    if tasks.counts().active == 0 {
                        return tasks
                            .list(crate::tasks::TaskFilter::Failed)
                            .iter()
                            .map(|task| format!("{}: {:?}", task.name, task.state))
                            .collect::<Vec<_>>();
                    }
                }
            }
            vec!["imports did not finish".to_string()]
        };
        let loopback_endpoint = draft.endpoint.contains("127.0.0.1")
            || draft.endpoint.contains("localhost")
            || draft.endpoint.contains("[::1]");
        let failed_before = settle().await.len();
        steps.push(("queue an import", import("imported.txt").await.map(|_| ())));
        let failed = settle().await;
        if loopback_endpoint {
            // SSRF protection must refuse URL imports pointing at a local/loopback endpoint.
            steps.push((
                "loopback import is blocked by SSRF guard",
                if failed.len() > failed_before
                    && failed
                        .iter()
                        .any(|msg| msg.contains("private/local networks are blocked"))
                {
                    Ok(())
                } else {
                    Err(format!("expected SSRF refusal, got: {failed:?}"))
                },
            ));
        } else {
            steps.push((
                "the import finishes",
                if failed.len() == failed_before {
                    Ok(())
                } else {
                    Err(failed.join("; "))
                },
            ));
            let imported = ObjectRef {
                key: format!("{run}imported.txt"),
                ..object.clone()
            };
            let text = requests.read_text(FileRef::Remote(imported.clone())).await;
            steps.push((
                "the imported object has the source's content",
                match &text {
                    Ok(text) if text.content == "# 新标题\n" => Ok(()),
                    other => Err(format!("{:?}", other.as_ref().map(|t| &t.content))),
                },
            ));
            // The same name again: queued, then refused without a write.
            let again = import("imported.txt").await;
            let failed = settle().await;
            println!("importing over an existing object: {again:?}, failed: {failed:?}");
            steps.push((
                "an import never replaces an existing object",
                if again.is_err() || failed.len() > failed_before {
                    Ok(())
                } else {
                    Err("the second import succeeded".to_string())
                },
            ));
        }

        // A folder's access, as the job sets it: every object in turn.
        if supported {
            struct Storage<'a> {
                requests: &'a crate::backend::Requests,
                profile: &'a supas3_core::credentials::Profile,
                bucket: String,
            }
            impl crate::folder_access::AccessBackend for Storage<'_> {
                fn set(&self, key: &str) -> Result<(), String> {
                    let object = ObjectRef {
                        profile_id: self.profile.id.clone(),
                        bucket: self.bucket.clone(),
                        key: key.to_string(),
                    };
                    futures_lite(self.requests.set_object_access(object, Access::Private))
                }
                fn identity(&self) -> Option<String> {
                    Some(self.profile.cache_identity())
                }
            }
            struct Run;
            impl crate::folder_access::Control for Run {
                fn cancelled(&self) -> bool {
                    false
                }
                fn progress(&self, _: u64, _: u64) {}
            }
            let keys: Vec<String> = requests
                .list_keys(profile.id.clone(), draft.bucket.clone(), run.clone())
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|listed| listed.key)
                .collect();
            let storage = Storage {
                requests: &requests,
                profile: &profile,
                bucket: draft.bucket.clone(),
            };
            // On a thread of its own, as the job runs.
            let identity = profile.cache_identity();
            let report = std::thread::scope(|scope| {
                scope
                    .spawn(|| crate::folder_access::run(&keys, &identity, &storage, &Run))
                    .join()
                    .unwrap()
            });
            let min_keys = if loopback_endpoint { 1 } else { 2 };
            steps.push((
                "every object of the folder is made private",
                if keys.len() >= min_keys && report.changed == keys.len() && report.failed == 0 {
                    Ok(())
                } else {
                    Err(format!("{} keys: {report:?}", keys.len()))
                },
            ));
        }

        // Remove what this run created.
        let parent = here.parent().unwrap();
        let rows = requests
            .list(parent.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries;
        let own: Vec<_> = rows
            .into_iter()
            .filter(|entry| entry.prefix.as_deref() == Some(run.as_str()))
            .collect();
        let deleted = match plan_deletion(&parent, &own) {
            Ok(deletion) => requests.delete(deletion).await.map(|_| ()),
            Err(refusal) => Err(format!("{refusal:?}")),
        };
        steps.push(("delete", deleted));
        let _ = requests.delete_profile(profile.id).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(work);

    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Creates, renames and moves on real storage the way the panes do.
/// Uses the SUPAS3_PANE1_* variables of the paging test.
#[test]
#[ignore]
fn file_operations_work_end_to_end_on_real_storage() {
    let _serial = one_backend_at_a_time();
    use crate::connection::{Draft, Service};
    use crate::file_ops::folder_moves;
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
    let draft = Draft {
        name: "files".into(),
        region: key("REGION"),
        endpoint: key("ENDPOINT"),
        access_key: key("ACCESS_KEY"),
        secret_key: key("SECRET_KEY"),
        bucket: key("BUCKET"),
        ..Draft::new(service)
    };
    let config = test_dir("files");
    let work = test_dir("files-data");
    std::fs::create_dir_all(&work).unwrap();
    let queue = std::sync::Arc::new(crate::tasks::EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-files/{}/", std::process::id());

    let report = futures_lite(async {
        let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
        let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };
        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let here = Location::objects(&profile.id, &draft.bucket, &run);
        let names = |location: Location| async {
            let page = requests
                .list(location, None, true, crate::listing::Sort::default())
                .await?;
            let mut names: Vec<String> = page.entries.into_iter().map(|entry| entry.name).collect();
            names.sort();
            Ok::<_, String>(names)
        };

        // Local: a folder is created once, and renamed only to a free name.
        let local = Location::Local(work.clone());
        steps.push((
            "local folder",
            requests.create_folder(local.clone(), "a".into()).await,
        ));
        let again = requests.create_folder(local.clone(), "a".into()).await;
        steps.push((
            "local folder exists",
            check(again.is_err(), format!("{again:?}")),
        ));
        std::fs::create_dir(work.join("b")).unwrap();
        let clash = requests.rename_local(work.join("a"), work.join("b")).await;
        steps.push((
            "local rename onto existing",
            check(clash.is_err(), format!("{clash:?}")),
        ));
        steps.push((
            "local rename",
            requests.rename_local(work.join("a"), work.join("c")).await,
        ));
        steps.push((
            "local rename result",
            check(
                work.join("c").is_dir() && !work.join("a").exists(),
                "missing".into(),
            ),
        ));

        // Storage: a folder marker, refused a second time.
        steps.push((
            "storage folder",
            requests.create_folder(here.clone(), "docs".into()).await,
        ));
        let twice = requests.create_folder(here.clone(), "docs".into()).await;
        steps.push((
            "storage folder exists",
            check(twice.is_err(), format!("{twice:?}")),
        ));
        std::fs::write(work.join("x.txt"), b"x").unwrap();
        std::fs::write(work.join("y.txt"), b"y").unwrap();
        let rows = requests
            .list(local.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries
            .into_iter()
            .filter(|entry| entry.name.ends_with(".txt"))
            .collect::<Vec<_>>();
        let into_docs = here.child("docs");
        let queued = requests
            .execute(crate::transfer_plan::plan(&local, &rows, &into_docs).unwrap())
            .await;
        steps.push(("upload into the folder", queued.map(|_| ())));
        for _ in 0..300 {
            if names(into_docs.clone()).await.map(|n| n.len()) == Ok(2) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }

        // Rename one object, then refuse renaming onto an existing one.
        let (profile_id, bucket) = (profile.id.clone(), draft.bucket.clone());
        steps.push((
            "rename object",
            requests
                .move_object(
                    profile_id.clone(),
                    bucket.clone(),
                    format!("{run}docs/x.txt"),
                    format!("{run}docs/z.txt"),
                )
                .await,
        ));
        let onto = requests
            .move_object(
                profile_id.clone(),
                bucket.clone(),
                format!("{run}docs/y.txt"),
                format!("{run}docs/z.txt"),
            )
            .await;
        steps.push((
            "rename onto existing is refused",
            check(onto.is_err(), format!("{onto:?}")),
        ));
        steps.push((
            "renamed listing",
            match names(into_docs.clone()).await {
                Ok(found) if found == ["y.txt", "z.txt"] => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        // Rename the folder the way the job does: every key, one by one.
        let keys = requests
            .list_keys(profile_id.clone(), bucket.clone(), format!("{run}docs/"))
            .await;
        steps.push((
            "list the folder",
            check(
                keys.as_ref().map(|k| k.len()) == Ok(3),
                format!("{:?}", keys.as_ref().map(|k| k.len())),
            ),
        ));
        let listed = keys.unwrap_or_default();
        let keys: Vec<String> = listed.iter().map(|k| k.key.clone()).collect();
        let mut moved = Ok(());
        for (from, to) in folder_moves(&keys, &format!("{run}docs/"), &format!("{run}papers/")) {
            let result = if from.ends_with('/') {
                let etag = listed
                    .iter()
                    .find(|k| k.key == from)
                    .and_then(|k| k.etag.clone())
                    .unwrap_or_default();
                requests
                    .move_folder_marker(profile_id.clone(), bucket.clone(), from, to, etag)
                    .await
            } else {
                requests
                    .move_object(profile_id.clone(), bucket.clone(), from, to)
                    .await
            };
            if let Err(error) = result {
                moved = Err(error);
                break;
            }
        }
        steps.push(("rename the folder", moved));
        steps.push((
            "folder under its new name",
            match (names(here.clone()).await, names(here.child("papers")).await) {
                (Ok(top), Ok(inside)) if top == ["papers"] && inside == ["y.txt", "z.txt"] => {
                    Ok(())
                }
                other => Err(format!("{other:?}")),
            },
        ));

        // Conflicts: replace, keep both, and refuse once the target moved on.
        {
            use crate::conflicts::{conflicts, resolve, Choice};
            let settle = || async {
                for _ in 0..300 {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    let jobs = requests.transfers().await.unwrap_or_default();
                    if jobs.iter().all(|job| {
                        !matches!(
                            job.status,
                            supas3_core::transfer::TransferStatus::Pending
                                | supas3_core::transfer::TransferStatus::InProgress
                        )
                    }) {
                        return jobs;
                    }
                }
                Vec::new()
            };
            let papers = here.child("papers");
            std::fs::write(work.join("y.txt"), b"replaced y").unwrap();
            let rows: Vec<_> = requests
                .list(local.clone(), None, true, crate::listing::Sort::default())
                .await
                .unwrap()
                .entries
                .into_iter()
                .filter(|entry| entry.name == "y.txt")
                .collect();
            let upload = crate::transfer_plan::plan(&local, &rows, &papers).unwrap();
            let found = requests
                .existing(upload.target(), upload.target_names())
                .await
                .unwrap_or_default();
            steps.push((
                "the existing object is found",
                check(
                    conflicts(&upload, &found).len() == 1 && found[0].etag.is_some(),
                    format!("{found:?}"),
                ),
            ));
            let (replacing, _) = resolve(upload.clone(), &found, Choice::Replace);
            steps.push((
                "queue replacing upload",
                requests.execute(replacing).await.map(|_| ()),
            ));
            let jobs = settle().await;
            steps.push((
                "replacing upload finishes",
                check(
                    jobs.iter().all(|job| {
                        matches!(job.status, supas3_core::transfer::TransferStatus::Completed)
                    }),
                    format!(
                        "{:?}",
                        jobs.iter().map(|job| &job.status).collect::<Vec<_>>()
                    ),
                ),
            ));
            let replaced = requests
                .read_text(crate::object_actions::FileRef::Remote(
                    crate::object_actions::ObjectRef {
                        profile_id: profile_id.clone(),
                        bucket: bucket.clone(),
                        key: format!("{run}papers/y.txt"),
                    },
                ))
                .await;
            steps.push((
                "the object was replaced",
                match &replaced {
                    Ok(text) if text.content == "replaced y" => Ok(()),
                    other => Err(format!("{other:?}")),
                },
            ));
            // The ETag found earlier is now stale: a replacement must fail.
            let (stale, _) = resolve(upload.clone(), &found, Choice::Replace);
            steps.push((
                "queue stale replacement",
                requests.execute(stale).await.map(|_| ()),
            ));
            let jobs = settle().await;
            steps.push((
                "a stale replacement fails",
                check(
                    jobs.iter().any(|job| {
                        matches!(job.status, supas3_core::transfer::TransferStatus::Failed(_))
                    }),
                    format!(
                        "{:?}",
                        jobs.iter().map(|job| &job.status).collect::<Vec<_>>()
                    ),
                ),
            ));
            // Keep both: a second copy under a new name.
            let found = requests
                .existing(upload.target(), upload.target_names())
                .await
                .unwrap_or_default();
            let (both, _) = resolve(upload, &found, Choice::KeepBoth);
            steps.push((
                "queue keep-both upload",
                requests.execute(both).await.map(|_| ()),
            ));
            settle().await;
            steps.push((
                "both are kept",
                match names(papers.clone()).await {
                    Ok(found) if found == ["y (1).txt", "y.txt", "z.txt"] => Ok(()),
                    other => Err(format!("{other:?}")),
                },
            ));
            // Copy within the bucket over an existing object.
            let rows: Vec<_> = requests
                .list(papers.clone(), None, true, crate::listing::Sort::default())
                .await
                .unwrap()
                .entries
                .into_iter()
                .filter(|entry| entry.name == "z.txt")
                .collect();
            let within = crate::transfer_plan::plan(&papers, &rows, &papers.child("sub")).unwrap();
            steps.push((
                "copy z into sub",
                requests.execute(within.clone()).await.map(|_| ()),
            ));
            let found = requests
                .existing(within.target(), within.target_names())
                .await
                .unwrap_or_default();
            let (over, _) = resolve(within, &found, Choice::Replace);
            steps.push((
                "copy over the existing object",
                match requests.execute(over).await {
                    Ok(outcome) if outcome.copied == 1 && outcome.failures.is_empty() => Ok(()),
                    other => Err(format!("{other:?}")),
                },
            ));
            // Download over a local file, refused once the file changed.
            let out = work.join("out");
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(out.join("z.txt"), b"local").unwrap();
            let download =
                crate::transfer_plan::plan(&papers, &rows, &Location::Local(out.clone())).unwrap();
            let found = requests
                .existing(download.target(), download.target_names())
                .await
                .unwrap_or_default();
            let (fresh, _) = resolve(download.clone(), &found, Choice::Replace);
            std::fs::write(out.join("z.txt"), b"local, changed meanwhile").unwrap();
            steps.push((
                "queue replacing download",
                requests.execute(fresh).await.map(|_| ()),
            ));
            settle().await;
            steps.push((
                "a changed local file is kept",
                check(
                    std::fs::read(out.join("z.txt")).ok().as_deref()
                        == Some(&b"local, changed meanwhile"[..]),
                    "overwritten".into(),
                ),
            ));
            let found = requests
                .existing(download.target(), download.target_names())
                .await
                .unwrap_or_default();
            let (fresh, _) = resolve(download, &found, Choice::Replace);
            steps.push((
                "queue download again",
                requests.execute(fresh).await.map(|_| ()),
            ));
            settle().await;
            steps.push((
                "an unchanged local file is replaced",
                check(
                    std::fs::read(out.join("z.txt")).ok().as_deref() == Some(&b"x"[..]),
                    format!("{:?}", std::fs::read(out.join("z.txt"))),
                ),
            ));
        }

        // Clean up.
        let parent = here.parent().unwrap();
        let own: Vec<_> = requests
            .list(parent.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries
            .into_iter()
            .filter(|entry| entry.prefix.as_deref() == Some(run.as_str()))
            .collect();
        let deleted = match crate::transfer_plan::plan_deletion(&parent, &own) {
            Ok(deletion) => requests.delete(deletion).await.map(|_| ()),
            Err(refusal) => Err(format!("{refusal:?}")),
        };
        steps.push(("delete", deleted));
        let _ = requests.delete_profile(profile.id).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(work);
    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Phase 4 end-to-end test against real storage (MinIO / S3-compatible):
/// - Object Tags CRUD + empty-tag delete + conflict check (exercises custom-endpoint Content-MD5)
/// - Bucket Lifecycle put/get/conflict/delete + raw-XML lossless verification (+ CORS probe)
/// - Batch presigned URLs with unified X-Amz-Date and real HTTP GET verification
/// - Batch tag merge/remove and batch Content-Type CopyObject preserving metadata & tags
#[test]
#[ignore]
fn phase4_work_end_to_end_on_real_storage() {
    let _serial = one_backend_at_a_time();
    use crate::connection::{Draft, Service};
    use crate::object_actions::ObjectRef;
    use crate::tasks::{EventQueue, Tasks};
    use crate::transfer_plan::{plan, plan_deletion};
    use std::collections::HashMap;
    use std::sync::{atomic::AtomicBool, Arc};
    use supas3_core::commands::bucket_config::{
        lifecycle_templates, BucketConfigRead, ExpectedBucketConfig,
    };
    use supas3_core::commands::operations::{
        BatchPropertyEdit, MetadataBatchEdit, ObjectTag, SeenProperties, TagBatchMode,
    };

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
    let draft = Draft {
        name: "phase4".into(),
        region: key("REGION"),
        endpoint: key("ENDPOINT"),
        access_key: key("ACCESS_KEY"),
        secret_key: key("SECRET_KEY"),
        bucket: key("BUCKET"),
        ..Draft::new(service)
    };
    let config = test_dir("phase4");
    let work = test_dir("phase4-data");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("alpha.txt"), b"alpha-body-v1").unwrap();
    std::fs::write(work.join("beta.txt"), b"beta-body-v1").unwrap();

    let queue = Arc::new(EventQueue::default());
    let backend = Backend::start(config.clone(), queue.sink()).unwrap();
    let requests = backend.requests().unwrap();
    let run = format!("supas3-ui-phase4/{}/", std::process::id());
    let temp_bucket = format!("supas3-p4-{}", std::process::id());

    let report = futures_lite(async {
        let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
        let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };

        let profile = requests
            .save_profile(draft.to_profile(None), false)
            .await
            .unwrap();
        let pid = profile.id.clone();
        let bucket = draft.bucket.clone();
        let here = Location::objects(&pid, &bucket, &run);
        let local = Location::Local(work.clone());
        let obj = |name: &str| ObjectRef {
            profile_id: pid.clone(),
            bucket: bucket.clone(),
            key: format!("{run}{name}"),
        };

        let settle = || async {
            let mut tasks = Tasks::default();
            for _ in 0..200 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if let Ok(jobs) = requests.transfers().await {
                    tasks.merge_snapshot(&jobs);
                    if tasks.counts().active == 0 {
                        return tasks
                            .list(crate::tasks::TaskFilter::Failed)
                            .first()
                            .map(|t| Err(format!("{}: {:?}", t.name, t.state)))
                            .unwrap_or(Ok(()));
                    }
                }
            }
            Err("timed out".into())
        };

        // 1. Upload alpha.txt and beta.txt.
        let rows = requests
            .list(local.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap()
            .entries;
        steps.push((
            "upload phase4 fixtures",
            requests
                .execute(plan(&local, &rows, &here).unwrap())
                .await
                .map(|_| ()),
        ));
        steps.push(("upload settles", settle().await));

        // Seed user metadata on alpha.txt so we verify preservation across tags & batch edits.
        let meta_a = requests.object_properties(obj("alpha.txt")).await;
        if let Ok(meta) = meta_a {
            let seen = SeenProperties {
                etag: meta.e_tag.clone().unwrap_or_default(),
                content_type: meta.content_type.clone(),
                metadata: meta.user_metadata.clone(),
                storage_class: meta.storage_class.clone(),
                last_modified: meta.last_modified.clone(),
            };
            let mut custom = HashMap::new();
            custom.insert("author".into(), "alice".into());
            steps.push((
                "seed alpha metadata",
                requests.set_metadata(obj("alpha.txt"), custom, seen).await,
            ));
        } else {
            steps.push(("read alpha metadata", meta_a.map(|_| ())));
        }

        // 2. Object Tags CRUD + stale conflict + empty clear (exercises custom-endpoint Content-MD5).
        let init_tags = requests.object_tags(obj("alpha.txt"), None).await;
        steps.push((
            "initial tags available and empty",
            match &init_tags {
                Ok(t) if t.status == "available" && t.tags.is_empty() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        let desired_tags = vec![
            ObjectTag {
                key: "env".into(),
                value: "staging".into(),
            },
            ObjectTag {
                key: "team".into(),
                value: "core".into(),
            },
        ];
        steps.push((
            "put object tags",
            requests
                .put_object_tags(
                    obj("alpha.txt"),
                    None,
                    desired_tags.clone(),
                    Some(Vec::new()),
                )
                .await,
        ));
        let read_tags = requests.object_tags(obj("alpha.txt"), None).await;
        steps.push((
            "read back put tags",
            match &read_tags {
                Ok(t) if t.status == "available" && t.tags == desired_tags => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));
        let stale_put = requests
            .put_object_tags(obj("alpha.txt"), None, Vec::new(), Some(Vec::new()))
            .await;
        steps.push((
            "stale expected tags rejected",
            check(
                stale_put.is_err(),
                format!("expected conflict, got {stale_put:?}"),
            ),
        ));
        steps.push((
            "clear object tags via delete",
            requests
                .put_object_tags(obj("alpha.txt"), None, Vec::new(), Some(desired_tags))
                .await,
        ));
        let cleared = requests.object_tags(obj("alpha.txt"), None).await;
        steps.push((
            "tags empty after clear",
            match &cleared {
                Ok(t) if t.status == "available" && t.tags.is_empty() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        // 3. Bucket Lifecycle lossless round-trip + conflict check + delete on temp bucket.
        steps.push((
            "create temp bucket for config",
            requests
                .create_bucket(pid.clone(), temp_bucket.clone(), draft.region.clone())
                .await,
        ));
        let lc_empty = requests
            .bucket_lifecycle(pid.clone(), temp_bucket.clone())
            .await;
        steps.push((
            "new bucket lifecycle is empty",
            check(
                matches!(lc_empty, Ok(BucketConfigRead::Empty)),
                format!("{lc_empty:?}"),
            ),
        ));
        // MinIO supports Expiration lifecycle rules (not AbortIncompleteMultipartUpload),
        // so exercise template #1 (`expire-logs-30d`) end-to-end with Content-MD5 + raw XML check.
        let tpl = lifecycle_templates()[1].json.to_string();
        steps.push((
            "put bucket lifecycle template",
            requests
                .put_bucket_lifecycle(
                    pid.clone(),
                    temp_bucket.clone(),
                    Some(tpl),
                    ExpectedBucketConfig::Absent,
                )
                .await,
        ));
        let lc_read = requests
            .bucket_lifecycle(pid.clone(), temp_bucket.clone())
            .await;
        let lc_json = match &lc_read {
            Ok(BucketConfigRead::Editable { config, json })
                if config.rules.len() == 1
                    && config.rules[0].id.as_deref() == Some("expire-logs-30d") =>
            {
                steps.push(("read back lifecycle lossless editable", Ok(())));
                Some(json.clone())
            }
            other => {
                steps.push((
                    "read back lifecycle lossless editable",
                    Err(format!("{other:?}")),
                ));
                None
            }
        };
        if let Some(current_json) = lc_json {
            let stale_lc = requests
                .put_bucket_lifecycle(
                    pid.clone(),
                    temp_bucket.clone(),
                    None,
                    ExpectedBucketConfig::Absent,
                )
                .await;
            steps.push((
                "stale lifecycle conflict rejected",
                check(
                    stale_lc.is_err(),
                    format!("expected conflict: {stale_lc:?}"),
                ),
            ));
            steps.push((
                "delete bucket lifecycle",
                requests
                    .put_bucket_lifecycle(
                        pid.clone(),
                        temp_bucket.clone(),
                        None,
                        ExpectedBucketConfig::Present(current_json),
                    )
                    .await,
            ));
            let lc_after = requests
                .bucket_lifecycle(pid.clone(), temp_bucket.clone())
                .await;
            steps.push((
                "lifecycle empty after delete",
                check(
                    matches!(lc_after, Ok(BucketConfigRead::Empty)),
                    format!("{lc_after:?}"),
                ),
            ));
        }
        // Probe CORS honestly (MinIO may return Empty or Unavailable/NotImplemented).
        let cors_probe = requests.bucket_cors(pid.clone(), temp_bucket.clone()).await;
        steps.push((
            "bucket cors probe succeeds or reports unavailable",
            check(
                matches!(
                    cors_probe,
                    Ok(BucketConfigRead::Empty | BucketConfigRead::Unavailable(_))
                ),
                format!("{cors_probe:?}"),
            ),
        ));
        steps.push((
            "delete temp config bucket",
            requests
                .delete_bucket(pid.clone(), temp_bucket.clone(), temp_bucket.clone())
                .await,
        ));

        // 4. Batch presigned URLs: unified X-Amz-Date + real HTTP GET of both objects.
        let batch_keys = vec![format!("{run}alpha.txt"), format!("{run}beta.txt")];
        let signed = requests
            .signed_links_batch(
                pid.clone(),
                bucket.clone(),
                batch_keys.clone(),
                300,
                Some(Arc::new(AtomicBool::new(false))),
            )
            .await;
        match signed {
            Ok(batch) => {
                let all_ok = batch.items.len() == 2
                    && batch
                        .items
                        .iter()
                        .all(|i| i.url.is_some() && i.error.is_none());
                steps.push((
                    "batch presign returns 2 urls",
                    check(all_ok, format!("{batch:?}")),
                ));
                if all_ok {
                    let u0 = batch.items[0].url.as_deref().unwrap();
                    let u1 = batch.items[1].url.as_deref().unwrap();
                    let extract_date = |u: &str| {
                        u.split('?')
                            .nth(1)
                            .and_then(|q| q.split('&').find_map(|p| p.strip_prefix("X-Amz-Date=")))
                            .map(str::to_string)
                    };
                    steps.push((
                        "batch presign uses unified X-Amz-Date",
                        check(
                            extract_date(u0).is_some() && extract_date(u0) == extract_date(u1),
                            format!("{u0} vs {u1}"),
                        ),
                    ));
                    for (label, url, expected_body) in [
                        ("batch presigned GET alpha", u0, &b"alpha-body-v1"[..]),
                        ("batch presigned GET beta", u1, &b"beta-body-v1"[..]),
                    ] {
                        let fetched = std::process::Command::new("curl")
                            .args(["-fsS", "--max-time", "30", url])
                            .output()
                            .map_err(|e| e.to_string())
                            .and_then(|out| {
                                if out.status.success() && out.stdout == expected_body {
                                    Ok(())
                                } else {
                                    Err(format!(
                                        "status {:?}, body {:?}",
                                        out.status.code(),
                                        String::from_utf8_lossy(&out.stdout)
                                    ))
                                }
                            });
                        steps.push((label, fetched));
                    }
                }
            }
            Err(err) => steps.push(("batch presign returns 2 urls", Err(err))),
        }

        // 5. Batch tags merge + batch Content-Type + metadata preservation.
        let tag_merge = requests
            .batch_update_object_properties(
                pid.clone(),
                bucket.clone(),
                batch_keys.clone(),
                BatchPropertyEdit::Tags {
                    mode: TagBatchMode::Merge(vec![ObjectTag {
                        key: "batch".into(),
                        value: "yes".into(),
                    }]),
                },
                Arc::new(AtomicBool::new(false)),
                |_, _| {},
            )
            .await;
        steps.push((
            "batch tag merge updates both objects",
            match &tag_merge {
                Ok(out) if out.succeeded == 2 && out.failed.is_empty() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        let prop_update = requests
            .batch_update_object_properties(
                pid.clone(),
                bucket.clone(),
                batch_keys.clone(),
                BatchPropertyEdit::ObjectProperties {
                    content_type: Some("text/markdown".into()),
                    storage_class: None,
                    metadata: Some(MetadataBatchEdit::Merge(HashMap::from([(
                        "reviewed".into(),
                        "true".into(),
                    )]))),
                },
                Arc::new(AtomicBool::new(false)),
                |_, _| {},
            )
            .await;
        steps.push((
            "batch properties updates content-type and merges metadata",
            match &prop_update {
                Ok(out) if out.succeeded == 2 && out.failed.is_empty() => Ok(()),
                other => Err(format!("{other:?}")),
            },
        ));

        let alpha_after = requests.object_properties(obj("alpha.txt")).await;
        steps.push((
            "alpha preserves author metadata and gets new content-type",
            match &alpha_after {
                Ok(m)
                    if m.content_type.as_deref() == Some("text/markdown")
                        && m.user_metadata.get("author").map(String::as_str) == Some("alice")
                        && m.user_metadata.get("reviewed").map(String::as_str) == Some("true") =>
                {
                    Ok(())
                }
                Ok(m) => Err(format!(
                    "ct={:?}, meta={:?}",
                    m.content_type, m.user_metadata
                )),
                Err(err) => Err(err.clone()),
            },
        ));
        let alpha_tags_after = requests.object_tags(obj("alpha.txt"), None).await;
        steps.push((
            "alpha preserves tags across batch copy",
            match &alpha_tags_after {
                Ok(t)
                    if t.status == "available"
                        && t.tags.len() == 1
                        && t.tags[0].key == "batch"
                        && t.tags[0].value == "yes" =>
                {
                    Ok(())
                }
                other => Err(format!("{other:?}")),
            },
        ));

        // Clean up test prefix + profile.
        let parent = here.parent().unwrap();
        let own: Vec<_> = requests
            .list(parent.clone(), None, true, crate::listing::Sort::default())
            .await
            .unwrap_or_default()
            .entries
            .into_iter()
            .filter(|entry| entry.prefix.as_deref() == Some(run.as_str()))
            .collect();
        if let Ok(deletion) = plan_deletion(&parent, &own) {
            steps.push((
                "cleanup phase4 objects",
                requests.delete(deletion).await.map(|_| ()),
            ));
        }
        let _ = requests.delete_profile(pid).await;
        steps
    });
    drop(backend);
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(work);
    for (step, result) in &report {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = report
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Phase 5 end-to-end test on real MinIO storage:
/// 1. Machine A creates a connection + scheduled sync job and exports a sanitized bundle.
/// 2. Verifies the bundle contains zero secret keys, zero secret_ref, and zero internal IDs.
/// 3. Machine B imports the bundle with approved local folder identity.
/// 4. Verifies fail-closed `MissingCredentials` on check/list/run_saved_job and paused job state.
/// 5. Verifies metadata-only rename on a `Missing` connection succeeds and remains `Missing`.
/// 6. Enters the secret key -> restores live MinIO connectivity.
/// 7. Tests same-endpoint `Overwrite(keep_existing_secret = true)` preserves credentials + reports affected jobs.
/// 8. Re-approves the drifted imported job and executes it against real MinIO -> verifies synced payload.
/// 9. Tests cross-endpoint overwrite rejects `keep_existing_secret = true`, while `keep_existing_secret = false`
///    marks the profile `Missing` and immediately evicts the warm S3 client cache.
#[test]
#[ignore]
fn phase5_config_import_export_and_missing_secret_e2e_on_real_storage() {
    use crate::backend::BackendErrorKind;
    use crate::connection::{Draft, Service};
    use crate::object_actions::{FileRef, ObjectRef};
    use crate::tasks::EventQueue;
    use crate::transfer_plan::plan_deletion;
    use std::sync::Arc;
    use supas3_core::commands::config_bundle::{
        ApprovedJobSnapshot, ExportOptions, ImportPlan, JobImportDecision, LocalPathStatus,
        ProfileImportAction, ProfileImportDecision,
    };
    use supas3_core::commands::jobs::JobConfig;
    use supas3_core::credentials::{CredentialType, SecretState};
    use supas3_core::transfer::controls::SyncOptions;

    let _serial = one_backend_at_a_time();
    let key = |name| std::env::var(format!("SUPAS3_PANE1_{name}")).unwrap();
    let service = match key("SERVICE").as_str() {
        "oss" => Service::Oss,
        "cos" => Service::Cos,
        "obs" => Service::Obs,
        "e2" => Service::IdriveE2,
        "minio" => Service::Minio,
        _ => Service::Generic,
    };
    let secret_value = key("SECRET_KEY");
    let access_key_value = key("ACCESS_KEY");
    let endpoint_value = key("ENDPOINT");
    let region_value = key("REGION");
    let bucket = key("BUCKET");

    let draft = Draft {
        name: "phase5-source".into(),
        region: region_value.clone(),
        endpoint: endpoint_value.clone(),
        access_key: access_key_value.clone(),
        secret_key: secret_value.clone(),
        bucket: bucket.clone(),
        ..Draft::new(service)
    };

    let src_config = test_dir("phase5-src");
    let dst_config = test_dir("phase5-dst");
    let sync_dir = test_dir("phase5-sync");
    std::fs::create_dir_all(&sync_dir).unwrap();
    std::fs::write(sync_dir.join("hello.txt"), b"phase5-sync-payload").unwrap();

    let run_prefix = format!("supas3-ui-phase5/{}/", std::process::id());
    let mut steps: Vec<(&str, Result<(), String>)> = Vec::new();
    let check = |ok: bool, detail: String| if ok { Ok(()) } else { Err(detail) };

    // --- Machine A: create profile + scheduled job, export sanitized bundle ---
    let exported_json = {
        let queue = Arc::new(EventQueue::default());
        let backend = Backend::start(src_config.clone(), queue.sink()).unwrap();
        let requests = backend.requests().unwrap();
        let result = futures_lite(async {
            let profile = requests
                .save_profile(draft.to_profile(None), false)
                .await
                .unwrap();
            let job_cfg = JobConfig {
                name: "Phase5 Sync".into(),
                local_path: sync_dir.to_string_lossy().into(),
                profile_id: profile.id.clone(),
                bucket: bucket.clone(),
                region: Some(region_value.clone()),
                prefix: run_prefix.clone(),
                options: SyncOptions {
                    skip_existing: true,
                    ..Default::default()
                },
                bandwidth: 0,
                interval_minutes: Some(30),
                allow_replacement: false,
                direction: supas3_core::transfer::controls::SyncDirection::Upload,
            };
            let _saved_job = requests
                .save_sync_job(job_cfg, true, Some(profile.cache_identity()))
                .await
                .unwrap();

            let exported = requests
                .export_config_bundle(ExportOptions {
                    include_jobs: true,
                    omit_access_key_ids: false,
                })
                .await
                .unwrap();
            steps.push((
                "export excludes secret key and secret_ref",
                check(
                    exported.profile_count == 1
                        && exported.job_count == 1
                        && !exported.json.contains(&secret_value)
                        && !exported.json.contains(&profile.id)
                        && profile
                            .secret_ref
                            .as_deref()
                            .is_none_or(|sr| !exported.json.contains(sr)),
                    "exported bundle leaked secret material or internal ids".into(),
                ),
            ));
            exported.json
        });
        drop(backend);
        result
    };

    // --- Machine B: import sanitized bundle, verify Missing fail-closed, recover, re-approve, sync ---
    {
        let queue = Arc::new(EventQueue::default());
        let backend = Backend::start(dst_config.clone(), queue.sink()).unwrap();
        let requests = backend.requests().unwrap();
        futures_lite(async {
            let preview = requests
                .preview_config_import_json(exported_json.clone())
                .await
                .unwrap();
            let (canonical_folder, folder_id) = match &preview.jobs[0].local_path_status {
                LocalPathStatus::ExistingFolderNeedsReview {
                    canonical_path,
                    folder_identity,
                } => (canonical_path.clone(), *folder_identity),
                other => panic!("unexpected local path status: {other:?}"),
            };

            let import_report = requests
                .apply_config_import(ImportPlan {
                    preview_token: preview.preview_token,
                    profiles: vec![ProfileImportDecision {
                        export_key: preview.profiles[0].export_key.clone(),
                        action: ProfileImportAction::Create {
                            name: preview.profiles[0].name.clone(),
                        },
                    }],
                    jobs: vec![JobImportDecision {
                        job_index: 0,
                        include: true,
                        approved_snapshot: Some(ApprovedJobSnapshot {
                            name: preview.jobs[0].name.clone(),
                            profile_export_key: preview.jobs[0].profile_export_key.clone(),
                            local_path: canonical_folder,
                            folder_identity: folder_id,
                            bucket: preview.jobs[0].bucket.clone(),
                            region: preview.jobs[0].region.clone(),
                            prefix: preview.jobs[0].prefix.clone(),
                            options: preview.jobs[0].options.clone(),
                            bandwidth: preview.jobs[0].bandwidth,
                            interval_minutes: preview.jobs[0].interval_minutes,
                            allow_replacement: preview.jobs[0].allow_replacement,
                            direction: preview.jobs[0].direction,
                        }),
                    }],
                })
                .await
                .unwrap();
            steps.push((
                "import creates 1 missing-secret profile and 1 paused job",
                check(
                    import_report.profiles_created == 1
                        && import_report.jobs_imported == 1
                        && import_report.missing_credential_profiles.len() == 1
                        && import_report.phase2_error.is_none(),
                    format!("{import_report:?}"),
                ),
            ));

            let states = requests.profiles_with_secret_states().await.unwrap();
            let (imported_profile, imported_state) = states[0].clone();
            let pid = imported_profile.id.clone();
            steps.push((
                "imported profile reports SecretState::Missing",
                check(
                    imported_state == SecretState::Missing && imported_profile.credentials_missing,
                    format!("{imported_state:?}"),
                ),
            ));

            // Fail-closed checks before entering credentials.
            let check_res = requests.check_profile_typed(imported_profile.clone()).await;
            steps.push((
                "check_profile_typed fails closed with MissingCredentials",
                check(
                    check_res
                        .as_ref()
                        .err()
                        .is_some_and(|e| e.kind == BackendErrorKind::MissingCredentials),
                    format!("{check_res:?}"),
                ),
            ));
            let list_res = requests
                .list_typed(
                    Location::objects(&pid, &bucket, &run_prefix),
                    None,
                    true,
                    crate::listing::Sort::default(),
                )
                .await;
            steps.push((
                "list_typed fails closed with MissingCredentials",
                check(
                    list_res
                        .as_ref()
                        .err()
                        .is_some_and(|e| e.kind == BackendErrorKind::MissingCredentials),
                    format!("{list_res:?}"),
                ),
            ));
            let jobs_list = requests.list_saved_jobs().await.unwrap();
            let imported_job = jobs_list[0].clone();
            steps.push((
                "imported job starts paused (enabled = false)",
                check(
                    !imported_job.enabled && imported_job.next_run.is_none(),
                    format!(
                        "enabled={}, next_run={:?}",
                        imported_job.enabled, imported_job.next_run
                    ),
                ),
            ));
            let run_missing = requests.run_saved_job(imported_job.id.clone()).await;
            steps.push((
                "run_saved_job fails closed while credentials missing",
                check(run_missing.is_err(), format!("{run_missing:?}")),
            ));

            // Metadata-only rename while Missing succeeds and stays Missing.
            let mut renamed = imported_profile.clone();
            renamed.name = "phase5-renamed".into();
            let after_rename = requests.save_profile(renamed, true).await.unwrap();
            let states_after_rename = requests.profiles_with_secret_states().await.unwrap();
            steps.push((
                "metadata-only rename on Missing connection stays Missing",
                check(
                    after_rename.name == "phase5-renamed"
                        && states_after_rename[0].1 == SecretState::Missing,
                    format!("{:?}", states_after_rename[0].1),
                ),
            ));

            // Recover by entering the real secret key.
            let mut recovered = after_rename.clone();
            recovered.credential_type = CredentialType::CustomEndpoint {
                endpoint_url: endpoint_value.clone(),
                access_key_id: access_key_value.clone(),
                secret_access_key: secret_value.clone(),
            };
            let saved_recovered = requests.save_profile(recovered, true).await.unwrap();
            let check_ok = requests.check_profile_typed(saved_recovered.clone()).await;
            steps.push((
                "entering secret restores live MinIO connectivity",
                check_ok.map_err(|e| e.message),
            ));

            // Test same-endpoint Overwrite(keep=true) preserves working credentials.
            let same_bundle = serde_json::json!({
                "version": 1,
                "exported_at": "2026-01-01T00:00:00Z",
                "app_version": "0.8.0",
                "profiles": [{
                    "export_key": "p1",
                    "name": "phase5-renamed",
                    "credential": {
                        "type": "CustomEndpoint",
                        "endpoint_url": endpoint_value.clone(),
                        "access_key_id": access_key_value.clone()
                    },
                    "region": region_value.clone(),
                    "compat": saved_recovered.compat
                }],
                "scheduled_jobs": []
            })
            .to_string();
            let same_preview = requests
                .preview_config_import_json(same_bundle)
                .await
                .unwrap();
            steps.push((
                "same-endpoint overwrite allows keeping existing secret",
                check(
                    same_preview.profiles[0]
                        .conflict
                        .as_ref()
                        .is_some_and(|c| c.can_keep_existing_secret),
                    format!("{:?}", same_preview.profiles[0].conflict),
                ),
            ));
            let overwrite_report = requests
                .apply_config_import(ImportPlan {
                    preview_token: same_preview.preview_token,
                    profiles: vec![ProfileImportDecision {
                        export_key: "p1".into(),
                        action: ProfileImportAction::Overwrite {
                            existing_id: pid.clone(),
                            keep_existing_secret: true,
                        },
                    }],
                    jobs: vec![],
                })
                .await
                .unwrap();
            steps.push((
                "same-endpoint overwrite keeps secret and reports affected job",
                check(
                    overwrite_report.profiles_overwritten == 1
                        && overwrite_report.missing_credential_profiles.is_empty()
                        && overwrite_report.affected_existing_jobs_count == 1,
                    format!("{overwrite_report:?}"),
                ),
            ));

            // Re-approve the drifted imported job against the latest profile identity, then run!
            let latest_identity = requests
                .profile_cache_identity(pid.clone())
                .await
                .unwrap()
                .unwrap();
            let reapproved = requests
                .update_saved_job(
                    imported_job.id.clone(),
                    imported_job.config.clone(),
                    imported_job.profile_identity.clone(),
                    Some(latest_identity),
                )
                .await
                .unwrap();
            steps.push((
                "run re-approved imported sync job against real MinIO",
                requests.run_saved_job(reapproved.id.clone()).await,
            ));

            // Wait for the scheduled job run to complete and verify uploaded payload.
            let mut job_done = Err("timed out waiting for imported sync job".to_string());
            for _ in 0..100 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let latest = requests.list_saved_jobs().await.unwrap();
                if let Some(run) = latest[0].last_run.as_ref() {
                    if run.finished_at.is_some() {
                        job_done = if run.status == "Completed" {
                            Ok(())
                        } else {
                            Err(format!("{}: {}", run.status, run.message))
                        };
                        break;
                    }
                }
            }
            steps.push(("imported sync job completes", job_done));

            let uploaded = requests
                .read_text(FileRef::Remote(ObjectRef {
                    profile_id: pid.clone(),
                    bucket: bucket.clone(),
                    key: format!("{run_prefix}hello.txt"),
                }))
                .await;
            steps.push((
                "synced file matches local payload on MinIO",
                match &uploaded {
                    Ok(text) if text.content == "phase5-sync-payload" => Ok(()),
                    other => Err(format!("{other:?}")),
                },
            ));

            // Cleanup remote objects before testing cross-endpoint overwrite eviction.
            let here = Location::objects(&pid, &bucket, &run_prefix);
            let parent = here.parent().unwrap();
            let own: Vec<_> = requests
                .list(parent.clone(), None, true, crate::listing::Sort::default())
                .await
                .unwrap_or_default()
                .entries
                .into_iter()
                .filter(|e| e.prefix.as_deref() == Some(run_prefix.as_str()))
                .collect();
            if let Ok(deletion) = plan_deletion(&parent, &own) {
                let _ = requests.delete(deletion).await;
            }

            // Cross-endpoint overwrite must refuse keep_existing_secret = true, and
            // keep_existing_secret = false must transition to Missing & evict warm S3 client.
            let cross_bundle = serde_json::json!({
                "version": 1,
                "exported_at": "2026-01-01T00:00:00Z",
                "app_version": "0.8.0",
                "profiles": [{
                    "export_key": "p2",
                    "name": "phase5-renamed",
                    "credential": {
                        "type": "CustomEndpoint",
                        "endpoint_url": "https://other-storage.example.com",
                        "access_key_id": access_key_value.clone()
                    },
                    "region": region_value.clone(),
                    "compat": saved_recovered.compat
                }],
                "scheduled_jobs": []
            })
            .to_string();
            let cross_preview = requests
                .preview_config_import_json(cross_bundle)
                .await
                .unwrap();
            steps.push((
                "cross-endpoint overwrite disables can_keep_existing_secret",
                check(
                    cross_preview.profiles[0]
                        .conflict
                        .as_ref()
                        .is_some_and(|c| !c.can_keep_existing_secret),
                    format!("{:?}", cross_preview.profiles[0].conflict),
                ),
            ));
            let cross_apply = requests
                .apply_config_import(ImportPlan {
                    preview_token: cross_preview.preview_token,
                    profiles: vec![ProfileImportDecision {
                        export_key: "p2".into(),
                        action: ProfileImportAction::Overwrite {
                            existing_id: pid.clone(),
                            keep_existing_secret: false,
                        },
                    }],
                    jobs: vec![],
                })
                .await
                .unwrap();
            steps.push((
                "cross-endpoint overwrite marks profile Missing",
                check(
                    cross_apply.profiles_overwritten == 1
                        && cross_apply.missing_credential_profiles.len() == 1,
                    format!("{cross_apply:?}"),
                ),
            ));
            let after_evict = requests
                .list_typed(
                    Location::objects(&pid, &bucket, ""),
                    None,
                    true,
                    crate::listing::Sort::default(),
                )
                .await;
            steps.push((
                "warm S3 client cache evicted immediately after Missing overwrite",
                check(
                    after_evict
                        .as_ref()
                        .err()
                        .is_some_and(|e| e.kind == BackendErrorKind::MissingCredentials),
                    format!("{after_evict:?}"),
                ),
            ));

            let _ = requests.delete_profile(pid).await;
        });
        drop(backend);
    }

    let _ = std::fs::remove_dir_all(src_config);
    let _ = std::fs::remove_dir_all(dst_config);
    let _ = std::fs::remove_dir_all(sync_dir);

    for (step, result) in &steps {
        println!("{step}: {}", if result.is_ok() { "ok" } else { "FAILED" });
    }
    let failed: Vec<_> = steps.iter().filter(|(_, r)| r.is_err()).collect();
    assert!(failed.is_empty(), "{failed:#?}");
}
