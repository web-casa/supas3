//! Local-to-S3 sync primitives. Only an explicitly accepted preview can create sync jobs.
use crate::commands::operations::{
    classify_acl_error, encode_object_tags, s3_error_message, CopyAclHeaders,
};
use crate::error::{AppError, Result};
use aws_sdk_s3::{operation::head_object::HeadObjectOutput, Client};
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub const MAX_FILES: usize = 10_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSource {
    pub profile_identity: String,
    #[serde(skip)]
    pub current_session: bool,
    pub root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_identity: Option<crate::fsutil::FolderIdentity>,
    pub relative: PathBuf,
    pub sha256: String,
    pub size: u64,
    pub expected_etag: Option<String>,
}

#[derive(Clone)]
pub struct LocalFile {
    pub source: SyncSource,
    pub key: String,
    pub md5: String,
}

fn io_error(error: impl std::fmt::Display) -> AppError {
    AppError::IoError(error.to_string())
}

// Capability-relative opens cannot escape the selected root, even if a parent is replaced
// with a symlink after enumeration. Non-regular files and symlinks are rejected up front.
fn open_source(root: &Dir, relative: &Path) -> Result<cap_std::fs::File> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(io_error("Invalid relative sync path"));
    }
    let metadata = root.symlink_metadata(relative).map_err(io_error)?;
    if !metadata.is_file() || metadata.is_symlink() {
        return Err(io_error("Sync accepts regular files only"));
    }
    let file = root.open(relative).map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(io_error("Sync source is not a regular file"));
    }
    Ok(file)
}

fn hash_file(
    mut file: cap_std::fs::File,
    mut output: Option<&mut dyn Write>,
    deadline: Instant,
) -> Result<(u64, String, String)> {
    let mut sha = Sha256::new();
    let mut md5 = md5::Md5::new();
    let mut bytes = 0;
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        if Instant::now() > deadline {
            return Err(io_error(
                "Local sync scan timed out. Choose a smaller folder.",
            ));
        }
        let read = file.read(&mut buffer).map_err(io_error)?;
        if read == 0 {
            break;
        }
        sha.update(&buffer[..read]);
        md5.update(&buffer[..read]);
        bytes += read as u64;
        if let Some(target) = output.as_deref_mut() {
            target.write_all(&buffer[..read]).map_err(io_error)?;
        }
    }
    Ok((
        bytes,
        format!("{:x}", sha.finalize()),
        format!("{:x}", md5.finalize()),
    ))
}

pub fn scan(root: &Path, prefix: &str) -> Result<Vec<LocalFile>> {
    scan_verified(root, prefix, None)
}

/// Scans `root` strictly from an opened, no-follow directory handle. When
/// `expected_identity` is supplied, the opened handle's [`FolderIdentity`]
/// must match before any entries are read; otherwise the scan fails closed so
/// a replaced directory can never be uploaded under an older approval.
pub fn scan_verified(
    root: &Path,
    prefix: &str,
    expected_identity: Option<crate::fsutil::FolderIdentity>,
) -> Result<Vec<LocalFile>> {
    const MAX_DEPTH: usize = 256;

    let (canonical_root, dir_file, actual_identity) =
        crate::fsutil::open_verified_folder(root).map_err(io_error)?;
    if let Some(expected) = expected_identity {
        if actual_identity != expected {
            return Err(AppError::ConfigError(
                "The local folder was replaced or moved since this job was approved. Edit the job to review and re-approve it."
                    .into(),
            ));
        }
    }
    let root_dir = Dir::from_std_file(dir_file);
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut files = Vec::new();
    let mut pending_dirs = vec![PathBuf::new()];

    while let Some(rel_dir) = pending_dirs.pop() {
        if Instant::now() > deadline {
            return Err(io_error("Local scan timed out"));
        }
        if rel_dir.components().count() > MAX_DEPTH {
            return Err(io_error("Folder nesting exceeds maximum supported depth"));
        }
        let dir_handle =
            crate::fsutil::open_subdir_nofollow(&root_dir, &rel_dir).map_err(io_error)?;
        let entries = dir_handle.entries().map_err(io_error)?;
        for entry in entries {
            if Instant::now() > deadline {
                return Err(io_error("Local scan timed out"));
            }
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(crate::transfer::download::is_temp_name)
            {
                continue;
            }
            let relative = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel_dir.join(&name)
            };
            let meta = dir_handle.symlink_metadata(&name).map_err(io_error)?;
            if meta.is_symlink() {
                return Err(io_error(
                    "The folder contains a symbolic link. Select a folder without links.",
                ));
            }
            if meta.is_dir() {
                pending_dirs.push(relative);
                continue;
            }
            if !meta.is_file() {
                return Err(io_error("The folder contains a non-regular file"));
            }
            if files.len() >= MAX_FILES {
                return Err(io_error(
                    "Sync is limited to 10,000 files. Choose a smaller folder.",
                ));
            }
            let parts = relative
                .components()
                .map(|p| {
                    p.as_os_str()
                        .to_str()
                        .ok_or_else(|| io_error("Sync filenames must be valid Unicode"))
                })
                .collect::<Result<Vec<_>>>()?;
            let key = format!("{prefix}{}", parts.join("/"));
            if key.len() > 1024 {
                return Err(io_error("A destination key exceeds S3's 1,024-byte limit"));
            }
            let (size, sha256, md5) =
                hash_file(open_source(&root_dir, &relative)?, None, deadline)?;
            files.push(LocalFile {
                source: SyncSource {
                    profile_identity: String::new(),
                    current_session: true,
                    root: canonical_root.clone(),
                    folder_identity: Some(actual_identity),
                    relative,
                    sha256,
                    size,
                    expected_etag: None,
                },
                key,
                md5,
            });
        }
    }
    files.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(files)
}

