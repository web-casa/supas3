use super::listing::{format_system_time, list_local, object_page};
use super::Backend;

mod e2e_storage;
mod e2e_transfers;
use crate::listing::EntryKind;
use crate::location::Location;
use std::time::{Duration, UNIX_EPOCH};
use supas3_core::commands::objects::ListObjectsResult;
use supas3_core::s3::S3Object;

pub(super) fn test_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("supas3-app-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn text_over_the_limit_is_not_saved() {
    let _serial = super::one_backend_at_a_time();
    use crate::object_actions::{ObjectRef, TEXT_LIMIT};
    let dir = test_dir("too-large");
    let backend = Backend::start(dir.clone(), ignore_events()).unwrap();
    let requests = backend.requests().unwrap();
    let object = ObjectRef {
        profile_id: "none".into(),
        bucket: "bucket".into(),
        key: "big.txt".into(),
    };
    let content = "x".repeat(TEXT_LIMIT as usize + 1);
    let saved = futures_lite(requests.save_text(object, content, "\"etag\"".into()));
    assert!(saved.unwrap_err().contains("larger than"));
    drop(backend);
    let _ = std::fs::remove_dir_all(dir);
}

/// Saving a connection where the configuration cannot be written fails
/// with an error the form can show, and nothing is half-saved.
#[cfg(unix)]
#[test]
fn saving_a_connection_into_a_read_only_folder_reports_an_error() {
    let _serial = super::one_backend_at_a_time();
    use std::os::unix::fs::PermissionsExt as _;
    let dir = test_dir("read-only");
    let backend = Backend::start(dir.clone(), ignore_events()).unwrap();
    let requests = backend.requests().unwrap();
    let set_mode = |mode: u32| {
        let mut pending = vec![dir.clone()];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                for entry in std::fs::read_dir(&path).unwrap() {
                    pending.push(entry.unwrap().path());
                }
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
            }
        }
    };
    set_mode(0o555);
    let draft = crate::connection::Draft {
        name: "read-only".into(),
        region: "auto".into(),
        endpoint: "https://storage.example".into(),
        access_key: "key".into(),
        secret_key: "secret".into(),
        ..crate::connection::Draft::new(crate::connection::Service::Generic)
    };
    let saved = futures_lite(requests.save_profile(draft.to_profile(None), false));
    set_mode(0o755);
    assert!(saved.is_err(), "{saved:?}");
    drop(backend);
    // Nothing was kept: the connection is not listed after a restart.
    let reopened = Backend::start(dir.clone(), ignore_events()).unwrap();
    let listed = futures_lite(reopened.requests().unwrap().profiles());
    assert_eq!(listed.map(|profiles| profiles.len()), Ok(0));
    drop(reopened);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_backend_starts_answers_requests_shuts_down_and_can_be_reopened() {
    let _serial = super::one_backend_at_a_time();
    let dir = test_dir("backend");
    let mut backend = Backend::start(dir.clone(), ignore_events()).unwrap();
    let requests = backend.requests().unwrap();

    let profiles = futures_lite(requests.profiles());
    assert_eq!(profiles.map(|profiles| profiles.len()), Ok(0));

    backend.shutdown();
    backend.shutdown();
    assert!(backend.requests().is_none());
    // A handle taken before shutdown answers with an error.
    assert!(futures_lite(requests.profiles()).is_err());
    assert!(futures_lite(requests.list(
        Location::Local(dir.clone()),
        None,
        false,
        crate::listing::Sort::default()
    ))
    .is_err());
    drop(requests);

    // A request made after shutdown is refused rather than left hanging.
    let late = backend.requests();
    assert!(late.is_none());

    // The same directory can be opened again in this process, with its
    // stored data usable.
    let reopened = Backend::start(dir.clone(), ignore_events()).unwrap();
    let again = reopened.requests().unwrap();
    assert_eq!(
        futures_lite(again.profiles()).map(|profiles| profiles.len()),
        Ok(0)
    );
    drop(reopened);
    let _ = std::fs::remove_dir_all(dir);
}

pub(super) fn ignore_events() -> supas3_core::host::EventSink {
    std::sync::Arc::new(|_| {})
}

