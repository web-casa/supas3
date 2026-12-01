// SPDX-License-Identifier: AGPL-3.0-or-later
//! Transactional backend commands for S3 network/proxy and custom CA settings.
//!
//! Write ordering is strictly enforced to prevent settings/keychain drift:
//! 1. Validate `NetworkSettings` and load/pre-validate all CA PEM files in memory
//!    into an opaque `ValidatedCaBundle` (zero TOCTOU, zero panic risk).
//! 2. Resolve the effective proxy password in memory (refusing to silently reuse
//!    an old password when `proxy_username` changes) and construct the new
//!    `NetworkRuntime` (`ConnectionPool` + `TlsContext`) BEFORE touching the
//!    keychain or disk.
//! 3. Mutate the `config_dir`-scoped proxy password entry in `KeychainStorage`.
//! 4. Atomically write `<data_dir>/network.json` via `write_private_file`; if
//!    disk persistence fails, roll back the keychain mutation best-effort.
//! 5. Atomically swap the active `NetworkRuntime` in `S3ClientManager` with a
//!    strictly monotonic `network_revision` and evict cached clients.

use super::profiles::ProfileState;
use crate::credentials::keychain::SecretLookup;
use crate::credentials::SecretState;
use crate::error::{AppError, Result};
use crate::host::State;
use crate::s3::network::{
    load_and_validate_ca_pems, proxy_password_key, save_network_settings_file, NetworkRuntime,
    NetworkSettings, NetworkSettingsSnapshot, ValidatedCaBundle,
};
use crate::s3::S3State;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// How a [`save_network_settings`] call updates the proxy password in the keychain.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ProxyPasswordAction {
    /// Keep any previously stored proxy password (only when Manual proxy + username remain active).
    #[default]
    Keep,
    /// Store a newly entered proxy password in the keychain.
    Set { password: String },
    /// Explicitly delete any stored proxy password from the keychain.
    Clear,
}

impl std::fmt::Debug for ProxyPasswordAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keep => f.write_str("Keep"),
            Self::Set { .. } => f.write_str("Set([redacted])"),
            Self::Clear => f.write_str("Clear"),
        }
    }
}

fn snapshot_from(runtime: &NetworkRuntime, password_state: SecretState) -> NetworkSettingsSnapshot {
    NetworkSettingsSnapshot {
        settings: runtime.settings().clone(),
        password_state,
        ca_certificate_count: runtime.ca_bundle().certificate_count(),
        revision: runtime.revision(),
        load_warning: runtime.load_warning().map(str::to_string),
    }
}