/// Freeze exactly the bytes approved in the preview. The temporary file stays alive for
/// the whole upload, including retries, and is removed on completion or cancellation.
pub fn snapshot(source: &SyncSource) -> Result<super::staging::StagingFile> {
    snapshot_in(source, None)
}

/// Freeze exactly the bytes approved in the preview inside `staging_dir` (or
/// the system temp dir when `None`), pre-checking free disk space before writing.
pub fn snapshot_in(
    source: &SyncSource,
    staging_dir: Option<&Path>,
) -> Result<super::staging::StagingFile> {
    let (_canonical, dir_file, actual_identity) =
        crate::fsutil::open_verified_folder(&source.root).map_err(io_error)?;
    if let Some(expected) = source.folder_identity {
        if actual_identity != expected {
            return Err(io_error(
                "The local folder was replaced since preview. Preview the folder again before syncing.",
            ));
        }
    }
    let root = Dir::from_std_file(dir_file);
    let mut temp = super::staging::create_staging_file(staging_dir, Some(source.size))?;
    let (size, digest, _) = hash_file(
        open_source(&root, &source.relative)?,
        Some(temp.as_file_mut()),
        Instant::now() + Duration::from_secs(300),
    )?;
    if size != source.size || digest != source.sha256 {
        return Err(io_error(
            "Local file changed since preview. Preview the folder again before syncing.",
        ));
    }
    Ok(temp)
}

pub fn unchanged(file: &LocalFile, head: &HeadObjectOutput) -> bool {
    if head.content_length() != Some(file.source.size as i64) {
        return false;
    }
    // ETags are only used as content hashes for unencrypted/SSE-S3 single-part objects.
    let encryption = head.server_side_encryption().map(|s| s.as_str());
    matches!(encryption, None | Some("AES256"))
        && head.sse_customer_algorithm().is_none()
        && head
            .e_tag()
            .is_some_and(|e| e.trim_matches('"').eq_ignore_ascii_case(&file.md5))
}

pub struct Attributes {
    pub head: HeadObjectOutput,
    pub(crate) acl: Option<CopyAclHeaders>,
    pub tags: Option<String>,
}

