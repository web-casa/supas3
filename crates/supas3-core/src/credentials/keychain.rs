use crate::error::{AppError, Result};
use keyring::Entry;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const SERVICE_NAME: &str = "supas3-credentials";

/// Secrets held for this run only, one set per configuration directory.
///
/// Upstream wrote secrets to a plaintext `secrets.json` whenever the system
/// keychain was unavailable. supaS3 keeps them in memory instead: they work
/// until the application exits and are never written to disk.
static SESSION_SECRETS: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, SecretsData>>> =
    std::sync::LazyLock::new(Default::default);

/// Removes and zeroes any session-only secrets held for `config_dir`.
pub(crate) fn clear_session_secrets(config_dir: &Path) {
    let removed = SESSION_SECRETS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(config_dir);
    drop(removed);
}

/// Where a stored secret lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretState {
    /// The connection type has no secret of its own.
    NotNeeded,
    /// Saved in the system keychain; available after a restart.
    Saved,
    /// Held in memory because the keychain is unavailable; gone after exit.
    SessionOnly,
    /// No secret is available: it must be entered again.
    Missing,
}

#[derive(Default, Clone)]
struct SecretsData {
    secrets: HashMap<String, Zeroizing<String>>,
}

impl fmt::Debug for SecretsData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretsData")
            .field("count", &self.secrets.len())
            .finish()
    }
}

/// Internal lookup classification preserving whether a secret is persisted,
/// session-only (in-memory or unmigrated Linux `keyutils`), absent, or
/// temporarily unreadable because the OS keychain is unavailable.
#[derive(Debug, Clone)]
pub(crate) enum SecretLookup {
    Saved(String),
    SessionOnly(String),
    #[cfg(target_os = "linux")]
    LegacySessionOnly(String),
    NotFound,
    Unavailable(String),
}

/// Secure credential storage using OS keychain
pub struct KeychainStorage {
    app_name: String,
    /// Identifies this storage's in-memory secrets; nothing is written here.
    session_key: PathBuf,
    force_fallback: bool,
}

impl KeychainStorage {
    pub fn new(app_name: &str, config_dir: &Path, force_fallback: bool) -> Self {
        Self {
            app_name: app_name.to_string(),
            session_key: config_dir.to_path_buf(),
            force_fallback,
        }
    }

    fn get_entry(&self, key: &str) -> Result<Entry> {
        Entry::new(SERVICE_NAME, &format!("{}-{}", self.app_name, key))
            .map_err(|e| AppError::KeychainError(e.to_string()))
    }

    #[cfg(target_os = "linux")]
    fn get_legacy_linux_entry(&self, key: &str) -> Result<Entry> {
        let credential = keyring::keyutils::KeyutilsCredential::new_with_target(
            None,
            SERVICE_NAME,
            &format!("{}-{}", self.app_name, key),
        )
        .map_err(|e| AppError::KeychainError(e.to_string()))?;

        Ok(Entry::new_with_credential(Box::new(credential)))
    }

    /// Unified read-only lookup order shared by [`Self::state`] and [`Self::get`].
    /// Session-only fallback values take precedence over native entries, and on
    /// Linux legacy `keyutils` is checked whenever native Secret Service fails.
    pub(crate) fn probe(&self, key: &str) -> SecretLookup {
        if let Ok(secret) = self.get_fallback(key) {
            if !secret.is_empty() {
                return SecretLookup::SessionOnly(secret);
            }
        }
        if self.force_fallback {
            return SecretLookup::NotFound;
        }
        let entry = match self.get_entry(key) {
            Ok(entry) => entry,
            Err(err) => return SecretLookup::Unavailable(err.to_string()),
        };
        match entry.get_password() {
            Ok(secret) if !secret.is_empty() => SecretLookup::Saved(secret),
            Ok(_) => SecretLookup::NotFound,
            Err(err) => {
                #[cfg(target_os = "linux")]
                if let Ok(legacy_entry) = self.get_legacy_linux_entry(key) {
                    if let Ok(secret) = legacy_entry.get_password() {
                        if !secret.is_empty() {
                            return SecretLookup::LegacySessionOnly(secret);
                        }
                    }
                }
                if matches!(err, keyring::Error::NoEntry) {
                    SecretLookup::NotFound
                } else {
                    SecretLookup::Unavailable(err.to_string())
                }
            }
        }
    }

