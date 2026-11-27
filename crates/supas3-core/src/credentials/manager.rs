use crate::error::{AppError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use uuid::Uuid;

const PROFILES_FILE: &str = "profiles.json";

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum CredentialType {
    /// Use environment variables (AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY)
    Environment,

    /// Use AWS shared config file (~/.aws/credentials)
    SharedConfig { profile_name: Option<String> },

    /// Manual entry with access key and secret (stored in keychain)
    Manual {
        access_key_id: String,
        #[serde(default, skip_serializing)]
        secret_access_key: String,
    },

    /// Custom S3-compatible endpoint (MinIO, Wasabi, etc.)
    CustomEndpoint {
        endpoint_url: String,
        access_key_id: String,
        #[serde(default, skip_serializing)]
        secret_access_key: String,
    },
}

impl fmt::Debug for CredentialType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Environment => f.write_str("Environment"),
            Self::SharedConfig { profile_name } => f
                .debug_struct("SharedConfig")
                .field("profile_name", profile_name)
                .finish(),
            Self::Manual {
                access_key_id,
                secret_access_key,
            } => f
                .debug_struct("Manual")
                .field("access_key_id", access_key_id)
                .field(
                    "secret_access_key",
                    &if secret_access_key.is_empty() {
                        ""
                    } else {
                        "[redacted]"
                    },
                )
                .finish(),
            Self::CustomEndpoint {
                endpoint_url,
                access_key_id,
                secret_access_key,
            } => f
                .debug_struct("CustomEndpoint")
                .field("endpoint_url", endpoint_url)
                .field("access_key_id", access_key_id)
                .field(
                    "secret_access_key",
                    &if secret_access_key.is_empty() {
                        ""
                    } else {
                        "[redacted]"
                    },
                )
                .finish(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Profile {
    /// Compatibility settings for custom endpoints; ignored for AWS profiles.
    #[serde(default)]
    pub compat: super::Compatibility,
    #[serde(default)]
    pub public_urls: crate::transfer::public_url::PublicUrls,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub secret_ref: Option<String>,
    /// Session token of temporary credentials. Like the secret key it is kept
    /// in the secret store, never in the profile file, and is not refreshed:
    /// when it expires the user enters new credentials.
    #[serde(default, skip_serializing)]
    pub session_token: Option<String>,
    pub name: String,
    pub credential_type: CredentialType,
    pub region: Option<String>,
    pub is_default: bool,
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl fmt::Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("compat", &self.compat)
            .field("public_urls", &self.public_urls)
            .field("id", &self.id)
            .field("secret_ref", &self.secret_ref)
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .field("name", &self.name)
            .field("credential_type", &self.credential_type)
            .field("region", &self.region)
            .field("is_default", &self.is_default)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl Profile {
    /// Returns a copy with in-memory secret material cleared, matching what is
    /// persisted on disk and returned by `list_profiles`.
    pub(crate) fn without_secrets(&self) -> Self {
        let mut stripped = self.clone();
        stripped.session_token = None;
        match &mut stripped.credential_type {
            CredentialType::Manual {
                secret_access_key, ..
            }
            | CredentialType::CustomEndpoint {
                secret_access_key, ..
            } => secret_access_key.clear(),
            _ => {}
        }
        stripped
    }

    pub fn cache_identity(&self) -> String {
        format!(
            "{}:{}",
            self.id,
            self.updated_at
                .map(|date| date.to_rfc3339())
                .unwrap_or_default()
        )
    }

    pub fn new(name: String, credential_type: CredentialType, region: Option<String>) -> Self {
        let now = chrono::Utc::now();
        Self {
            compat: Default::default(),
            public_urls: Default::default(),
            id: Uuid::new_v4().to_string(),
            name,
            secret_ref: None,
            session_token: None,
            credential_type,
            region,
            is_default: false,
            created_at: Some(now),
            updated_at: Some(now),
        }
    }
}

const PACKED_SECRET_MARKER: &str = "supas3_credentials";

/// Stores the secret key together with a session token as one keychain value.
/// A secret without a token is stored as it always was, so existing entries
/// keep working.
fn pack_secret(secret_access_key: &str, session_token: Option<&str>) -> String {
    match session_token.filter(|token| !token.is_empty()) {
        None => secret_access_key.to_string(),
        Some(token) => serde_json::json!({
            PACKED_SECRET_MARKER: 1,
            "secret_access_key": secret_access_key,
            "session_token": token,
        })
        .to_string(),
    }
}

/// Reads a stored value back. Only the exact shape [`pack_secret`] writes is
/// treated as packed; anything else, including a secret that merely looks like
/// JSON, is the secret itself.
fn unpack_secret(stored: &str) -> (String, Option<String>) {
    let packed = serde_json::from_str::<serde_json::Value>(stored)
        .ok()
        .and_then(|value| {
            let fields = value.as_object()?;
            let secret = fields.get("secret_access_key")?.as_str()?;
            let token = fields.get("session_token")?.as_str()?;
            let well_formed = fields.len() == 3
                && fields.get(PACKED_SECRET_MARKER)?.as_u64() == Some(1)
                && !secret.is_empty()
                && !token.is_empty();
            well_formed.then(|| (secret.to_string(), Some(token.to_string())))
        });
    packed.unwrap_or_else(|| (stored.to_string(), None))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct ProfilesData {
    profiles: HashMap<String, Profile>,
    active_profile_id: Option<String>,
    pending_secret_deletions: Vec<String>,
}

pub struct ProfileManager {
    config_dir: PathBuf,
    data: ProfilesData,
    keychain: super::KeychainStorage,
}

impl ProfileManager {
    pub fn new(config_dir: PathBuf, force_secret_fallback: bool) -> Result<Self> {
        let profiles_path = config_dir.join(PROFILES_FILE);
        log::info!(
            "Initializing ProfileManager. Storage path: {:?}",
            profiles_path
        );

        let data = if profiles_path.exists() {
            log::info!("Found existing profiles file.");
            let content = std::fs::read_to_string(&profiles_path)?;
            match Self::load_profiles_data(&content) {
                Ok(d) => {
                    log::info!("Successfully loaded profiles data.");
                    d
                }
                Err(e) => {
                    use std::io::Write;
                    let backup_path =
                        config_dir.join(format!("profiles.invalid-{}.json", Uuid::new_v4()));
                    let mut options = std::fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.mode(0o600);
                    }
                    let mut backup = options.open(&backup_path)?;
                    backup.write_all(content.as_bytes())?;
                    backup.sync_all()?;
                    log::error!(
                        "Failed to parse profiles.json: {}. Original saved to {:?}.",
                        e,
                        backup_path
                    );
                    ProfilesData::default()
                }
            }
        } else {
            log::info!("No profiles file found. Creating new.");
            ProfilesData::default()
        };

        let keychain = super::KeychainStorage::new("supas3", &config_dir, force_secret_fallback);

        let mut manager = Self {
            config_dir,
            data,
            keychain,
        };
        manager.cleanup_pending_secrets();
        Ok(manager)
    }

    fn load_profiles_data(content: &str) -> std::result::Result<ProfilesData, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(content)?;
        if value.is_array() {
            let profiles: Vec<Profile> = serde_json::from_value(value)?;
            return Ok(Self::normalize_profiles_data(ProfilesData {
                profiles: profiles
                    .into_iter()
                    .map(|profile| (profile.id.clone(), profile))
                    .collect(),
                active_profile_id: None,
                pending_secret_deletions: Vec::new(),
            }));
        }

        if value.get("profiles").is_some() || value.get("active_profile_id").is_some() {
            if let Ok(data) = serde_json::from_value::<ProfilesData>(value.clone()) {
                return Ok(Self::normalize_profiles_data(data));
            }
        }

        let profiles = serde_json::from_value::<HashMap<String, Profile>>(value)?;
        Ok(Self::normalize_profiles_data(ProfilesData {
            profiles,
            active_profile_id: None,
            pending_secret_deletions: Vec::new(),
        }))
    }

    fn normalize_profiles_data(mut data: ProfilesData) -> ProfilesData {
        let mut normalized_profiles = HashMap::with_capacity(data.profiles.len());
        let mut first_profile_id: Option<String> = None;
        let mut default_profile_id: Option<String> = None;

        for (key, mut profile) in data.profiles.drain() {
            if profile.id.is_empty() {
                profile.id = if !key.is_empty() {
                    key
                } else {
                    Uuid::new_v4().to_string()
                };
            }

            if first_profile_id.is_none() {
                first_profile_id = Some(profile.id.clone());
            }
            if profile.is_default && default_profile_id.is_none() {
                default_profile_id = Some(profile.id.clone());
            }

            normalized_profiles.insert(profile.id.clone(), profile);
        }

        let mut active_profile_id = data
            .active_profile_id
            .filter(|id| normalized_profiles.contains_key(id));

        if active_profile_id.is_none() {
            active_profile_id = default_profile_id.or(first_profile_id.clone());
        }

        for profile in normalized_profiles.values_mut() {
            profile.is_default = active_profile_id.as_ref() == Some(&profile.id);
        }

        ProfilesData {
            profiles: normalized_profiles,
            active_profile_id,
            pending_secret_deletions: data.pending_secret_deletions,
        }
    }

    fn sync_default_flags(&mut self) {
        let active_profile_id = self.data.active_profile_id.clone();
        for profile in self.data.profiles.values_mut() {
            profile.is_default = active_profile_id.as_ref() == Some(&profile.id);
        }
    }

    fn commit(&mut self, previous: ProfilesData) -> Result<()> {
        if let Err(error) = self.save() {
            self.data = previous;
            return Err(error);
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        let profiles_path = self.config_dir.join(PROFILES_FILE);
        log::info!("Saving profiles atomically to {:?}", profiles_path);
        let content = serde_json::to_string_pretty(&self.data)?;
        super::write_private_file(&profiles_path, content.as_bytes())
    }

    pub async fn list_profiles(&self) -> Result<Vec<Profile>> {
        let mut profiles: Vec<Profile> = self.data.profiles.values().cloned().collect();
        profiles.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(profiles)
    }

    /// Reads one profile's `cache_identity()` directly from memory without
    /// touching the system keychain or cloning other profiles.
    pub fn profile_cache_identity(&self, id: &str) -> Option<String> {
        self.data.profiles.get(id).map(Profile::cache_identity)
    }

    pub async fn get_profile(&self, id: &str) -> Result<Profile> {
        let profile = self
            .data
            .profiles
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::ProfileNotFound(id.to_string()))?;
        Ok(self.hydrate_profile(profile))
    }

    pub async fn add_profile(&mut self, mut profile: Profile) -> Result<Profile> {
        profile.public_urls.validate()?;
        // Generate ID if not provided
        if profile.id.is_empty() {
            profile.id = Uuid::new_v4().to_string();
        }
        // Check for duplicate name
        if self.data.profiles.values().any(|p| p.name == profile.name) {
            return Err(AppError::ProfileExists(profile.name.clone()));
        }

        if self.data.profiles.contains_key(&profile.id) {
            return Err(AppError::ProfileExists(profile.id));
        }
        let previous = self.data.clone();
        profile.secret_ref = Some(Uuid::new_v4().to_string());
        self.store_secret(&profile)?;

        // Set timestamps
        let now = chrono::Utc::now();
        profile.created_at = Some(now);
        profile.updated_at = Some(now);

        // If this is the first profile, make it default
        if self.data.profiles.is_empty() {
            profile.is_default = true;
            self.data.active_profile_id = Some(profile.id.clone());
        }

        self.data
            .profiles
            .insert(profile.id.clone(), profile.without_secrets());
        self.sync_default_flags();
        if let Err(error) = self.commit(previous) {
            self.remove_secret(&profile);
            return Err(error);
        }

        Ok(self.hydrate_profile(
            self.data
                .profiles
                .get(&profile.id)
                .cloned()
                .ok_or_else(|| AppError::ProfileNotFound(profile.id.clone()))?,
        ))
    }

    pub async fn update_profile(&mut self, id: &str, mut profile: Profile) -> Result<Profile> {
        profile.public_urls.validate()?;
        let existing_profile = self
            .data
            .profiles
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::ProfileNotFound(id.to_string()))?;
        let hydrated_existing_profile = self.hydrate_profile(existing_profile.clone());

        if self
            .data
            .profiles
            .values()
            .any(|p| p.id != id && p.name == profile.name)
        {
            return Err(AppError::ProfileExists(profile.name.clone()));
        }

        profile.id = id.to_string();
        profile.created_at = existing_profile.created_at;
        profile.is_default = self.data.active_profile_id.as_deref() == Some(id);
        profile.updated_at = Some(chrono::Utc::now());

        // An edit that omits the secret keeps the stored credentials whole,
        // session token included.
        let secret_omitted = matches!(
            &profile.credential_type,
            CredentialType::Manual { secret_access_key, .. }
                | CredentialType::CustomEndpoint { secret_access_key, .. }
                if secret_access_key.is_empty()
        );
        if secret_omitted && profile.session_token.is_none() {
            profile.session_token = hydrated_existing_profile.session_token.clone();
        }

        // Keep previous secret if the edit payload omitted it.
        match (
            &hydrated_existing_profile.credential_type,
            &mut profile.credential_type,
        ) {
            (
                CredentialType::Manual {
                    secret_access_key: old_secret,
                    ..
                },
                CredentialType::Manual {
                    secret_access_key, ..
                },
            ) if secret_access_key.is_empty() => {
                *secret_access_key = old_secret.clone();
            }
            (
                CredentialType::CustomEndpoint {
                    secret_access_key: old_secret,
                    ..
                },
                CredentialType::CustomEndpoint {
                    secret_access_key, ..
                },
            ) if secret_access_key.is_empty() => {
                *secret_access_key = old_secret.clone();
            }
            (
                CredentialType::Manual {
                    secret_access_key: old_secret,
                    ..
                },
                CredentialType::CustomEndpoint {
                    secret_access_key, ..
                },
            ) if secret_access_key.is_empty() && !old_secret.is_empty() => {
                *secret_access_key = old_secret.clone();
            }
            (
                CredentialType::CustomEndpoint {
                    secret_access_key: old_secret,
                    ..
                },
                CredentialType::Manual {
                    secret_access_key, ..
                },
            ) if secret_access_key.is_empty() && !old_secret.is_empty() => {
                *secret_access_key = old_secret.clone();
            }
            _ => {}
        }

        let previous = self.data.clone();
        profile.secret_ref = Some(Uuid::new_v4().to_string());
        self.store_secret(&profile)?;

        self.queue_secret_cleanup(&existing_profile);
        self.data
            .profiles
            .insert(id.to_string(), profile.without_secrets());
        self.sync_default_flags();
        if let Err(error) = self.commit(previous) {
            self.remove_secret(&profile);
            return Err(error);
        }

        self.cleanup_pending_secrets();
        Ok(self.hydrate_profile(profile.without_secrets()))
    }

    pub async fn delete_profile(&mut self, id: &str) -> Result<()> {
        let previous = self.data.clone();
        let profile = self
            .data
            .profiles
            .remove(id)
            .ok_or_else(|| AppError::ProfileNotFound(id.to_string()))?;

        self.queue_secret_cleanup(&profile);
        // If this was the active profile, clear it
        if self.data.active_profile_id.as_deref() == Some(id) {
            self.data.active_profile_id = self.data.profiles.keys().next().cloned();
        }

        self.sync_default_flags();

        self.commit(previous)?;
        self.cleanup_pending_secrets();
        Ok(())
    }

    pub async fn set_active_profile(&mut self, id: &str) -> Result<()> {
        if !self.data.profiles.contains_key(id) {
            return Err(AppError::ProfileNotFound(id.to_string()));
        }

        let previous = self.data.clone();
        self.data.active_profile_id = Some(id.to_string());
        self.sync_default_flags();
        self.commit(previous)?;
        Ok(())
    }

    /// The profile operations run against: the one named by an enclosing
    /// [`super::with_profile`], otherwise the globally selected one.
    pub async fn get_active_profile(&self) -> Result<Option<Profile>> {
        if let Some(id) = super::scope::current() {
            let profile = self.data.profiles.get(&id).cloned();
            return Ok(profile.map(|p| self.hydrate_profile(p)));
        }
        match &self.data.active_profile_id {
            Some(id) => {
                let profile = self.data.profiles.get(id).cloned();
                Ok(profile.map(|p| self.hydrate_profile(p)))
            }
            None => Ok(None),
        }
    }

    /// Get a profile and populate its secret from the keychain if applicable
    pub fn hydrate_profile(&self, mut profile: Profile) -> Profile {
        let stored = self.data.profiles.get(&profile.id).unwrap_or(&profile);
        if let Some(stored_secret) = self.load_secret(stored).ok().flatten() {
            let (secret, session_token) = unpack_secret(&stored_secret);
            // A token the caller supplied (one just typed into a form) wins
            // over the stored one; profiles read from the store carry none.
            if profile.session_token.is_none() {
                profile.session_token = session_token;
            }
            match &mut profile.credential_type {
                CredentialType::Manual {
                    secret_access_key, ..
                } => {
                    *secret_access_key = secret;
                }
                CredentialType::CustomEndpoint {
                    secret_access_key, ..
                } => {
                    *secret_access_key = secret;
                }
                _ => {}
            }
        }
        profile
    }

    fn store_secret(&self, profile: &Profile) -> Result<()> {
        match &profile.credential_type {
            CredentialType::Manual {
                secret_access_key, ..
            }
            | CredentialType::CustomEndpoint {
                secret_access_key, ..
            } => {
                if secret_access_key.is_empty() {
                    return Err(AppError::InvalidCredentials(
                        "Enter a secret access key; the stored secret could not be read.".into(),
                    ));
                }
                self.keychain.store(
                    profile.secret_ref.as_deref().unwrap_or(&profile.id),
                    &pack_secret(secret_access_key, profile.session_token.as_deref()),
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn queue_secret_cleanup(&mut self, profile: &Profile) {
        if matches!(
            profile.credential_type,
            CredentialType::Manual { .. } | CredentialType::CustomEndpoint { .. }
        ) {
            self.data.pending_secret_deletions.push(
                profile
                    .secret_ref
                    .clone()
                    .unwrap_or_else(|| profile.id.clone()),
            );
        }
    }

    fn cleanup_pending_secrets(&mut self) {
        if self.data.pending_secret_deletions.is_empty() {
            return;
        }
        self.data.pending_secret_deletions.retain(|key| {
            if let Err(error) = self.keychain.delete(key) {
                log::error!("Secret cleanup pending; will retry on next startup: {error}");
                true
            } else {
                false
            }
        });
        if let Err(error) = self.save() {
            log::warn!("Could not persist secret cleanup progress: {error}");
        }
    }

    fn remove_secret(&self, profile: &Profile) {
        match &profile.credential_type {
            CredentialType::Manual { .. } | CredentialType::CustomEndpoint { .. } => {
                if let Err(error) = self
                    .keychain
                    .delete(profile.secret_ref.as_deref().unwrap_or(&profile.id))
                {
                    log::error!("Profile secret cleanup failed: {error}");
                }
            }
            _ => {}
        }
    }

    /// Whether the profile's secret is saved, held for this run only, or has
    /// to be entered again (after a restart without a usable keychain).
    pub fn secret_state(&self, profile: &Profile) -> super::SecretState {
        match profile.credential_type {
            CredentialType::Manual { .. } | CredentialType::CustomEndpoint { .. } => self
                .keychain
                .state(profile.secret_ref.as_deref().unwrap_or(&profile.id)),
            _ => super::SecretState::NotNeeded,
        }
    }

    pub fn load_secret(&self, profile: &Profile) -> Result<Option<String>> {
        match &profile.credential_type {
            CredentialType::Manual { .. } | CredentialType::CustomEndpoint { .. } => Ok(self
                .keychain
                .get(profile.secret_ref.as_deref().unwrap_or(&profile.id))
                .ok()),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CredentialType, Profile, ProfileManager};
    use std::collections::HashMap;

    #[test]
    fn secrets_pack_a_session_token_and_plain_secrets_stay_plain() {
        assert_eq!(super::pack_secret("plain", None), "plain");
        assert_eq!(super::pack_secret("plain", Some("")), "plain");
        assert_eq!(super::unpack_secret("plain"), ("plain".to_string(), None));
        // A secret that happens to be JSON is still only a secret.
        assert_eq!(
            super::unpack_secret("{\"a\":1}"),
            ("{\"a\":1}".to_string(), None)
        );

        // Values that only resemble the packed form stay untouched.
        for lookalike in [
            "{\"supas3_credentials\":0}",
            "{\"supas3_credentials\":1,\"secret_access_key\":\"\",\"session_token\":\"t\"}",
            "{\"supas3_credentials\":1,\"secret_access_key\":\"k\"}",
            "{\"supas3_credentials\":2,\"secret_access_key\":\"k\",\"session_token\":\"t\"}",
            "{\"supas3_credentials\":1,\"secret_access_key\":\"k\",\"session_token\":\"t\",\"x\":1}",
        ] {
            assert_eq!(super::unpack_secret(lookalike), (lookalike.to_string(), None));
        }

        let packed = super::pack_secret("key/+=", Some("token/+=\"quoted\""));
        assert_eq!(
            super::unpack_secret(&packed),
            ("key/+=".to_string(), Some("token/+=\"quoted\"".to_string()))
        );
    }

    #[tokio::test]
    async fn filling_in_a_stored_secret_keeps_a_newly_supplied_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let custom = |secret: &str| CredentialType::CustomEndpoint {
            endpoint_url: "https://storage.example".into(),
            access_key_id: "AK".into(),
            secret_access_key: secret.into(),
        };
        let mut profile = Profile::new("temporary".into(), custom("stored-key"), None);
        profile.session_token = Some("stored-token".into());
        let saved = manager.add_profile(profile).await.unwrap();

        // A form that keeps the secret but supplies a new token.
        let mut edited = Profile::new("temporary".into(), custom(""), None);
        edited.id = saved.id.clone();
        edited.session_token = Some("new-token".into());
        let hydrated = manager.hydrate_profile(edited);

        assert_eq!(hydrated.session_token.as_deref(), Some("new-token"));
        assert!(matches!(
            &hydrated.credential_type,
            CredentialType::CustomEndpoint { secret_access_key, .. } if secret_access_key == "stored-key"
        ));
    }

    #[tokio::test]
    async fn temporary_credentials_survive_reopening_and_stay_out_of_the_profile_file() {
        let dir = tempfile::tempdir().unwrap();
        let custom = |secret: &str| CredentialType::CustomEndpoint {
            endpoint_url: "https://storage.example".into(),
            access_key_id: "AK".into(),
            secret_access_key: secret.into(),
        };
        let saved = {
            let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
            let mut profile = Profile::new("temporary".into(), custom("secret-key"), None);
            profile.session_token = Some("session-token".into());
            manager.add_profile(profile).await.unwrap()
        };

        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let loaded = manager.get_profile(&saved.id).await.unwrap();
        assert_eq!(loaded.session_token.as_deref(), Some("session-token"));
        assert!(matches!(
            &loaded.credential_type,
            CredentialType::CustomEndpoint { secret_access_key, .. } if secret_access_key == "secret-key"
        ));
        assert_eq!(
            manager.secret_state(&loaded),
            crate::credentials::SecretState::SessionOnly
        );
        let file = std::fs::read_to_string(dir.path().join("profiles.json")).unwrap();
        assert!(!file.contains("session-token") && !file.contains("secret-key"));

        // Renaming without re-entering the secret keeps the token too.
        let mut renamed = Profile::new("renamed".into(), custom(""), None);
        renamed.session_token = None;
        manager.update_profile(&saved.id, renamed).await.unwrap();
        let kept = manager.get_profile(&saved.id).await.unwrap();
        assert_eq!(kept.session_token.as_deref(), Some("session-token"));

        // Entering new long-lived credentials drops the old token.
        let replaced = Profile::new("renamed".into(), custom("new-key"), None);
        manager.update_profile(&saved.id, replaced).await.unwrap();
        assert_eq!(
            manager.get_profile(&saved.id).await.unwrap().session_token,
            None
        );
    }

    #[tokio::test]
    async fn operations_use_the_scoped_profile_without_changing_the_selection() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let first = manager
            .add_profile(Profile::new(
                "first".into(),
                CredentialType::Environment,
                None,
            ))
            .await
            .unwrap();
        let second = manager
            .add_profile(Profile::new(
                "second".into(),
                CredentialType::Environment,
                None,
            ))
            .await
            .unwrap();
        manager.set_active_profile(&first.id).await.unwrap();

        let scoped = crate::credentials::with_profile(second.id.clone(), async {
            manager.get_active_profile().await.unwrap().unwrap().id
        })
        .await;
        assert_eq!(scoped, second.id);
        assert_eq!(
            manager.get_active_profile().await.unwrap().unwrap().id,
            first.id
        );

        // A profile that no longer exists is reported as absent, not replaced
        // by the selected one.
        let missing = crate::credentials::with_profile("deleted", async {
            manager.get_active_profile().await.unwrap()
        })
        .await;
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn failed_metadata_commit_preserves_selection_profile_and_secret() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let first = manager
            .add_profile(Profile::new(
                "first".into(),
                CredentialType::Manual {
                    access_key_id: "key".into(),
                    secret_access_key: "original".into(),
                },
                None,
            ))
            .await
            .unwrap();
        let second = manager
            .add_profile(Profile::new(
                "second".into(),
                CredentialType::Environment,
                None,
            ))
            .await
            .unwrap();
        // A directory at the metadata filename deterministically fails atomic replacement.
        std::fs::rename(
            dir.path().join("profiles.json"),
            dir.path().join("saved.json"),
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("profiles.json")).unwrap();
        assert!(manager.set_active_profile(&second.id).await.is_err());
        assert_eq!(
            manager.get_active_profile().await.unwrap().unwrap().id,
            first.id
        );
        let mut edited = first.clone();
        edited.name = "changed".into();
        edited.credential_type = CredentialType::Manual {
            access_key_id: "new-key".into(),
            secret_access_key: "new-secret".into(),
        };
        assert!(manager.update_profile(&first.id, edited).await.is_err());
        assert_eq!(manager.get_profile(&first.id).await.unwrap().name, "first");
        assert_eq!(
            manager.load_secret(&first).unwrap().as_deref(),
            Some("original")
        );
        assert!(manager.delete_profile(&first.id).await.is_err());
        assert!(manager.get_profile(&first.id).await.is_ok());
        assert_eq!(
            manager.load_secret(&first).unwrap().as_deref(),
            Some("original")
        );
        assert!(manager
            .add_profile(Profile::new(
                "third".into(),
                CredentialType::Environment,
                None
            ))
            .await
            .is_err());
        assert_eq!(manager.list_profiles().await.unwrap().len(), 2);
    }
    use std::path::PathBuf;

    fn temp_config_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("supas3-test-{}-{}", name, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp config dir should be created");
        dir
    }

    #[test]
    fn legacy_profile_maps_keep_their_entries_and_ids() {
        let json = r#"{"legacy-id":{"name":"Legacy","credential_type":{"type":"Environment"},"region":"us-east-1","is_default":true}}"#;
        let data = ProfileManager::load_profiles_data(json).unwrap();
        assert_eq!(data.profiles.len(), 1);
        assert_eq!(data.profiles["legacy-id"].id, "legacy-id");
        assert_eq!(data.active_profile_id.as_deref(), Some("legacy-id"));
        assert!(ProfileManager::load_profiles_data(r#"{"unexpected":42}"#).is_err());
    }

    #[tokio::test]
    async fn malformed_profiles_are_backed_up_before_new_profiles_are_saved() {
        let directory = temp_config_dir("invalid-profile-backup");
        let original = "{incomplete";
        std::fs::write(directory.join(super::PROFILES_FILE), original).unwrap();
        let mut manager = ProfileManager::new(directory.clone(), true).unwrap();
        manager
            .add_profile(Profile::new(
                "New".into(),
                CredentialType::Environment,
                None,
            ))
            .await
            .unwrap();
        let backup = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("profiles.invalid-")
            })
            .unwrap();
        assert_eq!(std::fs::read_to_string(backup.path()).unwrap(), original);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn manual_profile_deserializes_without_secret_in_json() {
        let json = r#"{
            "id": "manual-1",
            "name": "Manual",
            "credential_type": {
                "type": "Manual",
                "access_key_id": "AKIA123"
            },
            "region": "us-east-1",
            "is_default": true
        }"#;

        let profile: Profile = serde_json::from_str(json).expect("profile should deserialize");
        match profile.credential_type {
            CredentialType::Manual {
                access_key_id,
                secret_access_key,
            } => {
                assert_eq!(access_key_id, "AKIA123");
                assert!(secret_access_key.is_empty());
            }
            _ => panic!("expected manual credentials"),
        }
    }

    #[test]
    fn custom_endpoint_profile_deserializes_without_secret_in_json() {
        let json = r#"{
            "id": "custom-1",
            "name": "MinIO",
            "credential_type": {
                "type": "CustomEndpoint",
                "endpoint_url": "http://localhost:9000",
                "access_key_id": "minio"
            },
            "region": "us-east-1",
            "is_default": false
        }"#;

        let profile: Profile = serde_json::from_str(json).expect("profile should deserialize");
        match profile.credential_type {
            CredentialType::CustomEndpoint {
                endpoint_url,
                access_key_id,
                secret_access_key,
            } => {
                assert_eq!(endpoint_url, "http://localhost:9000");
                assert_eq!(access_key_id, "minio");
                assert!(secret_access_key.is_empty());
            }
            _ => panic!("expected custom endpoint credentials"),
        }
    }

    #[test]
    fn profiles_data_deserializes_without_active_profile_id() {
        let json = r#"{
            "profiles": {
                "profile-1": {
                    "id": "profile-1",
                    "name": "MinIO",
                    "credential_type": {
                        "type": "CustomEndpoint",
                        "endpoint_url": "http://localhost:9000",
                        "access_key_id": "minio"
                    },
                    "region": "us-east-1",
                    "is_default": true
                }
            }
        }"#;

        let data =
            ProfileManager::load_profiles_data(json).expect("profiles data should deserialize");
        assert_eq!(data.active_profile_id.as_deref(), Some("profile-1"));
        assert_eq!(data.profiles.len(), 1);
    }

    #[test]
    fn profiles_data_deserializes_from_legacy_array() {
        let json = r#"[
            {
                "id": "profile-1",
                "name": "Legacy",
                "credential_type": {
                    "type": "Manual",
                    "access_key_id": "AKIA123"
                },
                "region": "us-east-1",
                "is_default": false
            }
        ]"#;

        let data =
            ProfileManager::load_profiles_data(json).expect("legacy array should deserialize");
        assert_eq!(data.active_profile_id.as_deref(), Some("profile-1"));
        assert!(data.profiles.contains_key("profile-1"));
    }

    #[test]
    fn normalize_profiles_data_repairs_missing_ids_and_default_flag() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "legacy-key".to_string(),
            Profile {
                compat: Default::default(),
                public_urls: Default::default(),
                secret_ref: None,
                session_token: None,
                id: String::new(),
                name: "Legacy".to_string(),
                credential_type: CredentialType::Environment,
                region: None,
                is_default: false,
                created_at: None,
                updated_at: None,
            },
        );

        let data = ProfileManager::normalize_profiles_data(super::ProfilesData {
            profiles,
            active_profile_id: None,
            pending_secret_deletions: Vec::new(),
        });

        assert_eq!(data.profiles.len(), 1);
        assert_eq!(data.active_profile_id.as_deref(), Some("legacy-key"));
        let profile = data
            .profiles
            .get("legacy-key")
            .expect("profile should exist");
        assert_eq!(profile.id, "legacy-key");
        assert!(profile.is_default);
    }

    #[tokio::test]
    async fn update_preserves_secret_when_switching_manual_to_custom_endpoint() {
        let config_dir = temp_config_dir("manual-to-custom");
        let mut manager = ProfileManager::new(config_dir, true).expect("manager should initialize");

        let created = manager
            .add_profile(Profile::new(
                "Manual".to_string(),
                CredentialType::Manual {
                    access_key_id: "access".to_string(),
                    secret_access_key: "secret".to_string(),
                },
                Some("us-east-1".to_string()),
            ))
            .await
            .expect("profile should be added");

        let updated = manager
            .update_profile(
                &created.id,
                Profile::new(
                    "Custom".to_string(),
                    CredentialType::CustomEndpoint {
                        endpoint_url: "https://example.com".to_string(),
                        access_key_id: "access".to_string(),
                        secret_access_key: String::new(),
                    },
                    Some("auto".to_string()),
                ),
            )
            .await
            .expect("profile should be updated");

        match updated.credential_type {
            CredentialType::CustomEndpoint {
                secret_access_key, ..
            } => assert_eq!(secret_access_key, "secret"),
            _ => panic!("expected custom endpoint credentials"),
        }
    }

    #[tokio::test]
    async fn update_preserves_secret_when_switching_custom_endpoint_to_manual() {
        let config_dir = temp_config_dir("custom-to-manual");
        let mut manager = ProfileManager::new(config_dir, true).expect("manager should initialize");

        let created = manager
            .add_profile(Profile::new(
                "Custom".to_string(),
                CredentialType::CustomEndpoint {
                    endpoint_url: "https://example.com".to_string(),
                    access_key_id: "access".to_string(),
                    secret_access_key: "secret".to_string(),
                },
                Some("auto".to_string()),
            ))
            .await
            .expect("profile should be added");

        let updated = manager
            .update_profile(
                &created.id,
                Profile::new(
                    "Manual".to_string(),
                    CredentialType::Manual {
                        access_key_id: "access".to_string(),
                        secret_access_key: String::new(),
                    },
                    Some("us-east-1".to_string()),
                ),
            )
            .await
            .expect("profile should be updated");

        match updated.credential_type {
            CredentialType::Manual {
                secret_access_key, ..
            } => assert_eq!(secret_access_key, "secret"),
            _ => panic!("expected manual credentials"),
        }
    }

    #[tokio::test]
    async fn update_removes_secret_when_leaving_keychain_backed_credentials() {
        let config_dir = temp_config_dir("leave-keychain");
        let mut manager = ProfileManager::new(config_dir, true).expect("manager should initialize");

        let created = manager
            .add_profile(Profile::new(
                "Manual".to_string(),
                CredentialType::Manual {
                    access_key_id: "access".to_string(),
                    secret_access_key: "secret".to_string(),
                },
                Some("us-east-1".to_string()),
            ))
            .await
            .expect("profile should be added");

        manager
            .update_profile(
                &created.id,
                Profile::new(
                    "Shared".to_string(),
                    CredentialType::SharedConfig {
                        profile_name: Some("default".to_string()),
                    },
                    Some("us-east-1".to_string()),
                ),
            )
            .await
            .expect("profile should be updated");

        let manual_again = manager
            .update_profile(
                &created.id,
                Profile::new(
                    "Manual Again".to_string(),
                    CredentialType::Manual {
                        access_key_id: "access".to_string(),
                        secret_access_key: String::new(),
                    },
                    Some("us-east-1".to_string()),
                ),
            )
            .await
            .expect_err("a removed secret must not be reused");

        assert!(manual_again
            .to_string()
            .contains("Enter a secret access key"));
        assert!(manager.load_secret(&created).unwrap().is_none());
    }

    #[tokio::test]
    async fn profile_debug_and_list_profiles_never_expose_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();
        let mut profile = Profile::new(
            "Sensitive".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "https://storage.example".into(),
                access_key_id: "AK-PUBLIC".into(),
                secret_access_key: "SK-VERY-SECRET".into(),
            },
            Some("us-east-1".into()),
        );
        profile.session_token = Some("TOK-VERY-SECRET".into());

        let debug = format!("{profile:?}");
        assert!(debug.contains("AK-PUBLIC"));
        assert!(!debug.contains("SK-VERY-SECRET"));
        assert!(!debug.contains("TOK-VERY-SECRET"));

        let added = manager.add_profile(profile).await.unwrap();
        let listed = manager.list_profiles().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].session_token.is_none());
        match &listed[0].credential_type {
            CredentialType::CustomEndpoint {
                secret_access_key, ..
            } => assert!(secret_access_key.is_empty()),
            other => panic!("unexpected credential type: {other:?}"),
        }

        // Fetching a specific profile still hydrates both the secret and token.
        let hydrated = manager.get_profile(&added.id).await.unwrap();
        assert_eq!(hydrated.session_token.as_deref(), Some("TOK-VERY-SECRET"));
        match &hydrated.credential_type {
            CredentialType::CustomEndpoint {
                secret_access_key, ..
            } => assert_eq!(secret_access_key, "SK-VERY-SECRET"),
            other => panic!("unexpected credential type: {other:?}"),
        }
    }
}
