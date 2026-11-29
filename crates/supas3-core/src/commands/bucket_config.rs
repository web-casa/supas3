// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket CORS and Lifecycle configuration with raw-XML inspection, lossless
//! DTOs, mandatory read-before-write comparison, and read-only degradation.
//!
//! Because `aws-sdk-s3` XML deserializers silently skip unrecognized XML
//! elements (`_ => {}`), every read attaches a per-request interceptor at
//! `read_before_deserialization` to capture the raw HTTP response body and
//! headers. Any unrecognized XML element, attribute, configuration header, or
//! unknown SDK enum variant downgrades the configuration to
//! [`BucketConfigRead::ReadOnly`], and the backend write/delete endpoints
//! re-verify the live raw XML inside a process-local write lock and refuse to
//! overwrite or delete any read-only configuration.

use super::bucket_management::selected_client;
use super::operations::{
    classify_s3_feature_error, s3_error_message, ObjectTag, S3FeatureErrorKind,
};
use super::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::config::interceptors::AfterDeserializationInterceptorContextRef;
use aws_sdk_s3::config::{ConfigBag, Intercept, RuntimeComponents};
use aws_sdk_s3::error::{BoxError, DisplayErrorContext, ProvideErrorMetadata};
use aws_sdk_s3::types::{
    AbortIncompleteMultipartUpload, BucketLifecycleConfiguration, CorsConfiguration, CorsRule,
    ExpirationStatus, LifecycleExpiration, LifecycleRule, LifecycleRuleAndOperator,
    LifecycleRuleFilter, NoncurrentVersionExpiration, NoncurrentVersionTransition, Tag, Transition,
    TransitionDefaultMinimumObjectSize, TransitionStorageClass,
};
use aws_sdk_s3::Client;
use aws_smithy_types::date_time::Format as DateTimeFormat;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

pub const MAX_CORS_RULES: usize = 100;
pub const MAX_CORS_JSON_BYTES: usize = 64 * 1024;
pub const MAX_LIFECYCLE_RULES: usize = 1_000;
pub const MAX_LIFECYCLE_JSON_BYTES: usize = 256 * 1024;

const ALLOWED_CORS_METHODS: &[&str] = &["GET", "PUT", "HEAD", "POST", "DELETE"];
const BUCKET_CONFIG_TIMEOUT: Duration = Duration::from_secs(120);

static CORS_WRITES: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));
static LIFECYCLE_WRITES: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Mandatory optimistic-concurrency snapshot observed when the config was loaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExpectedBucketConfig {
    /// Bucket had no CORS / Lifecycle configuration when read.
    Absent,
    /// Bucket had an editable configuration matching this canonical JSON snapshot.
    Present(String),
}

/// Outcome of reading a bucket's CORS or Lifecycle configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum BucketConfigRead<T> {
    /// Explicitly absent (`NoSuchCORSConfiguration` / `NoSuchLifecycleConfiguration`).
    Empty,
    /// Verified lossless against raw XML, headers, and known SDK enums.
    Editable {
        config: T,
        /// Canonical pretty-printed JSON (also used as [`ExpectedBucketConfig::Present`]).
        json: String,
    },
    /// Contains unrecognized XML elements/attributes, headers, or SDK enum variants:
    /// strictly read-only on both frontend and backend.
    ReadOnly {
        raw_summary: String,
        raw_content: String,
        reason: String,
    },
    /// Service does not implement this API or credentials lack permission.
    Unavailable(String),
}

// ---------------------------------------------------------------------------
// CORS DTOs & validation
// ---------------------------------------------------------------------------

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

fn canonical_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| AppError::ConfigError(format!("Could not format configuration JSON: {err}")))
}

