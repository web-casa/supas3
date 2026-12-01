// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket CORS DTOs, validation, templates, and read/write commands.

use super::xml::{verify_captured_response, RawResponseCapture, XmlConfigKind};
use super::{
    canonical_json, is_exact_missing_code, verify_expected_bucket_config, BucketConfigRead,
    BucketConfigTemplate, ExpectedBucketConfig, KeyedWriteLocks, BUCKET_CONFIG_TIMEOUT,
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
use aws_sdk_s3::types::{CorsConfiguration, CorsRule};
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const MAX_CORS_RULES: usize = 100;
pub const MAX_CORS_JSON_BYTES: usize = 64 * 1024;

const ALLOWED_CORS_METHODS: &[&str] = &["GET", "PUT", "HEAD", "POST", "DELETE"];

static CORS_WRITES: LazyLock<KeyedWriteLocks<(String, String)>> =
    LazyLock::new(KeyedWriteLocks::new);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorsConfigDto {
    pub rules: Vec<CorsRuleDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CorsRuleDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub allowed_origins: Vec<String>,
    pub allowed_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_headers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expose_headers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_seconds: Option<i32>,
}

pub fn validate_and_parse_cors_json(raw: &str) -> Result<CorsConfigDto> {
    if raw.len() > MAX_CORS_JSON_BYTES {
        return Err(AppError::ConfigError(format!(
            "CORS configuration JSON must be at most {} KiB.",
            MAX_CORS_JSON_BYTES / 1024
        )));
    }
    let dto: CorsConfigDto = serde_json::from_str(raw)
        .map_err(|err| AppError::ConfigError(format!("Invalid CORS JSON: {err}")))?;
    validate_cors_dto(&dto)?;
    Ok(dto)
}

pub fn validate_cors_dto(dto: &CorsConfigDto) -> Result<()> {
    if dto.rules.len() > MAX_CORS_RULES {
        return Err(AppError::ConfigError(format!(
            "A bucket can have at most {MAX_CORS_RULES} CORS rules (got {}).",
            dto.rules.len()
        )));
    }
    for (idx, rule) in dto.rules.iter().enumerate() {
        let label = format!("CORS rule #{}", idx + 1);
        if let Some(id) = &rule.id {
            if id.chars().count() > 255 {
                return Err(AppError::ConfigError(format!(
                    "{label}: id cannot exceed 255 characters."
                )));
            }
        }
        if rule.allowed_origins.is_empty() {
            return Err(AppError::ConfigError(format!(
                "{label}: allowed_origins must contain at least one origin."
            )));
        }
        if rule.allowed_origins.iter().any(|o| o.trim().is_empty()) {
            return Err(AppError::ConfigError(format!(
                "{label}: allowed_origins cannot contain empty strings."
            )));
        }
        if rule.allowed_methods.is_empty() {
            return Err(AppError::ConfigError(format!(
                "{label}: allowed_methods must contain at least one HTTP method."
            )));
        }
        for method in &rule.allowed_methods {
            if !ALLOWED_CORS_METHODS.contains(&method.as_str()) {
                return Err(AppError::ConfigError(format!(
                    "{label}: unsupported HTTP method '{method}' (allowed: GET, PUT, HEAD, POST, DELETE)."
                )));
            }
        }
        if let Some(max_age) = rule.max_age_seconds {
            if max_age < 0 {
                return Err(AppError::ConfigError(format!(
                    "{label}: max_age_seconds must be non-negative."
                )));
            }
        }
    }
    Ok(())
}

fn cors_dto_from_sdk(rules: &[CorsRule]) -> CorsConfigDto {
    CorsConfigDto {
        rules: rules
            .iter()
            .map(|r| CorsRuleDto {
                id: r.id.clone(),
                allowed_origins: r.allowed_origins.clone(),
                allowed_methods: r.allowed_methods.clone(),
                allowed_headers: r.allowed_headers.clone(),
                expose_headers: r.expose_headers.clone(),
                max_age_seconds: r.max_age_seconds,
            })
            .collect(),
    }
}

fn cors_sdk_from_dto(dto: &CorsConfigDto) -> Result<CorsConfiguration> {
    let mut sdk_rules = Vec::with_capacity(dto.rules.len());
    for rule in &dto.rules {
        let built = CorsRule::builder()
            .set_id(rule.id.clone())
            .set_allowed_origins(Some(rule.allowed_origins.clone()))
            .set_allowed_methods(Some(rule.allowed_methods.clone()))
            .set_allowed_headers(rule.allowed_headers.clone())
            .set_expose_headers(rule.expose_headers.clone())
            .set_max_age_seconds(rule.max_age_seconds)
            .build()
            .map_err(|err| AppError::ConfigError(format!("Invalid CORS rule: {err}")))?;
        sdk_rules.push(built);
    }
    CorsConfiguration::builder()
        .set_cors_rules(Some(sdk_rules))
        .build()
        .map_err(|err| AppError::ConfigError(format!("Invalid CORS configuration: {err}")))
}

pub fn cors_templates() -> &'static [BucketConfigTemplate] {
    &[
        BucketConfigTemplate {
            id: "browser_read_only",
            json: r#"{
  "rules": [
    {
      "id": "browser-read-only",
      "allowed_origins": ["https://example.com"],
      "allowed_methods": ["GET", "HEAD"],
      "allowed_headers": ["*"],
      "expose_headers": ["ETag"],
      "max_age_seconds": 3600
    }
  ]
}"#,
        },
        BucketConfigTemplate {
            id: "browser_upload_and_read",
            json: r#"{
  "rules": [
    {
      "id": "browser-direct-upload",
      "allowed_origins": ["https://example.com"],
      "allowed_methods": ["GET", "PUT", "HEAD", "POST"],
      "allowed_headers": ["*"],
      "expose_headers": ["ETag", "x-amz-request-id"],
      "max_age_seconds": 3600
    }
  ]
}"#,
        },
    ]
}

