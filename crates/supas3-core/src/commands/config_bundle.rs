// SPDX-License-Identifier: AGPL-3.0-or-later
//! Sanitized configuration export & two-phase approved import for connections
//! (`profiles.json`) and scheduled local-folder sync jobs (`saved-jobs.json`).
//!
//! Security invariants:
//! - Secret storage fields (`secret_access_key`, `session_token`, `secret_ref`)
//!   do not exist on export DTOs and are never read from the keychain on export.
//! - Custom endpoint and public URLs are validated on both export and import to
//!   reject embedded credentials (userinfo), queries, and fragments.
//! - Imported `id` and `secret_ref` are never accepted; every created profile
//!   receives fresh UUIDs and starts in `SecretState::Missing` when a secret is
//!   required.
//! - Preview returns an opaque, single-use, expiring token bound to the parsed
//!   bundle and observed conflict `cache_identity` values; apply re-verifies
//!   every profile conflict, active transfer/job, and local `FolderIdentity`
//!   under the global lock order `JobState -> ProfileState`.
//! - Imported scheduled jobs are always written with `enabled = false`,
//!   `next_run = None`, and `last_run = None`.

use super::{
    jobs::{JobConfig, JobState, SavedJob},
    profiles::ProfileState,
    transfer::TransferState,
};
use crate::credentials::{
    credentials_match_for_secret_reuse, validate_endpoint_url_safe, validate_profile_name,
    Addressing, Compatibility, CredentialType, ImportProfileOp, ListVersion, Profile, Provider,
    SecretState, WriteGuard,
};
use crate::error::{AppError, Result};
use crate::fsutil::{
    inspect_local_folder, open_verified_folder, read_bounded_file, FolderIdentity,
};
use crate::host::State;
use crate::s3::S3State;
use crate::transfer::controls::{validate_bandwidth, Filters, SyncDirection, SyncOptions};
use crate::transfer::public_url::PublicUrls;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const CONFIG_BUNDLE_VERSION: u32 = 1;
pub const MAX_CONFIG_BUNDLE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_EXPORTED_PROFILES: usize = 200;
pub const MAX_EXPORTED_JOBS: usize = 50;

const MAX_PREVIEW_SESSIONS: usize = 8;
const PREVIEW_SESSION_TTL: Duration = Duration::from_secs(900);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigBundle {
    pub version: u32,
    pub exported_at: String,
    pub app_version: String,
    pub profiles: Vec<ExportedProfile>,
    #[serde(default)]
    pub scheduled_jobs: Vec<ExportedScheduledJob>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportedProfile {
    /// Bundle-internal link key referenced by `ExportedScheduledJob`; never
    /// reused as a persisted `Profile.id` or `secret_ref`.
    pub export_key: String,
    pub name: String,
    pub credential: ExportedCredential,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default)]
    pub compat: ExportedCompatibility,
    #[serde(default)]
    pub public_urls: ExportedPublicUrls,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ExportedCredential {
    Environment,
    SharedConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_name: Option<String>,
    },
    Manual {
        #[serde(default)]
        access_key_id: String,
    },
    CustomEndpoint {
        endpoint_url: String,
        #[serde(default)]
        access_key_id: String,
    },
}

/// Strict bundle-only DTO for [`Compatibility`] so the bundle enforces
/// `deny_unknown_fields` recursively without breaking older `profiles.json`
/// files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExportedCompatibility {
    pub provider: Provider,
    pub addressing: Addressing,
    pub list_version: ListVersion,
    pub write_guard: WriteGuard,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_bucket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_prefix: Option<String>,
}

impl From<&Compatibility> for ExportedCompatibility {
    fn from(value: &Compatibility) -> Self {
        Self {
            provider: value.provider,
            addressing: value.addressing,
            list_version: value.list_version,
            write_guard: value.write_guard,
            default_bucket: value.default_bucket.clone(),
            default_prefix: value.default_prefix.clone(),
        }
    }
}

impl From<ExportedCompatibility> for Compatibility {
    fn from(value: ExportedCompatibility) -> Self {
        Self {
            provider: value.provider,
            addressing: value.addressing,
            list_version: value.list_version,
            write_guard: value.write_guard,
            default_bucket: value.default_bucket,
            default_prefix: value.default_prefix,
        }
    }
}

/// Strict bundle-only DTO for [`PublicUrls`] enforcing `deny_unknown_fields`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExportedPublicUrls {
    pub base_url: String,
    pub include_bucket: bool,
    pub bucket_overrides: BTreeMap<String, String>,
}

impl From<&PublicUrls> for ExportedPublicUrls {
    fn from(value: &PublicUrls) -> Self {
        Self {
            base_url: value.base_url.clone(),
            include_bucket: value.include_bucket,
            bucket_overrides: value.bucket_overrides.clone(),
        }
    }
}

