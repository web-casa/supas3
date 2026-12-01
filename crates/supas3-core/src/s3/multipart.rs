use crate::error::{AppError, Result};
use aws_sdk_s3::Client;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

type ActiveUploadKey = (String, String, String, String);
type CreatingUploadKey = (String, String, String);

#[derive(Debug, Default)]
struct RegistryInner {
    active: HashMap<ActiveUploadKey, (Option<String>, usize)>,
    creating: HashMap<CreatingUploadKey, usize>,
}

/// Tracks in-flight multipart uploads and in-progress `CreateMultipartUpload`
/// calls so neither retry cleanup nor the MPU Manager can accidentally abort
/// uploads owned by active tasks.
///
/// Both `active` and `creating` live under a single lock so snapshots and
/// create-to-active handoffs are strictly atomic (eliminating any window where
/// a newly created upload disappears from `creating` before appearing in `active`).
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ActiveUploadRegistry {
    inner: RwLock<RegistryInner>,
}

/// Snapshot of all multipart uploads currently owned by this application instance
/// for one `(profile_id, bucket)`.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct OwnedUploadsSnapshot {
    pub active_ids: HashMap<String, Option<String>>,
    pub paused_resumable: HashMap<String, String>,
    pub creating_keys: HashSet<String>,
}

impl OwnedUploadsSnapshot {
    pub fn is_protected(&self, key: &str, upload_id: &str) -> bool {
        self.active_ids.contains_key(upload_id)
            || self.paused_resumable.contains_key(upload_id)
            || self.creating_keys.contains(key)
    }
}

/// RAII placeholder held while `CreateMultipartUpload` is in flight so a
/// concurrent `ListMultipartUploads` + batch abort cannot race between
/// server-side creation and `ActiveUploadHandle` registration.
#[doc(hidden)]
pub struct PendingCreateGuard {
    registry: Arc<ActiveUploadRegistry>,
    key: Option<CreatingUploadKey>,
}

impl PendingCreateGuard {
    /// Atomically transitions this pending creation into an active upload handle
    /// under a single write lock so there is zero window where neither `creating`
    /// nor `active` protects the upload.
    pub fn activate(mut self, upload_id: String, job_id: Option<String>) -> ActiveUploadHandle {
        let Some((profile_id, bucket, key)) = self.key.take() else {
            unreachable!("PendingCreateGuard::activate consumes an active guard");
        };
        let active_key = (profile_id.clone(), bucket.clone(), key.clone(), upload_id);
        let creating_key = (profile_id, bucket, key);
        {
            let mut inner = self
                .registry
                .inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = inner
                .active
                .entry(active_key.clone())
                .or_insert((job_id, 0));
            entry.1 = entry.1.saturating_add(1);
            if let Some(count) = inner.creating.get_mut(&creating_key) {
                if *count <= 1 {
                    inner.creating.remove(&creating_key);
                } else {
                    *count -= 1;
                }
            }
        }
        ActiveUploadHandle {
            registry: Arc::clone(&self.registry),
            key: Some(active_key),
        }
    }
}

