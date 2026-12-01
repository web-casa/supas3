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

mod cors;
mod encryption;
mod lifecycle;
mod object_lock;
mod public_access_block;
mod xml;

#[cfg(test)]
mod tests;

pub use cors::{
    cors_templates, get_bucket_cors, put_bucket_cors, validate_and_parse_cors_json,
    validate_cors_dto, CorsConfigDto, CorsRuleDto, MAX_CORS_JSON_BYTES, MAX_CORS_RULES,
};
pub use encryption::{
    get_bucket_encryption, put_bucket_encryption, validate_bucket_encryption_dto,
    BucketEncryptionAlgorithm, BucketEncryptionDto, MAX_KMS_KEY_ID_LEN,
};
pub use lifecycle::{
    get_bucket_lifecycle, lifecycle_templates, put_bucket_lifecycle,
    validate_and_parse_lifecycle_json, validate_lifecycle_dto, AbortIncompleteMultipartDto,
    LifecycleAndDto, LifecycleConfigDto, LifecycleExpirationDto, LifecycleFilterDto,
    LifecycleRuleDto, LifecycleStatusDto, LifecycleTransitionDto, NoncurrentExpirationDto,
    NoncurrentTransitionDto, TransitionDefaultMinSizeDto, MAX_LIFECYCLE_JSON_BYTES,
    MAX_LIFECYCLE_RULES,
};
pub use object_lock::{
    format_rfc3339_utc_and_local, future_rfc3339_after_days, get_object_legal_hold,
    get_object_lock_configuration, get_object_retention, parse_rfc3339_instant, parse_rfc3339_utc,
    put_object_legal_hold, put_object_lock_configuration, put_object_retention,
    BucketObjectLockConfigDto, DefaultRetentionDto, ObjectLegalHoldDto, ObjectLockRead,
    ObjectRetentionDto, ObjectRetentionMode, ObjectRetentionUpdate, MAX_DEFAULT_RETENTION_DAYS,
    MAX_DEFAULT_RETENTION_YEARS, MAX_VERSION_ID_LEN,
};
pub use public_access_block::{
    get_public_access_block, put_public_access_block, PublicAccessBlockDto,
};

#[cfg(test)]
pub(crate) use cors::{read_bucket_cors_with_client, write_bucket_cors_with_client};
#[cfg(test)]
pub(crate) use encryption::{
    read_bucket_encryption_with_client, write_bucket_encryption_with_client,
};
#[cfg(test)]
pub(crate) use lifecycle::{read_bucket_lifecycle_with_client, write_bucket_lifecycle_with_client};
#[cfg(test)]
pub(crate) use object_lock::{
    read_object_legal_hold_with_client, read_object_lock_configuration_with_client,
    read_object_retention_with_client, resolve_pinned_object_version,
    write_object_legal_hold_with_client, write_object_lock_configuration_with_client,
    write_object_retention_with_client,
};
#[cfg(test)]
pub(crate) use public_access_block::{
    read_public_access_block_with_client, write_public_access_block_with_client,
};

use crate::error::{AppError, Result};
use aws_sdk_s3::error::ProvideErrorMetadata;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub(super) const BUCKET_CONFIG_TIMEOUT: Duration = Duration::from_secs(120);

/// Keyed async mutex map that serializes read-verify-write sequences per
/// resource key (e.g. `(profile_identity, bucket)` or
/// `(profile_identity, bucket, key, version_id)`) and automatically evicts idle
/// entries when the last guard drops.
pub(super) struct KeyedWriteLocks<K> {
    map: StdMutex<HashMap<K, Arc<AsyncMutex<()>>>>,
}

pub(super) struct KeyedWriteGuard<'a, K: Eq + Hash + Clone> {
    locks: &'a KeyedWriteLocks<K>,
    key: K,
    _guard: Option<OwnedMutexGuard<()>>,
}

impl<K: Eq + Hash + Clone> Drop for KeyedWriteGuard<'_, K> {
    fn drop(&mut self) {
        // Release the async mutex guard BEFORE checking strong_count under `map`.
        let _ = self._guard.take();
        let mut map = self
            .locks
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = map.get(&self.key) {
            if Arc::strong_count(entry) == 1 {
                map.remove(&self.key);
            }
        }
    }
}

impl<K: Eq + Hash + Clone> KeyedWriteLocks<K> {
    pub(super) fn new() -> Self {
        Self {
            map: StdMutex::new(HashMap::new()),
        }
    }

    pub(super) async fn lock(&self, key: K) -> KeyedWriteGuard<'_, K> {
        let arc = {
            let mut map = self
                .map
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        struct PendingCancelGuard<'a, K: Eq + Hash + Clone> {
            locks: &'a KeyedWriteLocks<K>,
            key: Option<K>,
        }
        impl<K: Eq + Hash + Clone> Drop for PendingCancelGuard<'_, K> {
            fn drop(&mut self) {
                let Some(key) = self.key.take() else {
                    return;
                };
                let mut map = self
                    .locks
                    .map
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = map.get(&key) {
                    if Arc::strong_count(entry) == 1 {
                        map.remove(&key);
                    }
                }
            }
        }
        let mut cancel_guard = PendingCancelGuard {
            locks: self,
            key: Some(key.clone()),
        };
        let guard = arc.lock_owned().await;
        cancel_guard.key = None;
        KeyedWriteGuard {
            locks: self,
            key,
            _guard: Some(guard),
        }
    }
}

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

#[derive(Debug, Clone)]
pub struct BucketConfigTemplate {
    pub id: &'static str,
    pub json: &'static str,
}

pub(super) fn canonical_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| AppError::ConfigError(format!("Could not format configuration JSON: {err}")))
}

pub(super) fn is_exact_missing_code<E: ProvideErrorMetadata>(
    error: &aws_sdk_s3::error::SdkError<E>,
    expected_code: &str,
) -> bool {
    error
        .as_service_error()
        .and_then(|service| service.code())
        .is_some_and(|code| code.eq_ignore_ascii_case(expected_code))
}

pub(super) fn verify_expected_bucket_config<T>(
    label: &str,
    current: BucketConfigRead<T>,
    expected: &ExpectedBucketConfig,
) -> Result<()> {
    match current {
        BucketConfigRead::ReadOnly { reason, .. } => Err(AppError::ConfigError(format!(
            "Refusing to modify this bucket's {label} configuration because it contains unsupported fields and is read-only ({reason}). Reload before saving."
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
