// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bucket Object Lock configuration (`?object-lock`) and object-level WORM
//! Retention (`?retention`) & Legal Hold (`?legal-hold`) with strict raw-XML
//! inspection, version pinning, and irreversible/relaxation safety guards.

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
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata};
use aws_sdk_s3::types::{
    DefaultRetention, ObjectLockConfiguration, ObjectLockEnabled, ObjectLockLegalHold,
    ObjectLockLegalHoldStatus, ObjectLockRetention, ObjectLockRetentionMode, ObjectLockRule,
};
use aws_sdk_s3::Client;
use aws_smithy_types::date_time::Format as DateTimeFormat;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const MAX_VERSION_ID_LEN: usize = 1024;
pub const MAX_DEFAULT_RETENTION_DAYS: i32 = 36_500;
pub const MAX_DEFAULT_RETENTION_YEARS: i32 = 100;

static BUCKET_OBJECT_LOCK_WRITES: LazyLock<KeyedWriteLocks<(String, String)>> =
    LazyLock::new(KeyedWriteLocks::new);

type ObjectVersionLockKey = (String, String, String, String);

static OBJECT_RETENTION_WRITES: LazyLock<KeyedWriteLocks<ObjectVersionLockKey>> =
    LazyLock::new(KeyedWriteLocks::new);

static OBJECT_LEGAL_HOLD_WRITES: LazyLock<KeyedWriteLocks<ObjectVersionLockKey>> =
    LazyLock::new(KeyedWriteLocks::new);

/// S3 Object Lock retention mode (`GOVERNANCE` or `COMPLIANCE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectRetentionMode {
    #[serde(rename = "GOVERNANCE")]
    Governance,
    #[serde(rename = "COMPLIANCE")]
    Compliance,
}

impl ObjectRetentionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Governance => "GOVERNANCE",
            Self::Compliance => "COMPLIANCE",
        }
    }

    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw {
            "GOVERNANCE" => Some(Self::Governance),
            "COMPLIANCE" => Some(Self::Compliance),
            _ => None,
        }
    }

    fn to_sdk(self) -> ObjectLockRetentionMode {
        match self {
            Self::Governance => ObjectLockRetentionMode::Governance,
            Self::Compliance => ObjectLockRetentionMode::Compliance,
        }
    }
}

/// Bucket-level default Object Lock retention rule (`days` XOR `years`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultRetentionDto {
    pub mode: ObjectRetentionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub years: Option<i32>,
}

impl DefaultRetentionDto {
    pub fn validate(&self) -> Result<()> {
        match (self.days, self.years) {
            (Some(d), None) if (1..=MAX_DEFAULT_RETENTION_DAYS).contains(&d) => Ok(()),
            (None, Some(y)) if (1..=MAX_DEFAULT_RETENTION_YEARS).contains(&y) => Ok(()),
            (Some(_), Some(_)) => Err(AppError::ConfigError(
                "Default retention must specify either days or years, not both.".into(),
            )),
            (None, None) => Err(AppError::ConfigError(
                "Default retention must specify a positive number of days or years.".into(),
            )),
            _ => Err(AppError::ConfigError(format!(
                "Default retention must be 1..={MAX_DEFAULT_RETENTION_DAYS} days or 1..={MAX_DEFAULT_RETENTION_YEARS} years."
            ))),
        }
    }

    const fn min_days_bound(&self) -> i64 {
        if let Some(d) = self.days {
            d as i64
        } else if let Some(y) = self.years {
            (y as i64) * 365
        } else {
            0
        }
    }

    const fn max_days_bound(&self) -> i64 {
        if let Some(d) = self.days {
            d as i64
        } else if let Some(y) = self.years {
            (y as i64) * 366
        } else {
            0
        }
    }

    /// Conservatively returns `true` if `next` may shorten `self`'s duration
    /// (including ambiguous `years -> days` conversions across leap years).
    pub const fn shortened_by(&self, next: &Self) -> bool {
        match (self.days, self.years, next.days, next.years) {
            (Some(d1), None, Some(d2), None) => d2 < d1,
            (None, Some(y1), None, Some(y2)) => y2 < y1,
            _ => next.min_days_bound() < self.max_days_bound(),
        }
    }
}

/// Bucket-level Object Lock configuration (`ObjectLockEnabled == Enabled`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BucketObjectLockConfigDto {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_retention: Option<DefaultRetentionDto>,
}