// ---------------------------------------------------------------------------
// Lifecycle DTOs & validation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionDefaultMinSizeDto {
    #[serde(rename = "all_storage_classes_128K")]
    AllStorageClasses128K,
    #[serde(rename = "varies_by_storage_class")]
    VariesByStorageClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleStatusDto {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleConfigDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_default_minimum_object_size: Option<TransitionDefaultMinSizeDto>,
    pub rules: Vec<LifecycleRuleDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleRuleDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub status: LifecycleStatusDto,
    /// Legacy top-level `Prefix` field preserved losslessly when present.
    /// Cannot be specified together with `filter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<LifecycleFilterDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration: Option<LifecycleExpirationDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transitions: Option<Vec<LifecycleTransitionDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noncurrent_version_transitions: Option<Vec<NoncurrentTransitionDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noncurrent_version_expiration: Option<NoncurrentExpirationDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_incomplete_multipart_upload: Option<AbortIncompleteMultipartDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleFilterDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<ObjectTag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_size_greater_than: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_size_less_than: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub and: Option<LifecycleAndDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleAndDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<ObjectTag>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_size_greater_than: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_size_less_than: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleExpirationDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired_object_delete_marker: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleTransitionDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<i32>,
    pub storage_class: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoncurrentTransitionDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noncurrent_days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer_noncurrent_versions: Option<i32>,
    pub storage_class: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoncurrentExpirationDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noncurrent_days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer_noncurrent_versions: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbortIncompleteMultipartDto {
    pub days_after_initiation: i32,
}

fn parse_iso_datetime(raw: &str, context: &str) -> Result<aws_smithy_types::DateTime> {
    aws_smithy_types::DateTime::from_str(raw, DateTimeFormat::DateTime).map_err(|err| {
        AppError::ConfigError(format!(
            "{context}: invalid ISO-8601 UTC timestamp '{raw}' ({err}). Expected format like 2027-01-01T00:00:00Z."
        ))
    })
}

fn format_iso_datetime(dt: &aws_smithy_types::DateTime) -> std::result::Result<String, String> {
    dt.fmt(DateTimeFormat::DateTime)
        .map_err(|err| format!("Could not format lifecycle DateTime losslessly: {err}"))
}

fn parse_known_transition_storage_class(
    value: &str,
    context: &str,
) -> Result<TransitionStorageClass> {
    match value {
        "GLACIER" => Ok(TransitionStorageClass::Glacier),
        "STANDARD_IA" => Ok(TransitionStorageClass::StandardIa),
        "ONEZONE_IA" => Ok(TransitionStorageClass::OnezoneIa),
        "INTELLIGENT_TIERING" => Ok(TransitionStorageClass::IntelligentTiering),
        "DEEP_ARCHIVE" => Ok(TransitionStorageClass::DeepArchive),
        "GLACIER_IR" => Ok(TransitionStorageClass::GlacierIr),
        _ => Err(AppError::ConfigError(format!(
            "{context}: unsupported transition storage_class '{value}' (supported: STANDARD_IA, ONEZONE_IA, INTELLIGENT_TIERING, GLACIER_IR, GLACIER, DEEP_ARCHIVE)."
        ))),
    }
}

fn transition_storage_class_from_sdk(
    sc: Option<&TransitionStorageClass>,
    context: &str,
) -> std::result::Result<String, String> {
    match sc {
        Some(TransitionStorageClass::Glacier) => Ok("GLACIER".to_string()),
        Some(TransitionStorageClass::StandardIa) => Ok("STANDARD_IA".to_string()),
        Some(TransitionStorageClass::OnezoneIa) => Ok("ONEZONE_IA".to_string()),
        Some(TransitionStorageClass::IntelligentTiering) => Ok("INTELLIGENT_TIERING".to_string()),
        Some(TransitionStorageClass::DeepArchive) => Ok("DEEP_ARCHIVE".to_string()),
        Some(TransitionStorageClass::GlacierIr) => Ok("GLACIER_IR".to_string()),
        Some(other) => Err(format!(
            "{context} uses unrecognized TransitionStorageClass '{}'",
            other.as_str()
        )),
        None => Err(format!("{context} is missing StorageClass")),
    }
}

pub fn validate_and_parse_lifecycle_json(raw: &str) -> Result<LifecycleConfigDto> {
    if raw.len() > MAX_LIFECYCLE_JSON_BYTES {
        return Err(AppError::ConfigError(format!(
            "Lifecycle configuration JSON must be at most {} KiB.",
            MAX_LIFECYCLE_JSON_BYTES / 1024
        )));
    }
    let dto: LifecycleConfigDto = serde_json::from_str(raw)
        .map_err(|err| AppError::ConfigError(format!("Invalid Lifecycle JSON: {err}")))?;
    validate_lifecycle_dto(&dto)?;
    Ok(dto)
}

pub fn validate_lifecycle_dto(dto: &LifecycleConfigDto) -> Result<()> {
    if dto.rules.len() > MAX_LIFECYCLE_RULES {
        return Err(AppError::ConfigError(format!(
            "A bucket can have at most {MAX_LIFECYCLE_RULES} lifecycle rules (got {}).",
            dto.rules.len()
        )));
    }
    for (idx, rule) in dto.rules.iter().enumerate() {
        let label = format!("Lifecycle rule #{}", idx + 1);
        if let Some(id) = &rule.id {
            if id.chars().count() > 255 {
                return Err(AppError::ConfigError(format!(
                    "{label}: id cannot exceed 255 characters."
                )));
            }
        }
        if rule.prefix.is_some() && rule.filter.is_some() {
            return Err(AppError::ConfigError(format!(
                "{label}: specify either legacy top-level 'prefix' or 'filter', not both."
            )));
        }
        if let Some(filter) = &rule.filter {
            let mut active = 0usize;
            if filter.prefix.is_some() {
                active += 1;
            }
            if filter.tag.is_some() {
                active += 1;
            }
            if filter.object_size_greater_than.is_some() {
                active += 1;
            }
            if filter.object_size_less_than.is_some() {
                active += 1;
            }
            if filter.and.is_some() {
                active += 1;
            }
            if active > 1 {
                return Err(AppError::ConfigError(format!(
                    "{label}: filter must specify at most one predicate (wrap multiple predicates inside 'and')."
                )));
            }
            if let Some(tag) = &filter.tag {
                if tag.key.is_empty() {
                    return Err(AppError::ConfigError(format!(
                        "{label}: filter tag key cannot be empty."
                    )));
                }
            }
            if let Some(and) = &filter.and {
                if let Some(tags) = &and.tags {
                    if tags.iter().any(|t| t.key.is_empty()) {
                        return Err(AppError::ConfigError(format!(
                            "{label}: filter 'and.tags' cannot contain an empty tag key."
                        )));
                    }
                }
                if let (Some(gt), Some(lt)) =
                    (and.object_size_greater_than, and.object_size_less_than)
                {
                    if gt >= lt {
                        return Err(AppError::ConfigError(format!(
                            "{label}: object_size_greater_than ({gt}) must be less than object_size_less_than ({lt})."
                        )));
                    }
                }
            }
        }

        let has_action = rule.expiration.is_some()
            || rule.transitions.as_ref().is_some_and(|v| !v.is_empty())
            || rule
                .noncurrent_version_transitions
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            || rule.noncurrent_version_expiration.is_some()
            || rule.abort_incomplete_multipart_upload.is_some();
        if !has_action {
            return Err(AppError::ConfigError(format!(
                "{label}: rule must define at least one action (expiration, transitions, noncurrent_version_*, or abort_incomplete_multipart_upload)."
            )));
        }

        if let Some(exp) = &rule.expiration {
            if exp.date.is_none()
                && exp.days.is_none()
                && exp.expired_object_delete_marker.is_none()
            {
                return Err(AppError::ConfigError(format!(
                    "{label}: expiration must specify days, date, or expired_object_delete_marker."
                )));
            }
            if exp.date.is_some() && exp.days.is_some() {
                return Err(AppError::ConfigError(format!(
                    "{label}: expiration cannot set both 'date' and 'days'."
                )));
            }
            if exp.expired_object_delete_marker.is_some()
                && (exp.date.is_some() || exp.days.is_some())
            {
                return Err(AppError::ConfigError(format!(
                    "{label}: expired_object_delete_marker cannot be combined with 'days' or 'date'."
                )));
            }
            if let Some(days) = exp.days {
                if days <= 0 {
                    return Err(AppError::ConfigError(format!(
                        "{label}: expiration days must be > 0."
                    )));
                }
            }
            if let Some(date) = &exp.date {
                parse_iso_datetime(date, &format!("{label} expiration"))?;
            }
        }

        if let Some(transitions) = &rule.transitions {
            for (t_idx, tr) in transitions.iter().enumerate() {
                let t_label = format!("{label} transition #{}", t_idx + 1);
                if tr.date.is_none() && tr.days.is_none() {
                    return Err(AppError::ConfigError(format!(
                        "{t_label}: specify either 'days' or 'date'."
                    )));
                }
                if tr.date.is_some() && tr.days.is_some() {
                    return Err(AppError::ConfigError(format!(
                        "{t_label}: cannot specify both 'days' and 'date'."
                    )));
                }
                if let Some(days) = tr.days {
                    if days < 0 {
                        return Err(AppError::ConfigError(format!(
                            "{t_label}: transition days must be >= 0."
                        )));
                    }
                }
                if let Some(date) = &tr.date {
                    parse_iso_datetime(date, &t_label)?;
                }
                parse_known_transition_storage_class(&tr.storage_class, &t_label)?;
            }
        }

        if let Some(nc_transitions) = &rule.noncurrent_version_transitions {
            for (t_idx, tr) in nc_transitions.iter().enumerate() {
                let t_label = format!("{label} noncurrent transition #{}", t_idx + 1);
                if let Some(days) = tr.noncurrent_days {
                    if days < 0 {
                        return Err(AppError::ConfigError(format!(
                            "{t_label}: noncurrent_days must be >= 0."
                        )));
                    }
                }
                if let Some(n) = tr.newer_noncurrent_versions {
                    if n <= 0 {
                        return Err(AppError::ConfigError(format!(
                            "{t_label}: newer_noncurrent_versions must be > 0."
                        )));
                    }
                }
                parse_known_transition_storage_class(&tr.storage_class, &t_label)?;
            }
        }

        if let Some(nc_exp) = &rule.noncurrent_version_expiration {
            if nc_exp.noncurrent_days.is_none() && nc_exp.newer_noncurrent_versions.is_none() {
                return Err(AppError::ConfigError(format!(
                    "{label}: noncurrent_version_expiration must set noncurrent_days or newer_noncurrent_versions."
                )));
            }
            if let Some(days) = nc_exp.noncurrent_days {
                if days <= 0 {
                    return Err(AppError::ConfigError(format!(
                        "{label}: noncurrent_days must be > 0."
                    )));
                }
            }
            if let Some(n) = nc_exp.newer_noncurrent_versions {
                if n <= 0 {
                    return Err(AppError::ConfigError(format!(
                        "{label}: newer_noncurrent_versions must be > 0."
                    )));
                }
            }
        }

        if let Some(abort) = &rule.abort_incomplete_multipart_upload {
            if abort.days_after_initiation <= 0 {
                return Err(AppError::ConfigError(format!(
                    "{label}: abort_incomplete_multipart_upload.days_after_initiation must be > 0."
                )));
            }
        }
    }
    Ok(())
}

fn lifecycle_dto_from_sdk(
    output: &aws_sdk_s3::operation::get_bucket_lifecycle_configuration::GetBucketLifecycleConfigurationOutput,
) -> std::result::Result<LifecycleConfigDto, String> {
    let transition_default_minimum_object_size =
        match output.transition_default_minimum_object_size() {
            None => None,
            Some(TransitionDefaultMinimumObjectSize::AllStorageClasses128K) => {
                Some(TransitionDefaultMinSizeDto::AllStorageClasses128K)
            }
            Some(TransitionDefaultMinimumObjectSize::VariesByStorageClass) => {
                Some(TransitionDefaultMinSizeDto::VariesByStorageClass)
            }
            Some(other) => {
                return Err(format!(
                    "Unrecognized TransitionDefaultMinimumObjectSize value '{}'",
                    other.as_str()
                ));
            }
        };

    let mut rules = Vec::with_capacity(output.rules().len());
    for (idx, rule) in output.rules().iter().enumerate() {
        let ctx = format!("Lifecycle rule #{}", idx + 1);
        let status = match rule.status() {
            ExpirationStatus::Enabled => LifecycleStatusDto::Enabled,
            ExpirationStatus::Disabled => LifecycleStatusDto::Disabled,
            other => {
                return Err(format!(
                    "{ctx} has unrecognized ExpirationStatus '{}'",
                    other.as_str()
                ));
            }
        };

        #[allow(deprecated)]
        let prefix = rule.prefix.clone();

        let filter = rule.filter.as_ref().map(|f| LifecycleFilterDto {
            prefix: f.prefix.clone(),
            tag: f.tag.as_ref().map(|t| ObjectTag {
                key: t.key.clone(),
                value: t.value.clone(),
            }),
            object_size_greater_than: f.object_size_greater_than,
            object_size_less_than: f.object_size_less_than,
            and: f.and.as_ref().map(|and| LifecycleAndDto {
                prefix: and.prefix.clone(),
                tags: and.tags.as_ref().map(|tags| {
                    tags.iter()
                        .map(|t| ObjectTag {
                            key: t.key.clone(),
                            value: t.value.clone(),
                        })
                        .collect()
                }),
                object_size_greater_than: and.object_size_greater_than,
                object_size_less_than: and.object_size_less_than,
            }),
        });

        let expiration = match &rule.expiration {
            None => None,
            Some(exp) => Some(LifecycleExpirationDto {
                date: exp.date.as_ref().map(format_iso_datetime).transpose()?,
                days: exp.days,
                expired_object_delete_marker: exp.expired_object_delete_marker,
            }),
        };

        let transitions = match &rule.transitions {
            None => None,
            Some(list) => {
                let mut out = Vec::with_capacity(list.len());
                for (t_idx, tr) in list.iter().enumerate() {
                    let t_ctx = format!("{ctx} transition #{}", t_idx + 1);
                    out.push(LifecycleTransitionDto {
                        date: tr.date.as_ref().map(format_iso_datetime).transpose()?,
                        days: tr.days,
                        storage_class: transition_storage_class_from_sdk(
                            tr.storage_class.as_ref(),
                            &t_ctx,
                        )?,
                    });
                }
                Some(out)
            }
        };

        let noncurrent_version_transitions = match &rule.noncurrent_version_transitions {
            None => None,
            Some(list) => {
                let mut out = Vec::with_capacity(list.len());
                for (t_idx, tr) in list.iter().enumerate() {
                    let t_ctx = format!("{ctx} noncurrent transition #{}", t_idx + 1);
                    out.push(NoncurrentTransitionDto {
                        noncurrent_days: tr.noncurrent_days,
                        newer_noncurrent_versions: tr.newer_noncurrent_versions,
                        storage_class: transition_storage_class_from_sdk(
                            tr.storage_class.as_ref(),
                            &t_ctx,
                        )?,
                    });
                }
                Some(out)
            }
        };

        let noncurrent_version_expiration =
            rule.noncurrent_version_expiration
                .as_ref()
                .map(|exp| NoncurrentExpirationDto {
                    noncurrent_days: exp.noncurrent_days,
                    newer_noncurrent_versions: exp.newer_noncurrent_versions,
                });

        let abort_incomplete_multipart_upload = match &rule.abort_incomplete_multipart_upload {
            None => None,
            Some(abort) => {
                let days = abort.days_after_initiation.ok_or_else(|| {
                    format!("{ctx} AbortIncompleteMultipartUpload is missing DaysAfterInitiation")
                })?;
                Some(AbortIncompleteMultipartDto {
                    days_after_initiation: days,
                })
            }
        };

        rules.push(LifecycleRuleDto {
            id: rule.id.clone(),
            status,
            prefix,
            filter,
            expiration,
            transitions,
            noncurrent_version_transitions,
            noncurrent_version_expiration,
            abort_incomplete_multipart_upload,
        });
    }

    Ok(LifecycleConfigDto {
        transition_default_minimum_object_size,
        rules,
    })
}

fn lifecycle_sdk_from_dto(
    dto: &LifecycleConfigDto,
) -> Result<(
    BucketLifecycleConfiguration,
    Option<TransitionDefaultMinimumObjectSize>,
)> {
    let min_size = dto.transition_default_minimum_object_size.map(|v| match v {
        TransitionDefaultMinSizeDto::AllStorageClasses128K => {
            TransitionDefaultMinimumObjectSize::AllStorageClasses128K
        }
        TransitionDefaultMinSizeDto::VariesByStorageClass => {
            TransitionDefaultMinimumObjectSize::VariesByStorageClass
        }
    });

    let mut sdk_rules = Vec::with_capacity(dto.rules.len());
    for (idx, rule) in dto.rules.iter().enumerate() {
        let label = format!("Lifecycle rule #{}", idx + 1);
        let status = match rule.status {
            LifecycleStatusDto::Enabled => ExpirationStatus::Enabled,
            LifecycleStatusDto::Disabled => ExpirationStatus::Disabled,
        };

        let filter = match &rule.filter {
            None => None,
            Some(f) => {
                let tag = match &f.tag {
                    None => None,
                    Some(t) => Some(Tag::builder().key(&t.key).value(&t.value).build().map_err(
                        |err| AppError::ConfigError(format!("{label} filter tag: {err}")),
                    )?),
                };
                let and = match &f.and {
                    None => None,
                    Some(and) => {
                        let tags = match &and.tags {
                            None => None,
                            Some(list) => {
                                let mut out = Vec::with_capacity(list.len());
                                for t in list {
                                    out.push(
                                        Tag::builder()
                                            .key(&t.key)
                                            .value(&t.value)
                                            .build()
                                            .map_err(|err| {
                                                AppError::ConfigError(format!(
                                                    "{label} filter and.tag: {err}"
                                                ))
                                            })?,
                                    );
                                }
                                Some(out)
                            }
                        };
                        Some(
                            LifecycleRuleAndOperator::builder()
                                .set_prefix(and.prefix.clone())
                                .set_tags(tags)
                                .set_object_size_greater_than(and.object_size_greater_than)
                                .set_object_size_less_than(and.object_size_less_than)
                                .build(),
                        )
                    }
                };
                Some(
                    LifecycleRuleFilter::builder()
                        .set_prefix(f.prefix.clone())
                        .set_tag(tag)
                        .set_object_size_greater_than(f.object_size_greater_than)
                        .set_object_size_less_than(f.object_size_less_than)
                        .set_and(and)
                        .build(),
                )
            }
        };

        let expiration = match &rule.expiration {
            None => None,
            Some(exp) => Some(
                LifecycleExpiration::builder()
                    .set_date(
                        exp.date
                            .as_deref()
                            .map(|d| parse_iso_datetime(d, &format!("{label} expiration")))
                            .transpose()?,
                    )
                    .set_days(exp.days)
                    .set_expired_object_delete_marker(exp.expired_object_delete_marker)
                    .build(),
            ),
        };

        let transitions = match &rule.transitions {
            None => None,
            Some(list) => {
                let mut out = Vec::with_capacity(list.len());
                for (t_idx, tr) in list.iter().enumerate() {
                    let t_label = format!("{label} transition #{}", t_idx + 1);
                    out.push(
                        Transition::builder()
                            .set_date(
                                tr.date
                                    .as_deref()
                                    .map(|d| parse_iso_datetime(d, &t_label))
                                    .transpose()?,
                            )
                            .set_days(tr.days)
                            .storage_class(parse_known_transition_storage_class(
                                &tr.storage_class,
                                &t_label,
                            )?)
                            .build(),
                    );
                }
                Some(out)
            }
        };

        let noncurrent_version_transitions = match &rule.noncurrent_version_transitions {
            None => None,
            Some(list) => {
                let mut out = Vec::with_capacity(list.len());
                for (t_idx, tr) in list.iter().enumerate() {
                    let t_label = format!("{label} noncurrent transition #{}", t_idx + 1);
                    out.push(
                        NoncurrentVersionTransition::builder()
                            .set_noncurrent_days(tr.noncurrent_days)
                            .set_newer_noncurrent_versions(tr.newer_noncurrent_versions)
                            .storage_class(parse_known_transition_storage_class(
                                &tr.storage_class,
                                &t_label,
                            )?)
                            .build(),
                    );
                }
                Some(out)
            }
        };

        let noncurrent_version_expiration = rule.noncurrent_version_expiration.as_ref().map(|e| {
            NoncurrentVersionExpiration::builder()
                .set_noncurrent_days(e.noncurrent_days)
                .set_newer_noncurrent_versions(e.newer_noncurrent_versions)
                .build()
        });

        let abort_incomplete_multipart_upload =
            rule.abort_incomplete_multipart_upload.as_ref().map(|a| {
                AbortIncompleteMultipartUpload::builder()
                    .days_after_initiation(a.days_after_initiation)
                    .build()
            });

        #[allow(deprecated)]
        let built = LifecycleRule::builder()
            .set_id(rule.id.clone())
            .status(status)
            .set_prefix(rule.prefix.clone())
            .set_filter(filter)
            .set_expiration(expiration)
            .set_transitions(transitions)
            .set_noncurrent_version_transitions(noncurrent_version_transitions)
            .set_noncurrent_version_expiration(noncurrent_version_expiration)
            .set_abort_incomplete_multipart_upload(abort_incomplete_multipart_upload)
            .build()
            .map_err(|err| AppError::ConfigError(format!("{label}: {err}")))?;
        sdk_rules.push(built);
    }

    let config = BucketLifecycleConfiguration::builder()
        .set_rules(Some(sdk_rules))
        .build()
        .map_err(|err| AppError::ConfigError(format!("Invalid lifecycle configuration: {err}")))?;
    Ok((config, min_size))
}

// ---------------------------------------------------------------------------
// Built-in templates (shared between core & UI)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BucketConfigTemplate {
    pub id: &'static str,
    pub json: &'static str,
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

pub fn lifecycle_templates() -> &'static [BucketConfigTemplate] {
    &[
        BucketConfigTemplate {
            id: "abort_incomplete_mpu_7d",
            json: r#"{
  "rules": [
    {
      "id": "abort-incomplete-multipart-7d",
      "status": "Enabled",
      "filter": {},
      "abort_incomplete_multipart_upload": {
        "days_after_initiation": 7
      }
    }
  ]
}"#,
        },
        BucketConfigTemplate {
            id: "expire_prefix_30d",
            json: r#"{
  "rules": [
    {
      "id": "expire-logs-30d",
      "status": "Enabled",
      "filter": {
        "prefix": "logs/"
      },
      "expiration": {
        "days": 30
      }
    }
  ]
}"#,
        },
        BucketConfigTemplate {
            id: "tier_ia_30d_glacier_90d",
            json: r#"{
  "rules": [
    {
      "id": "tier-archive-30d-90d",
      "status": "Enabled",
      "filter": {
        "prefix": "archive/"
      },
      "transitions": [
        {
          "days": 30,
          "storage_class": "STANDARD_IA"
        },
        {
          "days": 90,
          "storage_class": "GLACIER"
        }
      ]
    }
  ]
}"#,
        },
    ]
}