fn permission_headers(
    output: &aws_sdk_s3::operation::get_object_acl::GetObjectAclOutput,
    owner_without_id: bool,
) -> Result<Option<CopyAclHeaders>> {
    // MinIO's documented dummy ACL has exactly one anonymous CanonicalUser
    // FULL_CONTROL grant and an empty owner. It carries no per-object grants.
    // Do not relax parsing of any real or additional grant.
    // https://github.com/minio/minio/blob/master/cmd/acl-handlers.go
    let empty_owner = output.owner().is_none_or(|o| {
        o.id().unwrap_or("").is_empty() && o.display_name().unwrap_or("").is_empty()
    });
    let placeholder = output.grants().len() == 1
        && output.grants()[0].permission() == Some(&aws_sdk_s3::types::Permission::FullControl)
        && output.grants()[0].grantee().is_some_and(|g| {
            g.r#type() == &aws_sdk_s3::types::Type::CanonicalUser
                && g.id().unwrap_or("").is_empty()
                && g.display_name().unwrap_or("").is_empty()
                && g.uri().is_none()
                && g.email_address().is_none()
        });
    if empty_owner && placeholder {
        Ok(None)
    } else {
        crate::commands::operations::acl_to_preserve(output, owner_without_id)
    }
}

pub async fn attributes(
    client: &Client,
    bucket: &str,
    key: &str,
    expected: &str,
) -> Result<Attributes> {
    tokio::time::timeout(Duration::from_secs(60), async {
        let head = client
            .head_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| AppError::S3Error(s3_error_message(&e)))?;
        if !head
            .e_tag()
            .is_some_and(|etag| crate::s3::same_etag(etag, expected))
        {
            return Err(io_error(
                "Destination changed since preview. Preview again.",
            ));
        }
        if head.sse_customer_algorithm().is_some() {
            return Err(io_error(
                "Cannot safely sync an object encrypted with a customer-provided key",
            ));
        }
        let acl = match client
            .get_object_acl()
            .bucket(bucket)
            .key(key)
            .set_version_id(head.version_id.clone())
            .send()
            .await
        {
            Ok(a) => permission_headers(
                &a,
                crate::s3::guard::owner_grant_without_id_is_default(client),
            )?,
            Err(e)
                if matches!(
                    classify_acl_error(&s3_error_message(&e)),
                    Some(("unsupported", _))
                ) =>
            {
                None
            }
            Err(e) => {
                return Err(io_error(format!(
                    "Cannot preserve destination permissions: {}",
                    s3_error_message(&e)
                )))
            }
        };
        let tags = match client
            .get_object_tagging()
            .bucket(bucket)
            .key(key)
            .set_version_id(head.version_id.clone())
            .send()
            .await
        {
            Ok(t) => encode_object_tags(t.tag_set()),
            Err(e)
                if matches!(
                    classify_acl_error(&s3_error_message(&e)),
                    Some(("unsupported", _))
                ) =>
            {
                None
            }
            Err(e) => {
                return Err(io_error(format!(
                    "Cannot preserve destination tags: {}",
                    s3_error_message(&e)
                )))
            }
        };
        Ok(Attributes { head, acl, tags })
    })
    .await
    .map_err(|_| io_error("Checking destination attributes timed out"))?
}

/// Whether a write was refused because the service does not take ACL grant
/// headers. AWS says so with its own code when a bucket disables ACLs. OSS
/// answers `NotImplemented` and names the `x-amz-grant-*` header it refused
/// in the response body; a `NotImplemented` about anything else is not this.
/// The write is then repeated without the grants, under the same `If-Match`.
pub(crate) fn rejects_acl_grants<E>(
    error: &aws_sdk_s3::error::SdkError<E, aws_sdk_s3::config::http::HttpResponse>,
) -> bool
where
    E: aws_sdk_s3::error::ProvideErrorMetadata,
{
    let code = error.as_service_error().and_then(|service| service.code());
    let body = error
        .raw_response()
        .and_then(|response| response.body().bytes());
    grants_refused(code, body)
}

fn grants_refused(code: Option<&str>, body: Option<&[u8]>) -> bool {
    match code {
        Some("AccessControlListNotSupported") => true,
        Some("NotImplemented") => body.is_some_and(|body| {
            String::from_utf8_lossy(body)
                .to_ascii_lowercase()
                .contains("x-amz-grant-")
        }),
        _ => false,
    }
}