impl BucketObjectLockConfigDto {
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Err(AppError::ConfigError(
                "S3 Object Lock cannot be disabled once enabled on a bucket.".into(),
            ));
        }
        if let Some(rule) = &self.default_retention {
            rule.validate()?;
        }
        Ok(())
    }

    /// Whether transitioning from `prev` (`None` = `Empty`) to `self` requires
    /// irreversible-action confirmation (enabling Object Lock or setting
    /// default retention to `COMPLIANCE`).
    pub fn requires_irreversible_confirmation(&self, prev: Option<&Self>) -> bool {
        if prev.is_none() {
            return true;
        }
        if let Some(next_ret) = &self.default_retention {
            if next_ret.mode == ObjectRetentionMode::Compliance {
                let same_or_tighter_existing_compliance = prev
                    .and_then(|p| p.default_retention.as_ref())
                    .is_some_and(|p_ret| {
                        p_ret.mode == ObjectRetentionMode::Compliance && p_ret == next_ret
                    });
                if !same_or_tighter_existing_compliance {
                    return true;
                }
            }
        }
        false
    }

    /// Whether transitioning from `prev` to `self` weakens existing default
    /// retention (removing default retention, downgrading `COMPLIANCE` ->
    /// `GOVERNANCE`, or shortening the retention period).
    pub fn relaxes_from(&self, prev: Option<&Self>) -> bool {
        let Some(prev_ret) = prev.and_then(|p| p.default_retention.as_ref()) else {
            return false;
        };
        let Some(next_ret) = &self.default_retention else {
            return true;
        };
        if prev_ret.mode == ObjectRetentionMode::Compliance
            && next_ret.mode == ObjectRetentionMode::Governance
        {
            return true;
        }
        prev_ret.shortened_by(next_ret)
    }

    fn to_sdk(&self) -> Result<ObjectLockConfiguration> {
        self.validate()?;
        let rule = self.default_retention.map(|ret| {
            let default_ret = DefaultRetention::builder()
                .mode(ret.mode.to_sdk())
                .set_days(ret.days)
                .set_years(ret.years)
                .build();
            ObjectLockRule::builder()
                .default_retention(default_ret)
                .build()
        });
        Ok(ObjectLockConfiguration::builder()
            .object_lock_enabled(ObjectLockEnabled::Enabled)
            .set_rule(rule)
            .build())
    }
}

pub(crate) async fn read_object_lock_configuration_with_client(
    client: &Client,
    bucket: &str,
) -> Result<BucketConfigRead<BucketObjectLockConfigDto>> {
    let (capture, slot) = RawResponseCapture::new();
    let response = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .get_object_lock_configuration()
            .bucket(bucket)
            .customize()
            .interceptor(capture)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading bucket Object Lock configuration timed out.".into()))?;

    match response {
        Ok(output) => {
            let raw_xml =
                match verify_captured_response(&slot, XmlConfigKind::ObjectLockConfiguration) {
                    Ok(xml) => xml,
                    Err((raw_content, reason)) => {
                        return Ok(BucketConfigRead::ReadOnly {
                            raw_summary: "Bucket Object Lock configuration (read-only)".into(),
                            raw_content,
                            reason,
                        });
                    }
                };
            let Some(cfg) = output.object_lock_configuration() else {
                return Ok(BucketConfigRead::Empty);
            };
            let Some(enabled_enum) = cfg.object_lock_enabled() else {
                // Some S3-compatible servers return HTTP 200 `<ObjectLockConfiguration/>`
                // when Object Lock is not enabled on the bucket.
                if cfg.rule().is_none() {
                    return Ok(BucketConfigRead::Empty);
                }
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: "Object Lock configuration without enabled flag (read-only)"
                        .into(),
                    raw_content: raw_xml,
                    reason: "ObjectLockConfiguration has a Rule without ObjectLockEnabled.".into(),
                });
            };
            if enabled_enum.as_str() != "Enabled" {
                return Ok(BucketConfigRead::ReadOnly {
                    raw_summary: format!(
                        "Object Lock state '{}' (read-only)",
                        enabled_enum.as_str()
                    ),
                    raw_content: raw_xml,
                    reason: format!(
                        "Unrecognized ObjectLockEnabled value '{}'.",
                        enabled_enum.as_str()
                    ),
                });
            }
            let default_retention = match cfg.rule().and_then(|r| r.default_retention()) {
                None => None,
                Some(ret) => {
                    if ret.default_event_hold().is_some() {
                        return Ok(BucketConfigRead::ReadOnly {
                            raw_summary: "Object Lock with DefaultEventHold (read-only)".into(),
                            raw_content: raw_xml,
                            reason: "Configuration contains DefaultEventHold, which would be dropped on save.".into(),
                        });
                    }
                    let Some(mode_raw) = ret.mode().map(|m| m.as_str()) else {
                        return Ok(BucketConfigRead::ReadOnly {
                            raw_summary: "Object Lock default retention without mode (read-only)"
                                .into(),
                            raw_content: raw_xml,
                            reason: "DefaultRetention is missing Mode.".into(),
                        });
                    };
                    let Some(mode) = ObjectRetentionMode::from_wire(mode_raw) else {
                        return Ok(BucketConfigRead::ReadOnly {
                            raw_summary: format!("Object Lock mode '{mode_raw}' (read-only)"),
                            raw_content: raw_xml,
                            reason: format!("Unrecognized DefaultRetention Mode '{mode_raw}'."),
                        });
                    };
                    let candidate = DefaultRetentionDto {
                        mode,
                        days: ret.days(),
                        years: ret.years(),
                    };
                    if let Err(err) = candidate.validate() {
                        return Ok(BucketConfigRead::ReadOnly {
                            raw_summary: "Object Lock default retention (read-only)".into(),
                            raw_content: raw_xml,
                            reason: format!(
                                "Server returned DefaultRetention that cannot be re-validated cleanly: {err}"
                            ),
                        });
                    }
                    Some(candidate)
                }
            };
            let dto = BucketObjectLockConfigDto {
                enabled: true,
                default_retention,
            };
            let json = canonical_json(&dto)?;
            Ok(BucketConfigRead::Editable { config: dto, json })
        }
        Err(error) if is_exact_missing_code(&error, "ObjectLockConfigurationNotFoundError") => {
            Ok(BucketConfigRead::Empty)
        }
        Err(error) => match classify_s3_feature_error(&error) {
            S3FeatureErrorKind::AccessDenied
            | S3FeatureErrorKind::Unsupported
            | S3FeatureErrorKind::AclDisabled => {
                Ok(BucketConfigRead::Unavailable(s3_error_message(&error)))
            }
            S3FeatureErrorKind::Other => Err(AppError::S3Error(format!(
                "Could not read bucket Object Lock configuration: {}",
                DisplayErrorContext(&error)
            ))),
        },
    }
}