// ---------------------------------------------------------------------------
// Raw response capture & strict XML whitelist inspector (fixes Codex P1-3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CapturedResponse {
    status: u16,
    /// `(lowercase_header_name, utf8_value_or_none_if_non_utf8)` captured via `iter_bytes()`.
    headers: Vec<(String, Option<String>)>,
    body: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct RawResponseCapture {
    slot: Arc<Mutex<Option<CapturedResponse>>>,
}

impl RawResponseCapture {
    fn new() -> (Self, Arc<Mutex<Option<CapturedResponse>>>) {
        let slot = Arc::new(Mutex::new(None));
        (Self { slot: slot.clone() }, slot)
    }
}

impl Intercept for RawResponseCapture {
    fn name(&self) -> &'static str {
        "supas3-bucket-config-raw-capture"
    }

    fn read_after_deserialization(
        &self,
        context: &AfterDeserializationInterceptorContextRef<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> std::result::Result<(), BoxError> {
        let response = context.response();
        let captured = CapturedResponse {
            status: response.status().as_u16(),
            headers: response
                .headers()
                .iter_bytes()
                .map(|(k, v)| {
                    (
                        k.to_ascii_lowercase(),
                        std::str::from_utf8(v).ok().map(str::to_string),
                    )
                })
                .collect(),
            body: response.body().bytes().map(|b| b.to_vec()),
        };
        let mut guard = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(captured);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum XmlConfigKind {
    Cors,
    Lifecycle,
}

fn inspect_response_headers(
    headers: &[(String, Option<String>)],
    kind: XmlConfigKind,
) -> std::result::Result<(), String> {
    for (name, val) in headers {
        if !name.starts_with("x-amz-") {
            continue;
        }
        if val.is_none() {
            return Err(format!(
                "Response contains non-UTF-8 S3 configuration header '{name}'"
            ));
        }
        let allowed = matches!(
            name.as_str(),
            "x-amz-request-id"
                | "x-amz-id-2"
                | "x-amz-bucket-region"
                | "x-amz-trace-id"
                | "x-amz-date"
                | "x-amz-version-id"
                | "x-amz-expected-bucket-owner"
                | "x-amz-server-side-encryption"
                | "x-amz-content-sha256"
        ) || name.starts_with("x-amz-checksum-")
            || name.starts_with("x-amz-cf-")
            || name.starts_with("x-amz-server-side-encryption-")
            || (matches!(kind, XmlConfigKind::Lifecycle)
                && name == "x-amz-transition-default-minimum-object-size");
        if !allowed {
            return Err(format!(
                "Response contains unrecognized S3 configuration header '{name}'"
            ));
        }
    }
    Ok(())
}

fn is_allowed_xml_path(kind: XmlConfigKind, path: &[&str]) -> bool {
    match kind {
        XmlConfigKind::Cors => matches!(
            path,
            ["CORSConfiguration"]
                | ["CORSConfiguration", "CORSRule"]
                | ["CORSConfiguration", "CORSRule", "ID"]
                | ["CORSConfiguration", "CORSRule", "AllowedOrigin"]
                | ["CORSConfiguration", "CORSRule", "AllowedMethod"]
                | ["CORSConfiguration", "CORSRule", "AllowedHeader"]
                | ["CORSConfiguration", "CORSRule", "ExposeHeader"]
                | ["CORSConfiguration", "CORSRule", "MaxAgeSeconds"]
        ),
        XmlConfigKind::Lifecycle => matches!(
            path,
            ["LifecycleConfiguration"]
                | ["LifecycleConfiguration", "Rule"]
                | ["LifecycleConfiguration", "Rule", "ID"]
                | ["LifecycleConfiguration", "Rule", "Prefix"]
                | ["LifecycleConfiguration", "Rule", "Status"]
                | ["LifecycleConfiguration", "Rule", "Filter"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Prefix"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "ObjectSizeGreaterThan"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "ObjectSizeLessThan"
                ]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag", "Key"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag", "Value"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Prefix"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "ObjectSizeGreaterThan"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "ObjectSizeLessThan"
                ]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Tag"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "Tag",
                    "Key"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Filter",
                    "And",
                    "Tag",
                    "Value"
                ]
                | ["LifecycleConfiguration", "Rule", "Expiration"]
                | ["LifecycleConfiguration", "Rule", "Expiration", "Date"]
                | ["LifecycleConfiguration", "Rule", "Expiration", "Days"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Expiration",
                    "ExpiredObjectDeleteMarker"
                ]
                | ["LifecycleConfiguration", "Rule", "Transition"]
                | ["LifecycleConfiguration", "Rule", "Transition", "Date"]
                | ["LifecycleConfiguration", "Rule", "Transition", "Days"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "Transition",
                    "StorageClass"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition",
                    "NoncurrentDays"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition",
                    "NewerNoncurrentVersions"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition",
                    "StorageClass"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration",
                    "NoncurrentDays"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration",
                    "NewerNoncurrentVersions"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "AbortIncompleteMultipartUpload"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "AbortIncompleteMultipartUpload",
                    "DaysAfterInitiation"
                ]
        ),
    }
}