impl Drop for PendingCreateGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut inner = self
                .registry
                .inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(count) = inner.creating.get_mut(&key) {
                if *count <= 1 {
                    inner.creating.remove(&key);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

/// RAII registration of an active multipart `upload_id` inside [`ActiveUploadRegistry`].
#[doc(hidden)]
pub struct ActiveUploadHandle {
    registry: Arc<ActiveUploadRegistry>,
    key: Option<ActiveUploadKey>,
}

impl Drop for ActiveUploadHandle {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut inner = self
                .registry
                .inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((_, count)) = inner.active.get_mut(&key) {
                if *count <= 1 {
                    inner.active.remove(&key);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

impl ActiveUploadRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `(profile_id, bucket, key)` as currently creating a multipart upload.
    pub fn begin_create(
        self: &Arc<Self>,
        profile_id: &str,
        bucket: &str,
        key: &str,
    ) -> PendingCreateGuard {
        let entry_key = (profile_id.to_string(), bucket.to_string(), key.to_string());
        {
            let mut inner = self
                .inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *inner.creating.entry(entry_key.clone()).or_insert(0) += 1;
        }
        PendingCreateGuard {
            registry: Arc::clone(self),
            key: Some(entry_key),
        }
    }

    /// Registers an active `upload_id` until the returned handle drops.
    pub fn register_active(
        self: &Arc<Self>,
        profile_id: &str,
        bucket: &str,
        key: &str,
        upload_id: &str,
        job_id: Option<String>,
    ) -> ActiveUploadHandle {
        let entry_key = (
            profile_id.to_string(),
            bucket.to_string(),
            key.to_string(),
            upload_id.to_string(),
        );
        {
            let mut inner = self
                .inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = inner.active.entry(entry_key.clone()).or_insert((job_id, 0));
            entry.1 = entry.1.saturating_add(1);
        }
        ActiveUploadHandle {
            registry: Arc::clone(self),
            key: Some(entry_key),
        }
    }

    /// Live single-lock ownership check performed immediately before sending
    /// `AbortMultipartUpload` so uploads started after a listing snapshot are
    /// never aborted.
    pub fn is_active_or_creating(
        &self,
        profile_id: &str,
        bucket: &str,
        key: &str,
        upload_id: &str,
    ) -> bool {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .creating
            .contains_key(&(profile_id.to_string(), bucket.to_string(), key.to_string()))
            || inner.active.contains_key(&(
                profile_id.to_string(),
                bucket.to_string(),
                key.to_string(),
                upload_id.to_string(),
            ))
    }

    /// Atomically snapshots active upload IDs and creating keys for `(profile_id, bucket)`.
    pub fn snapshot_for_bucket(
        &self,
        profile_id: &str,
        bucket: &str,
    ) -> (HashMap<String, Option<String>>, HashSet<String>) {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let active_ids = inner
            .active
            .iter()
            .filter(|((p, b, _, _), _)| p == profile_id && b == bucket)
            .map(|((_, _, _, uid), (job_id, _))| (uid.clone(), job_id.clone()))
            .collect();
        let creating_keys = inner
            .creating
            .keys()
            .filter(|(p, b, _)| p == profile_id && b == bucket)
            .map(|(_, _, k)| k.clone())
            .collect();
        (active_ids, creating_keys)
    }
}

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const MIN_PART_SIZE: u64 = 5 * MIB;
const SMALL_PART_SIZE: u64 = 8 * MIB;
const MEDIUM_PART_SIZE: u64 = 16 * MIB;
const LARGE_PART_SIZE: u64 = 32 * MIB;
const MAX_PART_SIZE: u64 = 5 * GIB;
const MAX_PARTS: u64 = 10_000;
const MAX_OBJECT_SIZE: u64 = 50_000_000_000_000;

/// Files at or above 32 MiB use concurrent multipart upload so uploads saturate
/// high-latency links and can pause/resume in bounded chunks.
pub const MULTIPART_UPLOAD_THRESHOLD: u64 = 32 * MIB;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MultipartPart {
    pub number: i32,
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MultipartPlan {
    pub part_size: u64,
    pub parts: Vec<MultipartPart>,
}

fn target_part_size(object_size: u64) -> u64 {
    if object_size < 512 * MIB {
        SMALL_PART_SIZE
    } else if object_size < 4 * GIB {
        MEDIUM_PART_SIZE
    } else {
        LARGE_PART_SIZE
    }
}

pub fn plan_multipart_upload(object_size: u64) -> Result<MultipartPlan> {
    if object_size == 0 {
        return Err(AppError::ConfigError(
            "Cannot create a multipart upload for an empty object".to_string(),
        ));
    }
    if object_size > MAX_OBJECT_SIZE {
        return Err(AppError::ConfigError(format!(
            "Object size {object_size} bytes exceeds the S3 multipart object limit of {MAX_OBJECT_SIZE} bytes"
        )));
    }

    let minimum_for_part_limit = object_size.div_ceil(MAX_PARTS);
    let part_size = round_up_to_mib(target_part_size(object_size).max(minimum_for_part_limit));
    if !(MIN_PART_SIZE..=MAX_PART_SIZE).contains(&part_size) {
        return Err(AppError::ConfigError(format!(
            "No valid S3 multipart part size is available for an object of {object_size} bytes"
        )));
    }

    let part_count = object_size.div_ceil(part_size);
    if part_count > MAX_PARTS {
        return Err(AppError::ConfigError(format!(
            "Multipart upload would require {part_count} parts, exceeding the S3 limit of {MAX_PARTS}"
        )));
    }

    let mut parts = Vec::with_capacity(part_count as usize);
    for index in 0..part_count {
        let offset = index * part_size;
        parts.push(MultipartPart {
            number: (index + 1) as i32,
            offset,
            length: (object_size - offset).min(part_size),
        });
    }

    Ok(MultipartPlan { part_size, parts })
}

fn round_up_to_mib(value: u64) -> u64 {
    value.div_ceil(MIB) * MIB
}

/// Owns an in-progress multipart upload. Explicit error paths await abort;
/// cancellation and task panics still trigger a best-effort asynchronous abort.
pub struct MultipartUploadGuard {
    client: Client,
    bucket: String,
    key: String,
    upload_id: Option<String>,
    registration: Option<ActiveUploadHandle>,
}

impl MultipartUploadGuard {
    pub fn new(client: Client, bucket: &str, key: &str, upload_id: String) -> Self {
        Self {
            client,
            bucket: bucket.to_string(),
            key: key.to_string(),
            upload_id: Some(upload_id),
            registration: None,
        }
    }

    /// Creates a guard that also keeps `upload_id` registered in `registry`
    /// while active (automatically unregistered on `disarm`, `abort`, or `Drop`).
    pub(crate) fn with_tracking(
        client: Client,
        bucket: &str,
        key: &str,
        upload_id: String,
        registry: &Arc<ActiveUploadRegistry>,
        profile_id: &str,
        job_id: Option<String>,
    ) -> Self {
        let registration = registry.register_active(profile_id, bucket, key, &upload_id, job_id);
        Self {
            client,
            bucket: bucket.to_string(),
            key: key.to_string(),
            upload_id: Some(upload_id),
            registration: Some(registration),
        }
    }

    pub fn upload_id(&self) -> &str {
        self.upload_id
            .as_deref()
            .expect("multipart upload guard must be armed")
    }

    pub fn is_armed(&self) -> bool {
        self.upload_id.is_some()
    }

    pub fn disarm(&mut self) {
        self.upload_id = None;
        self.registration = None;
    }

    pub async fn abort(&mut self) -> Result<()> {
        let Some(upload_id) = self.upload_id.clone() else {
            self.registration = None;
            return Ok(());
        };

        let response = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            self.client
                .abort_multipart_upload()
                .bucket(&self.bucket)
                .key(&self.key)
                .upload_id(&upload_id)
                .send(),
        )
        .await
        .map_err(|_| {
            AppError::S3Error(format!(
                "Aborting multipart upload {upload_id} timed out after 60 seconds"
            ))
        })?;

        match response {
            Ok(_) => {
                self.upload_id = None;
                self.registration = None;
                Ok(())
            }
            Err(error) => {
                use aws_sdk_s3::error::ProvideErrorMetadata as _;
                let status = error.raw_response().map(|raw| raw.status().as_u16());
                if error.code() == Some("NoSuchUpload") || status == Some(404) {
                    self.upload_id = None;
                    self.registration = None;
                    return Ok(());
                }
                // Retain `self.upload_id` so the caller can retry or Drop can
                // issue a best-effort background cleanup.
                Err(AppError::S3Error(format!(
                    "Failed to abort multipart upload {upload_id} for s3://{}/{}: {}",
                    self.bucket,
                    self.key,
                    aws_sdk_s3::error::DisplayErrorContext(&error)
                )))
            }
        }
    }
}

impl Drop for MultipartUploadGuard {
    fn drop(&mut self) {
        self.registration = None;
        let Some(upload_id) = self.upload_id.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            log::error!(
                "Could not schedule abort for multipart upload {} because no Tokio runtime is available",
                upload_id
            );
            return;
        };

        let client = self.client.clone();
        let bucket = self.bucket.clone();
        let key = self.key.clone();
        runtime.spawn(async move {
            let mut guard = MultipartUploadGuard::new(client, &bucket, &key, upload_id.clone());
            if let Err(error) = guard.abort().await {
                log::error!(
                    "Best-effort abort failed for multipart upload {} at s3://{}/{}: {}",
                    upload_id,
                    bucket,
                    key,
                    error
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        plan_multipart_upload, GIB, LARGE_PART_SIZE, MAX_OBJECT_SIZE, MAX_PARTS, MAX_PART_SIZE,
        MEDIUM_PART_SIZE, MIB, MIN_PART_SIZE, MULTIPART_UPLOAD_THRESHOLD, SMALL_PART_SIZE,
    };

    #[tokio::test]
    async fn abort_returns_when_the_provider_never_responds() {
        let (endpoint, received, server) = crate::commands::test_s3::stalled_endpoint("").await;
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "TEST",
                "test-secret",
                None,
                None,
                "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .build();
        let mut guard = super::MultipartUploadGuard::new(
            aws_sdk_s3::Client::from_conf(config),
            "bucket",
            "file",
            "upload".into(),
        );
        let task = tokio::spawn(async move {
            let err = guard.abort().await.unwrap_err();
            let still_armed = guard.is_armed();
            guard.disarm();
            (err, still_armed)
        });
        received.await.unwrap();
        tokio::time::pause();
        let (error, still_armed) = task.await.unwrap();
        tokio::time::resume();
        server.abort();
        assert!(error.to_string().contains("timed out"));
        assert!(
            still_armed,
            "failed abort must retain upload_id so callers or Drop can retry"
        );
    }

    #[test]
    fn plans_normal_large_uploads_with_contiguous_parts() {
        let size = 14_700_000_000;
        let plan = plan_multipart_upload(size).unwrap();

        assert_eq!(plan.part_size, LARGE_PART_SIZE);
        assert!(plan.parts.len() > 1);
        assert!(plan.parts.len() <= MAX_PARTS as usize);
        assert_eq!(plan.parts.first().unwrap().offset, 0);
        assert_eq!(plan.parts.last().unwrap().number, plan.parts.len() as i32);
        assert_eq!(plan.parts.iter().map(|part| part.length).sum::<u64>(), size);

        for pair in plan.parts.windows(2) {
            assert_eq!(pair[0].offset + pair[0].length, pair[1].offset);
            assert!(pair[0].length >= MIN_PART_SIZE);
        }
    }

    #[test]
    fn adapts_part_size_across_file_size_tiers() {
        assert_eq!(MULTIPART_UPLOAD_THRESHOLD, 32 * MIB);
        let p32 = plan_multipart_upload(32 * MIB).unwrap();
        assert_eq!(p32.part_size, SMALL_PART_SIZE);
        assert_eq!(p32.parts.len(), 4);

        let p100 = plan_multipart_upload(100 * MIB).unwrap();
        assert_eq!(p100.part_size, SMALL_PART_SIZE);
        assert_eq!(p100.parts.len(), 13);

        let p1g = plan_multipart_upload(GIB).unwrap();
        assert_eq!(p1g.part_size, MEDIUM_PART_SIZE);
        assert_eq!(p1g.parts.len(), 64);

        let p10g = plan_multipart_upload(10 * GIB).unwrap();
        assert_eq!(p10g.part_size, LARGE_PART_SIZE);
        assert_eq!(p10g.parts.len(), 320);
    }

    #[test]
    fn increases_part_size_without_exceeding_s3_limits() {
        let plan = plan_multipart_upload(MAX_OBJECT_SIZE).unwrap();

        assert!(plan.part_size <= MAX_PART_SIZE);
        assert!(plan.parts.len() <= MAX_PARTS as usize);
        assert_eq!(
            plan.parts.iter().map(|part| part.length).sum::<u64>(),
            MAX_OBJECT_SIZE
        );
    }

    #[test]
    fn rejects_empty_and_oversized_objects() {
        assert!(plan_multipart_upload(0).is_err());
        assert!(plan_multipart_upload(MAX_OBJECT_SIZE + 1).is_err());
    }

    #[test]
    fn active_upload_registry_atomic_handoff_and_refcount() {
        let reg = std::sync::Arc::new(super::ActiveUploadRegistry::new());
        let pending = reg.begin_create("p1", "b1", "k1");
        assert!(reg.is_active_or_creating("p1", "b1", "k1", "u1"));
        let h1 = pending.activate("u1".into(), Some("job-1".into()));
        let (active, creating) = reg.snapshot_for_bucket("p1", "b1");
        assert!(creating.is_empty());
        assert_eq!(active.get("u1").cloned(), Some(Some("job-1".into())));

        // Duplicate registration must reference-count rather than prematurely unregister.
        let h2 = reg.register_active("p1", "b1", "k1", "u1", Some("job-1".into()));
        drop(h1);
        assert!(reg.is_active_or_creating("p1", "b1", "k1", "u1"));
        drop(h2);
        assert!(!reg.is_active_or_creating("p1", "b1", "k1", "u1"));
    }
}