pub(crate) async fn read_bucket_cors_with_client(
    client: &Client,
    bucket: &str,
) -> Result<BucketConfigRead<CorsConfigDto>> {
    let (capture, slot) = RawResponseCapture::new();
    let response = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .get_bucket_cors()
            .bucket(bucket)
            .customize()
            .interceptor(capture)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading bucket CORS configuration timed out.".into()))?;

    match response {
        Ok(output) => {
            let raw_xml = match verify_captured_response(&slot, XmlConfigKind::Cors) {
                Ok(xml) => xml,
                Err((raw_content, reason)) => {
                    return Ok(BucketConfigRead::ReadOnly {
                        raw_summary: format!(
                            "{} CORS rule(s) (read-only)",
                            output.cors_rules().len()
                        ),
                        raw_content,
                        reason,
                    });
                }
            };
            let dto = cors_dto_from_sdk(output.cors_rules());
            if let Err(err) = validate_cors_dto(&dto) {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: format!("{} CORS rule(s) (read-only)", dto.rules.len()),
                    raw_content: raw_xml,
                    reason: format!("Server returned a CORS configuration that cannot be re-validated cleanly: {err}"),
                });
            }
            let json = canonical_json(&dto)?;
            Ok(BucketConfigRead::Editable { config: dto, json })
        }
        Err(error) if is_exact_missing_code(&error, "NoSuchCORSConfiguration") => {
            Ok(BucketConfigRead::Empty)
        }
        Err(error) => match classify_s3_feature_error(&error) {
            S3FeatureErrorKind::AccessDenied
            | S3FeatureErrorKind::Unsupported
            | S3FeatureErrorKind::AclDisabled => {
                Ok(BucketConfigRead::Unavailable(s3_error_message(&error)))
            }
            S3FeatureErrorKind::Other => Err(AppError::S3Error(format!(
                "Could not read bucket CORS configuration: {}",
                DisplayErrorContext(&error)
            ))),
        },
    }
}

#[cfg(test)]
pub(crate) async fn write_bucket_cors_with_client(
    client: &Client,
    bucket: &str,
    config_json: Option<&str>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    write_bucket_cors_keyed(client, "test-profile", bucket, config_json, expected).await
}

pub(crate) async fn write_bucket_cors_keyed(
    client: &Client,
    profile_identity: &str,
    bucket: &str,
    config_json: Option<&str>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    let _write = CORS_WRITES
        .lock((profile_identity.to_string(), bucket.to_string()))
        .await;

    // Parse & validate target configuration before touching the network.
    let parsed_new = match config_json.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => {
            let dto = validate_and_parse_cors_json(raw)?;
            if dto.rules.is_empty() {
                None
            } else {
                Some(dto)
            }
        }
    };

    // Always re-read live raw XML inside the lock to enforce ReadOnly and
    // optimistic concurrency for both updates and deletions.
    let current = read_bucket_cors_with_client(client, bucket).await?;
    verify_expected_bucket_config("CORS", current, expected)?;

    match parsed_new {
        None => {
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client.delete_bucket_cors().bucket(bucket).send(),
            )
            .await
            .map_err(|_| AppError::S3Error("Deleting bucket CORS configuration timed out.".into()))?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not delete bucket CORS configuration: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
        Some(dto) => {
            let sdk_cfg = cors_sdk_from_dto(&dto)?;
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client
                    .put_bucket_cors()
                    .bucket(bucket)
                    .cors_configuration(sdk_cfg)
                    .send(),
            )
            .await
            .map_err(|_| AppError::S3Error("Saving bucket CORS configuration timed out.".into()))?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not save bucket CORS configuration: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
    }

    Ok(())
}

pub async fn get_bucket_cors(
    bucket_name: String,
    bucket_region: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BucketConfigRead<CorsConfigDto>> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    read_bucket_cors_with_client(&resolved.client, &bucket_name).await
}

#[allow(clippy::too_many_arguments)]
pub async fn put_bucket_cors(
    bucket_name: String,
    bucket_region: Option<String>,
    config_json: Option<String>,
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
    write_bucket_cors_keyed(
        &resolved.client,
        &resolved.profile.cache_identity(),
        &bucket_name,
        config_json.as_deref(),
        &expected,
    )
    .await
}
