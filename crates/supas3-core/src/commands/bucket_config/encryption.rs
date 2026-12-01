// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket default server-side encryption (`?encryption`) DTOs, lossless XML
//! verification, validation, and optimistic-concurrency read/write commands.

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
use aws_sdk_s3::types::{
    ServerSideEncryption, ServerSideEncryptionByDefault, ServerSideEncryptionConfiguration,
    ServerSideEncryptionRule,
};
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const MAX_KMS_KEY_ID_LEN: usize = 2048;

static ENCRYPTION_WRITES: LazyLock<KeyedWriteLocks<(String, String)>> =
    LazyLock::new(KeyedWriteLocks::new);

/// Supported S3 bucket default encryption algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BucketEncryptionAlgorithm {
    #[serde(rename = "AES256")]
    Aes256,
    #[serde(rename = "aws:kms")]
    AwsKms,
    #[serde(rename = "aws:kms:dsse")]
    AwsKmsDsse,
}

impl BucketEncryptionAlgorithm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aes256 => "AES256",
            Self::AwsKms => "aws:kms",
            Self::AwsKmsDsse => "aws:kms:dsse",
        }
    }

    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw {
            "AES256" => Some(Self::Aes256),
            "aws:kms" => Some(Self::AwsKms),
            "aws:kms:dsse" => Some(Self::AwsKmsDsse),
            _ => None,
        }
    }

    pub fn uses_kms(self) -> bool {
        matches!(self, Self::AwsKms | Self::AwsKmsDsse)
    }

    fn to_sdk(self) -> ServerSideEncryption {
        match self {
            Self::Aes256 => ServerSideEncryption::Aes256,
            Self::AwsKms => ServerSideEncryption::AwsKms,
            Self::AwsKmsDsse => ServerSideEncryption::AwsKmsDsse,
        }
    }
}

/// Lossless single-rule bucket default server-side encryption configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BucketEncryptionDto {
    pub algorithm: BucketEncryptionAlgorithm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kms_master_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket_key_enabled: Option<bool>,
}

pub fn validate_bucket_encryption_dto(dto: &BucketEncryptionDto) -> Result<BucketEncryptionDto> {
    validate_bucket_encryption_inner(dto, false)
}

fn validate_loaded_bucket_encryption_dto(dto: &BucketEncryptionDto) -> Result<BucketEncryptionDto> {
    validate_bucket_encryption_inner(dto, true)
}

fn validate_bucket_encryption_inner(
    dto: &BucketEncryptionDto,
    allow_aes256_bucket_key_true: bool,
) -> Result<BucketEncryptionDto> {
    let normalized_key = match dto.kms_master_key_id.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                if trimmed.len() > MAX_KMS_KEY_ID_LEN || trimmed.chars().any(|ch| ch.is_control()) {
                    return Err(AppError::ConfigError(
                        "KMS key ID/ARN must not contain control characters or exceed 2048 bytes."
                            .into(),
                    ));
                }
                Some(trimmed.to_string())
            }
        }
    };

    if !dto.algorithm.uses_kms() {
        if normalized_key.is_some() {
            return Err(AppError::ConfigError(
                "SSE-S3 (AES256) cannot specify a KMS key ID/ARN.".into(),
            ));
        }
        if !allow_aes256_bucket_key_true && dto.bucket_key_enabled == Some(true) {
            return Err(AppError::ConfigError(
                "S3 Bucket Key can only be enabled with SSE-KMS or DSSE-KMS.".into(),
            ));
        }
    }

    Ok(BucketEncryptionDto {
        algorithm: dto.algorithm,
        kms_master_key_id: normalized_key,
        bucket_key_enabled: dto.bucket_key_enabled,
    })
}

fn is_missing_encryption_error<E: aws_sdk_s3::error::ProvideErrorMetadata>(
    error: &aws_sdk_s3::error::SdkError<E>,
) -> bool {
    is_exact_missing_code(error, "ServerSideEncryptionConfigurationNotFoundError")
        || is_exact_missing_code(error, "NoSuchServerSideEncryptionRule")
}

fn encryption_sdk_from_dto(dto: &BucketEncryptionDto) -> Result<ServerSideEncryptionConfiguration> {
    let validated = validate_bucket_encryption_dto(dto)?;
    let by_default = ServerSideEncryptionByDefault::builder()
        .sse_algorithm(validated.algorithm.to_sdk())
        .set_kms_master_key_id(validated.kms_master_key_id)
        .build()
        .map_err(|err| AppError::ConfigError(format!("Invalid default encryption rule: {err}")))?;
    let rule = ServerSideEncryptionRule::builder()
        .apply_server_side_encryption_by_default(by_default)
        .set_bucket_key_enabled(validated.bucket_key_enabled)
        .build();
    ServerSideEncryptionConfiguration::builder()
        .rules(rule)
        .build()
        .map_err(|err| {
            AppError::ConfigError(format!(
                "Invalid server-side encryption configuration: {err}"
            ))
        })
}

