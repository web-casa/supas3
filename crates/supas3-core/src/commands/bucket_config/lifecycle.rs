// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket Lifecycle DTOs, validation, templates, and read/write commands.

use super::xml::{verify_captured_response, RawResponseCapture, XmlConfigKind};
use super::{
    canonical_json, is_exact_missing_code, verify_expected_bucket_config, BucketConfigRead,
    BucketConfigTemplate, ExpectedBucketConfig, KeyedWriteLocks, BUCKET_CONFIG_TIMEOUT,
};
use crate::commands::context::resolve_selected_bucket_context;
use crate::commands::operations::{
    classify_s3_feature_error, s3_error_message, ObjectTag, S3FeatureErrorKind,
};
use crate::commands::profiles::ProfileState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::types::{
    AbortIncompleteMultipartUpload, BucketLifecycleConfiguration, ExpirationStatus,
    LifecycleExpiration, LifecycleRule, LifecycleRuleAndOperator, LifecycleRuleFilter,
    NoncurrentVersionExpiration, NoncurrentVersionTransition, Tag, Transition,
    TransitionDefaultMinimumObjectSize, TransitionStorageClass,
};
use aws_sdk_s3::Client;
use aws_smithy_types::date_time::Format as DateTimeFormat;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const MAX_LIFECYCLE_RULES: usize = 1_000;
pub const MAX_LIFECYCLE_JSON_BYTES: usize = 256 * 1024;

static LIFECYCLE_WRITES: LazyLock<KeyedWriteLocks<(String, String)>> =
    LazyLock::new(KeyedWriteLocks::new);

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

#[cfg(test)]
pub(crate) async fn write_bucket_lifecycle_with_client(
    client: &Client,
    bucket: &str,
    config_json: Option<&str>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    write_bucket_lifecycle_keyed(client, "test-profile", bucket, config_json, expected).await
}

pub(crate) async fn write_bucket_lifecycle_keyed(
    client: &Client,
    profile_identity: &str,
    bucket: &str,
    config_json: Option<&str>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    let _write = LIFECYCLE_WRITES
        .lock((profile_identity.to_string(), bucket.to_string()))
        .await;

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

pub async fn get_bucket_lifecycle(
    bucket_name: String,
    bucket_region: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BucketConfigRead<LifecycleConfigDto>> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    read_bucket_lifecycle_with_client(&resolved.client, &bucket_name).await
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
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    write_bucket_lifecycle_keyed(
        &resolved.client,
        &resolved.profile.cache_identity(),
        &bucket_name,
        config_json.as_deref(),
        &expected,
    )
    .await
}