#[cfg(test)]
pub(crate) async fn write_object_lock_configuration_with_client(
    client: &Client,
    bucket: &str,
    config: &BucketObjectLockConfigDto,
    expected: &ExpectedBucketConfig,
    confirm_irreversible: bool,
    confirm_relaxation: bool,
) -> Result<()> {
    write_object_lock_configuration_keyed(
        client,
        "test-profile",
        bucket,
        config,
        expected,
        confirm_irreversible,
        confirm_relaxation,
    )
    .await
}

pub(crate) async fn write_object_lock_configuration_keyed(
    client: &Client,
    profile_identity: &str,
    bucket: &str,
    config: &BucketObjectLockConfigDto,
    expected: &ExpectedBucketConfig,
    confirm_irreversible: bool,
    confirm_relaxation: bool,
) -> Result<()> {
    let _write = BUCKET_OBJECT_LOCK_WRITES
        .lock((profile_identity.to_string(), bucket.to_string()))
        .await;

    let sdk_cfg = config.to_sdk()?;

    let current = read_object_lock_configuration_with_client(client, bucket).await?;
    let prev_dto = match &current {
        BucketConfigRead::Editable { config, .. } => Some(config.clone()),
        _ => None,
    };
    verify_expected_bucket_config("Object Lock", current, expected)?;

    if config.requires_irreversible_confirmation(prev_dto.as_ref()) && !confirm_irreversible {
        return Err(AppError::ConfigError(
            "Enabling Object Lock or setting COMPLIANCE default retention is irreversible and requires explicit confirmation.".into(),
        ));
    }
    if config.relaxes_from(prev_dto.as_ref()) && !confirm_relaxation {
        return Err(AppError::ConfigError(
            "Removing, downgrading, or shortening default Object Lock retention requires explicit confirmation.".into(),
        ));
    }

    tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .put_object_lock_configuration()
            .bucket(bucket)
            .object_lock_configuration(sdk_cfg)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Saving bucket Object Lock configuration timed out.".into()))?
    .map_err(|error| {
        AppError::S3Error(format!(
            "Could not save bucket Object Lock configuration: {}",
            DisplayErrorContext(&error)
        ))
    })?;

    Ok(())
}

pub async fn get_object_lock_configuration(
    bucket_name: String,
    bucket_region: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<BucketConfigRead<BucketObjectLockConfigDto>> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    read_object_lock_configuration_with_client(&resolved.client, &bucket_name).await
}

#[allow(clippy::too_many_arguments)]
pub async fn put_object_lock_configuration(
    bucket_name: String,
    bucket_region: Option<String>,
    config: BucketObjectLockConfigDto,
    expected: ExpectedBucketConfig,
    confirm_irreversible: bool,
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
    write_object_lock_configuration_keyed(
        &resolved.client,
        &resolved.profile.cache_identity(),
        &bucket_name,
        &config,
        &expected,
        confirm_irreversible,
        confirm_relaxation,
    )
    .await
}

// ---------------------------------------------------------------------------
// Object-level WORM Retention (`?retention`) & Legal Hold (`?legal-hold`)
// ---------------------------------------------------------------------------

/// Read outcome for object-level Retention or Legal Hold, always carrying the
/// pinned `version_id` when Object Lock is enabled on the bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ObjectLockRead<T> {
    /// Bucket does not have Object Lock enabled (HTTP 400 `InvalidRequest`).
    NotEnabled,
    /// Object version has no Retention / Legal Hold configured (HTTP 404
    /// `NoSuchObjectLockConfiguration` or empty XML container).
    Empty { version_id: String },
    /// Losslessly verified against raw XML and known enum values.
    Editable {
        state: T,
        json: String,
        version_id: String,
    },
    /// Contains unrecognized XML elements (e.g. `<EventHold>`) or unknown enums.
    ReadOnly {
        raw_summary: String,
        raw_content: String,
        reason: String,
        version_id: String,
    },
    /// Service does not implement Object Lock or credentials lack permission.
    Unavailable(String),
}

