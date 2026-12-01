// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{BackendError, Requests};
use supas3_core::commands::{preview, profiles};
use supas3_core::credentials::{with_profile, Profile, SecretState};
use supas3_core::s3::WriteTraits;

impl Requests {
    #[cfg(test)]
    pub async fn profiles(&self) -> Result<Vec<Profile>, String> {
        self.run(|core| async move { profiles::list_profiles(core.profiles()).await })
            .await
    }

    pub async fn profiles_with_secret_states(&self) -> Result<Vec<(Profile, SecretState)>, String> {
        self.run(
            |core| async move { profiles::list_profiles_with_secret_states(core.profiles()).await },
        )
        .await
    }

    /// Adds a profile, or replaces the one with the same id.
    pub async fn save_profile(&self, profile: Profile, editing: bool) -> Result<Profile, String> {
        self.run(move |core| async move {
            if editing {
                let id = profile.id.clone();
                let updated =
                    profiles::update_profile(id.clone(), profile, core.profiles()).await?;
                core.s3().read().await.invalidate_profile(&id);
                Ok(updated)
            } else {
                profiles::add_profile(profile, core.profiles()).await
            }
        })
        .await
    }

    pub async fn delete_profile(&self, id: String) -> Result<(), String> {
        self.run(move |core| async move {
            profiles::delete_profile(id.clone(), core.profiles()).await?;
            core.s3().read().await.invalidate_profile(&id);
            Ok(())
        })
        .await
    }

    /// Checks that a profile works without saving it, preserving structured
    /// [`BackendErrorKind`] so callers can distinguish missing credentials
    /// from network/auth failures without matching English strings.
    pub async fn check_profile_typed(&self, profile: Profile) -> Result<(), BackendError> {
        self.run_typed(move |core| async move {
            let result = match profile.compat.default_bucket.clone() {
                Some(bucket) => {
                    let prefix = profile.compat.default_prefix.clone().unwrap_or_default();
                    profiles::test_bucket_access_typed(
                        profile,
                        bucket,
                        prefix,
                        core.profiles(),
                        core.s3(),
                    )
                    .await
                    .map_err(BackendError::from_core)?
                }
                None => profiles::test_connection_typed(profile, core.profiles(), core.s3())
                    .await
                    .map_err(BackendError::from_core)?,
            };
            if result.success {
                Ok(())
            } else {
                Err(BackendError::other(result.message))
            }
        })
        .await
    }

    /// Checks that a profile works without saving it: reads its default
    /// bucket when it has one, otherwise lists buckets. On failure returns the
    /// service's own explanation.
    #[cfg(test)]
    pub async fn check_profile(&self, profile: Profile) -> Result<(), String> {
        self.check_profile_typed(profile)
            .await
            .map_err(|error| error.message)
    }

    /// How a connection's client writes: whether it uses a custom endpoint
    /// and whether the service refuses a save over a changed object.
    pub async fn write_traits(&self, profile_id: String) -> Result<WriteTraits, String> {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                preview::connection_write_traits(profile_id, core.profiles(), core.s3()),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads one connection's `cache_identity()` directly from memory without
    /// touching the system keychain or cloning other profiles.
    pub async fn profile_cache_identity(&self, id: String) -> Result<Option<String>, String> {
        self.run(
            move |core| async move { Ok(core.profiles().read().await.profile_cache_identity(&id)) },
        )
        .await
    }

    /// Runs `aws sso login --profile <name>` on the backend runtime, streaming
    /// verification URLs and device codes over `progress` and invalidating all
    /// cached S3 clients belonging to matching AWS profiles on success.
    pub async fn login_sso(
        &self,
        profile_name: String,
        session_id: String,
        progress: tokio::sync::mpsc::UnboundedSender<profiles::SsoLoginEvent>,
        cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<String, String> {
        self.run(move |core| async move {
            profiles::login_sso_with_progress(
                profile_name,
                session_id,
                core.app(),
                Some(progress),
                cancel,
                Some(core.profiles()),
                Some(core.s3()),
            )
            .await
        })
        .await
    }
}