impl From<ExportedPublicUrls> for PublicUrls {
    fn from(value: ExportedPublicUrls) -> Self {
        Self {
            base_url: value.base_url,
            include_bucket: value.include_bucket,
            bucket_overrides: value.bucket_overrides,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportedScheduledJob {
    pub name: String,
    pub profile_export_key: String,
    pub local_path: String,
    pub bucket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub options: SyncOptions,
    #[serde(default)]
    pub bandwidth: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_minutes: Option<u32>,
    #[serde(default)]
    pub allow_replacement: bool,
    #[serde(default, skip_serializing_if = "SyncDirection::is_upload")]
    pub direction: SyncDirection,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ExportOptions {
    pub include_jobs: bool,
    pub omit_access_key_ids: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            include_jobs: true,
            omit_access_key_ids: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportBundleResult {
    pub json: String,
    pub profile_count: usize,
    pub job_count: usize,
    pub skipped_orphan_jobs: usize,
    pub omitted_access_key_ids: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepSecretUnavailableReason {
    CredentialTypeChanged,
    EndpointChanged,
    AccessKeyChangedOrOmitted,
    ExistingSecretMissing,
    NotSecretBased,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConflictInfo {
    pub existing_profile_id: String,
    pub existing_cache_identity: String,
    pub existing_secret_state: SecretState,
    pub can_keep_existing_secret: bool,
    pub keep_secret_unavailable_reason: Option<KeepSecretUnavailableReason>,
    pub active_transfers_count: usize,
    pub active_jobs_count: usize,
    pub existing_saved_jobs_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileImportPreview {
    pub export_key: String,
    pub name: String,
    pub credential_kind: String,
    pub endpoint_url: Option<String>,
    pub region: Option<String>,
    pub access_key_id_present: bool,
    pub needs_secret: bool,
    pub suggested_rename: String,
    pub conflict: Option<ProfileConflictInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalPathStatus {
    /// A real, non-symlink directory already exists at this path on this
    /// machine. Because it may belong to different data than on the exporting
    /// machine, the user must review and explicitly approve it (or re-select).
    ExistingFolderNeedsReview {
        canonical_path: String,
        folder_identity: FolderIdentity,
    },
    /// The path is missing, non-absolute on this OS, a file, or a symlink.
    NeedsReselect { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedImportFolder {
    pub canonical_path: String,
    pub folder_identity: FolderIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobImportPreview {
    pub job_index: usize,
    pub name: String,
    pub profile_export_key: String,
    pub profile_name: String,
    pub local_path: String,
    pub local_path_status: LocalPathStatus,
    pub bucket: String,
    pub region: Option<String>,
    pub prefix: String,
    pub options: SyncOptions,
    pub bandwidth: u64,
    pub interval_minutes: Option<u32>,
    pub allow_replacement: bool,
    #[serde(default)]
    pub direction: SyncDirection,
    pub target_needs_secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigImportPreview {
    pub preview_token: String,
    pub exported_at: String,
    pub app_version: String,
    pub existing_jobs_count: usize,
    pub max_jobs: usize,
    pub jobs_store_unavailable: Option<String>,
    pub profiles: Vec<ProfileImportPreview>,
    pub jobs: Vec<JobImportPreview>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ProfileImportAction {
    Skip,
    Create {
        name: String,
    },
    Overwrite {
        existing_id: String,
        keep_existing_secret: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileImportDecision {
    pub export_key: String,
    pub action: ProfileImportAction,
}

/// Complete, user-reviewed job snapshot bound to the import approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovedJobSnapshot {
    pub name: String,
    pub profile_export_key: String,
    pub local_path: String,
    pub folder_identity: FolderIdentity,
    pub bucket: String,
    pub region: Option<String>,
    pub prefix: String,
    pub options: SyncOptions,
    pub bandwidth: u64,
    pub interval_minutes: Option<u32>,
    pub allow_replacement: bool,
    #[serde(default)]
    pub direction: SyncDirection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobImportDecision {
    pub job_index: usize,
    pub include: bool,
    pub approved_snapshot: Option<ApprovedJobSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportPlan {
    pub preview_token: String,
    pub profiles: Vec<ProfileImportDecision>,
    pub jobs: Vec<JobImportDecision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobSkipReason {
    UserSkipped,
    ParentProfileSkipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedJobReport {
    pub job_index: usize,
    pub name: String,
    pub reason: JobSkipReason,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigImportReport {
    pub profiles_created: usize,
    pub profiles_overwritten: usize,
    pub profiles_skipped: usize,
    pub overwritten_profile_ids: Vec<String>,
    pub missing_credential_profiles: Vec<String>,
    pub affected_existing_jobs_count: usize,
    pub jobs_imported: usize,
    pub jobs_skipped: Vec<SkippedJobReport>,
    pub phase2_error: Option<String>,
}

#[derive(Debug, Clone)]
struct ObservedConflict {
    existing_id: String,
    expected_cache_identity: String,
}

#[derive(Debug, Clone)]
struct ImportSession {
    created_at: Instant,
    bundle: ConfigBundle,
    observed_conflicts: HashMap<String, ObservedConflict>,
}

#[derive(Default)]
pub struct ImportPreviewStore(Mutex<HashMap<String, ImportSession>>);

impl ImportPreviewStore {
    async fn insert(&self, session: ImportSession) -> String {
        let token = uuid::Uuid::new_v4().to_string();
        let mut sessions = self.0.lock().await;
        sessions.retain(|_, s| s.created_at.elapsed() < PREVIEW_SESSION_TTL);
        while sessions.len() >= MAX_PREVIEW_SESSIONS {
            if let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&oldest);
            } else {
                break;
            }
        }
        sessions.insert(token.clone(), session);
        token
    }

    async fn get(&self, token: &str) -> Result<ImportSession> {
        let mut sessions = self.0.lock().await;
        sessions.retain(|_, s| s.created_at.elapsed() < PREVIEW_SESSION_TTL);
        sessions.get(token).cloned().ok_or_else(|| {
            AppError::ConfigError(
                "Import preview expired or was already used. Open the configuration file again."
                    .into(),
            )
        })
    }

    async fn remove(&self, token: &str) {
        self.0.lock().await.remove(token);
    }
}

pub async fn cancel_import_preview(token: String, previews: State<'_, ImportPreviewStore>) {
    previews.remove(&token).await;
}

fn canonical_path_to_utf8(path: &std::path::Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| AppError::ConfigError("Local folder path must be valid UTF-8.".into()))
}

/// Validates a local folder chosen by the user inside the import preview
/// dialog and returns its canonical path and [`FolderIdentity`].
pub async fn verify_import_folder(path: String) -> Result<VerifiedImportFolder> {
    let (canonical, folder_identity) =
        tokio::task::spawn_blocking(move || inspect_local_folder(&PathBuf::from(&path)))
            .await
            .map_err(|e| AppError::IoError(e.to_string()))?
            .map_err(|e| AppError::ConfigError(e.to_string()))?;
    let canonical_path = canonical_path_to_utf8(&canonical)?;
    Ok(VerifiedImportFolder {
        canonical_path,
        folder_identity,
    })
}

fn exported_profile_to_profile(item: &ExportedProfile) -> Result<Profile> {
    let name = validate_profile_name(&item.name)?;
    let credential_type = match &item.credential {
        ExportedCredential::Environment => CredentialType::Environment,
        ExportedCredential::SharedConfig { profile_name } => CredentialType::SharedConfig {
            profile_name: profile_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string),
        },
        ExportedCredential::Manual { access_key_id } => CredentialType::Manual {
            access_key_id: access_key_id.trim().to_string(),
            secret_access_key: String::new(),
        },
        ExportedCredential::CustomEndpoint {
            endpoint_url,
            access_key_id,
        } => {
            validate_endpoint_url_safe(endpoint_url)?;
            CredentialType::CustomEndpoint {
                endpoint_url: endpoint_url.trim().to_string(),
                access_key_id: access_key_id.trim().to_string(),
                secret_access_key: String::new(),
            }
        }
    };
    let region = item
        .region
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string);
    let mut profile = Profile::new(name, credential_type, region);
    profile.compat = item.compat.clone().into();
    profile
        .compat
        .normalize_default_prefix_in_place()
        .map_err(AppError::ConfigError)?;
    profile.public_urls = item.public_urls.clone().into();
    profile.public_urls.validate()?;
    crate::s3::client::validate_profile_compat(&profile)?;
    Ok(profile)
}

fn validate_exported_job_fields(
    job: &ExportedScheduledJob,
    target_profile: &Profile,
) -> Result<()> {
    if job.name.trim().is_empty() || job.name.len() > 120 || job.name.chars().any(char::is_control)
    {
        return Err(AppError::ConfigError(
            "Use a job name of 1 to 120 bytes without control characters.".into(),
        ));
    }
    if job.local_path.len() > 4096 {
        return Err(AppError::ConfigError(
            "Scheduled job local path exceeds 4,096 bytes.".into(),
        ));
    }
    if job.bucket.is_empty()
        || job.bucket.len() > 255
        || job.prefix.len() > 1024
        || (!job.prefix.is_empty() && !job.prefix.ends_with('/'))
    {
        return Err(AppError::ConfigError(format!(
            "Scheduled job '{}' has an invalid bucket or folder prefix.",
            job.name
        )));
    }
    crate::s3::client::ensure_bucket_allowed(target_profile, &job.bucket)?;
    if job
        .interval_minutes
        .is_some_and(|m| !(15..=10080).contains(&m))
    {
        return Err(AppError::ConfigError(
            "Schedule intervals must be 15 minutes to 7 days.".into(),
        ));
    }
    if !job.options.skip_existing && !job.allow_replacement {
        return Err(AppError::ConfigError(format!(
            "Scheduled job '{}' must either skip existing objects or explicitly declare replacement.",
            job.name
        )));
    }
    Filters::new(&job.options)?;
    validate_bandwidth(job.bandwidth)?;
    Ok(())
}

fn suggest_unique_name(base: &str, existing_names: &HashSet<String>) -> String {
    let trimmed = base.trim();
    for suffix_num in 1..=999 {
        let suffix = if suffix_num == 1 {
            " (imported)".to_string()
        } else {
            format!(" (imported {suffix_num})")
        };
        let max_prefix = 120usize.saturating_sub(suffix.len());
        let mut prefix = trimmed;
        while prefix.len() > max_prefix {
            let mut end = max_prefix;
            while end > 0 && !prefix.is_char_boundary(end) {
                end -= 1;
            }
            prefix = &prefix[..end];
        }
        let candidate = format!("{prefix}{suffix}");
        if !existing_names.contains(&candidate) {
            return candidate;
        }
    }
    format!(
        "imported-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

fn evaluate_keep_secret(
    existing: &Profile,
    incoming: &Profile,
    existing_has_readable_secret: bool,
) -> (bool, Option<KeepSecretUnavailableReason>) {
    if !incoming.needs_secret() {
        return (false, Some(KeepSecretUnavailableReason::NotSecretBased));
    }
    if !existing.needs_secret() {
        return (
            false,
            Some(KeepSecretUnavailableReason::CredentialTypeChanged),
        );
    }
    let same_variant = matches!(
        (&existing.credential_type, &incoming.credential_type),
        (CredentialType::Manual { .. }, CredentialType::Manual { .. })
            | (
                CredentialType::CustomEndpoint { .. },
                CredentialType::CustomEndpoint { .. }
            )
    );
    if !same_variant {
        return (
            false,
            Some(KeepSecretUnavailableReason::CredentialTypeChanged),
        );
    }
    if let (
        CredentialType::CustomEndpoint {
            endpoint_url: old_ep,
            ..
        },
        CredentialType::CustomEndpoint {
            endpoint_url: new_ep,
            ..
        },
    ) = (&existing.credential_type, &incoming.credential_type)
    {
        if crate::credentials::canonical_endpoint_for_comparison(old_ep)
            != crate::credentials::canonical_endpoint_for_comparison(new_ep)
        {
            return (false, Some(KeepSecretUnavailableReason::EndpointChanged));
        }
    }
    if !credentials_match_for_secret_reuse(existing, incoming) {
        return (
            false,
            Some(KeepSecretUnavailableReason::AccessKeyChangedOrOmitted),
        );
    }
    if existing.credentials_missing || !existing_has_readable_secret {
        return (
            false,
            Some(KeepSecretUnavailableReason::ExistingSecretMissing),
        );
    }
    (true, None)
}

/// Exports profiles (and optionally saved sync jobs) into a strictly sanitized,
/// versioned JSON configuration bundle. Secret keys, session tokens, and
/// `secret_ref` keys are never read or serialized.
pub async fn export_config_bundle(
    options: ExportOptions,
    app_version: String,
    profiles_state: State<'_, ProfileState>,
    jobs_state: State<'_, JobState>,
) -> Result<ExportBundleResult> {
    // Global lock order: JobState -> ProfileState.
    let (profiles_snapshot, jobs_snapshot) = {
        let jobs_snapshot = if options.include_jobs {
            let store = jobs_state.lock().await;
            if let Some(error) = store.error() {
                return Err(AppError::ConfigError(format!(
                    "Cannot export scheduled jobs while the jobs store is unavailable: {error}"
                )));
            }
            store.jobs_snapshot()
        } else {
            Vec::new()
        };
        let pm = profiles_state.read().await;
        let profiles = pm.list_profiles().await?;
        (profiles, jobs_snapshot)
    };

    if profiles_snapshot.len() > MAX_EXPORTED_PROFILES {
        return Err(AppError::ConfigError(format!(
            "Cannot export more than {MAX_EXPORTED_PROFILES} connections."
        )));
    }

    let mut id_to_export_key = HashMap::with_capacity(profiles_snapshot.len());
    let mut exported_profiles = Vec::with_capacity(profiles_snapshot.len());

    for (idx, profile) in profiles_snapshot.iter().enumerate() {
        validate_profile_name(&profile.name)?;
        profile.public_urls.validate()?;
        crate::s3::client::validate_profile_compat(profile)?;

        let export_key = format!("profile-{}", idx + 1);
        let credential = match &profile.credential_type {
            CredentialType::Environment => ExportedCredential::Environment,
            CredentialType::SharedConfig { profile_name } => ExportedCredential::SharedConfig {
                profile_name: profile_name.clone(),
            },
            CredentialType::Manual { access_key_id, .. } => ExportedCredential::Manual {
                access_key_id: if options.omit_access_key_ids {
                    String::new()
                } else {
                    access_key_id.clone()
                },
            },
            CredentialType::CustomEndpoint {
                endpoint_url,
                access_key_id,
                ..
            } => {
                validate_endpoint_url_safe(endpoint_url).map_err(|err| {
                    AppError::ConfigError(format!(
                        "Connection '{}' cannot be exported safely: {err}",
                        profile.name
                    ))
                })?;
                ExportedCredential::CustomEndpoint {
                    endpoint_url: endpoint_url.clone(),
                    access_key_id: if options.omit_access_key_ids {
                        String::new()
                    } else {
                        access_key_id.clone()
                    },
                }
            }
        };

        id_to_export_key.insert(profile.id.clone(), export_key.clone());
        exported_profiles.push(ExportedProfile {
            export_key,
            name: profile.name.clone(),
            credential,
            region: profile.region.clone(),
            compat: ExportedCompatibility::from(&profile.compat),
            public_urls: ExportedPublicUrls::from(&profile.public_urls),
        });
    }

    let mut exported_jobs = Vec::new();
    let mut skipped_orphan_jobs = 0usize;
    if options.include_jobs {
        for job in &jobs_snapshot {
            let Some(profile_export_key) = id_to_export_key.get(&job.config.profile_id) else {
                skipped_orphan_jobs += 1;
                continue;
            };
            exported_jobs.push(ExportedScheduledJob {
                name: job.config.name.clone(),
                profile_export_key: profile_export_key.clone(),
                local_path: job.config.local_path.clone(),
                bucket: job.config.bucket.clone(),
                region: job.config.region.clone(),
                prefix: job.config.prefix.clone(),
                options: job.config.options.clone(),
                bandwidth: job.config.bandwidth,
                interval_minutes: job.config.interval_minutes,
                allow_replacement: job.config.allow_replacement,
                direction: job.config.direction,
            });
        }
        if exported_jobs.len() > MAX_EXPORTED_JOBS {
            return Err(AppError::ConfigError(format!(
                "Cannot export more than {MAX_EXPORTED_JOBS} scheduled jobs."
            )));
        }
    }

    let bundle = ConfigBundle {
        version: CONFIG_BUNDLE_VERSION,
        exported_at: chrono::Utc::now().to_rfc3339(),
        app_version,
        profiles: exported_profiles,
        scheduled_jobs: exported_jobs,
    };

    let json = serde_json::to_string_pretty(&bundle)?;
    if json.len() > MAX_CONFIG_BUNDLE_BYTES {
        return Err(AppError::ConfigError(format!(
            "Exported configuration exceeds the {} MiB limit and cannot be imported safely.",
            MAX_CONFIG_BUNDLE_BYTES / (1024 * 1024)
        )));
    }

    Ok(ExportBundleResult {
        json,
        profile_count: bundle.profiles.len(),
        job_count: bundle.scheduled_jobs.len(),
        skipped_orphan_jobs,
        omitted_access_key_ids: options.omit_access_key_ids,
    })
}

/// Reads a configuration bundle file safely with bounded regular-file I/O
/// (4 MiB hard cap, rejecting FIFOs/devices) and runs [`preview_config_import_json`].
pub async fn preview_config_import_file(
    path: PathBuf,
    profiles_state: State<'_, ProfileState>,
    jobs_state: State<'_, JobState>,
    transfers_state: State<'_, TransferState>,
    previews_state: State<'_, ImportPreviewStore>,
) -> Result<ConfigImportPreview> {
    let bytes =
        tokio::task::spawn_blocking(move || read_bounded_file(&path, MAX_CONFIG_BUNDLE_BYTES))
            .await
            .map_err(|e| AppError::IoError(e.to_string()))?
            .map_err(|e| AppError::ConfigError(e.to_string()))?;
    let json = String::from_utf8(bytes)
        .map_err(|_| AppError::ConfigError("Configuration file is not valid UTF-8.".into()))?;
    preview_config_import_json(
        json,
        profiles_state,
        jobs_state,
        transfers_state,
        previews_state,
    )
    .await
}

/// Parses and validates a configuration bundle JSON string, checks local
/// conflicts and folder status, and stores an immutable, single-use
/// [`ImportSession`] bound to the returned `preview_token`.
pub async fn preview_config_import_json(
    json: String,
    profiles_state: State<'_, ProfileState>,
    jobs_state: State<'_, JobState>,
    transfers_state: State<'_, TransferState>,
    previews_state: State<'_, ImportPreviewStore>,
) -> Result<ConfigImportPreview> {
    if json.len() > MAX_CONFIG_BUNDLE_BYTES {
        return Err(AppError::ConfigError(format!(
            "Configuration file exceeds the {} MiB maximum size.",
            MAX_CONFIG_BUNDLE_BYTES / (1024 * 1024)
        )));
    }

    let bundle: ConfigBundle = serde_json::from_str(&json).map_err(|e| {
        AppError::ConfigError(format!(
            "Configuration file is invalid or contains unsupported fields: {e}"
        ))
    })?;

    if bundle.version != CONFIG_BUNDLE_VERSION {
        return Err(AppError::ConfigError(format!(
            "Unsupported configuration bundle version {} (expected {}).",
            bundle.version, CONFIG_BUNDLE_VERSION
        )));
    }
    if bundle.profiles.len() > MAX_EXPORTED_PROFILES {
        return Err(AppError::ConfigError(format!(
            "Configuration file contains more than {MAX_EXPORTED_PROFILES} connections."
        )));
    }
    if bundle.scheduled_jobs.len() > MAX_EXPORTED_JOBS {
        return Err(AppError::ConfigError(format!(
            "Configuration file contains more than {MAX_EXPORTED_JOBS} scheduled jobs."
        )));
    }

    let mut seen_export_keys = HashSet::with_capacity(bundle.profiles.len());
    let mut seen_bundle_names = HashSet::with_capacity(bundle.profiles.len());
    let mut parsed_profiles: HashMap<String, Profile> =
        HashMap::with_capacity(bundle.profiles.len());

    for item in &bundle.profiles {
        if item.export_key.trim().is_empty()
            || item.export_key.len() > 120
            || !seen_export_keys.insert(item.export_key.clone())
        {
            return Err(AppError::ConfigError(
                "Configuration file contains missing or duplicate connection export keys.".into(),
            ));
        }
        let profile = exported_profile_to_profile(item)?;
        if !seen_bundle_names.insert(profile.name.clone()) {
            return Err(AppError::ConfigError(format!(
                "Configuration file contains duplicate connection name '{}'.",
                profile.name
            )));
        }
        parsed_profiles.insert(item.export_key.clone(), profile);
    }

    // Validate all jobs against their referenced bundle profiles and inspect
    // local folder paths on the blocking pool.
    let mut folder_paths = Vec::with_capacity(bundle.scheduled_jobs.len());
    for job in &bundle.scheduled_jobs {
        let target_profile = parsed_profiles
            .get(&job.profile_export_key)
            .ok_or_else(|| {
                AppError::ConfigError(format!(
                    "Scheduled job '{}' references unknown connection '{}'.",
                    job.name, job.profile_export_key
                ))
            })?;
        validate_exported_job_fields(job, target_profile)?;
        folder_paths.push(job.local_path.clone());
    }

    let folder_statuses: Vec<LocalPathStatus> = tokio::task::spawn_blocking(move || {
        folder_paths
            .into_iter()
            .map(|raw| match inspect_local_folder(&PathBuf::from(&raw)) {
                Ok((canonical, folder_identity)) => match canonical_path_to_utf8(&canonical) {
                    Ok(canonical_path) => LocalPathStatus::ExistingFolderNeedsReview {
                        canonical_path,
                        folder_identity,
                    },
                    Err(err) => LocalPathStatus::NeedsReselect {
                        reason: err.to_string(),
                    },
                },
                Err(err) => LocalPathStatus::NeedsReselect {
                    reason: err.to_string(),
                },
            })
            .collect()
    })
    .await
    .map_err(|e| AppError::IoError(e.to_string()))?;

    // Gather existing state under canonical lock order: JobState -> ProfileState.
    let (
        existing_jobs_count,
        jobs_store_unavailable,
        existing_by_name,
        existing_names,
        existing_profile_meta,
    ) = {
        let jobs_guard = jobs_state.lock().await;
        let jobs_err = jobs_guard.error().map(str::to_string);
        let jobs_count = jobs_guard.job_count();

        let pm = profiles_state.read().await;
        let existing_list = pm.list_profiles().await?;
        let mut by_name = HashMap::with_capacity(existing_list.len());
        let mut names = HashSet::with_capacity(existing_list.len());
        let mut meta = HashMap::new();
        for existing in existing_list {
            names.insert(existing.name.clone());
            // Only probe OS keychain and job counts for connections that
            // actually collide by name with the incoming bundle.
            if seen_bundle_names.contains(&existing.name) {
                let (secret_state, readable) = pm.secret_state_and_readable(&existing);
                let active_jobs = jobs_guard.count_active_jobs_for_profile(&existing.id);
                let saved_jobs = jobs_guard.count_jobs_for_profile(&existing.id);
                meta.insert(
                    existing.id.clone(),
                    (secret_state, readable, active_jobs, saved_jobs),
                );
            }
            by_name.insert(existing.name.clone(), existing);
        }
        (jobs_count, jobs_err, by_name, names, meta)
    };

    let mut all_reserved_names = existing_names;
    for name in &seen_bundle_names {
        all_reserved_names.insert(name.clone());
    }

    let mut observed_conflicts = HashMap::new();
    let mut profile_previews = Vec::with_capacity(bundle.profiles.len());

    for item in &bundle.profiles {
        let parsed = &parsed_profiles[&item.export_key];
        let (credential_kind, endpoint_url, access_key_id_present) = match &item.credential {
            ExportedCredential::Environment => ("environment".to_string(), None, false),
            ExportedCredential::SharedConfig { .. } => ("shared_config".to_string(), None, false),
            ExportedCredential::Manual { access_key_id } => {
                ("manual".to_string(), None, !access_key_id.trim().is_empty())
            }
            ExportedCredential::CustomEndpoint {
                endpoint_url,
                access_key_id,
            } => (
                "custom_endpoint".to_string(),
                Some(endpoint_url.trim().to_string()),
                !access_key_id.trim().is_empty(),
            ),
        };

        let conflict = if let Some(existing) = existing_by_name.get(&parsed.name) {
            let (existing_secret_state, readable, active_jobs_count, existing_saved_jobs_count) =
                existing_profile_meta[&existing.id];
            let active_transfers_count = transfers_state
                .count_active_jobs_for_profile(&existing.id)
                .await;
            let (can_keep_existing_secret, keep_secret_unavailable_reason) =
                evaluate_keep_secret(existing, parsed, readable);
            let existing_cache_identity = existing.cache_identity();
            observed_conflicts.insert(
                item.export_key.clone(),
                ObservedConflict {
                    existing_id: existing.id.clone(),
                    expected_cache_identity: existing_cache_identity.clone(),
                },
            );
            Some(ProfileConflictInfo {
                existing_profile_id: existing.id.clone(),
                existing_cache_identity,
                existing_secret_state,
                can_keep_existing_secret,
                keep_secret_unavailable_reason,
                active_transfers_count,
                active_jobs_count,
                existing_saved_jobs_count,
            })
        } else {
            None
        };

        let suggested_rename = suggest_unique_name(&parsed.name, &all_reserved_names);
        all_reserved_names.insert(suggested_rename.clone());

        profile_previews.push(ProfileImportPreview {
            export_key: item.export_key.clone(),
            name: parsed.name.clone(),
            credential_kind,
            endpoint_url,
            region: parsed.region.clone(),
            access_key_id_present,
            needs_secret: parsed.needs_secret(),
            suggested_rename,
            conflict,
        });
    }

    let mut job_previews = Vec::with_capacity(bundle.scheduled_jobs.len());
    for (idx, (job, path_status)) in bundle
        .scheduled_jobs
        .iter()
        .zip(folder_statuses)
        .enumerate()
    {
        let target = &parsed_profiles[&job.profile_export_key];
        job_previews.push(JobImportPreview {
            job_index: idx,
            name: job.name.clone(),
            profile_export_key: job.profile_export_key.clone(),
            profile_name: target.name.clone(),
            local_path: job.local_path.clone(),
            local_path_status: path_status,
            bucket: job.bucket.clone(),
            region: job.region.clone(),
            prefix: job.prefix.clone(),
            options: job.options.clone(),
            bandwidth: job.bandwidth,
            interval_minutes: job.interval_minutes,
            allow_replacement: job.allow_replacement,
            direction: job.direction,
            target_needs_secret: target.needs_secret(),
        });
    }

    let exported_at = bundle.exported_at.clone();
    let app_version = bundle.app_version.clone();
    let preview_token = previews_state
        .insert(ImportSession {
            created_at: Instant::now(),
            bundle,
            observed_conflicts,
        })
        .await;

    Ok(ConfigImportPreview {
        preview_token,
        exported_at,
        app_version,
        existing_jobs_count,
        max_jobs: MAX_EXPORTED_JOBS,
        jobs_store_unavailable,
        profiles: profile_previews,
        jobs: job_previews,
    })
}

/// Applies an approved [`ImportPlan`] against the immutable [`ImportSession`]
/// identified by `plan.preview_token`.
///
/// Two-phase commit under canonical lock order `JobState -> ProfileState`:
/// 1. Phase 1 atomically commits all selected profiles to `profiles.json`. If
///    Phase 1 fails, nothing is written and Phase 2 does not run.
/// 2. Phase 2 binds approved jobs to the exact committed `profile_id` and
///    `cache_identity` while still holding both locks, and commits atomically
///    to `saved-jobs.json` with `enabled = false`. If Phase 2 fails, Phase 1
///    remains committed and `report.phase2_error` honestly reports the failure.
pub async fn apply_config_import(
    plan: ImportPlan,
    profiles_state: State<'_, ProfileState>,
    jobs_state: State<'_, JobState>,
    transfers_state: State<'_, TransferState>,
    s3_state: State<'_, S3State>,
    previews_state: State<'_, ImportPreviewStore>,
) -> Result<ConfigImportReport> {
    let session = previews_state.get(&plan.preview_token).await?;

    let bundle_profiles: HashMap<&str, &ExportedProfile> = session
        .bundle
        .profiles
        .iter()
        .map(|p| (p.export_key.as_str(), p))
        .collect();

    let mut seen_decision_keys = HashSet::with_capacity(plan.profiles.len());
    let mut profile_ops = Vec::new();
    let mut active_export_keys = HashSet::new();
    let mut overwrite_ids = Vec::new();
    let mut profiles_skipped = 0usize;

    for decision in &plan.profiles {
        if !seen_decision_keys.insert(decision.export_key.as_str()) {
            return Err(AppError::ConfigError(
                "Duplicate profile decision in import plan.".into(),
            ));
        }
        let exported = bundle_profiles
            .get(decision.export_key.as_str())
            .ok_or_else(|| {
                AppError::ConfigError(format!(
                    "Import plan references unknown connection '{}'.",
                    decision.export_key
                ))
            })?;
        match &decision.action {
            ProfileImportAction::Skip => {
                profiles_skipped += 1;
            }
            ProfileImportAction::Create { name } => {
                let mut profile = exported_profile_to_profile(exported)?;
                profile.name = validate_profile_name(name)?;
                active_export_keys.insert(decision.export_key.clone());
                profile_ops.push(ImportProfileOp::Create {
                    export_key: decision.export_key.clone(),
                    profile,
                });
            }
            ProfileImportAction::Overwrite {
                existing_id,
                keep_existing_secret,
            } => {
                let observed = session
                    .observed_conflicts
                    .get(&decision.export_key)
                    .ok_or_else(|| {
                        AppError::ConfigError(
                            "Overwrite target was not present during import preview. Reload preview."
                                .into(),
                        )
                    })?;
                if observed.existing_id != *existing_id {
                    return Err(AppError::ConfigError(
                        "Overwrite target does not match the previewed connection.".into(),
                    ));
                }
                let profile = exported_profile_to_profile(exported)?;
                active_export_keys.insert(decision.export_key.clone());
                overwrite_ids.push(existing_id.clone());
                profile_ops.push(ImportProfileOp::Overwrite {
                    export_key: decision.export_key.clone(),
                    existing_id: existing_id.clone(),
                    expected_cache_identity: observed.expected_cache_identity.clone(),
                    keep_existing_secret: *keep_existing_secret,
                    profile,
                });
            }
        }
    }

    // Any bundle profile omitted from plan.profiles counts as skipped.
    profiles_skipped += session
        .bundle
        .profiles
        .len()
        .saturating_sub(seen_decision_keys.len());

    // Validate job decisions against the immutable bundle snapshot.
    let mut seen_job_indices = HashSet::with_capacity(plan.jobs.len());
    let mut selected_jobs: Vec<(usize, ApprovedJobSnapshot)> = Vec::new();
    let mut jobs_skipped: Vec<SkippedJobReport> = Vec::new();

    for decision in &plan.jobs {
        if !seen_job_indices.insert(decision.job_index) {
            return Err(AppError::ConfigError(
                "Duplicate scheduled job decision in import plan.".into(),
            ));
        }
        let bundle_job = session
            .bundle
            .scheduled_jobs
            .get(decision.job_index)
            .ok_or_else(|| {
                AppError::ConfigError(format!(
                    "Import plan references unknown scheduled job index {}.",
                    decision.job_index
                ))
            })?;

        if !decision.include {
            let reason = if !active_export_keys.contains(&bundle_job.profile_export_key) {
                JobSkipReason::ParentProfileSkipped
            } else {
                JobSkipReason::UserSkipped
            };
            jobs_skipped.push(SkippedJobReport {
                job_index: decision.job_index,
                name: bundle_job.name.clone(),
                reason,
            });
            continue;
        }

        if !active_export_keys.contains(&bundle_job.profile_export_key) {
            return Err(AppError::ConfigError(format!(
                "Scheduled job '{}' cannot be imported because its connection was skipped.",
                bundle_job.name
            )));
        }

        let snap = decision.approved_snapshot.as_ref().ok_or_else(|| {
            AppError::ConfigError(format!(
                "Scheduled job '{}' must be explicitly approved before importing.",
                bundle_job.name
            ))
        })?;

        // Bind immutable bundle fields so a modified plan cannot silently swap
        // destinations, names, filters, bandwidth, or schedules.
        if snap.name != bundle_job.name
            || snap.profile_export_key != bundle_job.profile_export_key
            || snap.bucket != bundle_job.bucket
            || snap.region != bundle_job.region
            || snap.prefix != bundle_job.prefix
            || snap.options.include != bundle_job.options.include
            || snap.options.exclude != bundle_job.options.exclude
            || snap.bandwidth != bundle_job.bandwidth
            || snap.interval_minutes != bundle_job.interval_minutes
            || snap.direction != bundle_job.direction
        {
            return Err(AppError::ConfigError(format!(
                "Approved snapshot for scheduled job '{}' does not match the previewed bundle.",
                bundle_job.name
            )));
        }
        if snap.allow_replacement && !bundle_job.allow_replacement {
            return Err(AppError::ConfigError(format!(
                "Scheduled job '{}' cannot enable replacement when the exported bundle had replacement disabled.",
                bundle_job.name
            )));
        }
        if !snap.options.skip_existing && !snap.allow_replacement {
            return Err(AppError::ConfigError(format!(
                "Scheduled job '{}' must either skip existing objects or explicitly approve replacement.",
                bundle_job.name
            )));
        }
        Filters::new(&snap.options)?;
        validate_bandwidth(snap.bandwidth)?;
        selected_jobs.push((decision.job_index, snap.clone()));
    }

    for (idx, bundle_job) in session.bundle.scheduled_jobs.iter().enumerate() {
        if !seen_job_indices.contains(&idx) {
            let reason = if !active_export_keys.contains(&bundle_job.profile_export_key) {
                JobSkipReason::ParentProfileSkipped
            } else {
                JobSkipReason::UserSkipped
            };
            jobs_skipped.push(SkippedJobReport {
                job_index: idx,
                name: bundle_job.name.clone(),
                reason,
            });
        }
    }

    // Off-lock preflight 1: reject overwriting any connection that currently
    // has queued or running transfers.
    for existing_id in &overwrite_ids {
        let active_transfers = transfers_state
            .count_active_jobs_for_profile(existing_id)
            .await;
        if active_transfers > 0 {
            return Err(AppError::ConfigError(
                "Wait for or cancel active transfers on the connection before overwriting it."
                    .into(),
            ));
        }
    }

    // Off-lock preflight 2: re-open every selected job's local folder with
    // no-follow semantics and verify its FolderIdentity still matches what the
    // user approved.
    let verify_targets: Vec<(String, FolderIdentity, String)> = selected_jobs
        .iter()
        .map(|(_, snap)| {
            (
                snap.local_path.clone(),
                snap.folder_identity,
                snap.name.clone(),
            )
        })
        .collect();
    let verified_paths: Vec<String> = tokio::task::spawn_blocking(move || {
        let mut canonical_paths = Vec::with_capacity(verify_targets.len());
        for (raw_path, expected_id, job_name) in verify_targets {
            let (canonical, _handle, actual_id) = open_verified_folder(&PathBuf::from(&raw_path))
                .map_err(|err| {
                AppError::ConfigError(format!(
                    "Scheduled job '{job_name}' local folder is not valid: {err}"
                ))
            })?;
            if actual_id != expected_id {
                return Err(AppError::ConfigError(format!(
                    "Scheduled job '{job_name}' local folder changed since preview. Re-select and approve the folder again."
                )));
            }
            let canonical_path = canonical_path_to_utf8(&canonical)?;
            canonical_paths.push(canonical_path);
        }
        Ok::<Vec<String>, AppError>(canonical_paths)
    })
    .await
    .map_err(|e| AppError::IoError(e.to_string()))??;

    // Critical section under canonical global lock order: JobState -> ProfileState.
    // Holding both locks across Phase 1 and Phase 2 guarantees zero drift
    // between committing profiles and binding imported jobs to their identities.
    let (committed_profiles, affected_existing_jobs_count, jobs_imported, phase2_error) = {
        let mut job_store = jobs_state.lock().await;

        // Re-verify the preview token under the serialized critical section so
        // concurrent `apply_config_import` calls using the same token cannot
        // double-commit, while validation errors leave the token reusable.
        let _still_valid = previews_state.get(&plan.preview_token).await?;

        for existing_id in &overwrite_ids {
            if job_store.has_active_job_for_profile(existing_id) {
                return Err(AppError::ConfigError(
                    "Wait for or cancel active scheduled sync runs on the connection before overwriting it."
                        .into(),
                ));
            }
        }
        if !selected_jobs.is_empty() {
            if let Some(error) = job_store.error() {
                return Err(AppError::ConfigError(format!(
                    "Cannot import scheduled jobs while the jobs store is unavailable: {error}"
                )));
            }
            if job_store.job_count() + selected_jobs.len() > MAX_EXPORTED_JOBS {
                return Err(AppError::ConfigError(format!(
                    "Importing {} scheduled job(s) would exceed the limit of {MAX_EXPORTED_JOBS} saved jobs.",
                    selected_jobs.len()
                )));
            }
        }

        let affected_existing_jobs_count: usize = overwrite_ids
            .iter()
            .map(|id| job_store.count_jobs_for_profile(id))
            .sum();

        let mut profile_manager = profiles_state.write().await;

        // Re-check active transfers inside the critical section (after taking
        // `profiles_state.write()`) to close the preflight-to-commit window.
        for existing_id in &overwrite_ids {
            if transfers_state
                .count_active_jobs_for_profile(existing_id)
                .await
                > 0
            {
                return Err(AppError::ConfigError(
                    "Wait for or cancel active transfers on the connection before overwriting it."
                        .into(),
                ));
            }
        }

        // Phase 1: atomic commit of profiles.json.
        let committed_profiles = profile_manager.apply_import_batch(profile_ops)?;

        // Consume single-use preview token as soon as Phase 1 commits.
        previews_state.remove(&plan.preview_token).await;

        // Phase 2: bind approved jobs to committed profile IDs & identities
        // while both locks are still held, and commit saved-jobs.json atomically.
        let mut export_key_to_committed = HashMap::with_capacity(committed_profiles.len());
        for entry in &committed_profiles {
            export_key_to_committed.insert(entry.export_key.as_str(), entry);
        }

        let mut phase2_error = None;
        let mut jobs_imported = 0usize;
        if !selected_jobs.is_empty() {
            let mut prepared_jobs = Vec::with_capacity(selected_jobs.len());
            let mut prep_err: Option<AppError> = None;

            for ((_, snap), canonical_path) in selected_jobs.iter().zip(verified_paths) {
                let Some(committed) = export_key_to_committed.get(snap.profile_export_key.as_str())
                else {
                    prep_err = Some(AppError::ConfigError(format!(
                        "Scheduled job '{}' target connection was not committed.",
                        snap.name
                    )));
                    break;
                };
                let Some(target_profile) =
                    profile_manager.get_stored_profile(&committed.profile_id)
                else {
                    prep_err = Some(AppError::ProfileNotFound(committed.profile_id.clone()));
                    break;
                };
                if let Err(err) =
                    crate::s3::client::ensure_bucket_allowed(&target_profile, &snap.bucket)
                {
                    prep_err = Some(err);
                    break;
                }
                let config = JobConfig {
                    name: snap.name.clone(),
                    local_path: canonical_path,
                    profile_id: committed.profile_id.clone(),
                    bucket: snap.bucket.clone(),
                    region: snap.region.clone(),
                    prefix: snap.prefix.clone(),
                    options: snap.options.clone(),
                    bandwidth: snap.bandwidth,
                    interval_minutes: snap.interval_minutes,
                    allow_replacement: snap.allow_replacement,
                    direction: snap.direction,
                };
                if let Err(err) = config.validate() {
                    prep_err = Some(err);
                    break;
                }
                prepared_jobs.push(SavedJob {
                    id: uuid::Uuid::new_v4().to_string(),
                    config,
                    profile_identity: committed.cache_identity.clone(),
                    folder_identity: Some(snap.folder_identity),
                    enabled: false,
                    next_run: None,
                    last_run: None,
                });
            }

            if let Some(err) = prep_err {
                phase2_error = Some(err.to_string());
            } else {
                match job_store.import_jobs(prepared_jobs) {
                    Ok(saved) => jobs_imported = saved.len(),
                    Err(err) => phase2_error = Some(err.to_string()),
                }
            }
        }

        (
            committed_profiles,
            affected_existing_jobs_count,
            jobs_imported,
            phase2_error,
        )
    };

    // Post-commit cleanup outside JobState lock so keychain deletion never
    // blocks scheduled jobs, plus cache invalidation for overwritten profiles.
    {
        let s3 = s3_state.read().await;
        for id in &overwrite_ids {
            s3.invalidate_profile(id);
        }
    }
    profiles_state.write().await.cleanup_pending_secrets();

    let mut profiles_created = 0usize;
    let mut profiles_overwritten = 0usize;
    let mut overwritten_profile_ids = Vec::new();
    let mut missing_credential_profiles = Vec::new();
    for entry in committed_profiles {
        if entry.overwritten {
            profiles_overwritten += 1;
            overwritten_profile_ids.push(entry.profile_id);
        } else {
            profiles_created += 1;
        }
        if entry.credentials_missing {
            missing_credential_profiles.push(entry.profile_name);
        }
    }

    Ok(ConfigImportReport {
        profiles_created,
        profiles_overwritten,
        profiles_skipped,
        overwritten_profile_ids,
        missing_credential_profiles,
        affected_existing_jobs_count,
        jobs_imported,
        jobs_skipped,
        phase2_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::jobs::JobStore;
    use crate::credentials::ProfileManager;
    use crate::s3::S3ClientManager;
    use crate::transfer::TransferManager;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    struct TestEnv {
        _dir: tempfile::TempDir,
        profiles: ProfileState,
        jobs: JobState,
        transfers: TransferState,
        s3: S3State,
        previews: ImportPreviewStore,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let pm = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
            let js = JobStore::open(dir.path().join("saved-jobs.json"), 100).unwrap();
            Self {
                _dir: dir,
                profiles: Arc::new(RwLock::new(pm)),
                jobs: Arc::new(Mutex::new(js)),
                transfers: Arc::new(TransferManager::new()),
                s3: Arc::new(RwLock::new(S3ClientManager::new())),
                previews: ImportPreviewStore::default(),
            }
        }
    }

    #[tokio::test]
    async fn export_strips_all_secrets_rejects_unsafe_urls_and_roundtrips_all_four_types() {
        let src = TestEnv::new();
        let sync_folder = tempfile::tempdir().unwrap();

        let env_p = src
            .profiles
            .write()
            .await
            .add_profile(Profile::new(
                "AWS Env".into(),
                CredentialType::Environment,
                None,
            ))
            .await
            .unwrap();
        let shared_p = src
            .profiles
            .write()
            .await
            .add_profile(Profile::new(
                "AWS Shared".into(),
                CredentialType::SharedConfig {
                    profile_name: Some("sso-dev".into()),
                },
                None,
            ))
            .await
            .unwrap();
        let manual_p = src
            .profiles
            .write()
            .await
            .add_profile(Profile::new(
                "AWS Manual".into(),
                CredentialType::Manual {
                    access_key_id: "user-manual".into(),
                    secret_access_key: "super-secret-manual-1".into(),
                },
                Some("ap-northeast-1".into()),
            ))
            .await
            .unwrap();
        let mut custom = Profile::new(
            "OSS Bound".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "https://cdn.example.com".into(),
                access_key_id: "user-oss".into(),
                secret_access_key: "super-secret-oss-2".into(),
            },
            Some("cn-hangzhou".into()),
        );
        custom.session_token = Some("temporary-session-token-99".into());
        custom.compat = Compatibility::preset(Provider::Oss);
        custom.compat.addressing = Addressing::BucketDomain;
        custom.compat.default_bucket = Some("assets-bucket".into());
        custom.compat.default_prefix = Some("public/".into());
        custom.public_urls.base_url = "https://files.example.com".into();
        custom.public_urls.include_bucket = false;
        custom
            .public_urls
            .bucket_overrides
            .insert("assets-bucket".into(), "https://assets.example.com".into());
        let custom_p = src
            .profiles
            .write()
            .await
            .add_profile(custom)
            .await
            .unwrap();

        // Save a scheduled job pointing at custom_p's bound bucket.
        let (_, folder_id) = inspect_local_folder(sync_folder.path()).unwrap();
        src.jobs
            .lock()
            .await
            .import_jobs(vec![SavedJob {
                id: String::new(),
                profile_identity: custom_p.cache_identity(),
                folder_identity: Some(folder_id),
                enabled: false,
                next_run: None,
                last_run: None,
                config: JobConfig {
                    name: "Nightly Upload".into(),
                    local_path: sync_folder.path().to_string_lossy().into(),
                    profile_id: custom_p.id.clone(),
                    bucket: "assets-bucket".into(),
                    region: Some("cn-hangzhou".into()),
                    prefix: "backup/".into(),
                    options: SyncOptions {
                        include: vec!["**/*.png".into()],
                        exclude: vec!["tmp/**".into()],
                        skip_existing: false,
                    },
                    bandwidth: 128 * 1024,
                    interval_minutes: Some(60),
                    allow_replacement: true,
                    direction: SyncDirection::Upload,
                },
            }])
            .unwrap();

        let exported = export_config_bundle(
            ExportOptions {
                include_jobs: true,
                omit_access_key_ids: false,
            },
            "0.8.0".into(),
            State::new(&src.profiles),
            State::new(&src.jobs),
        )
        .await
        .unwrap();

        assert_eq!(exported.profile_count, 4);
        assert_eq!(exported.job_count, 1);
        assert!(!exported.json.contains("super-secret-manual-1"));
        assert!(!exported.json.contains("super-secret-oss-2"));
        assert!(!exported.json.contains("temporary-session-token-99"));
        assert!(!exported.json.contains(&custom_p.id));
        assert!(!exported.json.contains(&manual_p.id));
        assert!(!exported.json.contains(&env_p.id));
        assert!(!exported.json.contains(&shared_p.id));
        if let Some(ref sref) = custom_p.secret_ref {
            assert!(!exported.json.contains(sref));
        }

        // Export with omit_access_key_ids removes AKIDs too.
        let redacted = export_config_bundle(
            ExportOptions {
                include_jobs: false,
                omit_access_key_ids: true,
            },
            "0.8.0".into(),
            State::new(&src.profiles),
            State::new(&src.jobs),
        )
        .await
        .unwrap();
        assert!(!redacted.json.contains("user-manual"));
        assert!(!redacted.json.contains("user-oss"));
        assert_eq!(redacted.job_count, 0);

        // Import into a brand-new empty environment.
        let dst = TestEnv::new();
        let preview = preview_config_import_json(
            exported.json.clone(),
            State::new(&dst.profiles),
            State::new(&dst.jobs),
            State::new(&dst.transfers),
            State::new(&dst.previews),
        )
        .await
        .unwrap();
        assert_eq!(preview.profiles.len(), 4);
        assert_eq!(preview.jobs.len(), 1);
        let (canonical_folder, inspected_id) = match &preview.jobs[0].local_path_status {
            LocalPathStatus::ExistingFolderNeedsReview {
                canonical_path,
                folder_identity,
            } => (canonical_path.clone(), *folder_identity),
            other => panic!("expected ExistingFolderNeedsReview, got {other:?}"),
        };

        let plan = ImportPlan {
            preview_token: preview.preview_token.clone(),
            profiles: preview
                .profiles
                .iter()
                .map(|p| ProfileImportDecision {
                    export_key: p.export_key.clone(),
                    action: ProfileImportAction::Create {
                        name: p.name.clone(),
                    },
                })
                .collect(),
            jobs: vec![JobImportDecision {
                job_index: 0,
                include: true,
                approved_snapshot: Some(ApprovedJobSnapshot {
                    name: preview.jobs[0].name.clone(),
                    profile_export_key: preview.jobs[0].profile_export_key.clone(),
                    local_path: canonical_folder,
                    folder_identity: inspected_id,
                    bucket: preview.jobs[0].bucket.clone(),
                    region: preview.jobs[0].region.clone(),
                    prefix: preview.jobs[0].prefix.clone(),
                    options: SyncOptions {
                        include: preview.jobs[0].options.include.clone(),
                        exclude: preview.jobs[0].options.exclude.clone(),
                        // User can switch off replacement by enabling skip_existing.
                        skip_existing: true,
                    },
                    bandwidth: preview.jobs[0].bandwidth,
                    interval_minutes: preview.jobs[0].interval_minutes,
                    allow_replacement: false,
                    direction: preview.jobs[0].direction,
                }),
            }],
        };

        let report = apply_config_import(
            plan.clone(),
            State::new(&dst.profiles),
            State::new(&dst.jobs),
            State::new(&dst.transfers),
            State::new(&dst.s3),
            State::new(&dst.previews),
        )
        .await
        .unwrap();
        assert_eq!(report.profiles_created, 4);
        assert_eq!(report.jobs_imported, 1);
        assert!(report.phase2_error.is_none());
        assert_eq!(report.missing_credential_profiles.len(), 2);

        // Single-use token replay must fail.
        assert!(apply_config_import(
            plan,
            State::new(&dst.profiles),
            State::new(&dst.jobs),
            State::new(&dst.transfers),
            State::new(&dst.s3),
            State::new(&dst.previews),
        )
        .await
        .is_err());

        // Verify imported profiles & secret states.
        let states = dst.profiles.read().await.list_profiles_with_secret_states();
        assert_eq!(states.len(), 4);
        let by_name: HashMap<_, _> = states
            .into_iter()
            .map(|(p, st)| (p.name.clone(), (p, st)))
            .collect();
        assert_eq!(by_name["AWS Env"].1, SecretState::NotNeeded);
        assert!(by_name["AWS Env"].0.region.is_none());
        assert_eq!(by_name["AWS Shared"].1, SecretState::NotNeeded);
        assert_eq!(by_name["AWS Manual"].1, SecretState::Missing);
        assert_eq!(by_name["OSS Bound"].1, SecretState::Missing);
        assert_eq!(
            by_name["OSS Bound"].0.compat.addressing,
            Addressing::BucketDomain
        );
        assert_eq!(
            by_name["OSS Bound"].0.public_urls.base_url,
            "https://files.example.com"
        );

        // Empty store must have selected the first imported profile deterministically.
        let active = dst
            .profiles
            .read()
            .await
            .get_active_profile()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(active.name, "AWS Env");

        // Imported job is strictly paused and pinned to FolderIdentity.
        let imported_jobs = dst.jobs.lock().await.jobs_snapshot();
        assert_eq!(imported_jobs.len(), 1);
        assert!(!imported_jobs[0].enabled);
        assert_eq!(imported_jobs[0].next_run, None);
        assert_eq!(imported_jobs[0].folder_identity, Some(inspected_id));
        assert!(imported_jobs[0].config.options.skip_existing);
        assert!(!imported_jobs[0].config.allow_replacement);
    }

    #[tokio::test]
    async fn overwrite_blocks_cross_endpoint_secret_reuse_and_detects_preview_drift() {
        let env = TestEnv::new();
        let existing = env
            .profiles
            .write()
            .await
            .add_profile(Profile::new(
                "Prod".into(),
                CredentialType::CustomEndpoint {
                    endpoint_url: "https://a.storage.example".into(),
                    access_key_id: "user-1".into(),
                    secret_access_key: "secret-1".into(),
                },
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();

        // 1) Same endpoint + same AKID => can_keep_existing_secret = true.
        let same_bundle = serde_json::json!({
            "version": 1,
            "exported_at": "2026-01-01T00:00:00Z",
            "app_version": "0.8.0",
            "profiles": [{
                "export_key": "p1",
                "name": "Prod",
                "credential": {
                    "type": "CustomEndpoint",
                    "endpoint_url": "https://A.STORAGE.EXAMPLE:443/",
                    "access_key_id": "user-1"
                },
                "region": "eu-west-1"
            }],
            "scheduled_jobs": []
        })
        .to_string();

        let p_same = preview_config_import_json(
            same_bundle.clone(),
            State::new(&env.profiles),
            State::new(&env.jobs),
            State::new(&env.transfers),
            State::new(&env.previews),
        )
        .await
        .unwrap();
        let conflict = p_same.profiles[0].conflict.as_ref().unwrap();
        assert!(conflict.can_keep_existing_secret);
        assert_eq!(conflict.existing_profile_id, existing.id);

        // Mutate the profile concurrently between preview and apply => must reject!
        let mut concurrent_edit = existing.clone();
        concurrent_edit.region = Some("ap-south-1".into());
        concurrent_edit.credential_type = CredentialType::CustomEndpoint {
            endpoint_url: "https://a.storage.example".into(),
            access_key_id: "user-1".into(),
            secret_access_key: String::new(),
        };
        env.profiles
            .write()
            .await
            .update_profile(&existing.id, concurrent_edit)
            .await
            .unwrap();

        let drift_err = apply_config_import(
            ImportPlan {
                preview_token: p_same.preview_token,
                profiles: vec![ProfileImportDecision {
                    export_key: "p1".into(),
                    action: ProfileImportAction::Overwrite {
                        existing_id: existing.id.clone(),
                        keep_existing_secret: true,
                    },
                }],
                jobs: vec![],
            },
            State::new(&env.profiles),
            State::new(&env.jobs),
            State::new(&env.transfers),
            State::new(&env.s3),
            State::new(&env.previews),
        )
        .await
        .expect_err("concurrent edit between preview and apply must reject");
        assert!(drift_err.to_string().contains("changed since preview"));

        // 2) Different endpoint => can_keep_existing_secret = false; forcing keep_existing_secret fails!
        let diff_ep_bundle = serde_json::json!({
            "version": 1,
            "exported_at": "2026-01-01T00:00:00Z",
            "app_version": "0.8.0",
            "profiles": [{
                "export_key": "p1",
                "name": "Prod",
                "credential": {
                    "type": "CustomEndpoint",
                    "endpoint_url": "https://attacker.example",
                    "access_key_id": "user-1"
                },
                "region": "us-east-1"
            }],
            "scheduled_jobs": []
        })
        .to_string();

        let p_diff = preview_config_import_json(
            diff_ep_bundle,
            State::new(&env.profiles),
            State::new(&env.jobs),
            State::new(&env.transfers),
            State::new(&env.previews),
        )
        .await
        .unwrap();
        let diff_conflict = p_diff.profiles[0].conflict.as_ref().unwrap();
        assert!(!diff_conflict.can_keep_existing_secret);
        assert_eq!(
            diff_conflict.keep_secret_unavailable_reason,
            Some(KeepSecretUnavailableReason::EndpointChanged)
        );

        // Attempting to force keep_existing_secret = true must fail closed.
        assert!(apply_config_import(
            ImportPlan {
                preview_token: p_diff.preview_token.clone(),
                profiles: vec![ProfileImportDecision {
                    export_key: "p1".into(),
                    action: ProfileImportAction::Overwrite {
                        existing_id: existing.id.clone(),
                        keep_existing_secret: true,
                    },
                }],
                jobs: vec![],
            },
            State::new(&env.profiles),
            State::new(&env.jobs),
            State::new(&env.transfers),
            State::new(&env.s3),
            State::new(&env.previews),
        )
        .await
        .is_err());

        // Overwriting with keep_existing_secret = false clears old secret -> Missing.
        let report = apply_config_import(
            ImportPlan {
                preview_token: p_diff.preview_token,
                profiles: vec![ProfileImportDecision {
                    export_key: "p1".into(),
                    action: ProfileImportAction::Overwrite {
                        existing_id: existing.id.clone(),
                        keep_existing_secret: false,
                    },
                }],
                jobs: vec![],
            },
            State::new(&env.profiles),
            State::new(&env.jobs),
            State::new(&env.transfers),
            State::new(&env.s3),
            State::new(&env.previews),
        )
        .await
        .unwrap();
        assert_eq!(report.profiles_overwritten, 1);
        assert_eq!(report.missing_credential_profiles, vec!["Prod".to_string()]);
        let after = env
            .profiles
            .read()
            .await
            .get_profile(&existing.id)
            .await
            .unwrap();
        assert!(after.credentials_missing);
        assert!(env
            .profiles
            .read()
            .await
            .load_secret(&after)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn rejects_unknown_secret_fields_unsafe_urls_and_tampered_job_snapshots() {
        let env = TestEnv::new();

        // Unknown field (secret_access_key / secret_ref / nested compat unknown) rejected.
        for bad_json in [
            r#"{"version":1,"exported_at":"2026-01-01T00:00:00Z","app_version":"0.8.0","profiles":[{"export_key":"p1","name":"A","credential":{"type":"Manual","access_key_id":"u","secret_access_key":"leaked"}}]}"#,
            r#"{"version":1,"exported_at":"2026-01-01T00:00:00Z","app_version":"0.8.0","profiles":[{"export_key":"p1","name":"A","secret_ref":"hijack","credential":{"type":"Environment"}}]}"#,
            r#"{"version":1,"exported_at":"2026-01-01T00:00:00Z","app_version":"0.8.0","profiles":[{"export_key":"p1","name":"A","credential":{"type":"Environment"},"compat":{"unknown_field":true}}]}"#,
            r#"{"version":1,"exported_at":"2026-01-01T00:00:00Z","app_version":"0.8.0","profiles":[{"export_key":"p1","name":"A","credential":{"type":"CustomEndpoint","endpoint_url":"https://user:pass@host.example","access_key_id":"u"}}]}"#,
            r#"{"version":1,"exported_at":"2026-01-01T00:00:00Z","app_version":"0.8.0","profiles":[{"export_key":"p1","name":"A","credential":{"type":"CustomEndpoint","endpoint_url":"https://host.example?token=abc","access_key_id":"u"}}]}"#,
        ] {
            assert!(
                preview_config_import_json(
                    bad_json.into(),
                    State::new(&env.profiles),
                    State::new(&env.jobs),
                    State::new(&env.transfers),
                    State::new(&env.previews),
                )
                .await
                .is_err(),
                "must reject: {bad_json}"
            );
        }

        // Tampered approved_snapshot (changing bucket between preview and apply) rejected.
        let dir = tempfile::tempdir().unwrap();
        let (_, folder_id) = inspect_local_folder(dir.path()).unwrap();
        let valid_bundle = serde_json::json!({
            "version": 1,
            "exported_at": "2026-01-01T00:00:00Z",
            "app_version": "0.8.0",
            "profiles": [{
                "export_key": "p1",
                "name": "Env",
                "credential": {"type": "Environment"}
            }],
            "scheduled_jobs": [{
                "name": "Sync",
                "profile_export_key": "p1",
                "local_path": dir.path().to_string_lossy(),
                "bucket": "good-bucket",
                "prefix": "a/",
                "options": {"include": [], "exclude": [], "skip_existing": true},
                "bandwidth": 0,
                "interval_minutes": 30,
                "allow_replacement": false
            }]
        })
        .to_string();
        let preview = preview_config_import_json(
            valid_bundle,
            State::new(&env.profiles),
            State::new(&env.jobs),
            State::new(&env.transfers),
            State::new(&env.previews),
        )
        .await
        .unwrap();

        let err = apply_config_import(
            ImportPlan {
                preview_token: preview.preview_token,
                profiles: vec![ProfileImportDecision {
                    export_key: "p1".into(),
                    action: ProfileImportAction::Create { name: "Env".into() },
                }],
                jobs: vec![JobImportDecision {
                    job_index: 0,
                    include: true,
                    approved_snapshot: Some(ApprovedJobSnapshot {
                        name: "Sync".into(),
                        profile_export_key: "p1".into(),
                        local_path: dir.path().to_string_lossy().into(),
                        folder_identity: folder_id,
                        bucket: "tampered-bucket".into(),
                        region: None,
                        prefix: "a/".into(),
                        options: SyncOptions {
                            skip_existing: true,
                            ..Default::default()
                        },
                        bandwidth: 0,
                        interval_minutes: Some(30),
                        allow_replacement: false,
                        direction: SyncDirection::Upload,
                    }),
                }],
            },
            State::new(&env.profiles),
            State::new(&env.jobs),
            State::new(&env.transfers),
            State::new(&env.s3),
            State::new(&env.previews),
        )
        .await
        .expect_err("tampered job snapshot must be rejected");
        assert!(err.to_string().contains("does not match"));
    }
}
