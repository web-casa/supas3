// SPDX-License-Identifier: AGPL-3.0-or-later
//! Archive object restoration (`RestoreObject`) with provider-aware XML,
//! retrieval tier, and retention-day constraints.
//!
//! Provider compatibility rules (verified against official documentation):
//! - **AWS S3 / Generic / MinIO / R2 / IDrive e2**: standard AWS `RestoreRequest`
//!   with `<GlacierJobParameters><Tier>`. For `INTELLIGENT_TIERING` archive tiers
//!   (`ARCHIVE_ACCESS`, `DEEP_ARCHIVE_ACCESS`), `<Days>` MUST be omitted (objects
//!   move back to Frequent Access with no expiry). `DEEP_ARCHIVE` and
//!   `DEEP_ARCHIVE_ACCESS` disallow `Expedited`.
//! - **Alibaba Cloud OSS (`Provider::Oss`)** (implemented from official docs,
//!   not live-tested against a real archive bucket):
//!   - Standard `Archive`: `<RestoreRequest><Days>1..=7</Days></RestoreRequest>`
//!     (OSS explicitly rejects `<GlacierJobParameters>` with HTTP 400).
//!   - `ColdArchive` / `DeepColdArchive`:
//!     `<RestoreRequest><Days>1..=365</Days><JobParameters><Tier>...</Tier></JobParameters></RestoreRequest>`
//!     (`DeepColdArchive` disallows `Expedited`).
//! - **Tencent Cloud COS (`Provider::Cos`)** (official docs, not live-tested):
//!   `<RestoreRequest><Days>1..=365</Days><CASJobParameters><Tier>...</Tier></CASJobParameters></RestoreRequest>`
//!   (`DEEP_ARCHIVE` disallows `Expedited`).
//! - **Huawei Cloud OBS (`Provider::Obs`)** (official docs, not live-tested):
//!   `<RestoreRequest><Days>1..=30</Days><RestoreJob><Tier>Expedited|Standard</Tier></RestoreJob></RestoreRequest>`
//!   (`Bulk` is not supported and `Days` is bounded to `1..=30`).

use super::properties::{classify_archive_state_now, ArchiveState};
use crate::commands::context::resolve_selected_bucket_context;
use crate::commands::profiles::ProfileState;
use crate::credentials::Provider;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::S3State;
use aws_sdk_s3::config::interceptors::BeforeDeserializationInterceptorContextRef;
use aws_sdk_s3::config::{ConfigBag, Intercept, RuntimeComponents};
use aws_sdk_s3::error::{BoxError, DisplayErrorContext, ProvideErrorMetadata};
use aws_sdk_s3::types::{GlacierJobParameters, RestoreRequest, Tier};
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

const RESTORE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreTier {
    Expedited,
    #[default]
    Standard,
    Bulk,
}