/// Preserves object-level WORM retention headers only while `retain_until_date`
/// is strictly in the future; S3 rejects `PutObject` / `CopyObject` carrying an
/// already-expired `x-amz-object-lock-retain-until-date` with `400 InvalidArgument`.
pub(crate) fn active_object_lock_retention(
    mode: Option<&aws_sdk_s3::types::ObjectLockMode>,
    retain_until: Option<aws_smithy_types::DateTime>,
) -> (
    Option<aws_sdk_s3::types::ObjectLockMode>,
    Option<aws_smithy_types::DateTime>,
) {
    let Some(until) = retain_until else {
        return (None, None);
    };
    let in_future = std::time::SystemTime::try_from(until)
        .is_ok_and(|target| target > std::time::SystemTime::now());
    if in_future {
        (mode.cloned(), Some(until))
    } else {
        (None, None)
    }
}

// Keep ordinary uploads untouched. Only sync replacements inherit destination attributes.
macro_rules! apply_attributes {
    ($request:expr, $a:expr) => {{
        let a = $a;
        let h = &a.head;
        let (active_lock_mode, active_retain_until) = active_object_lock_retention(
            h.object_lock_mode.as_ref(),
            h.object_lock_retain_until_date,
        );
        let mut request = $request
            .set_content_type(h.content_type.clone())
            .set_cache_control(h.cache_control.clone())
            .set_content_disposition(h.content_disposition.clone())
            .set_content_encoding(h.content_encoding.clone())
            .set_content_language(h.content_language.clone())
            .set_metadata(h.metadata.clone())
            .set_website_redirect_location(h.website_redirect_location.clone())
            .set_storage_class(h.storage_class.clone())
            .set_server_side_encryption(h.server_side_encryption.clone())
            .set_ssekms_key_id(h.ssekms_key_id.clone())
            .set_bucket_key_enabled(h.bucket_key_enabled)
            .set_object_lock_mode(active_lock_mode)
            .set_object_lock_retain_until_date(active_retain_until)
            .set_object_lock_legal_hold_status(h.object_lock_legal_hold_status.clone())
            .set_tagging(a.tags.clone());
        #[allow(deprecated)]
        {
            request = request.set_expires(h.expires);
        }
        if let Some(acl) = &a.acl {
            request = request
                .set_grant_full_control(CopyAclHeaders::joined(&acl.full_control))
                .set_grant_read(CopyAclHeaders::joined(&acl.read))
                .set_grant_read_acp(CopyAclHeaders::joined(&acl.read_acp))
                .set_grant_write_acp(CopyAclHeaders::joined(&acl.write_acp));
        }
        request
    }};
}
pub fn apply_put(
    request: aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder,
    a: &Attributes,
) -> aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder {
    apply_attributes!(request, a)
}

