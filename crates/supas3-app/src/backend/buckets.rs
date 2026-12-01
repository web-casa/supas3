// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{bucket_region, Requests};
use crate::object_actions::ObjectRef;
use std::sync::{atomic::AtomicBool, Arc};
use supas3_core::commands::bucket_config::{
    BucketConfigRead, BucketEncryptionDto, BucketObjectLockConfigDto, CorsConfigDto,
    ExpectedBucketConfig, LifecycleConfigDto, ObjectLegalHoldDto, ObjectLockRead,
    ObjectRetentionDto, ObjectRetentionUpdate, PublicAccessBlockDto,
};
use supas3_core::commands::multipart::{
    self, AbortMultipartTarget, BatchAbortResult, MultipartPartsSummary, MultipartUploadsPage,
};
use supas3_core::commands::storage_stats::{self, SharedStatsProgress, StorageUsageSummary};
use supas3_core::commands::{bucket_admin, bucket_config, bucket_management};
use supas3_core::credentials::with_profile;

impl Requests {
    /// Creates a bucket in `region`.
    #[cfg(test)]
    pub async fn create_bucket(
        &self,
        profile_id: String,
        name: String,
        region: String,
    ) -> Result<(), String> {
        self.create_bucket_with_options(profile_id, name, region, false)
            .await
    }

    /// Creates a bucket in `region`, optionally enabling S3 Object Lock (WORM)
    /// irreversibly at bucket creation time.
    pub async fn create_bucket_with_options(
        &self,
        profile_id: String,
        name: String,
        region: String,
        object_lock_enabled: bool,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                bucket_management::create_bucket(
                    name,
                    region,
                    object_lock_enabled,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Deletes an empty bucket. `confirmation` is the name as the user
    /// typed it.
    pub async fn delete_bucket(
        &self,
        profile_id: String,
        name: String,
        confirmation: String,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &name).await;
            let result = with_profile(
                profile_id.clone(),
                bucket_management::delete_bucket(
                    name.clone(),
                    Some(region),
                    confirmation,
                    profile_id.clone(),
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string());
            if result.is_ok() {
                core.s3()
                    .write()
                    .await
                    .forget_bucket_region(&profile_id, &name);
            }
            result
        })
        .await
    }