/// Object version retention state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectRetentionDto {
    pub mode: ObjectRetentionMode,
    pub retain_until_date: String,
}

/// Explicit object retention mutation (`Set` vs `Clear` separated so clearing
/// governance retention never trips future-date validation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObjectRetentionUpdate {
    Set {
        mode: ObjectRetentionMode,
        retain_until_date: String,
    },
    Clear,
}

/// Object version Legal Hold state (`ON` = `true`, `OFF` = `false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectLegalHoldDto {
    pub enabled: bool,
}

pub fn parse_rfc3339_utc(raw: &str) -> Result<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::ConfigError(
            "Enter an RFC 3339 UTC retain-until timestamp (e.g. 2027-01-01T00:00:00Z).".into(),
        ));
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| {
            AppError::ConfigError(format!(
                "Invalid retain-until timestamp '{trimmed}' (use RFC 3339 UTC such as 2027-01-01T00:00:00Z): {err}"
            ))
        })
}

/// Formats an RFC 3339 timestamp into `(utc_display, local_display)`.
pub fn format_rfc3339_utc_and_local(raw: &str) -> Option<(String, String)> {
    let utc = parse_rfc3339_utc(raw).ok()?;
    let utc_str = utc.format("%Y-%m-%d %H:%M:%S UTC").to_string();
    let local_str = utc
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S %:z")
        .to_string();
    Some((utc_str, local_str))
}