impl RestoreTier {
    pub fn as_xml_str(self) -> &'static str {
        match self {
            Self::Expedited => "Expedited",
            Self::Standard => "Standard",
            Self::Bulk => "Bulk",
        }
    }

    fn to_sdk_tier(self) -> Tier {
        match self {
            Self::Expedited => Tier::Expedited,
            Self::Standard => Tier::Standard,
            Self::Bulk => Tier::Bulk,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreOutcomeStatus {
    /// Service accepted a new asynchronous restore job (HTTP 202).
    Initiated,
    /// Temporary restored copy expiry was extended (HTTP 200 for Glacier/Archive).
    Extended,
    /// Intelligent-Tiering object restore request accepted/completed (HTTP 200, no expiry).
    ActiveOrAccepted,
    /// A restore is already running (detected via HEAD or HTTP 409 `RestoreAlreadyInProgress`).
    AlreadyInProgress,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreObjectOutcome {
    pub status: RestoreOutcomeStatus,
    pub message: String,
    /// True when the request used a non-AWS provider XML adapter built from
    /// official documentation without live archive-bucket verification.
    pub provider_adapter_unverified: bool,
}

/// Shared UI + backend constraints for restoring one archived object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreConstraints {
    /// Allowed retention days, or `None` when the provider/tier forbids `<Days>`
    /// (AWS S3 Intelligent-Tiering archive tiers).
    pub days_range: Option<RangeInclusive<i32>>,
    /// Permitted retrieval speed tiers, empty when the class takes no tier (OSS `Archive`).
    pub allowed_tiers: Vec<RestoreTier>,
    /// True for AWS Intelligent-Tiering archive tiers (no temporary expiry).
    pub is_intelligent_tiering: bool,
    /// True for non-AWS XML adapters implemented from official docs.
    pub provider_adapter_unverified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreXmlDialect {
    /// Standard AWS S3 `<GlacierJobParameters>` (or omitted `<Days>` for IT).
    AwsStandard,
    /// Aliyun OSS `Archive`: `<Days>` only, no tier container.
    OssArchiveDaysOnly,
    /// Aliyun OSS `ColdArchive` / `DeepColdArchive`: `<JobParameters><Tier>`.
    OssColdJobParameters,
    /// Tencent COS: `<CASJobParameters><Tier>`.
    CosCasJobParameters,
    /// Huawei OBS: `<RestoreJob><Tier>` (Expedited | Standard, max 30 days).
    ObsRestoreJob,
}

fn normalize_token(value: Option<&str>) -> String {
    value
        .map(str::trim)
        .unwrap_or_default()
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

fn dialect_and_constraints(
    provider: Provider,
    storage_class: Option<&str>,
    archive_status: Option<&str>,
) -> (RestoreXmlDialect, RestoreConstraints) {
    let class_tok = normalize_token(storage_class);
    let archive_tok = normalize_token(archive_status);

    match provider {
        Provider::Oss => {
            if class_tok == "deepcoldarchive" {
                (
                    RestoreXmlDialect::OssColdJobParameters,
                    RestoreConstraints {
                        days_range: Some(1..=365),
                        allowed_tiers: vec![RestoreTier::Standard, RestoreTier::Bulk],
                        is_intelligent_tiering: false,
                        provider_adapter_unverified: true,
                    },
                )
            } else if class_tok == "coldarchive" {
                (
                    RestoreXmlDialect::OssColdJobParameters,
                    RestoreConstraints {
                        days_range: Some(1..=365),
                        allowed_tiers: vec![
                            RestoreTier::Expedited,
                            RestoreTier::Standard,
                            RestoreTier::Bulk,
                        ],
                        is_intelligent_tiering: false,
                        provider_adapter_unverified: true,
                    },
                )
            } else {
                // Standard OSS Archive: max 7 days, no GlacierJobParameters / JobParameters.
                (
                    RestoreXmlDialect::OssArchiveDaysOnly,
                    RestoreConstraints {
                        days_range: Some(1..=7),
                        allowed_tiers: Vec::new(),
                        is_intelligent_tiering: false,
                        provider_adapter_unverified: true,
                    },
                )
            }
        }
        Provider::Cos => {
            let is_deep = matches!(class_tok.as_str(), "deeparchive" | "mazdeeparchive");
            let allowed_tiers = if is_deep {
                vec![RestoreTier::Standard, RestoreTier::Bulk]
            } else {
                vec![
                    RestoreTier::Expedited,
                    RestoreTier::Standard,
                    RestoreTier::Bulk,
                ]
            };
            (
                RestoreXmlDialect::CosCasJobParameters,
                RestoreConstraints {
                    days_range: Some(1..=365),
                    allowed_tiers,
                    is_intelligent_tiering: false,
                    provider_adapter_unverified: true,
                },
            )
        }
        Provider::Obs => (
            RestoreXmlDialect::ObsRestoreJob,
            RestoreConstraints {
                days_range: Some(1..=30),
                allowed_tiers: vec![RestoreTier::Expedited, RestoreTier::Standard],
                is_intelligent_tiering: false,
                provider_adapter_unverified: true,
            },
        ),
        Provider::Generic | Provider::Minio | Provider::R2 | Provider::IdriveE2 => {
            let is_it = class_tok == "intelligenttiering"
                || matches!(archive_tok.as_str(), "archiveaccess" | "deeparchiveaccess")
                || matches!(class_tok.as_str(), "archiveaccess" | "deeparchiveaccess");
            let is_deep = class_tok == "deeparchive"
                || archive_tok == "deeparchiveaccess"
                || class_tok == "deeparchiveaccess";
            let allowed_tiers = if is_deep {
                vec![RestoreTier::Standard, RestoreTier::Bulk]
            } else {
                vec![
                    RestoreTier::Expedited,
                    RestoreTier::Standard,
                    RestoreTier::Bulk,
                ]
            };
            (
                RestoreXmlDialect::AwsStandard,
                RestoreConstraints {
                    days_range: if is_it { None } else { Some(1..=365) },
                    allowed_tiers,
                    is_intelligent_tiering: is_it,
                    provider_adapter_unverified: false,
                },
            )
        }
    }
}

/// Computes the valid restore parameters for a given provider + object storage
/// class / archive status. Shared by backend validation and UI controls.
pub fn restore_constraints(
    provider: Provider,
    storage_class: Option<&str>,
    archive_status: Option<&str>,
) -> RestoreConstraints {
    dialect_and_constraints(provider, storage_class, archive_status).1
}

fn build_custom_restore_xml(
    dialect: RestoreXmlDialect,
    days: Option<i32>,
    tier: Option<RestoreTier>,
) -> Result<Option<String>> {
    let require_days = || {
        days.ok_or_else(|| {
            AppError::ConfigError(
                "Restore retention days must be specified for this storage class.".into(),
            )
        })
    };
    match dialect {
        RestoreXmlDialect::AwsStandard => Ok(None),
        RestoreXmlDialect::OssArchiveDaysOnly => {
            let days = require_days()?;
            Ok(Some(format!(
                "<RestoreRequest><Days>{days}</Days></RestoreRequest>"
            )))
        }
        RestoreXmlDialect::OssColdJobParameters => {
            let days = require_days()?;
            let tier_str = tier.unwrap_or(RestoreTier::Standard).as_xml_str();
            Ok(Some(format!(
                "<RestoreRequest><Days>{days}</Days><JobParameters><Tier>{tier_str}</Tier></JobParameters></RestoreRequest>"
            )))
        }
        RestoreXmlDialect::CosCasJobParameters => {
            let days = require_days()?;
            let tier_str = tier.unwrap_or(RestoreTier::Standard).as_xml_str();
            Ok(Some(format!(
                "<RestoreRequest><Days>{days}</Days><CASJobParameters><Tier>{tier_str}</Tier></CASJobParameters></RestoreRequest>"
            )))
        }
        RestoreXmlDialect::ObsRestoreJob => {
            let days = require_days()?;
            let tier_str = tier.unwrap_or(RestoreTier::Standard).as_xml_str();
            Ok(Some(format!(
                "<RestoreRequest><Days>{days}</Days><RestoreJob><Tier>{tier_str}</Tier></RestoreJob></RestoreRequest>"
            )))
        }
    }
}

#[derive(Debug)]
struct CaptureHttpStatus(Arc<AtomicU16>);

impl Intercept for CaptureHttpStatus {
    fn name(&self) -> &'static str {
        "supas3-capture-restore-status"
    }

    fn read_before_deserialization(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> std::result::Result<(), BoxError> {
        self.0
            .store(context.response().status().as_u16(), Ordering::Release);
        Ok(())
    }
}

/// Initiates or extends an archive restore (`RestoreObject`) for `key` (or a
/// specific `version_id`) under `expected_profile_id`.
#[allow(clippy::too_many_arguments)]
pub async fn restore_archived_object(
    bucket: String,
    region: Option<String>,
    key: String,
    version_id: Option<String>,
    days: Option<i32>,
    tier: Option<RestoreTier>,
    storage_class_hint: Option<String>,
    archive_status_hint: Option<String>,
    expected_profile_id: String,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<RestoreObjectOutcome> {
    let ctx = resolve_selected_bucket_context(
        &expected_profile_id,
        &bucket,
        region,
        &profile_state,
        &s3_state,
    )
    .await?;
    let is_custom_endpoint = matches!(
        ctx.profile.credential_type,
        crate::credentials::CredentialType::CustomEndpoint { .. }
    ) || !crate::s3::guard::is_native_aws(&ctx.client);
    let provider = if is_custom_endpoint {
        ctx.profile.compat.provider
    } else {
        Provider::Generic
    };
    restore_archived_object_with_client_mode(
        &ctx.client,
        provider,
        is_custom_endpoint,
        &bucket,
        &key,
        version_id.as_deref(),
        days,
        tier,
        storage_class_hint.as_deref(),
        archive_status_hint.as_deref(),
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn restore_archived_object_with_client(
    client: &Client,
    provider: Provider,
    bucket: &str,
    key: &str,
    version_id: Option<&str>,
    days: Option<i32>,
    tier: Option<RestoreTier>,
    storage_class_hint: Option<&str>,
    archive_status_hint: Option<&str>,
) -> Result<RestoreObjectOutcome> {
    let is_custom_endpoint = matches!(
        provider,
        Provider::Oss
            | Provider::Cos
            | Provider::Obs
            | Provider::Minio
            | Provider::R2
            | Provider::IdriveE2
    ) || !crate::s3::guard::is_native_aws(client);
    restore_archived_object_with_client_mode(
        client,
        provider,
        is_custom_endpoint,
        bucket,
        key,
        version_id,
        days,
        tier,
        storage_class_hint,
        archive_status_hint,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn restore_archived_object_with_client_mode(
    client: &Client,
    provider: Provider,
    is_custom_endpoint: bool,
    bucket: &str,
    key: &str,
    version_id: Option<&str>,
    days: Option<i32>,
    tier: Option<RestoreTier>,
    storage_class_hint: Option<&str>,
    archive_status_hint: Option<&str>,
) -> Result<RestoreObjectOutcome> {
    let version_id = version_id.map(str::trim).filter(|v| !v.is_empty());

    // Best-effort HEAD check: rejects clearly non-archived objects and short-circuits
    // in-progress restores without sending redundant billable requests. If HEAD is
    // denied (403), allow RestoreObject to proceed using caller hints so restricted
    // IAM policies that allow s3:RestoreObject without s3:GetObject/Head still work.
    let (observed_class, observed_archive_status, was_already_restored) =
        match tokio::time::timeout(
            RESTORE_REQUEST_TIMEOUT,
            client
                .head_object()
                .bucket(bucket)
                .key(key)
                .set_version_id(version_id.map(str::to_string))
                .send(),
        )
        .await
        {
            Ok(Ok(head)) => {
                let sc = head.storage_class().map(|s| s.as_str().to_string());
                let ar = head.archive_status().map(|s| s.as_str().to_string());
                let state =
                    classify_archive_state_now(sc.as_deref(), ar.as_deref(), head.restore());
                match state {
                    ArchiveState::NotArchived => {
                        return Err(AppError::ConfigError(
                        "This object is not in an archive storage class and does not need to be restored."
                            .into(),
                    ));
                    }
                    ArchiveState::Restoring => {
                        let (_, constraints) =
                            dialect_and_constraints(provider, sc.as_deref(), ar.as_deref());
                        return Ok(RestoreObjectOutcome {
                            status: RestoreOutcomeStatus::AlreadyInProgress,
                            message: "A restore is already in progress for this object.".into(),
                            provider_adapter_unverified: constraints.provider_adapter_unverified,
                        });
                    }
                    ArchiveState::Restored { .. } => (sc, ar, true),
                    ArchiveState::Archived
                    | ArchiveState::RestoreExpired { .. }
                    | ArchiveState::Unknown(_) => (sc, ar, false),
                }
            }
            Ok(Err(err))
                if err
                    .raw_response()
                    .is_some_and(|raw| raw.status().as_u16() == 403) =>
            {
                log::warn!(
                "HEAD denied before RestoreObject for s3://{bucket}/{key}; proceeding with hints."
            );
                (
                    storage_class_hint.map(str::to_string),
                    archive_status_hint.map(str::to_string),
                    false,
                )
            }
            Ok(Err(err)) => {
                return Err(AppError::S3Error(format!(
                    "Could not inspect object before restore: {}",
                    DisplayErrorContext(&err)
                )));
            }
            Err(_) => {
                return Err(AppError::S3Error(
                    "Timed out checking object archive status before restore.".into(),
                ));
            }
        };

    let effective_class = observed_class.as_deref().or(storage_class_hint);
    let effective_archive = observed_archive_status.as_deref().or(archive_status_hint);
    let (dialect, constraints) =
        dialect_and_constraints(provider, effective_class, effective_archive);

    // Validate Days against provider + storage-class rules.
    let validated_days = match (&constraints.days_range, days) {
        (None, Some(_)) => {
            return Err(AppError::ConfigError(
                "Retention days cannot be specified for Intelligent-Tiering archive tiers; restored objects return to Frequent Access without an expiry."
                    .into(),
            ));
        }
        (None, None) => None,
        (Some(range), Some(value)) => {
            if !range.contains(&value) {
                return Err(AppError::ConfigError(format!(
                    "Restore duration must be between {} and {} days for this storage class.",
                    range.start(),
                    range.end()
                )));
            }
            Some(value)
        }
        (Some(range), None) => {
            return Err(AppError::ConfigError(format!(
                "Specify a restore duration between {} and {} days.",
                range.start(),
                range.end()
            )));
        }
    };

    // Validate Tier against provider + storage-class rules.
    let validated_tier = if constraints.allowed_tiers.is_empty() {
        None
    } else {
        let selected = tier.unwrap_or(RestoreTier::Standard);
        if !constraints.allowed_tiers.contains(&selected) {
            let allowed: Vec<&str> = constraints
                .allowed_tiers
                .iter()
                .map(|t| t.as_xml_str())
                .collect();
            return Err(AppError::ConfigError(format!(
                "Retrieval tier '{}' is not supported for this storage class (supported: {}).",
                selected.as_xml_str(),
                allowed.join(", ")
            )));
        }
        Some(selected)
    };

    // Construct standard SDK RestoreRequest (used directly for AWS/Generic and
    // replaced pre-signing when a non-AWS provider requires custom XML tags).
    let mut rr_builder = RestoreRequest::builder();
    if let Some(d) = validated_days {
        rr_builder = rr_builder.days(d);
    }
    if dialect == RestoreXmlDialect::AwsStandard {
        if let Some(t) = validated_tier {
            let gjp = GlacierJobParameters::builder()
                .tier(t.to_sdk_tier())
                .build()
                .map_err(|err| AppError::ConfigError(err.to_string()))?;
            rr_builder = rr_builder.glacier_job_parameters(gjp);
        }
    }
    let restore_request = rr_builder.build();

    let custom_xml = build_custom_restore_xml(dialect, validated_days, validated_tier)?;
    let captured_status = Arc::new(AtomicU16::new(0));

    let mut customized = client
        .restore_object()
        .bucket(bucket)
        .key(key)
        .set_version_id(version_id.map(str::to_string))
        .restore_request(restore_request)
        .customize()
        .interceptor(CaptureHttpStatus(captured_status.clone()));

    if let Some(xml) = custom_xml {
        customized = customized.mutate_request(move |req| {
            use md5::Digest as _;
            let bytes = xml.as_bytes().to_vec();
            let len_header = bytes.len().to_string();
            let md5_header = if is_custom_endpoint {
                Some(aws_smithy_types::base64::encode(md5::Md5::digest(&bytes)))
            } else {
                None
            };
            *req.body_mut() = aws_sdk_s3::primitives::SdkBody::from(bytes);
            req.headers_mut().insert("content-type", "application/xml");
            req.headers_mut().insert("content-length", len_header);
            if let Some(md5_val) = md5_header {
                req.headers_mut().insert("content-md5", md5_val);
            }
        });
    }

    let response = tokio::time::timeout(RESTORE_REQUEST_TIMEOUT, customized.send())
        .await
        .map_err(|_| AppError::S3Error("Restore request timed out after 60 seconds.".into()))?;

    match response {
        Ok(_) => {
            let status_code = captured_status.load(Ordering::Acquire);
            if status_code == 200 {
                if constraints.is_intelligent_tiering {
                    Ok(RestoreObjectOutcome {
                        status: RestoreOutcomeStatus::ActiveOrAccepted,
                        message: "Restore request accepted; object will return to Frequent Access."
                            .into(),
                        provider_adapter_unverified: constraints.provider_adapter_unverified,
                    })
                } else if !constraints.provider_adapter_unverified || was_already_restored {
                    Ok(RestoreObjectOutcome {
                        status: RestoreOutcomeStatus::Extended,
                        message: format!(
                            "Updated temporary restore retention to {} day(s).",
                            validated_days.unwrap_or(1)
                        ),
                        provider_adapter_unverified: constraints.provider_adapter_unverified,
                    })
                } else {
                    Ok(RestoreObjectOutcome {
                        status: RestoreOutcomeStatus::Initiated,
                        message:
                            "Archive restore accepted. Refresh object details later to check progress."
                                .into(),
                        provider_adapter_unverified: constraints.provider_adapter_unverified,
                    })
                }
            } else {
                Ok(RestoreObjectOutcome {
                    status: RestoreOutcomeStatus::Initiated,
                    message:
                        "Archive restore initiated. Refresh object details later to check progress."
                            .into(),
                    provider_adapter_unverified: constraints.provider_adapter_unverified,
                })
            }
        }
        Err(err) => {
            let code = err
                .as_service_error()
                .and_then(|s| s.code())
                .unwrap_or_default();
            let http_status = err.raw_response().map(|r| r.status().as_u16());
            if code.eq_ignore_ascii_case("RestoreAlreadyInProgress") || http_status == Some(409) {
                return Ok(RestoreObjectOutcome {
                    status: RestoreOutcomeStatus::AlreadyInProgress,
                    message: "A restore is already in progress for this object.".into(),
                    provider_adapter_unverified: constraints.provider_adapter_unverified,
                });
            }
            if code.eq_ignore_ascii_case("NotImplemented") || http_status == Some(501) {
                return Err(AppError::ConfigError(
                    "This storage service does not support archive object restoration (RestoreObject)."
                        .into(),
                ));
            }
            Err(AppError::S3Error(format!(
                "Could not restore archived object: {}",
                DisplayErrorContext(&err)
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_s3::{head_response, header, response, scripted_endpoint};
    use crate::credentials::WriteGuard;
    use crate::s3::guard::WriteGuardInterceptor;

    fn head_with_headers(headers: &[(&str, &str)]) -> String {
        let mut h = String::new();
        for (k, v) in headers {
            h.push_str(k);
            h.push_str(": ");
            h.push_str(v);
            h.push_str("\r\n");
        }
        head_response(200, 10, &h)
    }

    async fn build_scripted_client(endpoint: String, guard: Option<WriteGuard>) -> Client {
        let mut builder = aws_sdk_s3::config::Builder::new()
            .behavior_version_latest()
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "AKIA_TEST",
                "secret",
                None,
                None,
                "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled());
        if let Some(g) = guard {
            builder = builder.interceptor(WriteGuardInterceptor::new(g));
        }
        Client::from_conf(builder.build())
    }

    #[tokio::test]
    async fn aws_glacier_restore_sends_standard_xml_and_distinguishes_202_and_200() {
        let (endpoint, server) = scripted_endpoint(vec![
            head_with_headers(&[("x-amz-storage-class", "GLACIER")]),
            response(202, "", ""),
            head_with_headers(&[
                ("x-amz-storage-class", "GLACIER"),
                (
                    "x-amz-restore",
                    "ongoing-request=\"false\", expiry-date=\"Thu, 01 Jan 2099 00:00:00 GMT\"",
                ),
            ]),
            response(200, "", ""),
        ])
        .await;
        let client = build_scripted_client(endpoint, None).await;

        let initiated = restore_archived_object_with_client(
            &client,
            Provider::Generic,
            "b",
            "k",
            None,
            Some(3),
            Some(RestoreTier::Bulk),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(initiated.status, RestoreOutcomeStatus::Initiated);
        assert!(!initiated.provider_adapter_unverified);

        let extended = restore_archived_object_with_client(
            &client,
            Provider::Generic,
            "b",
            "k",
            None,
            Some(5),
            Some(RestoreTier::Standard),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(extended.status, RestoreOutcomeStatus::Extended);

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[1].starts_with("POST /b/k?restore"));
        assert!(requests[1].contains("<Days>3</Days>"));
        assert!(
            requests[1].contains("<GlacierJobParameters><Tier>Bulk</Tier></GlacierJobParameters>")
        );
    }

    #[tokio::test]
    async fn intelligent_tiering_omits_days_and_forbids_expedited_on_deep_archive_access() {
        let (endpoint, server) = scripted_endpoint(vec![
            head_with_headers(&[
                ("x-amz-storage-class", "INTELLIGENT_TIERING"),
                ("x-amz-archive-status", "DEEP_ARCHIVE_ACCESS"),
            ]),
            head_with_headers(&[
                ("x-amz-storage-class", "INTELLIGENT_TIERING"),
                ("x-amz-archive-status", "DEEP_ARCHIVE_ACCESS"),
            ]),
            head_with_headers(&[
                ("x-amz-storage-class", "INTELLIGENT_TIERING"),
                ("x-amz-archive-status", "DEEP_ARCHIVE_ACCESS"),
            ]),
            response(200, "", ""),
        ])
        .await;
        let client = build_scripted_client(endpoint, None).await;

        // Days forbidden for IT
        assert!(restore_archived_object_with_client(
            &client,
            Provider::Generic,
            "b",
            "it-key",
            None,
            Some(2),
            Some(RestoreTier::Standard),
            None,
            None,
        )
        .await
        .is_err());

        // Expedited forbidden for DEEP_ARCHIVE_ACCESS
        assert!(restore_archived_object_with_client(
            &client,
            Provider::Generic,
            "b",
            "it-key",
            None,
            None,
            Some(RestoreTier::Expedited),
            None,
            None,
        )
        .await
        .is_err());

        // Valid IT restore without Days returns ActiveOrAccepted on HTTP 200
        let ok = restore_archived_object_with_client(
            &client,
            Provider::Generic,
            "b",
            "it-key",
            None,
            None,
            Some(RestoreTier::Standard),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(ok.status, RestoreOutcomeStatus::ActiveOrAccepted);

        let requests = server.await.unwrap();
        assert!(!requests[3].contains("<Days>"));
        assert!(requests[3]
            .contains("<GlacierJobParameters><Tier>Standard</Tier></GlacierJobParameters>"));
    }

    #[tokio::test]
    async fn oss_archive_omits_glacier_job_parameters_and_enforces_7_day_limit_with_md5() {
        let (endpoint, server) = scripted_endpoint(vec![
            head_with_headers(&[("x-amz-storage-class", "Archive")]),
            head_with_headers(&[("x-amz-storage-class", "Archive")]),
            response(202, "", ""),
        ])
        .await;
        let client = build_scripted_client(endpoint, Some(WriteGuard::OssForbidOverwrite)).await;

        // 8 days rejected for OSS Archive
        assert!(restore_archived_object_with_client(
            &client,
            Provider::Oss,
            "b",
            "oss-arch",
            None,
            Some(8),
            None,
            None,
            None,
        )
        .await
        .is_err());

        let outcome = restore_archived_object_with_client(
            &client,
            Provider::Oss,
            "b",
            "oss-arch",
            None,
            Some(5),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, RestoreOutcomeStatus::Initiated);
        assert!(outcome.provider_adapter_unverified);

        let requests = server.await.unwrap();
        let req = &requests[2];
        assert!(req.contains("<RestoreRequest><Days>5</Days></RestoreRequest>"));
        assert!(!req.contains("GlacierJobParameters"));
        assert!(header(req, "content-md5").is_some());
    }

    #[tokio::test]
    async fn oss_cold_cos_and_obs_emit_provider_specific_xml_and_respect_bounds() {
        // OSS ColdArchive -> <JobParameters>
        let (endpoint, server) = scripted_endpoint(vec![
            head_with_headers(&[("x-amz-storage-class", "ColdArchive")]),
            response(202, "", ""),
        ])
        .await;
        let client = build_scripted_client(endpoint, Some(WriteGuard::OssForbidOverwrite)).await;
        restore_archived_object_with_client(
            &client,
            Provider::Oss,
            "b",
            "cold",
            None,
            Some(14),
            Some(RestoreTier::Bulk),
            None,
            None,
        )
        .await
        .unwrap();
        let reqs = server.await.unwrap();
        assert!(reqs[1].contains("<JobParameters><Tier>Bulk</Tier></JobParameters>"));
        assert!(header(&reqs[1], "content-md5").is_some());

        // COS -> <CASJobParameters>
        let (endpoint, server) = scripted_endpoint(vec![
            head_with_headers(&[("x-amz-storage-class", "ARCHIVE")]),
            response(202, "", ""),
        ])
        .await;
        let client = build_scripted_client(endpoint, Some(WriteGuard::CosForbidOverwrite)).await;
        restore_archived_object_with_client(
            &client,
            Provider::Cos,
            "b",
            "cos-a",
            None,
            Some(7),
            Some(RestoreTier::Expedited),
            None,
            None,
        )
        .await
        .unwrap();
        let reqs = server.await.unwrap();
        assert!(reqs[1].contains("<CASJobParameters><Tier>Expedited</Tier></CASJobParameters>"));
        assert!(header(&reqs[1], "content-md5").is_some());

        // OBS -> <RestoreJob>, max 30 days, no Bulk
        let (endpoint, server) = scripted_endpoint(vec![
            head_with_headers(&[("x-amz-storage-class", "COLD")]),
            head_with_headers(&[("x-amz-storage-class", "COLD")]),
            head_with_headers(&[("x-amz-storage-class", "COLD")]),
            response(202, "", ""),
        ])
        .await;
        let client = build_scripted_client(endpoint, Some(WriteGuard::CheckFirst)).await;
        assert!(restore_archived_object_with_client(
            &client,
            Provider::Obs,
            "b",
            "obs-c",
            Some("v1"),
            Some(31),
            Some(RestoreTier::Standard),
            None,
            None,
        )
        .await
        .is_err());
        assert!(restore_archived_object_with_client(
            &client,
            Provider::Obs,
            "b",
            "obs-c",
            Some("v1"),
            Some(10),
            Some(RestoreTier::Bulk),
            None,
            None,
        )
        .await
        .is_err());
        restore_archived_object_with_client(
            &client,
            Provider::Obs,
            "b",
            "obs-c",
            Some("v1"),
            Some(10),
            Some(RestoreTier::Standard),
            None,
            None,
        )
        .await
        .unwrap();
        let reqs = server.await.unwrap();
        assert!(reqs[3].contains("?restore&versionId=v1") || reqs[3].contains("versionId=v1"));
        assert!(reqs[3].contains("<RestoreJob><Tier>Standard</Tier></RestoreJob>"));
        assert!(header(&reqs[3], "content-md5").is_some());
    }

    #[tokio::test]
    async fn restore_409_already_in_progress_and_403_head_fallback_work() {
        let (endpoint, server) = scripted_endpoint(vec![
            response(403, "", ""),
            response(
                409,
                "",
                "<Error><Code>RestoreAlreadyInProgress</Code><Message>Object restore is already in progress.</Message></Error>",
            ),
        ])
        .await;
        let client = build_scripted_client(endpoint, None).await;
        let out = restore_archived_object_with_client(
            &client,
            Provider::Generic,
            "b",
            "k",
            None,
            Some(1),
            Some(RestoreTier::Standard),
            Some("GLACIER"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.status, RestoreOutcomeStatus::AlreadyInProgress);
        assert_eq!(server.await.unwrap().len(), 2);
    }
}