/// Waits for a request from a plain thread, as the interface thread does.
pub(super) fn futures_lite<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn local_folders_list_folders_first_with_sizes_for_files() {
    let dir = test_dir("local");
    std::fs::create_dir(dir.join("zeta")).unwrap();
    std::fs::write(dir.join("alpha.txt"), b"12345").unwrap();
    std::fs::write(dir.join("Beta.txt"), b"").unwrap();

    let page = list_local(&dir).unwrap();
    let rows: Vec<_> = page
        .entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.kind, entry.size))
        .collect();
    assert_eq!(
        rows,
        [
            ("zeta", EntryKind::Folder, None),
            ("alpha.txt", EntryKind::File, Some(5)),
            ("Beta.txt", EntryKind::File, Some(0)),
        ]
    );
    assert!(page.next_token.is_none());
    assert!(list_local(&dir.join("missing")).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_backend_lists_a_local_folder_through_a_request() {
    let _serial = super::one_backend_at_a_time();
    let dir = test_dir("request");
    let data = test_dir("request-data");
    std::fs::write(data.join("file.txt"), b"x").unwrap();
    let backend = Backend::start(dir.clone(), ignore_events()).unwrap();
    let requests = backend.requests().unwrap();

    let page = futures_lite(requests.list(
        Location::Local(data.clone()),
        None,
        false,
        crate::listing::Sort::default(),
    ))
    .unwrap();

    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].name, "file.txt");
    drop(backend);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(data);
}

pub(super) async fn futures_join<T>(
    futures: impl Iterator<Item = impl std::future::Future<Output = T>>,
) -> Vec<T> {
    let mut out = Vec::new();
    for future in futures {
        out.push(future.await);
    }
    out
}

#[test]
fn object_rows_are_named_relative_to_the_prefix() {
    let object = |key: &str, size: i64| S3Object {
        key: key.into(),
        last_modified: Some("2026-10-12T08:30:15Z".into()),
        size,
        storage_class: None,
    };
    let listed = ListObjectsResult {
        objects: vec![object("docs/", 0), object("docs/读我.txt", 12)],
        common_prefixes: vec!["docs/图片/".into()],
        next_continuation_token: Some("token".into()),
        is_truncated: true,
        prefix: "docs/".into(),
        bucket_region: None,
    };

    let page = object_page("docs/", listed);

    let rows: Vec<_> = page
        .entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.kind, entry.size))
        .collect();
    assert_eq!(
        rows,
        [
            ("图片", EntryKind::Folder, None),
            ("读我.txt", EntryKind::File, Some(12)),
        ]
    );
    assert_eq!(page.next_token.as_deref(), Some("token"));
    assert_eq!(page.entries[0].prefix.as_deref(), Some("docs/图片/"));
    assert_eq!(page.entries[1].prefix, None);
}

#[test]
fn folders_with_empty_names_keep_their_exact_prefix() {
    // The key `a//file` puts a folder named "" under `a/`.
    let listed = ListObjectsResult {
        objects: vec![],
        common_prefixes: vec!["a//".into(), "a/b/".into()],
        next_continuation_token: None,
        is_truncated: false,
        prefix: "a/".into(),
        bucket_region: None,
    };
    let page = object_page("a/", listed);
    let rows: Vec<_> = page
        .entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.prefix.as_deref()))
        .collect();
    assert_eq!(rows, [("/", Some("a//")), ("b", Some("a/b/"))]);
}

#[test]
fn a_token_on_a_complete_listing_is_not_followed() {
    let listed = ListObjectsResult {
        objects: vec![],
        common_prefixes: vec![],
        next_continuation_token: Some("stale".into()),
        is_truncated: false,
        prefix: String::new(),
        bucket_region: None,
    };
    assert!(object_page("", listed).next_token.is_none());
}

#[test]
fn file_times_are_formatted_as_utc_timestamps() {
    assert_eq!(format_system_time(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    assert_eq!(
        format_system_time(UNIX_EPOCH + Duration::from_secs(1_791_793_815)),
        "2026-10-12T08:30:15Z"
    );
    assert_eq!(
        format_system_time(UNIX_EPOCH + Duration::from_secs(951_782_400)),
        "2000-02-29T00:00:00Z"
    );
}