/// Returns a canonical RFC 3339 UTC timestamp `days` ahead of now.
pub fn future_rfc3339_after_days(days: i64) -> String {
    (Utc::now() + chrono::Duration::days(days)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Parses an RFC 3339 timestamp into Unix epoch nanoseconds (`i128`) and
/// `is_strictly_future`, plus canonical RFC 3339 UTC formatting (preserving
/// fractional seconds when present so subsecond server retention timestamps
/// are never truncated on round-trip).
pub fn parse_rfc3339_instant(raw: &str) -> Result<(i128, bool, String)> {
    let dt = parse_rfc3339_utc(raw)?;
    let now = Utc::now();
    let nanos = (dt.timestamp() as i128) * 1_000_000_000 + (dt.timestamp_subsec_nanos() as i128);
    let canonical = dt.to_rfc3339_opts(SecondsFormat::AutoSi, true);
    Ok((nanos, dt > now, canonical))
}

fn validate_object_key_and_version_input(
    key: &str,
    version_id: Option<&str>,
) -> Result<Option<String>> {
    if key.is_empty() || key.contains('\0') {
        return Err(AppError::ConfigError(
            "Invalid object key for Object Lock operation.".into(),
        ));
    }
    match version_id {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > MAX_VERSION_ID_LEN
                || trimmed.chars().any(|c| c.is_control())
            {
                return Err(AppError::ConfigError(
                    "Invalid object version ID for Object Lock operation.".into(),
                ));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

/// Pins the target `version_id` for an object-level lock operation.
///
/// The desktop UI (`DetailsPanel` / `VersionsView`) always passes an explicit
/// `version_id` from `ObjectMetadata` or the version row. Only programmatic
/// callers omitting `version_id` fall back to `HeadObject` (which requires
/// `s3:GetObject`), verifying `expected_etag` when supplied.
pub(crate) async fn resolve_pinned_object_version(
    client: &Client,
    bucket: &str,
    key: &str,
    version_id: Option<&str>,
    expected_etag: Option<&str>,
) -> Result<std::result::Result<String, ObjectLockNotVersioned>> {
    if let Some(explicit) = validate_object_key_and_version_input(key, version_id)? {
        return Ok(Ok(explicit));
    }
    let head = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client.head_object().bucket(bucket).key(key).send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Pinning object version via HeadObject timed out.".into()))?
    .map_err(|err| {
        AppError::S3Error(format!(
            "Could not resolve object version for '{key}' (pass an explicit version_id or grant s3:GetObject): {}",
            DisplayErrorContext(&err)
        ))
    })?;

    if let Some(exp) = expected_etag.map(str::trim).filter(|s| !s.is_empty()) {
        let actual = head.e_tag().unwrap_or("");
        if !crate::s3::guard::same_etag(actual, exp) {
            return Err(AppError::ConfigError(
                "The object changed since it was inspected (ETag mismatch). Reload before saving."
                    .into(),
            ));
        }
    }
    match head
        .version_id()
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "null")
    {
        Some(vid) => {
            if vid.len() > MAX_VERSION_ID_LEN || vid.chars().any(|c| c.is_control()) {
                return Err(AppError::S3Error(
                    "Server returned a malformed x-amz-version-id header.".into(),
                ));
            }
            Ok(Ok(vid.to_string()))
        }
        None => Ok(Err(ObjectLockNotVersioned)),
    }
}

pub(crate) struct ObjectLockNotVersioned;

fn is_bucket_object_lock_not_enabled_error<E: ProvideErrorMetadata>(
    error: &aws_sdk_s3::error::SdkError<E>,
) -> bool {
    if is_exact_missing_code(error, "ObjectLockConfigurationNotFoundError") {
        return true;
    }
    let status = error.raw_response().map(|r| r.status().as_u16());
    let Some(service) = error.as_service_error() else {
        return false;
    };
    let code = service.code().unwrap_or("");
    let msg = service.message().unwrap_or("").to_ascii_lowercase();
    status == Some(400)
        && code.eq_ignore_ascii_case("InvalidRequest")
        && (msg.contains("object lock") || msg.contains("objectlock"))
}

fn verify_expected_object_lock<T>(
    label: &str,
    current: &ObjectLockRead<T>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    match current {
        ObjectLockRead::NotEnabled => Err(AppError::ConfigError(format!(
            "Cannot modify object {label} because Object Lock is not enabled on this bucket."
        ))),
        ObjectLockRead::ReadOnly { reason, .. } => Err(AppError::ConfigError(format!(
            "Refusing to modify object {label} because the current configuration contains unsupported fields and is read-only ({reason}). Reload before saving."
        ))),
        ObjectLockRead::Unavailable(msg) => Err(AppError::S3Error(format!(
            "Cannot modify object {label} because the current state could not be read: {msg}"
        ))),
        ObjectLockRead::Empty { .. } => match expected {
            ExpectedBucketConfig::Absent => Ok(()),
            ExpectedBucketConfig::Present(_) => Err(AppError::ConfigError(format!(
                "The object's {label} was cleared since it was opened. Reload before saving."
            ))),
        },
        ObjectLockRead::Editable { json, .. } => match expected {
            ExpectedBucketConfig::Absent => Err(AppError::ConfigError(format!(
                "Object {label} was added since this dialog was opened. Reload before saving."
            ))),
            ExpectedBucketConfig::Present(exp) if exp == json => Ok(()),
            ExpectedBucketConfig::Present(_) => Err(AppError::ConfigError(format!(
                "The object's {label} changed since it was opened. Reload before saving."
            ))),
        },
    }
}

pub(crate) async fn read_object_retention_with_client(
    client: &Client,
    bucket: &str,
    key: &str,
    pinned_version_id: &str,
) -> Result<ObjectLockRead<ObjectRetentionDto>> {
    let (capture, slot) = RawResponseCapture::new();
    let response = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .get_object_retention()
            .bucket(bucket)
            .key(key)
            .version_id(pinned_version_id)
            .customize()
            .interceptor(capture)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading object retention timed out.".into()))?;

    match response {
        Ok(output) => {
            let raw_xml = match verify_captured_response(&slot, XmlConfigKind::ObjectRetention) {
                Ok(xml) => xml,
                Err((raw_content, reason)) => {
                    return Ok(ObjectLockRead::ReadOnly {
                        raw_summary: "Object retention (read-only)".into(),
                        raw_content,
                        reason,
                        version_id: pinned_version_id.to_string(),
                    });
                }
            };
            let Some(ret) = output.retention() else {
                return Ok(ObjectLockRead::Empty {
                    version_id: pinned_version_id.to_string(),
                });
            };
            if ret.event_hold().is_some() || ret.event_hold_duration().is_some() {
                return Ok(ObjectLockRead::ReadOnly {
                    raw_summary: "Object retention with EventHold (read-only)".into(),
                    raw_content: raw_xml,
                    reason: "Object retention specifies EventHold fields, which would be dropped on save.".into(),
                    version_id: pinned_version_id.to_string(),
                });
            }
            if ret.mode().is_none() && ret.retain_until_date().is_none() {
                return Ok(ObjectLockRead::Empty {
                    version_id: pinned_version_id.to_string(),
                });
            }
            let (Some(mode_raw), Some(until)) =
                (ret.mode().map(|m| m.as_str()), ret.retain_until_date())
            else {
                return Ok(ObjectLockRead::ReadOnly {
                    raw_summary: "Partial object retention XML (read-only)".into(),
                    raw_content: raw_xml,
                    reason: "Retention response did not include both Mode and RetainUntilDate."
                        .into(),
                    version_id: pinned_version_id.to_string(),
                });
            };
            let Some(mode) = ObjectRetentionMode::from_wire(mode_raw) else {
                return Ok(ObjectLockRead::ReadOnly {
                    raw_summary: format!("Object retention mode '{mode_raw}' (read-only)"),
                    raw_content: raw_xml,
                    reason: format!("Unrecognized object retention mode '{mode_raw}'."),
                    version_id: pinned_version_id.to_string(),
                });
            };
            let formatted = until
                .fmt(DateTimeFormat::DateTime)
                .map_err(|e| AppError::S3Error(format!("Malformed RetainUntilDate: {e}")))?;
            if let Err(err) = parse_rfc3339_utc(&formatted) {
                return Ok(ObjectLockRead::ReadOnly {
                    raw_summary: format!("Object retention {} (read-only)", mode.as_str()),
                    raw_content: raw_xml,
                    reason: format!("RetainUntilDate could not be parsed as RFC 3339 UTC: {err}"),
                    version_id: pinned_version_id.to_string(),
                });
            }
            let dto = ObjectRetentionDto {
                mode,
                retain_until_date: formatted,
            };
            let json = canonical_json(&dto)?;
            Ok(ObjectLockRead::Editable {
                state: dto,
                json,
                version_id: pinned_version_id.to_string(),
            })
        }
        Err(error) if is_exact_missing_code(&error, "NoSuchObjectLockConfiguration") => {
            Ok(ObjectLockRead::Empty {
                version_id: pinned_version_id.to_string(),
            })
        }
        Err(error) if is_bucket_object_lock_not_enabled_error(&error) => {
            Ok(ObjectLockRead::NotEnabled)
        }
        Err(error) => match classify_s3_feature_error(&error) {
            S3FeatureErrorKind::AccessDenied
            | S3FeatureErrorKind::Unsupported
            | S3FeatureErrorKind::AclDisabled => {
                Ok(ObjectLockRead::Unavailable(s3_error_message(&error)))
            }
            S3FeatureErrorKind::Other => Err(AppError::S3Error(format!(
                "Could not read object retention: {}",
                DisplayErrorContext(&error)
            ))),
        },
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_object_retention_with_client(
    client: &Client,
    bucket: &str,
    key: &str,
    pinned_version_id: &str,
    update: &ObjectRetentionUpdate,
    expected: &ExpectedBucketConfig,
    confirm_compliance_irreversible: bool,
    bypass_governance_retention: bool,
) -> Result<()> {
    write_object_retention_keyed(
        client,
        "test-profile",
        bucket,
        key,
        pinned_version_id,
        update,
        expected,
        confirm_compliance_irreversible,
        bypass_governance_retention,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_object_retention_keyed(
    client: &Client,
    profile_identity: &str,
    bucket: &str,
    key: &str,
    pinned_version_id: &str,
    update: &ObjectRetentionUpdate,
    expected: &ExpectedBucketConfig,
    confirm_compliance_irreversible: bool,
    bypass_governance_retention: bool,
) -> Result<()> {
    let lock_key = (
        profile_identity.to_string(),
        bucket.to_string(),
        key.to_string(),
        pinned_version_id.to_string(),
    );
    let _write = OBJECT_RETENTION_WRITES.lock(lock_key).await;

    // Pre-validate Set payload before network round-trip.
    let now = Utc::now();
    let parsed_target = match update {
        ObjectRetentionUpdate::Set {
            mode,
            retain_until_date,
        } => {
            let dt = parse_rfc3339_utc(retain_until_date)?;
            if dt <= now {
                return Err(AppError::ConfigError(
                    "Retain-until timestamp must be strictly in the future.".into(),
                ));
            }
            let canonical = dt.to_rfc3339_opts(SecondsFormat::AutoSi, true);
            let sdk_dt = aws_smithy_types::DateTime::from_str(&canonical, DateTimeFormat::DateTime)
                .map_err(|err| {
                    AppError::ConfigError(format!("Invalid retain-until timestamp: {err}"))
                })?;
            Some((*mode, dt, sdk_dt))
        }
        ObjectRetentionUpdate::Clear => None,
    };

    let current = read_object_retention_with_client(client, bucket, key, pinned_version_id).await?;
    verify_expected_object_lock("retention", &current, expected)?;

    let prev_active = match &current {
        ObjectLockRead::Editable { state, .. } => {
            let prev_dt = parse_rfc3339_utc(&state.retain_until_date)?;
            if prev_dt > Utc::now() {
                Some((state.mode, prev_dt))
            } else {
                None
            }
        }
        _ => None,
    };

    let (sdk_retention, send_bypass) = match parsed_target {
        Some((mode, target_dt, sdk_dt)) => {
            let mut need_bypass = false;
            if let Some((prev_mode, prev_dt)) = prev_active {
                match prev_mode {
                    ObjectRetentionMode::Compliance => {
                        if mode != ObjectRetentionMode::Compliance {
                            return Err(AppError::ConfigError(
                                "Active COMPLIANCE retention cannot be downgraded to GOVERNANCE."
                                    .into(),
                            ));
                        }
                        if target_dt < prev_dt {
                            return Err(AppError::ConfigError(
                                "Active COMPLIANCE retention period cannot be shortened.".into(),
                            ));
                        }
                    }
                    ObjectRetentionMode::Governance => {
                        if target_dt < prev_dt {
                            if !bypass_governance_retention {
                                return Err(AppError::ConfigError(
                                    "Shortening an active GOVERNANCE retention period requires enabling BypassGovernanceRetention.".into(),
                                ));
                            }
                            need_bypass = true;
                        }
                    }
                }
            }
            if mode == ObjectRetentionMode::Compliance {
                let unchanged_compliance = prev_active.is_some_and(|(pm, pd)| {
                    pm == ObjectRetentionMode::Compliance && pd == target_dt
                });
                if !unchanged_compliance && !confirm_compliance_irreversible {
                    return Err(AppError::ConfigError(
                        "Setting or extending COMPLIANCE retention is irreversible and requires explicit confirmation.".into(),
                    ));
                }
            }
            let retention = ObjectLockRetention::builder()
                .mode(mode.to_sdk())
                .retain_until_date(sdk_dt)
                .build();
            (retention, need_bypass || bypass_governance_retention)
        }
        None => {
            // Clear branch: mode & bypass checks depend strictly on the server-reported
            // `current` state rather than client wall-clock (`Utc::now()`), so clock
            // skew can never allow clearing COMPLIANCE or omitting BypassGovernanceRetention.
            match &current {
                ObjectLockRead::Empty { .. } => {
                    return Err(AppError::ConfigError(
                        "Object version has no retention configuration to clear.".into(),
                    ));
                }
                ObjectLockRead::Editable { state, .. } => {
                    if state.mode == ObjectRetentionMode::Compliance {
                        return Err(AppError::ConfigError(
                            "COMPLIANCE retention cannot be cleared.".into(),
                        ));
                    }
                    if !bypass_governance_retention {
                        return Err(AppError::ConfigError(
                            "Clearing GOVERNANCE retention requires enabling BypassGovernanceRetention.".into(),
                        ));
                    }
                }
                _ => unreachable!("handled by verify_expected_object_lock"),
            }
            (ObjectLockRetention::builder().build(), true)
        }
    };

    let mut req = client
        .put_object_retention()
        .bucket(bucket)
        .key(key)
        .version_id(pinned_version_id)
        .retention(sdk_retention);
    if send_bypass {
        req = req.bypass_governance_retention(true);
    }

    tokio::time::timeout(BUCKET_CONFIG_TIMEOUT, req.send())
        .await
        .map_err(|_| AppError::S3Error("Updating object retention timed out.".into()))?
        .map_err(|error| {
            AppError::S3Error(format!(
                "Could not update object retention: {}",
                DisplayErrorContext(&error)
            ))
        })?;

    Ok(())
}

pub(crate) async fn read_object_legal_hold_with_client(
    client: &Client,
    bucket: &str,
    key: &str,
    pinned_version_id: &str,
) -> Result<ObjectLockRead<ObjectLegalHoldDto>> {
    let (capture, slot) = RawResponseCapture::new();
    let response = tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .get_object_legal_hold()
            .bucket(bucket)
            .key(key)
            .version_id(pinned_version_id)
            .customize()
            .interceptor(capture)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Reading object Legal Hold timed out.".into()))?;

    match response {
        Ok(output) => {
            let raw_xml = match verify_captured_response(&slot, XmlConfigKind::ObjectLegalHold) {
                Ok(xml) => xml,
                Err((raw_content, reason)) => {
                    return Ok(ObjectLockRead::ReadOnly {
                        raw_summary: "Object Legal Hold (read-only)".into(),
                        raw_content,
                        reason,
                        version_id: pinned_version_id.to_string(),
                    });
                }
            };
            let Some(lh) = output.legal_hold() else {
                return Ok(ObjectLockRead::Empty {
                    version_id: pinned_version_id.to_string(),
                });
            };
            let Some(status) = lh.status() else {
                return Ok(ObjectLockRead::Empty {
                    version_id: pinned_version_id.to_string(),
                });
            };
            let enabled = match status.as_str() {
                "ON" => true,
                "OFF" => false,
                other => {
                    return Ok(ObjectLockRead::ReadOnly {
                        raw_summary: format!("Object Legal Hold '{other}' (read-only)"),
                        raw_content: raw_xml,
                        reason: format!("Unrecognized Legal Hold status '{other}'."),
                        version_id: pinned_version_id.to_string(),
                    });
                }
            };
            let dto = ObjectLegalHoldDto { enabled };
            let json = canonical_json(&dto)?;
            Ok(ObjectLockRead::Editable {
                state: dto,
                json,
                version_id: pinned_version_id.to_string(),
            })
        }
        Err(error) if is_exact_missing_code(&error, "NoSuchObjectLockConfiguration") => {
            Ok(ObjectLockRead::Empty {
                version_id: pinned_version_id.to_string(),
            })
        }
        Err(error) if is_bucket_object_lock_not_enabled_error(&error) => {
            Ok(ObjectLockRead::NotEnabled)
        }
        Err(error) => match classify_s3_feature_error(&error) {
            S3FeatureErrorKind::AccessDenied
            | S3FeatureErrorKind::Unsupported
            | S3FeatureErrorKind::AclDisabled => {
                Ok(ObjectLockRead::Unavailable(s3_error_message(&error)))
            }
            S3FeatureErrorKind::Other => Err(AppError::S3Error(format!(
                "Could not read object Legal Hold: {}",
                DisplayErrorContext(&error)
            ))),
        },
    }
}

#[cfg(test)]
pub(crate) async fn write_object_legal_hold_with_client(
    client: &Client,
    bucket: &str,
    key: &str,
    pinned_version_id: &str,
    enabled: bool,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    write_object_legal_hold_keyed(
        client,
        "test-profile",
        bucket,
        key,
        pinned_version_id,
        enabled,
        expected,
    )
    .await
}

pub(crate) async fn write_object_legal_hold_keyed(
    client: &Client,
    profile_identity: &str,
    bucket: &str,
    key: &str,
    pinned_version_id: &str,
    enabled: bool,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    let lock_key = (
        profile_identity.to_string(),
        bucket.to_string(),
        key.to_string(),
        pinned_version_id.to_string(),
    );
    let _write = OBJECT_LEGAL_HOLD_WRITES.lock(lock_key).await;

    let current =
        read_object_legal_hold_with_client(client, bucket, key, pinned_version_id).await?;
    verify_expected_object_lock("Legal Hold", &current, expected)?;

    let status = if enabled {
        ObjectLockLegalHoldStatus::On
    } else {
        ObjectLockLegalHoldStatus::Off
    };
    let lh = ObjectLockLegalHold::builder().status(status).build();

    tokio::time::timeout(
        BUCKET_CONFIG_TIMEOUT,
        client
            .put_object_legal_hold()
            .bucket(bucket)
            .key(key)
            .version_id(pinned_version_id)
            .legal_hold(lh)
            .send(),
    )
    .await
    .map_err(|_| AppError::S3Error("Updating object Legal Hold timed out.".into()))?
    .map_err(|error| {
        AppError::S3Error(format!(
            "Could not update object Legal Hold: {}",
            DisplayErrorContext(&error)
        ))
    })?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn get_object_retention(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    version_id: Option<String>,
    expected_etag: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectLockRead<ObjectRetentionDto>> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    let pinned = match resolve_pinned_object_version(
        &resolved.client,
        &bucket_name,
        &key,
        version_id.as_deref(),
        expected_etag.as_deref(),
    )
    .await?
    {
        Ok(vid) => vid,
        Err(ObjectLockNotVersioned) => return Ok(ObjectLockRead::NotEnabled),
    };
    read_object_retention_with_client(&resolved.client, &bucket_name, &key, &pinned).await
}

#[allow(clippy::too_many_arguments)]
pub async fn put_object_retention(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    version_id: Option<String>,
    expected_etag: Option<String>,
    update: ObjectRetentionUpdate,
    expected: ExpectedBucketConfig,
    confirm_compliance_irreversible: bool,
    bypass_governance_retention: bool,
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
    let pinned =
        match resolve_pinned_object_version(
            &resolved.client,
            &bucket_name,
            &key,
            version_id.as_deref(),
            expected_etag.as_deref(),
        )
        .await?
        {
            Ok(vid) => vid,
            Err(ObjectLockNotVersioned) => return Err(AppError::ConfigError(
                "Cannot modify object retention because Object Lock is not enabled on this bucket."
                    .into(),
            )),
        };
    write_object_retention_keyed(
        &resolved.client,
        &resolved.profile.cache_identity(),
        &bucket_name,
        &key,
        &pinned,
        &update,
        &expected,
        confirm_compliance_irreversible,
        bypass_governance_retention,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn get_object_legal_hold(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    version_id: Option<String>,
    expected_etag: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<ObjectLockRead<ObjectLegalHoldDto>> {
    let resolved = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket_name,
        bucket_region,
        &profile_state,
        &s3_state,
    )
    .await?;
    let pinned = match resolve_pinned_object_version(
        &resolved.client,
        &bucket_name,
        &key,
        version_id.as_deref(),
        expected_etag.as_deref(),
    )
    .await?
    {
        Ok(vid) => vid,
        Err(ObjectLockNotVersioned) => return Ok(ObjectLockRead::NotEnabled),
    };
    read_object_legal_hold_with_client(&resolved.client, &bucket_name, &key, &pinned).await
}

#[allow(clippy::too_many_arguments)]
pub async fn put_object_legal_hold(
    bucket_name: String,
    bucket_region: Option<String>,
    key: String,
    version_id: Option<String>,
    expected_etag: Option<String>,
    enabled: bool,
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
    let pinned = match resolve_pinned_object_version(
        &resolved.client,
        &bucket_name,
        &key,
        version_id.as_deref(),
        expected_etag.as_deref(),
    )
    .await?
    {
        Ok(vid) => vid,
        Err(ObjectLockNotVersioned) => return Err(AppError::ConfigError(
            "Cannot modify object Legal Hold because Object Lock is not enabled on this bucket."
                .into(),
        )),
    };
    write_object_legal_hold_keyed(
        &resolved.client,
        &resolved.profile.cache_identity(),
        &bucket_name,
        &key,
        &pinned,
        enabled,
        &expected,
    )
    .await
}
