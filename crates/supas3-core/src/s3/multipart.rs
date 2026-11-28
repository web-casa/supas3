use crate::error::{AppError, Result};
use aws_sdk_s3::Client;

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
}

impl MultipartUploadGuard {
    pub fn new(client: Client, bucket: &str, key: &str, upload_id: String) -> Self {
        Self {
            client,
            bucket: bucket.to_string(),
            key: key.to_string(),
            upload_id: Some(upload_id),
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
    }

    pub async fn abort(&mut self) -> Result<()> {
        let Some(upload_id) = self.upload_id.clone() else {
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
                Ok(())
            }
            Err(error) => {
                use aws_sdk_s3::error::ProvideErrorMetadata as _;
                let status = error.raw_response().map(|raw| raw.status().as_u16());
                if error.code() == Some("NoSuchUpload") || status == Some(404) {
                    self.upload_id = None;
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
}
