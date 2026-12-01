// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared bucket-operation context resolution enforcing a fixed,
//! non-reorderable security sequence:
//! 1. load active profile;
//! 2. verify `expected_profile_id` (mandatory, non-optional);
//! 3. verify credentials are ready (invalidating cached clients on failure);
//! 4. enforce bucket-bound custom-domain restrictions (`ensure_bucket_allowed`);
//! 5. resolve the region-matched S3 client.

use super::operations::validate_operation_profile;
use super::profiles::ProfileState;
use crate::credentials::Profile;
use crate::error::{AppError, Result};
use crate::s3::S3State;
use aws_sdk_s3::Client;

/// Validated profile + region-resolved client for one bucket-scoped command.
#[derive(Clone)]
pub(crate) struct ResolvedBucketClient {
    pub profile: Profile,
    pub client: Client,
    pub region: Option<String>,
}

/// Resolves and authorizes an S3 client for `bucket` under `expected_profile_id`.
///
/// The check ordering is fixed so profile mismatches, missing secrets, and
/// cross-bucket custom-domain requests always fail closed before any S3 client
/// lookup or network call occurs.
pub(crate) async fn resolve_selected_bucket_context(
    expected_profile_id: &str,
    bucket: &str,
    bucket_region: Option<String>,
    profile_state: &ProfileState,
    s3_state: &S3State,
) -> Result<ResolvedBucketClient> {
    if expected_profile_id.trim().is_empty() {
        return Err(AppError::ConfigError(
            "Missing expected profile identity for bucket operation.".into(),
        ));
    }
    let profile = {
        let manager = profile_state.read().await;
        manager
            .get_active_profile()
            .await?
            .ok_or_else(|| AppError::ProfileNotFound("No active profile selected".into()))?
    };
    validate_operation_profile(Some(expected_profile_id), &profile.id)?;
    if let Err(err) = crate::credentials::ensure_profile_credentials_ready(&profile) {
        s3_state.read().await.invalidate_profile(&profile.id);
        return Err(err);
    }
    crate::s3::client::ensure_bucket_allowed(&profile, bucket)?;

    let s3_manager = s3_state.read().await;
    let region = s3_manager
        .get_bucket_region(&profile, bucket)
        .or(bucket_region);
    let client = match region.as_deref() {
        Some(resolved) => s3_manager.get_client_for_region(&profile, resolved).await?,
        None => s3_manager.get_client(&profile).await?,
    };
    Ok(ResolvedBucketClient {
        profile,
        client,
        region,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{Addressing, Compatibility, CredentialType, ProfileManager, Provider};
    use crate::s3::S3ClientManager;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn mismatched_profile_rejects_before_touching_s3_or_network() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let added = manager
            .add_profile(Profile::new(
                "primary".into(),
                CredentialType::Manual {
                    access_key_id: "AKIA123".into(),
                    secret_access_key: "secret".into(),
                },
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();
        let profile_state: ProfileState = Arc::new(RwLock::new(manager));
        let s3_state: S3State = Arc::new(RwLock::new(S3ClientManager::new()));

        let err = resolve_selected_bucket_context(
            "wrong-profile-id",
            "demo-bucket",
            None,
            &profile_state,
            &s3_state,
        )
        .await
        .err()
        .expect("must reject mismatched profile");
        assert!(matches!(err, AppError::ConfigError(_)));
        assert_ne!(added.id, "wrong-profile-id");
    }

    #[tokio::test]
    async fn bucket_domain_disallowed_bucket_rejects_before_client_build() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let mut profile = Profile::new(
            "bound".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "https://files.example.com".into(),
                access_key_id: "AKIA123".into(),
                secret_access_key: "secret".into(),
            },
            Some("cn-hangzhou".into()),
        );
        let mut compat = Compatibility::preset(Provider::Oss);
        compat.addressing = Addressing::BucketDomain;
        compat.default_bucket = Some("allowed-bucket".into());
        profile.compat = compat;
        let added = manager.add_profile(profile).await.unwrap();
        let profile_state: ProfileState = Arc::new(RwLock::new(manager));
        let s3_state: S3State = Arc::new(RwLock::new(S3ClientManager::new()));

        let err = resolve_selected_bucket_context(
            &added.id,
            "other-bucket",
            None,
            &profile_state,
            &s3_state,
        )
        .await
        .err()
        .expect("must reject cross-bucket access");
        assert!(matches!(err, AppError::ConfigError(_)));
    }
}