fn is_repeatable_xml_path(kind: XmlConfigKind, path: &[&str]) -> bool {
    match kind {
        XmlConfigKind::Cors => matches!(
            path,
            ["CORSConfiguration", "CORSRule"]
                | ["CORSConfiguration", "CORSRule", "AllowedOrigin"]
                | ["CORSConfiguration", "CORSRule", "AllowedMethod"]
                | ["CORSConfiguration", "CORSRule", "AllowedHeader"]
                | ["CORSConfiguration", "CORSRule", "ExposeHeader"]
        ),
        XmlConfigKind::Lifecycle => matches!(
            path,
            ["LifecycleConfiguration", "Rule"]
                | ["LifecycleConfiguration", "Rule", "Transition"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition"
                ]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Tag"]
        ),
    }
}

fn is_container_xml_path(kind: XmlConfigKind, path: &[&str]) -> bool {
    match kind {
        XmlConfigKind::Cors => matches!(
            path,
            ["CORSConfiguration"] | ["CORSConfiguration", "CORSRule"]
        ),
        XmlConfigKind::Lifecycle => matches!(
            path,
            ["LifecycleConfiguration"]
                | ["LifecycleConfiguration", "Rule"]
                | ["LifecycleConfiguration", "Rule", "Filter"]
                | ["LifecycleConfiguration", "Rule", "Filter", "Tag"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And"]
                | ["LifecycleConfiguration", "Rule", "Filter", "And", "Tag"]
                | ["LifecycleConfiguration", "Rule", "Expiration"]
                | ["LifecycleConfiguration", "Rule", "Transition"]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionTransition"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "NoncurrentVersionExpiration"
                ]
                | [
                    "LifecycleConfiguration",
                    "Rule",
                    "AbortIncompleteMultipartUpload"
                ]
        ),
    }
}

