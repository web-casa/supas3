// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{bucket_region, Requests};
use supas3_core::commands::bucket_config::{
    BucketConfigRead, CorsConfigDto, ExpectedBucketConfig, LifecycleConfigDto,
};
use supas3_core::commands::{bucket_admin, bucket_config, bucket_management};
use supas3_core::credentials::with_profile;

impl Requests {
    /// Creates a bucket in `region`.
    pub async fn create_bucket(
        &self,
        profile_id: String,
        name: String,
        region: String,
    ) -> Result<(), String> {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                bucket_management::create_bucket(
                    name,
                    region,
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
}