/// Returns the current S3 network settings and live proxy-password [`SecretState`].
pub async fn get_network_settings(
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<NetworkSettingsSnapshot> {
    let runtime = s3_state.read().await.network_runtime();
    let password_state = {
        let pm = profile_state.read().await;
        let key = proxy_password_key(pm.config_dir());
        if runtime.settings().uses_manual_proxy_auth() {
            pm.keychain().state(&key)
        } else {
            SecretState::NotNeeded
        }
    };
    Ok(snapshot_from(&runtime, password_state))
}

/// Validates, persists, and activates updated S3 network & custom CA settings.
pub async fn save_network_settings(
    settings: NetworkSettings,
    password_action: ProxyPasswordAction,
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<NetworkSettingsSnapshot> {
    // 1. Validate settings and read/pre-validate all CA PEMs once in memory.
    let validated = settings.validated()?;
    let ca_paths = validated.custom_ca_paths.clone();
    let ca_bundle: ValidatedCaBundle =
        tokio::task::spawn_blocking(move || load_and_validate_ca_pems(&ca_paths))
            .await
            .map_err(|err| {
                AppError::IoError(format!("CA certificate validation task failed: {err}"))
            })??;

    // 2. Determine effective proxy password in memory BEFORE mutating keychain or disk.
    let (previously_used_auth, previous_username, next_revision) = {
        let s3 = s3_state.read().await;
        let current = s3.network_runtime();
        let prev_settings = current.settings();
        (
            prev_settings.uses_manual_proxy_auth(),
            prev_settings.proxy_username.clone(),
            s3.allocate_network_revision(),
        )
    };
    let explicit_clear = matches!(password_action, ProxyPasswordAction::Clear);
    let username_changed = validated.uses_manual_proxy_auth()
        && previously_used_auth
        && validated.proxy_username != previous_username;
    let effective_action = if !validated.uses_manual_proxy_auth() {
        ProxyPasswordAction::Clear
    } else if username_changed && matches!(password_action, ProxyPasswordAction::Keep) {
        // Never silently reuse a previous username's proxy password for a different username.
        ProxyPasswordAction::Clear
    } else {
        password_action
    };

    let (data_dir, old_password, effective_password) = {
        let pm = profile_state.read().await;
        let data_dir = pm.config_dir().to_path_buf();
        let key = proxy_password_key(&data_dir);
        let keychain = pm.keychain();
        let old_password = keychain.get(&key).ok();
        let effective_password = match &effective_action {
            ProxyPasswordAction::Clear => None,
            ProxyPasswordAction::Set { password } if password.is_empty() => None,
            ProxyPasswordAction::Set { password } => Some(password.clone()),
            ProxyPasswordAction::Keep => old_password.clone(),
        };
        (data_dir, old_password, effective_password)
    };

    // 3. Build the new ConnectionPool + TlsContext BEFORE touching keychain or disk.
    let runtime = Arc::new(NetworkRuntime::build(
        validated.clone(),
        ca_bundle,
        effective_password.as_deref(),
        next_revision,
    )?);

    // 4. Apply proxy password lifecycle to KeychainStorage.
    let (password_state, keychain_mutated) = {
        let pm = profile_state.read().await;
        let key = proxy_password_key(&data_dir);
        let keychain = pm.keychain();
        let mut mutated = false;

        match &effective_action {
            ProxyPasswordAction::Clear => match keychain.probe(&key) {
                SecretLookup::NotFound => {}
                SecretLookup::Unavailable(_) if !explicit_clear => {
                    // Best-effort clear any in-memory session copy without locking
                    // headless users out of switching back to Direct / another username.
                    if let Err(err) = keychain.delete(&key) {
                        log::warn!(
                            "OS keychain unavailable while clearing proxy password on mode/username change: {err}"
                        );
                    }
                }
                _ => {
                    keychain.delete(&key)?;
                    mutated = true;
                }
            },
            ProxyPasswordAction::Set { password } => {
                if password.is_empty() {
                    match keychain.probe(&key) {
                        SecretLookup::NotFound => {}
                        SecretLookup::Unavailable(_) if !previously_used_auth => {}
                        _ => {
                            keychain.delete(&key)?;
                            mutated = true;
                        }
                    }
                } else {
                    keychain.store(&key, password)?;
                    mutated = true;
                }
            }
            ProxyPasswordAction::Keep => {}
        }

        let state = if validated.uses_manual_proxy_auth() {
            keychain.state(&key)
        } else {
            SecretState::NotNeeded
        };
        (state, mutated)
    };

    // 5. Atomically write network.json; if persistence fails, roll back keychain best-effort.
    let settings_to_save = validated.clone();
    let dir_for_save = data_dir.clone();
    let write_res = tokio::task::spawn_blocking(move || {
        save_network_settings_file(&dir_for_save, &settings_to_save)
    })
    .await
    .map_err(|err| AppError::IoError(format!("Saving network settings task failed: {err}")))
    .and_then(|inner| inner);

    if let Err(err) = write_res {
        if keychain_mutated {
            let pm = profile_state.read().await;
            let key = proxy_password_key(&data_dir);
            let keychain = pm.keychain();
            match old_password.as_deref() {
                Some(prev) => {
                    let _ = keychain.store(&key, prev);
                }
                None => {
                    let _ = keychain.delete(&key);
                }
            }
        }
        return Err(err);
    }

    // 6. Atomically swap runtime and evict old cached S3 clients.
    s3_state.read().await.set_network_runtime(runtime.clone());
    Ok(snapshot_from(&runtime, password_state))
}

/// Re-reads and validates configured custom CA files from disk (useful after
/// enterprise PKI rotation) and refreshes the active [`NetworkRuntime`].
pub async fn reload_network_certificates(
    profile_state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<NetworkSettingsSnapshot> {
    let current = s3_state.read().await.network_runtime();
    let settings = current.settings().clone();
    save_network_settings(settings, ProxyPasswordAction::Keep, profile_state, s3_state).await
}

/// Checks if any configured custom CA file changed on disk and reloads the
/// runtime transparently when needed (called before connection tests).
pub(crate) async fn refresh_ca_bundle_if_changed(
    profile_state: &ProfileState,
    s3_state: &S3State,
) -> Result<()> {
    let current = s3_state.read().await.network_runtime();
    let expected_rev = current.revision();
    if current.ca_bundle().is_empty() {
        return Ok(());
    }
    let bundle = current.ca_bundle().clone();
    let changed = tokio::task::spawn_blocking(move || bundle.disk_changed())
        .await
        .map_err(|err| AppError::IoError(err.to_string()))??;
    if !changed {
        return Ok(());
    }
    let settings = current.settings().clone();
    let ca_paths = settings.custom_ca_paths.clone();
    let new_bundle = tokio::task::spawn_blocking(move || load_and_validate_ca_pems(&ca_paths))
        .await
        .map_err(|err| AppError::IoError(err.to_string()))??;
    let proxy_password = if settings.uses_manual_proxy_auth() {
        let pm = profile_state.read().await;
        let key = proxy_password_key(pm.config_dir());
        pm.keychain().get(&key).ok()
    } else {
        None
    };
    let next_rev = s3_state.read().await.allocate_network_revision();
    let updated = Arc::new(NetworkRuntime::build(
        settings,
        new_bundle,
        proxy_password.as_deref(),
        next_rev,
    )?);
    if s3_state
        .read()
        .await
        .compare_and_swap_network_runtime(expected_rev, updated)
    {
        log::info!("Reloaded updated custom CA certificate bundle (network revision {next_rev}).");
    } else {
        log::debug!(
            "Skipped background CA bundle reload because network settings changed concurrently."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::ProfileManager;
    use crate::s3::network::{load_network_settings_file, ProxyMode};
    use crate::s3::S3ClientManager;
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn saving_manual_proxy_and_clearing_on_switch_to_direct_cleans_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let pm = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let profile_state: ProfileState = Arc::new(RwLock::new(pm));
        let s3_state: S3State = Arc::new(RwLock::new(S3ClientManager::new()));

        let manual = NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some("http://127.0.0.1:8888".into()),
            proxy_username: Some("alice".into()),
            no_proxy: Some("localhost,127.0.0.1".into()),
            custom_ca_paths: Vec::new(),
        };
        let saved = save_network_settings(
            manual,
            ProxyPasswordAction::Set {
                password: "secret-proxy-password".into(),
            },
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap();
        assert_eq!(saved.password_state, SecretState::SessionOnly);
        assert_eq!(saved.revision, 1);

        // Verify password is never persisted in network.json.
        let disk_raw = std::fs::read_to_string(dir.path().join("network.json")).unwrap();
        assert!(!disk_raw.contains("secret-proxy-password"));
        assert!(!disk_raw.contains("proxy_has_password"));
        assert_eq!(
            load_network_settings_file(dir.path()).unwrap().proxy_mode,
            ProxyMode::Manual
        );

        // Switching back to Direct MUST delete the stored proxy password.
        let cleared = save_network_settings(
            NetworkSettings::default(),
            ProxyPasswordAction::Keep,
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap();
        assert_eq!(cleared.password_state, SecretState::NotNeeded);
        assert_eq!(cleared.revision, 2);

        let key = proxy_password_key(dir.path());
        assert_eq!(
            profile_state.read().await.keychain().state(&key),
            SecretState::Missing
        );
    }

    #[tokio::test]
    async fn invalid_ca_fails_before_touching_keychain_or_network_json() {
        let dir = tempfile::tempdir().unwrap();
        let pm = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let profile_state: ProfileState = Arc::new(RwLock::new(pm));
        let s3_state: S3State = Arc::new(RwLock::new(S3ClientManager::new()));

        let broken = NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some("http://127.0.0.1:8888".into()),
            proxy_username: Some("alice".into()),
            no_proxy: None,
            custom_ca_paths: vec![dir.path().join("missing.pem").display().to_string()],
        };
        let err = save_network_settings(
            broken,
            ProxyPasswordAction::Set {
                password: "should-not-be-stored".into(),
            },
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::ConfigError(_)));
        assert!(!dir.path().join("network.json").exists());
        let key = proxy_password_key(dir.path());
        assert_eq!(
            profile_state.read().await.keychain().state(&key),
            SecretState::Missing
        );
    }

    #[tokio::test]
    async fn changing_proxy_username_with_keep_clears_previous_password() {
        let dir = tempfile::tempdir().unwrap();
        let pm = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let profile_state: ProfileState = Arc::new(RwLock::new(pm));
        let s3_state: S3State = Arc::new(RwLock::new(S3ClientManager::new()));

        let alice = NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some("http://127.0.0.1:8888".into()),
            proxy_username: Some("alice".into()),
            no_proxy: None,
            custom_ca_paths: Vec::new(),
        };
        let saved_alice = save_network_settings(
            alice,
            ProxyPasswordAction::Set {
                password: "alice-password".into(),
            },
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap();
        assert_eq!(saved_alice.password_state, SecretState::SessionOnly);

        let bob = NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some("http://127.0.0.1:8888".into()),
            proxy_username: Some("bob".into()),
            no_proxy: None,
            custom_ca_paths: Vec::new(),
        };
        let saved_bob = save_network_settings(
            bob,
            ProxyPasswordAction::Keep,
            State::new(&profile_state),
            State::new(&s3_state),
        )
        .await
        .unwrap();
        assert_eq!(saved_bob.password_state, SecretState::Missing);
        assert!(saved_bob.revision > saved_alice.revision);
    }
}