/// Strictly inspects raw S3 XML before trusting SDK deserialization.
/// Rejects unknown elements, duplicate singleton elements, unexpected attributes,
/// CDATA sections, XML comments, non-prologue processing instructions, DOCTYPE
/// declarations, mixed text in containers, or malformed nesting so provider
/// extensions or SDK parser quirks can never silently corrupt or widen rules on save.
fn inspect_raw_xml(xml: &str, kind: XmlConfigKind) -> std::result::Result<(), String> {
    let s = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<String> = Vec::new();
    let mut seen_children: Vec<std::collections::HashSet<String>> = Vec::new();
    let mut saw_root = false;
    let mut saw_xml_decl = false;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            let text = &s[start..i];
            if !text.trim().is_empty() {
                if stack.is_empty() {
                    return Err("Unexpected text outside XML root element".to_string());
                }
                let path_refs: Vec<&str> = stack.iter().map(String::as_str).collect();
                if is_container_xml_path(kind, &path_refs) {
                    return Err(format!(
                        "Unexpected text inside XML container element '<{}>'",
                        path_refs.join("/")
                    ));
                }
            }
            continue;
        }

        // Starts with '<'
        let rest = &s[i..];
        if rest.starts_with("<!--") {
            return Err(
                "XML contains comments that cannot be preserved or parsed losslessly by the SDK"
                    .to_string(),
            );
        }
        if rest.starts_with("<![CDATA[") {
            return Err(
                "XML contains CDATA section that the SDK parser does not deserialize losslessly"
                    .to_string(),
            );
        }
        if rest.starts_with("<?") {
            let Some(end) = rest.find("?>") else {
                return Err("Unterminated XML processing instruction".to_string());
            };
            let pi = &rest[2..end];
            let target = pi.split_whitespace().next().unwrap_or("");
            // XML 1.0 §2.8: only a single lowercase `<?xml ...?>` declaration at the
            // very start of the document is valid; uppercase or mid-document PIs are
            // ignored/truncated by `aws-smithy-xml`.
            if target != "xml" || saw_root || !stack.is_empty() || saw_xml_decl {
                return Err(format!(
                    "Unsupported XML processing instruction '<?{target}'"
                ));
            }
            saw_xml_decl = true;
            i += end + 2;
            continue;
        }
        if rest.starts_with("<!") {
            return Err("Unsupported XML declaration (e.g. DOCTYPE)".to_string());
        }

        if rest.starts_with("</") {
            let Some(close_rel) = rest.find('>') else {
                return Err("Unterminated closing XML tag".to_string());
            };
            let name = rest[2..close_rel].trim();
            let Some(expected) = stack.pop() else {
                return Err(format!("Unexpected closing tag '</{name}>'"));
            };
            seen_children.pop();
            if expected != name {
                return Err(format!(
                    "Mismatched closing tag '</{name}>' (expected '</{expected}>')"
                ));
            }
            i += close_rel + 1;
            continue;
        }

        // Parse opening or self-closing tag respecting quoted attribute values.
        let mut cursor = i + 1;
        let mut quote: Option<u8> = None;
        let mut close_pos = None;
        while cursor < bytes.len() {
            let b = bytes[cursor];
            match quote {
                Some(q) => {
                    if b == q {
                        quote = None;
                    }
                }
                None => {
                    if b == b'"' || b == b'\'' {
                        quote = Some(b);
                    } else if b == b'>' {
                        close_pos = Some(cursor);
                        break;
                    }
                }
            }
            cursor += 1;
        }
        let Some(end_idx) = close_pos else {
            return Err("Unterminated XML start tag".to_string());
        };

        let inner = s[i + 1..end_idx].trim();
        let (tag_body, self_closing) = match inner.strip_suffix('/') {
            Some(stripped) => (stripped.trim_end(), true),
            None => (inner, false),
        };
        if tag_body.is_empty() {
            return Err("Empty XML tag".to_string());
        }

        let name_end = tag_body
            .find(|c: char| c.is_whitespace())
            .unwrap_or(tag_body.len());
        let elem_name = &tag_body[..name_end];
        let attrs_raw = tag_body[name_end..].trim();

        if stack.is_empty() {
            if saw_root {
                return Err("Multiple XML root elements".to_string());
            }
            saw_root = true;
        }

        stack.push(elem_name.to_string());
        let path_refs: Vec<&str> = stack.iter().map(String::as_str).collect();
        if !is_allowed_xml_path(kind, &path_refs) {
            return Err(format!(
                "Unrecognized XML element '<{}>' (SDK would silently drop it on save)",
                path_refs.join("/")
            ));
        }

        // Reject duplicate singleton elements (aws-sdk-s3 overwrites earlier siblings via last-write-wins).
        if let Some(parent_seen) = seen_children.last_mut() {
            if !is_repeatable_xml_path(kind, &path_refs)
                && !parent_seen.insert(elem_name.to_string())
            {
                return Err(format!(
                    "Duplicate singleton XML element '<{}>' (SDK would silently discard earlier value)",
                    path_refs.join("/")
                ));
            }
        }

        // Inspect attributes: only `xmlns` / `xmlns:*` on the root element are accepted.
        if !attrs_raw.is_empty() {
            let is_root = stack.len() == 1;
            inspect_xml_attributes(attrs_raw, &path_refs, is_root)?;
        }

        if self_closing {
            stack.pop();
        } else {
            seen_children.push(std::collections::HashSet::new());
        }
        i = end_idx + 1;
    }

    if !stack.is_empty() {
        return Err(format!("Unclosed XML element '<{}>'", stack.join("/")));
    }
    if !saw_root {
        return Err("Empty XML response body".to_string());
    }
    Ok(())
}