    /// Whether a bucket keeps versions of its objects.
    pub async fn bucket_versioning(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<bucket_admin::Versioning, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_admin::bucket_versioning(
                    bucket,
                    Some(region),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Turns a bucket's versioning on, or pauses it.
    pub async fn set_bucket_versioning(
        &self,
        profile_id: String,
        bucket: String,
        enabled: bool,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_admin::set_bucket_versioning(
                    bucket,
                    Some(region),
                    enabled,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// A bucket's policy, or `None` when it has none.
    pub async fn bucket_policy(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<Option<String>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_management::get_bucket_policy(
                    bucket,
                    Some(region),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Replaces a bucket's policy, or removes it with `None`, only while
    /// it is still `expected`.
    pub async fn put_bucket_policy(
        &self,
        profile_id: String,
        bucket: String,
        policy: Option<String>,
        expected: Option<String>,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_management::put_bucket_policy(
                    bucket,
                    Some(region),
                    policy,
                    expected,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads a bucket's CORS configuration with raw-XML lossless verification.
    pub async fn bucket_cors(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<BucketConfigRead<CorsConfigDto>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::get_bucket_cors(
                    bucket,
                    Some(region),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Saves or deletes a bucket's CORS configuration after live re-verification.
    pub async fn put_bucket_cors(
        &self,
        profile_id: String,
        bucket: String,
        config_json: Option<String>,
        expected: ExpectedBucketConfig,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::put_bucket_cors(
                    bucket,
                    Some(region),
                    config_json,
                    expected,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads a bucket's Lifecycle configuration with raw-XML lossless verification.
    pub async fn bucket_lifecycle(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<BucketConfigRead<LifecycleConfigDto>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::get_bucket_lifecycle(
                    bucket,
                    Some(region),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Saves or deletes a bucket's Lifecycle configuration after live re-verification.
    pub async fn put_bucket_lifecycle(
        &self,
        profile_id: String,
        bucket: String,
        config_json: Option<String>,
        expected: ExpectedBucketConfig,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::put_bucket_lifecycle(
                    bucket,
                    Some(region),
                    config_json,
                    expected,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Lists incomplete multipart uploads in a bucket with bounded pagination,
    /// URL decoding, and active/paused ownership tagging.
    pub async fn list_multipart_uploads(
        &self,
        profile_id: String,
        bucket: String,
        prefix: Option<String>,
        key_marker: Option<String>,
        upload_id_marker: Option<String>,
        max_pages: Option<u32>,
    ) -> Result<MultipartUploadsPage, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                multipart::list_multipart_uploads(
                    bucket,
                    Some(region),
                    prefix,
                    key_marker,
                    upload_id_marker,
                    max_pages,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Inspects uploaded parts and bytes for one incomplete multipart upload.
    pub async fn inspect_multipart_upload_parts(
        &self,
        profile_id: String,
        bucket: String,
        key: String,
        upload_id: String,
    ) -> Result<MultipartPartsSummary, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                multipart::inspect_multipart_upload_parts(
                    bucket,
                    Some(region),
                    key,
                    upload_id,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Aborts selected orphan incomplete multipart uploads (refusing active and
    /// paused resumable transfers).
    pub async fn abort_multipart_uploads(
        &self,
        profile_id: String,
        bucket: String,
        targets: Vec<AbortMultipartTarget>,
    ) -> Result<BatchAbortResult, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                multipart::abort_multipart_uploads(
                    bucket,
                    Some(region),
                    targets,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Runs a cancellable O(1)-memory storage usage scan over a bucket or prefix.
    pub async fn analyze_prefix_storage_cancellable(
        &self,
        profile_id: String,
        bucket: String,
        prefix: Option<String>,
        max_pages: Option<u32>,
        cancel: Arc<AtomicBool>,
        progress_slot: Option<SharedStatsProgress>,
    ) -> Result<StorageUsageSummary, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                storage_stats::analyze_prefix_storage_cancellable(
                    bucket,
                    Some(region),
                    prefix,
                    max_pages,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                    cancel,
                    progress_slot,
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads a bucket's default server-side encryption configuration.
    pub async fn bucket_encryption(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<BucketConfigRead<BucketEncryptionDto>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::get_bucket_encryption(
                    bucket,
                    Some(region),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Saves or removes (`None`) a bucket's default server-side encryption.
    pub async fn put_bucket_encryption(
        &self,
        profile_id: String,
        bucket: String,
        config: Option<BucketEncryptionDto>,
        expected: ExpectedBucketConfig,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::put_bucket_encryption(
                    bucket,
                    Some(region),
                    config,
                    expected,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads a bucket's Public Access Block configuration.
    pub async fn public_access_block(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<BucketConfigRead<PublicAccessBlockDto>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::get_public_access_block(
                    bucket,
                    Some(region),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Saves or removes (`None`) a bucket's Public Access Block configuration.
    pub async fn put_public_access_block(
        &self,
        profile_id: String,
        bucket: String,
        config: Option<PublicAccessBlockDto>,
        expected: ExpectedBucketConfig,
        confirm_relaxation: bool,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::put_public_access_block(
                    bucket,
                    Some(region),
                    config,
                    expected,
                    confirm_relaxation,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads a bucket's Object Lock configuration.
    pub async fn bucket_object_lock(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<BucketConfigRead<BucketObjectLockConfigDto>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::get_object_lock_configuration(
                    bucket,
                    Some(region),
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Saves a bucket's Object Lock configuration with irreversible & relaxation guards.
    pub async fn put_bucket_object_lock(
        &self,
        profile_id: String,
        bucket: String,
        config: BucketObjectLockConfigDto,
        expected: ExpectedBucketConfig,
        confirm_irreversible: bool,
        confirm_relaxation: bool,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                bucket_config::put_object_lock_configuration(
                    bucket,
                    Some(region),
                    config,
                    expected,
                    confirm_irreversible,
                    confirm_relaxation,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads an object version's WORM retention (`?retention`).
    pub async fn object_retention(
        &self,
        object: ObjectRef,
        version_id: Option<String>,
        expected_etag: Option<String>,
    ) -> Result<ObjectLockRead<ObjectRetentionDto>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &object.profile_id, &object.bucket).await;
            with_profile(
                object.profile_id.clone(),
                bucket_config::get_object_retention(
                    object.bucket,
                    Some(region),
                    object.key,
                    version_id,
                    expected_etag,
                    object.profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Updates or clears an object version's WORM retention (`?retention`).
    #[allow(clippy::too_many_arguments)]
    pub async fn put_object_retention(
        &self,
        object: ObjectRef,
        version_id: Option<String>,
        expected_etag: Option<String>,
        update: ObjectRetentionUpdate,
        expected: ExpectedBucketConfig,
        confirm_compliance_irreversible: bool,
        bypass_governance_retention: bool,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &object.profile_id, &object.bucket).await;
            with_profile(
                object.profile_id.clone(),
                bucket_config::put_object_retention(
                    object.bucket,
                    Some(region),
                    object.key,
                    version_id,
                    expected_etag,
                    update,
                    expected,
                    confirm_compliance_irreversible,
                    bypass_governance_retention,
                    object.profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads an object version's Legal Hold (`?legal-hold`).
    pub async fn object_legal_hold(
        &self,
        object: ObjectRef,
        version_id: Option<String>,
        expected_etag: Option<String>,
    ) -> Result<ObjectLockRead<ObjectLegalHoldDto>, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &object.profile_id, &object.bucket).await;
            with_profile(
                object.profile_id.clone(),
                bucket_config::get_object_legal_hold(
                    object.bucket,
                    Some(region),
                    object.key,
                    version_id,
                    expected_etag,
                    object.profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Updates an object version's Legal Hold (`?legal-hold`).
    pub async fn put_object_legal_hold(
        &self,
        object: ObjectRef,
        version_id: Option<String>,
        expected_etag: Option<String>,
        enabled: bool,
        expected: ExpectedBucketConfig,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &object.profile_id, &object.bucket).await;
            with_profile(
                object.profile_id.clone(),
                bucket_config::put_object_legal_hold(
                    object.bucket,
                    Some(region),
                    object.key,
                    version_id,
                    expected_etag,
                    enabled,
                    expected,
                    object.profile_id,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }
}
