// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket Public Access Block (`?publicAccessBlock`) DTOs, lossless XML
//! verification, relaxation guard, and optimistic-concurrency commands.

use super::xml::{verify_captured_response, RawResponseCapture, XmlConfigKind};
use super::{
    canonical_json, is_exact_missing_code, verify_expected_bucket_config, BucketConfigRead,
    ExpectedBucketConfig, KeyedWriteLocks, BUCKET_CONFIG_TIMEOUT,
};
use crate::commands::context::resolve_selected_bucket_context;
use crate::commands::operations::{
    classify_s3_feature_error, s3_error_message, S3FeatureErrorKind,
};
use crate::commands::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::types::PublicAccessBlockConfiguration;
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

static PAB_WRITES: LazyLock<KeyedWriteLocks<(String, String)>> =
    LazyLock::new(KeyedWriteLocks::new);

/// Bucket Public Access Block settings (all 4 S3 guardrails).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicAccessBlockDto {
    pub block_public_acls: bool,
    pub ignore_public_acls: bool,
    pub block_public_policy: bool,
    pub restrict_public_buckets: bool,
}

impl PublicAccessBlockDto {
    pub const fn block_all() -> Self {
        Self {
            block_public_acls: true,
            ignore_public_acls: true,
            block_public_policy: true,
            restrict_public_buckets: true,
        }
    }

    pub const fn is_all_blocked(&self) -> bool {
        self.block_public_acls
            && self.ignore_public_acls
            && self.block_public_policy
            && self.restrict_public_buckets
    }

    /// Returns `true` if `next` removes an existing Public Access Block
    /// configuration (`None`) or turns any `true` protection flag to `false`.
    pub const fn relaxes_from(prev: Option<&Self>, next: Option<&Self>) -> bool {
        let Some(p) = prev else {
            return false;
        };
        let Some(n) = next else {
            return true;
        };
        (p.block_public_acls && !n.block_public_acls)
            || (p.ignore_public_acls && !n.ignore_public_acls)
            || (p.block_public_policy && !n.block_public_policy)
            || (p.restrict_public_buckets && !n.restrict_public_buckets)
    }

    fn to_sdk(self) -> PublicAccessBlockConfiguration {
        PublicAccessBlockConfiguration::builder()
            .block_public_acls(self.block_public_acls)
            .ignore_public_acls(self.ignore_public_acls)
            .block_public_policy(self.block_public_policy)
            .restrict_public_buckets(self.restrict_public_buckets)
            .build()
    }
}

pub(crate) async fn read_public_access_block_with_client(
    client: &Client,
    bucket: &str,
) -> Result<BucketConfigRead<PublicAccessBlockDto>> {
    let (capture, slot) = RawResponseCapture::new();
    let response = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .get_public_access_block()
            .bucket(bucket)
            .customize()
            .interceptor(capture)
            .send(),
    )
    .await
    .map_err(|_| {
        AppError::S3Error("Reading Public Access Block configuration timed out.".into())
    })?;

    match response {
        Ok(output) => {
            if let Err((raw_content, reason)) =
                verify_captured_response(&slot, XmlConfigKind::PublicAccessBlock)
            {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: "Public Access Block (read-only)".into(),
                    raw_content,
                    reason,
                });
            }
            let Some(cfg) = output.public_access_block_configuration() else {
                return Ok(BucketConfigRead::Empty);
            };
            let dto = PublicAccessBlockDto {
                block_public_acls: cfg.block_public_acls().unwrap_or(false),
                ignore_public_acls: cfg.ignore_public_acls().unwrap_or(false),
                block_public_policy: cfg.block_public_policy().unwrap_or(false),
                restrict_public_buckets: cfg.restrict_public_buckets().unwrap_or(false),
            };
            let json = canonical_json(&dto)?;
            Ok(BucketConfigRead::Editable { config: dto, json })
        }
        Err(error) if is_exact_missing_code(&error, "NoSuchPublicAccessBlockConfiguration") => {
            Ok(BucketConfigRead::Empty)
        }
        Err(error) => match classify_s3_feature_error(&error) {
            S3FeatureErrorKind::AccessDenied
            | S3FeatureErrorKind::Unsupported
            | S3FeatureErrorKind::AclDisabled => {
                Ok(BucketConfigRead::Unavailable(s3_error_message(&error)))
            }
            S3FeatureErrorKind::Other => Err(AppError::S3Error(format!(
                "Could not read Public Access Block configuration: {}",
                DisplayErrorContext(&error)
            ))),
        },
    }
}

#[cfg(test)]
pub(crate) async fn write_public_access_block_with_client(
    client: &Client,
    bucket: &str,
    config: Option<&PublicAccessBlockDto>,
    expected: &ExpectedBucketConfig,
    confirm_relaxation: bool,
) -> Result<()> {
    write_public_access_block_keyed(
        client,
        "test-profile",
        bucket,
        config,
        expected,
        confirm_relaxation,
    )
    .await
}

pub(crate) async fn write_public_access_block_keyed(
    client: &Client,
    profile_identity: &str,
    bucket: &str,
    config: Option<&PublicAccessBlockDto>,
    expected: &ExpectedBucketConfig,
    confirm_relaxation: bool,
) -> Result<()> {
    let _write = PAB_WRITES
        .lock((profile_identity.to_string(), bucket.to_string()))
        .await;

    let current = read_public_access_block_with_client(client, bucket).await?;
    let prev_dto = match &current {
        BucketConfigRead::Editable { config, .. } => Some(*config),
        _ => None,
    };
    verify_expected_bucket_config("Public Access Block", current, expected)?;

    if PublicAccessBlockDto::relaxes_from(prev_dto.as_ref(), config) && !confirm_relaxation {
        return Err(AppError::ConfigError(
            "Relaxing or removing Public Access Block protection requires explicit confirmation."
                .into(),
        ));
    }

    match config {
        None => {
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client.delete_public_access_block().bucket(bucket).send(),
            )
            .await
            .map_err(|_| {
                AppError::S3Error("Removing Public Access Block configuration timed out.".into())
            })?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not remove Public Access Block configuration: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
        Some(dto) => {
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client
                    .put_public_access_block()
                    .bucket(bucket)
                    .public_access_block_configuration(dto.to_sdk())
                    .send(),
            )
            .await
            .map_err(|_| {
                AppError::S3Error("Saving Public Access Block configuration timed out.".into())
            })?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not save Public Access Block configuration: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
    }

    Ok(())
}

pub async fn get_public_access_block(
    bucket_name: String,
    bucket_region: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BucketConfigRead<PublicAccessBlockDto>> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    read_public_access_block_with_client(&resolved.client, &bucket_name).await
}

#[allow(clippy::too_many_arguments)]
pub async fn put_public_access_block(
    bucket_name: String,
    bucket_region: Option<String>,
    config: Option<PublicAccessBlockDto>,
    expected: ExpectedBucketConfig,
    confirm_relaxation: bool,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    write_public_access_block_keyed(
        &resolved.client,
        &resolved.profile.cache_identity(),
        &bucket_name,
        config.as_ref(),
        &expected,
        confirm_relaxation,
    )
    .await
}