fn inspect_xml_attributes(
    attrs: &str,
    path: &[&str],
    is_root: bool,
) -> std::result::Result<(), String> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let attr_name = &attrs[name_start..i];
        if attr_name.is_empty() {
            return Err(format!("Malformed XML attribute on '<{}>'", path.join("/")));
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(format!(
                "Malformed XML attribute '{attr_name}' on '<{}>'",
                path.join("/")
            ));
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            return Err(format!(
                "Unquoted XML attribute '{attr_name}' on '<{}>'",
                path.join("/")
            ));
        }
        let q = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != q {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(format!(
                "Unterminated value for XML attribute '{attr_name}' on '<{}>'",
                path.join("/")
            ));
        }
        let _val = &attrs[val_start..i];
        i += 1;

        let allowed_xmlns = is_root && (attr_name == "xmlns" || attr_name.starts_with("xmlns:"));
        if !allowed_xmlns {
            return Err(format!(
                "Unrecognized XML attribute '@{attr_name}' on '<{}>' (SDK would drop it on save)",
                path.join("/")
            ));
        }
    }
    Ok(())
}

fn verify_captured_response(
    slot: &Arc<Mutex<Option<CapturedResponse>>>,
    kind: XmlConfigKind,
) -> std::result::Result<String, (String, String)> {
    let captured = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(captured) = captured else {
        return Err((
            String::new(),
            "Raw HTTP response could not be captured for lossless verification.".to_string(),
        ));
    };
    let Some(body_bytes) = captured.body else {
        return Err((
            String::new(),
            format!(
                "Raw HTTP {} response body was not buffered in memory and cannot be verified losslessly.",
                captured.status
            ),
        ));
    };
    let raw_xml = match String::from_utf8(body_bytes) {
        Ok(text) => text,
        Err(_) => {
            return Err((
                "<binary or non-UTF-8 response body>".to_string(),
                "Response body is not valid UTF-8 XML and cannot be edited safely.".to_string(),
            ));
        }
    };
    if let Err(reason) = inspect_response_headers(&captured.headers, kind) {
        return Err((raw_xml, reason));
    }
    if let Err(reason) = inspect_raw_xml(&raw_xml, kind) {
        return Err((raw_xml, reason));
    }
    Ok(raw_xml)
}

// ---------------------------------------------------------------------------
// Core read/write helpers (testable with a direct Client)
// ---------------------------------------------------------------------------

fn is_exact_missing_code<E: ProvideErrorMetadata>(
    error: &aws_sdk_s3::error::SdkError<E>,
    expected_code: &str,
) -> bool {
    error
        .as_service_error()
        .and_then(|service| service.code())
        .is_some_and(|code| code.eq_ignore_ascii_case(expected_code))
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

pub(crate) async fn write_bucket_cors_with_client(
    client: &Client,
    bucket: &str,
    config_json: Option<&str>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    let _write = CORS_WRITES.lock().await;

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

pub(crate) async fn read_bucket_lifecycle_with_client(
    client: &Client,
    bucket: &str,
) -> Result<BucketConfigRead<LifecycleConfigDto>> {
    let (capture, slot) = RawResponseCapture::new();
    let response = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .get_bucket_lifecycle_configuration()
            .bucket(bucket)
            .customize()
            .interceptor(capture)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading bucket lifecycle configuration timed out.".into()))?;

    match response {
        Ok(output) => {
            let raw_xml = match verify_captured_response(&slot, XmlConfigKind::Lifecycle) {
                Ok(xml) => xml,
                Err((raw_content, reason)) => {
                    return Ok(BucketConfigRead::ReadOnly {
                        raw_summary: format!(
                            "{} lifecycle rule(s) (read-only)",
                            output.rules().len()
                        ),
                        raw_content,
                        reason,
                    });
                }
            };
            let dto = match lifecycle_dto_from_sdk(&output) {
                Ok(dto) => dto,
                Err(reason) => {
                    return Ok(BucketConfigRead::ReadOnly {
                        raw_summary: format!(
                            "{} lifecycle rule(s) (read-only)",
                            output.rules().len()
                        ),
                        raw_content: raw_xml,
                        reason,
                    });
                }
            };
            if let Err(err) = validate_lifecycle_dto(&dto) {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: format!("{} lifecycle rule(s) (read-only)", dto.rules.len()),
                    raw_content: raw_xml,
                    reason: format!(
                        "Server returned a lifecycle configuration that cannot be re-validated cleanly: {err}"
                    ),
                });
            }
            let json = canonical_json(&dto)?;
            Ok(BucketConfigRead::Editable { config: dto, json })
        }
        Err(error) if is_exact_missing_code(&error, "NoSuchLifecycleConfiguration") => {
            Ok(BucketConfigRead::Empty)
        }
        Err(error) => match classify_s3_feature_error(&error) {
            S3FeatureErrorKind::AccessDenied
            | S3FeatureErrorKind::Unsupported
            | S3FeatureErrorKind::AclDisabled => {
                Ok(BucketConfigRead::Unavailable(s3_error_message(&error)))
            }
            S3FeatureErrorKind::Other => Err(AppError::S3Error(format!(
                "Could not read bucket lifecycle configuration: {}",
                DisplayErrorContext(&error)
            ))),
        },
    }
}

pub(crate) async fn write_bucket_lifecycle_with_client(
    client: &Client,
    bucket: &str,
    config_json: Option<&str>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    let _write = LIFECYCLE_WRITES.lock().await;

    let parsed_new = match config_json.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => {
            let dto = validate_and_parse_lifecycle_json(raw)?;
            if dto.rules.is_empty() {
                None
            } else {
                Some(dto)
            }
        }
    };

    let current = read_bucket_lifecycle_with_client(client, bucket).await?;
    verify_expected_bucket_config("lifecycle", current, expected)?;

    match parsed_new {
        None => {
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client.delete_bucket_lifecycle().bucket(bucket).send(),
            )
            .await
            .map_err(|_| {
                AppError::S3Error("Deleting bucket lifecycle configuration timed out.".into())
            })?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not delete bucket lifecycle configuration: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
        Some(dto) => {
            let (sdk_cfg, min_size) = lifecycle_sdk_from_dto(&dto)?;
            tokio::time::timeout(
                BUCKET_CONFIG_TIMEOUT,
                client
                    .put_bucket_lifecycle_configuration()
                    .bucket(bucket)
                    .lifecycle_configuration(sdk_cfg)
                    .set_transition_default_minimum_object_size(min_size)
                    .send(),
            )
            .await
            .map_err(|_| {
                AppError::S3Error("Saving bucket lifecycle configuration timed out.".into())
            })?
            .map_err(|error| {
                AppError::S3Error(format!(
                    "Could not save bucket lifecycle configuration: {}",
                    DisplayErrorContext(&error)
                ))
            })?;
        }
    }

    Ok(())
}

fn verify_expected_bucket_config<T>(
    label: &str,
    current: BucketConfigRead<T>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    match current {
        BucketConfigRead::ReadOnly { reason, .. } => Err(AppError::ConfigError(format!(
            "Refusing to modify this bucket's {label} configuration because it contains unsupported fields and is read-only ({reason})."
        ))),
        BucketConfigRead::Unavailable(msg) => Err(AppError::S3Error(format!(
            "Cannot modify this bucket's {label} configuration because the current configuration could not be read: {msg}"
        ))),
        BucketConfigRead::Empty => match expected {
            ExpectedBucketConfig::Absent => Ok(()),
            ExpectedBucketConfig::Present(_) => Err(AppError::ConfigError(format!(
                "The bucket's {label} configuration was removed since it was opened. Reload before saving."
            ))),
        },
        BucketConfigRead::Editable { json, .. } => match expected {
            ExpectedBucketConfig::Absent => Err(AppError::ConfigError(format!(
                "A {label} configuration was added to this bucket since it was opened. Reload before saving."
            ))),
            ExpectedBucketConfig::Present(expected_json) if expected_json == &json => Ok(()),
            ExpectedBucketConfig::Present(_) => Err(AppError::ConfigError(format!(
                "The bucket's {label} configuration changed since it was opened. Reload before saving."
            ))),
        },
    }
}