    /// Whether a secret is saved for good, held for this run, or absent.
    /// Unmigrated Linux `keyutils` entries do not survive reboot, so they
    /// honestly report [`SecretState::SessionOnly`] until migrated.
    pub fn state(&self, key: &str) -> SecretState {
        match self.probe(key) {
            SecretLookup::Saved(_) => SecretState::Saved,
            SecretLookup::SessionOnly(_) => SecretState::SessionOnly,
            #[cfg(target_os = "linux")]
            SecretLookup::LegacySessionOnly(_) => SecretState::SessionOnly,
            SecretLookup::NotFound => SecretState::Missing,
            SecretLookup::Unavailable(reason) => {
                log::warn!(
                    "Native keychain unavailable while checking state for '{}': {}",
                    key,
                    reason
                );
                SecretState::Missing
            }
        }
    }

    fn store_fallback(&self, key: &str, secret: &str) -> Result<()> {
        let mut sessions = SESSION_SECRETS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions
            .entry(self.session_key.clone())
            .or_default()
            .secrets
            .insert(key.to_string(), Zeroizing::new(secret.to_string()));
        Ok(())
    }

    fn get_fallback(&self, key: &str) -> Result<String> {
        SESSION_SECRETS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&self.session_key)
            .and_then(|data| data.secrets.get(key))
            .map(|secret| secret.as_str().to_string())
            .ok_or_else(|| AppError::KeychainError("Secret not found for this session".to_string()))
    }

    fn delete_fallback(&self, key: &str) -> Result<bool> {
        let mut sessions = SESSION_SECRETS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = sessions
            .get_mut(&self.session_key)
            .and_then(|data| data.secrets.remove(key))
            .is_some();
        if sessions
            .get(&self.session_key)
            .is_some_and(|data| data.secrets.is_empty())
        {
            sessions.remove(&self.session_key);
        }
        Ok(removed)
    }

    /// Store a secret in the OS keychain
    pub fn store(&self, key: &str, secret: &str) -> Result<()> {
        if self.force_fallback {
            return self.store_fallback(key, secret);
        }

        let entry = self.get_entry(key)?;
        match entry.set_password(secret) {
            Ok(()) => {
                let _ = self.delete_fallback(key)?;
                Ok(())
            }
            Err(err) => {
                log::warn!(
                    "Native keychain store failed for '{}', keeping it for this session only: {}",
                    key,
                    err
                );
                self.store_fallback(key, secret)
            }
        }
    }

    /// Retrieve a secret from the OS keychain
    pub fn get(&self, key: &str) -> Result<String> {
        if self.force_fallback {
            return self.get_fallback(key).and_then(|secret| {
                if secret.is_empty() {
                    Err(AppError::KeychainError(
                        "Stored secret is empty".to_string(),
                    ))
                } else {
                    Ok(secret)
                }
            });
        }

        // Fallback writes supersede native values left behind by a failed write.
        if let Ok(secret) = self.get_fallback(key) {
            if !secret.is_empty() {
                return Ok(secret);
            }
        }
        let entry = self.get_entry(key)?;
        match entry.get_password() {
            Ok(secret) if !secret.is_empty() => Ok(secret),
            Ok(_) => Err(AppError::KeychainError(
                "Stored secret is empty".to_string(),
            )),
            Err(err) => {
                log::warn!("Native keychain read failed for '{}': {}", key, err);

                // v0.2.43 and older selected Linux kernel keyutils, whose
                // entries disappear on reboot. If an entry is still present
                // in this login session, migrate it immediately to Secret
                // Service (or the fallback file if Secret Service is down).
                #[cfg(target_os = "linux")]
                if let Ok(legacy_entry) = self.get_legacy_linux_entry(key) {
                    if let Ok(secret) = legacy_entry.get_password() {
                        if !secret.is_empty() {
                            if let Err(migration_err) = entry.set_password(&secret) {
                                log::warn!(
                                    "Secret Service migration failed for '{}', keeping it for this session only: {}",
                                    key,
                                    migration_err
                                );
                                self.store_fallback(key, &secret)?;
                            } else {
                                let _ = legacy_entry.delete_credential();
                                let _ = self.delete_fallback(key);
                            }
                            return Ok(secret);
                        }
                    }
                }

                Err(AppError::KeychainError(err.to_string()))
            }
        }
    }

    /// Delete a secret from the OS keychain
    pub fn delete(&self, key: &str) -> Result<()> {
        // Always remove any in-memory session copy and legacy Linux keyutils
        // entry first so a native Secret Service outage can never leave a
        // deleted secret readable.
        let removed_fallback = self.delete_fallback(key)?;
        #[cfg(target_os = "linux")]
        let removed_legacy = match self.get_legacy_linux_entry(key) {
            Ok(legacy_entry) => legacy_entry.delete_credential().is_ok(),
            Err(_) => false,
        };
        #[cfg(not(target_os = "linux"))]
        let removed_legacy = false;
        let removed_session_copy = removed_fallback || removed_legacy;
        if self.force_fallback {
            return Ok(());
        }

        let entry = self.get_entry(key)?;
        if let Err(err) = entry.delete_credential() {
            if !matches!(err, keyring::Error::NoEntry) {
                if removed_session_copy
                    && matches!(
                        err,
                        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)
                    )
                {
                    log::warn!(
                        "Native keychain unavailable while deleting session-only secret '{}': {}",
                        key,
                        err
                    );
                } else {
                    return Err(AppError::KeychainError(err.to_string()));
                }
            } else {
                log::warn!(
                    "Native keychain delete found no entry for '{}', cleared any session copy: {}",
                    key,
                    err
                );
            }
        }
        Ok(())
    }

    /// Check if a secret exists in the keychain
    pub fn exists(&self, key: &str) -> bool {
        self.get(key).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::KeychainStorage;

    #[test]
    fn fallback_value_is_authoritative_even_when_native_storage_is_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let storage = KeychainStorage::new("isolated-review-test", dir.path(), false);
        storage.store_fallback("revision", "new-value").unwrap();
        // Must return without touching the real OS keychain.
        assert_eq!(storage.get("revision").unwrap(), "new-value");
    }

    #[test]
    fn session_secrets_are_kept_apart_and_never_written_to_disk() {
        let directory = tempfile::tempdir().unwrap();
        let storage = KeychainStorage::new("test", directory.path(), true);
        storage.store("first", "first-secret").unwrap();
        storage.store("second", "second-secret").unwrap();
        storage.delete("first").unwrap();

        assert!(storage.get("first").is_err());
        assert_eq!(storage.get("second").unwrap(), "second-secret");
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            0,
            "no secret file may be created"
        );

        // Another configuration directory sees none of them.
        let other = tempfile::tempdir().unwrap();
        assert!(KeychainStorage::new("test", other.path(), true)
            .get("second")
            .is_err());
    }

    #[test]
    fn session_secrets_last_for_the_process_and_report_their_state() {
        use super::SecretState;
        let directory = tempfile::tempdir().unwrap();
        KeychainStorage::new("test", directory.path(), true)
            .store("profile", "secret")
            .unwrap();

        // A new storage for the same directory, as after reopening the backend.
        let reopened = KeychainStorage::new("test", directory.path(), true);
        assert_eq!(reopened.get("profile").unwrap(), "secret");
        assert_eq!(reopened.state("profile"), SecretState::SessionOnly);
        assert_eq!(reopened.state("unknown"), SecretState::Missing);

        super::clear_session_secrets(directory.path());
        assert_eq!(reopened.state("profile"), SecretState::Missing);
    }

    #[test]
    fn delete_clears_session_secret_and_debug_hides_values() {
        let directory = tempfile::tempdir().unwrap();
        let storage = KeychainStorage::new("isolated-delete-test", directory.path(), false);
        storage.store_fallback("k", "super-secret-value").unwrap();
        let debug = format!(
            "{:?}",
            super::SecretsData {
                secrets: [(
                    "k".into(),
                    zeroize::Zeroizing::new("super-secret-value".into())
                )]
                .into_iter()
                .collect()
            }
        );
        assert!(!debug.contains("super-secret-value"));
        // Even if the native keychain is unavailable, delete must clear the
        // session copy so it never stays alive in memory.
        let _ = storage.delete("k");
        assert!(storage.get_fallback("k").is_err());
    }

    #[test]
    fn failed_private_file_replacement_preserves_the_destination() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("existing");
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(destination.join("keep"), "original").unwrap();
        assert!(crate::credentials::write_private_file(&destination, b"replacement").is_err());
        assert_eq!(
            std::fs::read_to_string(destination.join("keep")).unwrap(),
            "original"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn forced_fallback_stores_reads_and_deletes_secret() {
        let config_dir =
            std::env::temp_dir().join(format!("supas3-keychain-test-{}", uuid::Uuid::new_v4()));
        let storage = KeychainStorage::new("supas3-test", &config_dir, true);

        storage.store("profile-1", "secret-value").unwrap();
        assert_eq!(storage.get("profile-1").unwrap(), "secret-value");

        storage.delete("profile-1").unwrap();
        assert!(storage.get("profile-1").is_err());

        let _ = std::fs::remove_dir_all(config_dir);
    }
}