pub(crate) async fn read_bucket_encryption_with_client(
    client: &Client,
    bucket: &str,
) -> Result<BucketConfigRead<BucketEncryptionDto>> {
    let (capture, slot) = RawResponseCapture::new();
    let response = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .get_bucket_encryption()
            .bucket(bucket)
            .customize()
            .interceptor(capture)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading bucket default encryption timed out.".into()))?;

    match response {
        Ok(output) => {
            let raw_xml = match verify_captured_response(&slot, XmlConfigKind::Encryption) {
                Ok(xml) => xml,
                Err((raw_content, reason)) => {
                    return Ok(BucketConfigRead::ReadOnly {
                        raw_summary: "Bucket default encryption (read-only)".into(),
                        raw_content,
                        reason,
                    });
                }
            };
            let Some(cfg) = output.server_side_encryption_configuration() else {
                return Ok(BucketConfigRead::Empty);
            };
            let rules = cfg.rules();
            if rules.is_empty() {
                return Ok(BucketConfigRead::Empty);
            }
            if rules.len() > 1 {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: format!("{} encryption rules (read-only)", rules.len()),
                    raw_content: raw_xml,
                    reason: "Configuration contains multiple encryption rules; editing is restricted to prevent rule loss.".into(),
                });
            }
            let rule = &rules[0];
            if rule.blocked_encryption_types().is_some() {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: "Bucket default encryption with blocked types (read-only)".into(),
                    raw_content: raw_xml,
                    reason: "Configuration specifies BlockedEncryptionTypes, which would be dropped on save.".into(),
                });
            }
            let Some(by_default) = rule.apply_server_side_encryption_by_default() else {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: "Bucket encryption rule without default algorithm (read-only)"
                        .into(),
                    raw_content: raw_xml,
                    reason: "Encryption rule does not contain ApplyServerSideEncryptionByDefault."
                        .into(),
                });
            };
            let raw_alg = by_default.sse_algorithm().as_str();
            let Some(algorithm) = BucketEncryptionAlgorithm::from_wire(raw_alg) else {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: format!("Encryption algorithm {raw_alg} (read-only)"),
                    raw_content: raw_xml,
                    reason: format!("Unrecognized SSE algorithm '{raw_alg}'."),
                });
            };
            let candidate = BucketEncryptionDto {
                algorithm,
                kms_master_key_id: by_default.kms_master_key_id().map(str::to_string),
                bucket_key_enabled: rule.bucket_key_enabled(),
            };
            let dto = match validate_loaded_bucket_encryption_dto(&candidate) {
                Ok(valid) => valid,
                Err(err) => {
                    return Ok(BucketConfigRead::ReadOnly {
                        raw_summary: format!("Encryption {} (read-only)", algorithm.as_str()),
                        raw_content: raw_xml,
                        reason: format!(
                            "Server returned an encryption rule that cannot be re-validated cleanly: {err}"
                        ),
                    });
                }
            };
            let json = canonical_json(&dto)?;
            Ok(BucketConfigRead::Editable { config: dto, json })
        }
        Err(error) if is_missing_encryption_error(&error) => Ok(BucketConfigRead::Empty),
        Err(error) => match classify_s3_feature_error(&error) {
            S3FeatureErrorKind::AccessDenied
            | S3FeatureErrorKind::Unsupported
            | S3FeatureErrorKind::AclDisabled => {
                Ok(BucketConfigRead::Unavailable(s3_error_message(&error)))
            }
            S3FeatureErrorKind::Other => Err(AppError::S3Error(format!(
                "Could not read bucket default encryption: {}",
                DisplayErrorContext(&error)
            ))),
        },
    }
}

#[cfg(test)]
pub(crate) async fn write_bucket_encryption_with_client(
    client: &Client,
    bucket: &str,
    config: Option<&BucketEncryptionDto>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    write_bucket_encryption_keyed(client, "test-profile", bucket, config, expected).await
}

pub(crate) async fn write_bucket_encryption_keyed(
    client: &Client,
    profile_identity: &str,
    bucket: &str,
    config: Option<&BucketEncryptionDto>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    let _write = ENCRYPTION_WRITES
        .lock((profile_identity.to_string(), bucket.to_string()))
        .await;

    let validated = config.map(encryption_sdk_from_dto).transpose()?;

    let current = read_bucket_encryption_with_client(client, bucket).await?;
    verify_expected_bucket_config("default encryption", current, expected)?;

    match validated {
        None => {
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client.delete_bucket_encryption().bucket(bucket).send(),
            )
            .await
            .map_err(|_| AppError::S3Error("Removing bucket default encryption timed out.".into()))?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not remove bucket default encryption: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
        Some(sdk_cfg) => {
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client
                    .put_bucket_encryption()
                    .bucket(bucket)
                    .server_side_encryption_configuration(sdk_cfg)
                    .send(),
            )
            .await
            .map_err(|_| AppError::S3Error("Saving bucket default encryption timed out.".into()))?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not save bucket default encryption: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
    }

    Ok(())
}

pub async fn get_bucket_encryption(
    bucket_name: String,
    bucket_region: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BucketConfigRead<BucketEncryptionDto>> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    read_bucket_encryption_with_client(&resolved.client, &bucket_name).await
}

#[allow(clippy::too_many_arguments)]
pub async fn put_bucket_encryption(
    bucket_name: String,
    bucket_region: Option<String>,
    config: Option<BucketEncryptionDto>,
    expected: ExpectedBucketConfig,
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
    write_bucket_encryption_keyed(
        &resolved.client,
        &resolved.profile.cache_identity(),
        &bucket_name,
        config.as_ref(),
        &expected,
    )
    .await
}