// ---------------------------------------------------------------------------
// Public command entrypoints
// ---------------------------------------------------------------------------

pub async fn get_bucket_cors(
    bucket_name: String,
    bucket_region: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BucketConfigRead<CorsConfigDto>> {
    let (profile, client, _) = selected_client(
        &expected_profile_id,
        bucket_region.as_deref(),
        &profile_state,
        &s3_state,
    )
    .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket_name)?;
    read_bucket_cors_with_client(&client, &bucket_name).await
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
    let (profile, client, _) = selected_client(
        &expected_profile_id,
        bucket_region.as_deref(),
        &profile_state,
        &s3_state,
    )
    .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket_name)?;
    write_bucket_cors_with_client(&client, &bucket_name, config_json.as_deref(), &expected).await
}

pub async fn get_bucket_lifecycle(
    bucket_name: String,
    bucket_region: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BucketConfigRead<LifecycleConfigDto>> {
    let (profile, client, _) = selected_client(
        &expected_profile_id,
        bucket_region.as_deref(),
        &profile_state,
        &s3_state,
    )
    .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket_name)?;
    read_bucket_lifecycle_with_client(&client, &bucket_name).await
}

#[allow(clippy::too_many_arguments)]
pub async fn put_bucket_lifecycle(
    bucket_name: String,
    bucket_region: Option<String>,
    config_json: Option<String>,
    expected: ExpectedBucketConfig,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<()> {
    let (profile, client, _) = selected_client(
        &expected_profile_id,
        bucket_region.as_deref(),
        &profile_state,
        &s3_state,
    )
    .await?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket_name)?;
    write_bucket_lifecycle_with_client(&client, &bucket_name, config_json.as_deref(), &expected)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{header, response, scripted_endpoint};
    use crate::credentials::WriteGuard;
    use crate::s3::guard::WriteGuardInterceptor;

    fn test_client(endpoint: &str, guard: Option<WriteGuard>) -> Client {
        let mut builder = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "AKIA", "SECRET", None, None, "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard().with_max_attempts(1));
        if let Some(guard) = guard {
            builder = builder.interceptor(WriteGuardInterceptor::new(guard));
        }
        Client::from_conf(builder.build())
    }

    #[test]
    fn templates_and_deny_unknown_fields_validate_strictly() {
        for tpl in cors_templates() {
            validate_and_parse_cors_json(tpl.json).expect(tpl.id);
        }
        for tpl in lifecycle_templates() {
            validate_and_parse_lifecycle_json(tpl.json).expect(tpl.id);
        }
        // Typo in field name must be rejected by #[serde(deny_unknown_fields)].
        let typo_cors = r#"{"rules":[{"allowed_origins":["*"],"allowed_methods":["GET"],"max_age_second":60}]}"#;
        assert!(validate_and_parse_cors_json(typo_cors).is_err());

        let typo_lc = r#"{"rules":[{"status":"Enabled","filter":{},"expirations":{"days":10}}]}"#;
        assert!(validate_and_parse_lifecycle_json(typo_lc).is_err());
    }

    #[tokio::test]
    async fn cors_round_trip_unknown_xml_readonly_and_exact_404_distinction() {
        let valid_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CORSConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <CORSRule>
    <ID>rule-1</ID>
    <AllowedOrigin>https://app.example.com</AllowedOrigin>
    <AllowedMethod>GET</AllowedMethod>
    <AllowedMethod>HEAD</AllowedMethod>
    <AllowedHeader>*</AllowedHeader>
    <ExposeHeader>ETag</ExposeHeader>
    <MaxAgeSeconds>3600</MaxAgeSeconds>
  </CORSRule>
</CORSConfiguration>"#;

        let unknown_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CORSConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <CORSRule>
    <AllowedOrigin>https://app.example.com</AllowedOrigin>
    <AllowedMethod>GET</AllowedMethod>
    <VendorVaryOrigin>true</VendorVaryOrigin>
  </CORSRule>
</CORSConfiguration>"#;

        let no_such_cors = r#"<Error><Code>NoSuchCORSConfiguration</Code><Message>The CORS configuration does not exist</Message></Error>"#;
        let no_such_bucket = r#"<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message></Error>"#;

        let (endpoint, server) = scripted_endpoint(vec![
            // 1. Valid CORS read -> Editable
            response(200, "Content-Type: application/xml\r\n", valid_xml),
            // 2. Write with matching expected -> re-reads valid_xml, then PUT with Content-MD5
            response(200, "Content-Type: application/xml\r\n", valid_xml),
            response(200, "", ""),
            // 3. Unknown XML field -> GET returns ReadOnly
            response(200, "Content-Type: application/xml\r\n", unknown_xml),
            // 4. Subsequent PUT and DELETE against live unknown XML MUST be refused by backend!
            response(200, "Content-Type: application/xml\r\n", unknown_xml),
            response(200, "Content-Type: application/xml\r\n", unknown_xml),
            // 5. NoSuchCORSConfiguration -> Empty; NoSuchBucket 404 -> Err!
            response(404, "Content-Type: application/xml\r\n", no_such_cors),
            response(404, "Content-Type: application/xml\r\n", no_such_bucket),
        ])
        .await;

        let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

        let read = read_bucket_cors_with_client(&client, "b").await.unwrap();
        let BucketConfigRead::Editable { config, json } = read else {
            panic!("expected Editable, got {read:?}");
        };
        assert_eq!(config.rules.len(), 1);
        assert_eq!(config.rules[0].id.as_deref(), Some("rule-1"));

        write_bucket_cors_with_client(
            &client,
            "b",
            Some(&json),
            &ExpectedBucketConfig::Present(json.clone()),
        )
        .await
        .unwrap();

        let ro = read_bucket_cors_with_client(&client, "b").await.unwrap();
        assert!(
            matches!(ro, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("VendorVaryOrigin")),
            "expected ReadOnly mentioning VendorVaryOrigin, got {ro:?}"
        );

        // Backend refuses BOTH overwrite and delete when live XML is ReadOnly.
        let put_err = write_bucket_cors_with_client(
            &client,
            "b",
            Some(&json),
            &ExpectedBucketConfig::Present(json.clone()),
        )
        .await
        .unwrap_err();
        assert!(put_err.to_string().contains("read-only"), "{put_err}");

        let del_err =
            write_bucket_cors_with_client(&client, "b", None, &ExpectedBucketConfig::Present(json))
                .await
                .unwrap_err();
        assert!(del_err.to_string().contains("read-only"), "{del_err}");

        let empty = read_bucket_cors_with_client(&client, "b").await.unwrap();
        assert_eq!(empty, BucketConfigRead::Empty);

        let missing_bucket = read_bucket_cors_with_client(&client, "b").await;
        assert!(
            missing_bucket.is_err(),
            "NoSuchBucket 404 must NOT be classified as Empty"
        );

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 8);
        assert!(reqs[2].starts_with("PUT "));
        assert!(header(&reqs[2], "content-md5").is_some());
    }

    #[tokio::test]
    async fn lifecycle_preserves_min_object_size_header_and_downgrades_unknown_enum_or_xml() {
        let full_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Rule>
    <ID>r-modern</ID>
    <Status>Enabled</Status>
    <Filter>
      <And>
        <Prefix>logs/</Prefix>
        <Tag><Key>env</Key><Value>prod</Value></Tag>
        <ObjectSizeGreaterThan>1024</ObjectSizeGreaterThan>
      </And>
    </Filter>
    <Transition>
      <Days>30</Days>
      <StorageClass>STANDARD_IA</StorageClass>
    </Transition>
    <NoncurrentVersionExpiration>
      <NoncurrentDays>90</NoncurrentDays>
      <NewerNoncurrentVersions>3</NewerNoncurrentVersions>
    </NoncurrentVersionExpiration>
    <AbortIncompleteMultipartUpload>
      <DaysAfterInitiation>7</DaysAfterInitiation>
    </AbortIncompleteMultipartUpload>
  </Rule>
  <Rule>
    <ID>r-legacy</ID>
    <Prefix>old/</Prefix>
    <Status>Disabled</Status>
    <Expiration>
      <Date>2027-01-01T00:00:00Z</Date>
    </Expiration>
  </Rule>
</LifecycleConfiguration>"#;

        let unknown_sc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Rule>
    <ID>r-future</ID>
    <Status>Enabled</Status>
    <Filter/>
    <Transition>
      <Days>30</Days>
      <StorageClass>QUANTUM_VAULT</StorageClass>
    </Transition>
  </Rule>
</LifecycleConfiguration>"#;

        let unknown_attr_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Rule vendor="oss">
    <ID>r-attr</ID>
    <Status>Enabled</Status>
    <Filter/>
    <Expiration><Days>7</Days></Expiration>
  </Rule>
</LifecycleConfiguration>"#;

        let (endpoint, server) = scripted_endpoint(vec![
            // 1. Read with all_storage_classes_128K
            response(
                200,
                "Content-Type: application/xml\r\nx-amz-transition-default-minimum-object-size: all_storage_classes_128K\r\n",
                full_xml,
            ),
            // 2. Write updates to varies_by_storage_class -> re-read + PUT
            response(
                200,
                "Content-Type: application/xml\r\nx-amz-transition-default-minimum-object-size: all_storage_classes_128K\r\n",
                full_xml,
            ),
            response(200, "", ""),
            // 3. Unknown TransitionDefaultMinimumObjectSize header -> ReadOnly
            response(
                200,
                "Content-Type: application/xml\r\nx-amz-transition-default-minimum-object-size: future_mode_256K\r\n",
                full_xml,
            ),
            // 4. Unknown TransitionStorageClass enum -> ReadOnly
            response(200, "Content-Type: application/xml\r\n", unknown_sc_xml),
            // 5. Unknown XML attribute -> ReadOnly
            response(200, "Content-Type: application/xml\r\n", unknown_attr_xml),
            // 6. Delete with Expected::Absent when live is Present -> conflict rejected
            response(200, "Content-Type: application/xml\r\n", full_xml),
        ])
        .await;

        let client = test_client(&endpoint, Some(WriteGuard::OssForbidOverwrite));

        let read = read_bucket_lifecycle_with_client(&client, "b")
            .await
            .unwrap();
        let BucketConfigRead::Editable { mut config, json } = read else {
            panic!("expected Editable, got {read:?}");
        };
        assert_eq!(
            config.transition_default_minimum_object_size,
            Some(TransitionDefaultMinSizeDto::AllStorageClasses128K)
        );
        assert_eq!(config.rules.len(), 2);
        assert_eq!(config.rules[0].id.as_deref(), Some("r-modern"));
        assert_eq!(config.rules[1].prefix.as_deref(), Some("old/"));

        config.transition_default_minimum_object_size =
            Some(TransitionDefaultMinSizeDto::VariesByStorageClass);
        let updated_json = canonical_json(&config).unwrap();
        write_bucket_lifecycle_with_client(
            &client,
            "b",
            Some(&updated_json),
            &ExpectedBucketConfig::Present(json),
        )
        .await
        .unwrap();

        let ro_min_size = read_bucket_lifecycle_with_client(&client, "b")
            .await
            .unwrap();
        assert!(
            matches!(ro_min_size, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("future_mode_256K")),
            "{ro_min_size:?}"
        );

        let ro_sc = read_bucket_lifecycle_with_client(&client, "b")
            .await
            .unwrap();
        assert!(
            matches!(ro_sc, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("QUANTUM_VAULT")),
            "{ro_sc:?}"
        );

        let ro_attr = read_bucket_lifecycle_with_client(&client, "b")
            .await
            .unwrap();
        assert!(
            matches!(ro_attr, BucketConfigRead::ReadOnly { ref reason, .. } if reason.contains("@vendor")),
            "{ro_attr:?}"
        );

        let del_conflict =
            write_bucket_lifecycle_with_client(&client, "b", None, &ExpectedBucketConfig::Absent)
                .await
                .unwrap_err();
        assert!(del_conflict.to_string().contains("added"), "{del_conflict}");

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 7);
        assert_eq!(
            header(&reqs[2], "x-amz-transition-default-minimum-object-size"),
            Some("varies_by_storage_class")
        );
        assert!(header(&reqs[2], "content-md5").is_some());
    }

    #[test]
    fn raw_xml_inspector_rejects_cdata_comments_uppercase_pi_duplicates_and_mixed_text() {
        // CDATA inside <Prefix> would be silently deserialized as "" by aws-smithy-xml.
        assert!(inspect_raw_xml(
            "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Prefix><![CDATA[logs/]]></Prefix></Filter><Expiration><Days>30</Days></Expiration></Rule></LifecycleConfiguration>",
            XmlConfigKind::Lifecycle,
        )
        .is_err());

        // Comment inside <Prefix> would truncate text after comment in aws-smithy-xml.
        assert!(inspect_raw_xml(
            "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Prefix>logs/<!-- note -->tmp/</Prefix></Filter><Expiration><Days>30</Days></Expiration></Rule></LifecycleConfiguration>",
            XmlConfigKind::Lifecycle,
        )
        .is_err());

        // Uppercase <?XML ...?> or mid-document <?xml ...?> must be rejected.
        assert!(inspect_raw_xml(
            "<?XML version=\"1.0\"?><CORSConfiguration><CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
            XmlConfigKind::Cors,
        )
        .is_err());
        assert!(inspect_raw_xml(
            "<CORSConfiguration><?xml version=\"1.0\"?><CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
            XmlConfigKind::Cors,
        )
        .is_err());

        // Valid lowercase prologue <?xml ...?> is accepted.
        assert!(inspect_raw_xml(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CORSConfiguration><CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
            XmlConfigKind::Cors,
        )
        .is_ok());

        // Duplicate singleton <Expiration> or <Filter><Tag> must be rejected (last-write-wins loss).
        assert!(inspect_raw_xml(
            "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Prefix>a/</Prefix></Filter><Expiration><Days>7</Days></Expiration><Expiration><Days>30</Days></Expiration></Rule></LifecycleConfiguration>",
            XmlConfigKind::Lifecycle,
        )
        .is_err());
        assert!(inspect_raw_xml(
            "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><Tag><Key>a</Key><Value>1</Value></Tag><Tag><Key>b</Key><Value>2</Value></Tag></Filter><Expiration><Days>7</Days></Expiration></Rule></LifecycleConfiguration>",
            XmlConfigKind::Lifecycle,
        )
        .is_err());

        // Multiple <And><Tag> siblings ARE repeatable and accepted.
        assert!(inspect_raw_xml(
            "<LifecycleConfiguration><Rule><ID>r1</ID><Status>Enabled</Status><Filter><And><Tag><Key>a</Key><Value>1</Value></Tag><Tag><Key>b</Key><Value>2</Value></Tag></And></Filter><Expiration><Days>7</Days></Expiration></Rule></LifecycleConfiguration>",
            XmlConfigKind::Lifecycle,
        )
        .is_ok());

        // Non-whitespace text inside container element must be rejected.
        assert!(inspect_raw_xml(
            "<CORSConfiguration>stray<CORSRule><AllowedOrigin>*</AllowedOrigin><AllowedMethod>GET</AllowedMethod></CORSRule></CORSConfiguration>",
            XmlConfigKind::Cors,
        )
        .is_err());

        // Non-UTF-8 x-amz-* response header must be rejected.
        assert!(inspect_response_headers(
            &[("x-amz-request-id".into(), None)],
            XmlConfigKind::Cors,
        )
        .is_err());
    }
}