pub fn apply_copy(
    request: aws_sdk_s3::operation::copy_object::builders::CopyObjectFluentBuilder,
    a: &Attributes,
) -> aws_sdk_s3::operation::copy_object::builders::CopyObjectFluentBuilder {
    // Always replace both metadata and tags so restoring an older version never
    // silently copies historical tags onto an untagged current object or over a
    // delete marker (when `a.tags` is None, REPLACE with no `x-amz-tagging`
    // header writes an empty tag set, matching staged PutObject).
    apply_attributes!(request, a)
        .metadata_directive(aws_sdk_s3::types::MetadataDirective::Replace)
        .tagging_directive(aws_sdk_s3::types::TaggingDirective::Replace)
}
pub fn apply_multipart(
    request: aws_sdk_s3::operation::create_multipart_upload::builders::CreateMultipartUploadFluentBuilder,
    a: &Attributes,
) -> aws_sdk_s3::operation::create_multipart_upload::builders::CreateMultipartUploadFluentBuilder {
    apply_attributes!(request, a)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grant_headers_are_dropped_only_when_they_are_what_was_refused() {
        let oss =
            b"<Error><Code>NotImplemented</Code><Header>X-AMZ-GRANT-FULL-CONTROL</Header></Error>";
        let other = b"<Error><Code>NotImplemented</Code><Header>x-amz-tagging</Header></Error>";
        assert!(grants_refused(Some("AccessControlListNotSupported"), None));
        assert!(grants_refused(Some("NotImplemented"), Some(oss)));
        assert!(!grants_refused(Some("NotImplemented"), Some(other)));
        assert!(!grants_refused(Some("NotImplemented"), None));
        assert!(!grants_refused(Some("AccessDenied"), Some(oss)));
        assert!(!grants_refused(None, Some(oss)));
    }
    #[test]
    fn snapshot_write_failure_and_scan_deadline_are_errors() {
        struct FullDisk;
        impl Write for FullDisk {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated full disk"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"hello").unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let error = hash_file(
            open_source(&dir, Path::new("file")).unwrap(),
            Some(&mut FullDisk),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(error.to_string().contains("full disk"));
        assert!(hash_file(
            open_source(&dir, Path::new("file")).unwrap(),
            None,
            Instant::now() - Duration::from_secs(1)
        )
        .is_err());
    }
    #[test]
    fn only_exact_minio_placeholder_acl_is_omitted() {
        use aws_sdk_s3::{
            operation::get_object_acl::GetObjectAclOutput,
            types::{Grant, Grantee, Permission, Type},
        };
        let grant = Grant::builder()
            .permission(Permission::FullControl)
            .grantee(
                Grantee::builder()
                    .r#type(Type::CanonicalUser)
                    .build()
                    .unwrap(),
            )
            .build();
        let placeholder = GetObjectAclOutput::builder().grants(grant.clone()).build();
        assert!(permission_headers(&placeholder, false).unwrap().is_none());
        let additional = GetObjectAclOutput::builder()
            .grants(grant.clone())
            .grants(grant)
            .build();
        assert!(permission_headers(&additional, false).is_err());
        let real = GetObjectAclOutput::builder()
            .grants(
                Grant::builder()
                    .permission(Permission::FullControl)
                    .grantee(
                        Grantee::builder()
                            .r#type(Type::CanonicalUser)
                            .id("owner")
                            .build()
                            .unwrap(),
                    )
                    .build(),
            )
            .build();
        assert!(permission_headers(&real, false).unwrap().is_some());
    }
    #[test]
    fn maps_contents_not_parent_and_snapshots_exact_bytes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/empty"), []).unwrap();
        std::fs::write(root.path().join("hello.txt"), b"hello").unwrap();
        let files = scan(root.path(), "target/").unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].key, "target/hello.txt");
        let snapshot = snapshot(&files[0].source).unwrap();
        assert_eq!(std::fs::read(snapshot.path()).unwrap(), b"hello");
        std::fs::write(root.path().join("hello.txt"), b"other").unwrap();
        assert!(super::snapshot(&files[0].source).is_err());
        assert_eq!(std::fs::read(snapshot.path()).unwrap(), b"hello");
        let snapshot_path = snapshot.path().to_owned();
        drop(snapshot);
        assert!(!snapshot_path.exists());
    }
    #[test]
    fn only_comparable_matching_content_is_unchanged() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"hello").unwrap();
        let file = scan(root.path(), "").unwrap().remove(0);
        let head = HeadObjectOutput::builder()
            .content_length(5)
            .e_tag(format!("\"{}\"", file.md5))
            .build();
        assert!(unchanged(&file, &head));
        let kms = HeadObjectOutput::builder()
            .content_length(5)
            .e_tag(file.md5.clone())
            .server_side_encryption(aws_sdk_s3::types::ServerSideEncryption::AwsKms)
            .build();
        assert!(!unchanged(&file, &kms));
        let multipart = HeadObjectOutput::builder()
            .content_length(5)
            .e_tag(format!("{}-2", file.md5))
            .build();
        assert!(!unchanged(&file, &multipart));
    }

    #[test]
    fn recovered_sync_requires_a_new_preview() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"hello").unwrap();
        let source = scan(root.path(), "").unwrap().remove(0).source;
        assert!(source.current_session);
        let saved = serde_json::to_string(&source).unwrap();
        let restored: SyncSource = serde_json::from_str(&saved).unwrap();
        assert!(!restored.current_session);
        assert_eq!(restored.sha256, source.sha256);
    }

    #[test]
    fn missing_file_and_invalid_key_fail_without_a_snapshot() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"hello").unwrap();
        assert!(scan(root.path(), &"x".repeat(1024)).is_err());
        let source = scan(root.path(), "").unwrap().remove(0).source;
        std::fs::remove_file(root.path().join("file")).unwrap();
        assert!(snapshot(&source).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_paths_escaping_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        assert!(scan(root.path(), "").is_err());
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        assert!(open_source(&dir, Path::new("../secret")).is_err());
        assert!(open_source(&dir, Path::new("escape/secret")).is_err());
    }
}
