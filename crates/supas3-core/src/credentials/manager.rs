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

fn is_false(value: &bool) -> bool {
    !*value
}

/// Validates that a custom endpoint URL is a well-formed `http`/`https` URL
/// with a non-empty host and no embedded credentials (userinfo), query string,
/// or fragment. Returns the normalized URL string without silently stripping
/// forbidden components.
pub fn validate_endpoint_url_safe(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::ConfigError("Enter an endpoint URL.".into()));
    }
    if trimmed.len() > 16_384 || trimmed.chars().any(char::is_control) {
        return Err(AppError::ConfigError(
            "Endpoint URL contains invalid characters or exceeds the maximum length.".into(),
        ));
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme)
        .map_err(|_| AppError::ConfigError("Endpoint URL is not a valid URL.".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::ConfigError(
            "Endpoint URL must use http or https.".into(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(AppError::ConfigError(
            "Endpoint URL must include a host name.".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::ConfigError(
            "Endpoint URL cannot contain embedded credentials.".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(AppError::ConfigError(
            "Endpoint URL cannot contain a query string or fragment.".into(),
        ));
    }
    Ok(with_scheme)
}

/// Canonicalizes an endpoint URL for equality comparison (scheme/host case,
/// default port normalization, and trailing slash trimming). Returns `None`
/// for malformed or unsafe URLs.
pub fn canonical_endpoint_for_comparison(raw: &str) -> Option<String> {
    let with_scheme = validate_endpoint_url_safe(raw).ok()?;
    let parsed = url::Url::parse(&with_scheme).ok()?;
    Some(parsed.as_str().trim_end_matches('/').to_string())
}

/// Unified policy deciding whether an existing stored secret may be reused
/// when updating or overwriting a profile with an empty secret field.
///
/// Reuse is only permitted when:
/// - Both profiles use the same secret-bearing credential variant (`Manual` or
///   `CustomEndpoint`),
/// - Both carry the exact same non-empty `access_key_id`, and
/// - For `CustomEndpoint`, both resolve to the exact same canonical endpoint.
pub fn credentials_match_for_secret_reuse(existing: &Profile, incoming: &Profile) -> bool {
    match (&existing.credential_type, &incoming.credential_type) {
        (
            CredentialType::Manual {
                access_key_id: old_ak,
                ..
            },
            CredentialType::Manual {
                access_key_id: new_ak,
                ..
            },
        ) => {
            let old_ak = old_ak.trim();
            let new_ak = new_ak.trim();
            !old_ak.is_empty() && !new_ak.is_empty() && old_ak == new_ak
        }
        (
            CredentialType::CustomEndpoint {
                endpoint_url: old_ep,
                access_key_id: old_ak,
                ..
            },
            CredentialType::CustomEndpoint {
                endpoint_url: new_ep,
                access_key_id: new_ak,
                ..
            },
        ) => {
            let old_ak = old_ak.trim();
            let new_ak = new_ak.trim();
            if old_ak.is_empty() || new_ak.is_empty() || old_ak != new_ak {
                return false;
            }
            match (
                canonical_endpoint_for_comparison(old_ep),
                canonical_endpoint_for_comparison(new_ep),
            ) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            }
        }
        _ => false,
    }
}

/// Verifies that a hydrated profile carries usable credentials before building
/// an S3 client, running a connection test, or queueing transfers/jobs.
pub fn ensure_profile_credentials_ready(profile: &Profile) -> Result<()> {
    if !profile.needs_secret() {
        return Ok(());
    }
    if profile.credentials_missing {
        return Err(AppError::MissingCredentials(
            "Connection is missing its credentials. Edit the connection to enter credentials before accessing storage.".into(),
        ));
    }
    match &profile.credential_type {
        CredentialType::Manual {
            access_key_id,
            secret_access_key,
        }
        | CredentialType::CustomEndpoint {
            access_key_id,
            secret_access_key,
            ..
        } => {
            if access_key_id.trim().is_empty() || secret_access_key.is_empty() {
                return Err(AppError::MissingCredentials(
                    "Connection is missing its credentials. Edit the connection to enter credentials before accessing storage.".into(),
                ));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates a profile name against the shared rules (1 to 120 bytes trimmed,
/// no control characters).
pub fn validate_profile_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 120 || trimmed.chars().any(char::is_control) {
        return Err(AppError::ConfigError(
            "Use a connection name of 1 to 120 bytes without control characters.".into(),
        ));
    }
    Ok(trimmed.to_string())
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
    /// Authoritative flag maintained by [`ProfileManager`] indicating that
    /// this profile currently has no secret stored (for example after importing
    /// a sanitized configuration bundle or clearing credentials on overwrite).
    #[serde(default, skip_serializing_if = "is_false")]
    pub credentials_missing: bool,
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
            .field("credentials_missing", &self.credentials_missing)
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
    /// Whether this profile's credential type requires an access key + secret.
    pub fn needs_secret(&self) -> bool {
        matches!(
            self.credential_type,
            CredentialType::Manual { .. } | CredentialType::CustomEndpoint { .. }
        )
    }

    /// Returns the non-secret access key ID for `Manual`/`CustomEndpoint`
    /// connections, or `None` for environment/shared-config connections.
    pub fn access_key_id(&self) -> Option<&str> {
        match &self.credential_type {
            CredentialType::Manual { access_key_id, .. }
            | CredentialType::CustomEndpoint { access_key_id, .. } => Some(access_key_id.as_str()),
            _ => None,
        }
    }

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
            credentials_missing: false,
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

fn next_updated_at(
    previous: Option<chrono::DateTime<chrono::Utc>>,
) -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    match previous {
        Some(prev) if now <= prev => prev + chrono::Duration::microseconds(1),
        _ => now,
    }
}

fn secret_key_of(profile: &Profile) -> &str {
    profile.secret_ref.as_deref().unwrap_or(&profile.id)
}

/// One validated profile mutation executed atomically inside
/// [`ProfileManager::apply_import_batch`].
#[derive(Debug, Clone)]
pub enum ImportProfileOp {
    Create {
        export_key: String,
        profile: Profile,
    },
    Overwrite {
        export_key: String,
        existing_id: String,
        expected_cache_identity: String,
        keep_existing_secret: bool,
        profile: Profile,
    },
}

/// Summary of one profile written during [`ProfileManager::apply_import_batch`].
#[derive(Debug, Clone)]
pub struct ImportedProfileResult {
    pub export_key: String,
    pub profile_id: String,
    pub profile_name: String,
    pub cache_identity: String,
    pub credentials_missing: bool,
    pub overwritten: bool,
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

            if let Ok(normalized) =
                super::compat::normalize_default_prefix(profile.compat.default_prefix.as_deref())
            {
                profile.compat.default_prefix = normalized;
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

    /// Lists all profiles paired with their current [`super::SecretState`] in
    /// one read lock so callers do not issue N separate IPC/keychain lookups.
    pub fn list_profiles_with_secret_states(&self) -> Vec<(Profile, super::SecretState)> {
        let mut profiles: Vec<Profile> = self.data.profiles.values().cloned().collect();
        profiles.sort_by(|a, b| a.name.cmp(&b.name));
        profiles
            .into_iter()
            .map(|profile| {
                let state = self.secret_state(&profile);
                (profile, state)
            })
            .collect()
    }

    /// Reads one profile's `cache_identity()` directly from memory without
    /// touching the system keychain or cloning other profiles.
    pub fn profile_cache_identity(&self, id: &str) -> Option<String> {
        self.data.profiles.get(id).map(Profile::cache_identity)
    }

    /// Returns a cloned stored profile without touching the keychain.
    pub fn get_stored_profile(&self, id: &str) -> Option<Profile> {
        self.data.profiles.get(id).cloned()
    }

    /// The resolved data directory owned by this profile manager.
    pub(crate) fn config_dir(&self) -> &std::path::Path {
        &self.config_dir
    }

    /// Shared keychain handle preserving this instance's portable fallback mode.
    pub(crate) fn keychain(&self) -> &super::KeychainStorage {
        &self.keychain
    }

    /// Returns whether `profile` currently has a readable, non-empty secret in
    /// the keychain or session store without migrating or mutating storage.
    pub fn has_readable_secret(&self, profile: &Profile) -> bool {
        if !profile.needs_secret() {
            return false;
        }
        let stored = self.data.profiles.get(&profile.id).unwrap_or(profile);
        if stored.credentials_missing {
            return false;
        }
        match self.keychain.probe(secret_key_of(stored)) {
            super::keychain::SecretLookup::Saved(raw)
            | super::keychain::SecretLookup::SessionOnly(raw) => {
                let (secret, _) = unpack_secret(&raw);
                !secret.is_empty()
            }
            #[cfg(target_os = "linux")]
            super::keychain::SecretLookup::LegacySessionOnly(raw) => {
                let (secret, _) = unpack_secret(&raw);
                !secret.is_empty()
            }
            super::keychain::SecretLookup::NotFound
            | super::keychain::SecretLookup::Unavailable(_) => false,
        }
    }

    /// Resolves a form draft for connection testing without letting persisted
    /// `credentials_missing` flags block newly entered credentials, and without
    /// silently reusing stored secrets across type/endpoint/AKID changes.
    pub fn resolve_profile_for_test(&self, mut draft: Profile) -> Result<Profile> {
        draft.credentials_missing = false;
        if let CredentialType::CustomEndpoint { endpoint_url, .. } = &draft.credential_type {
            validate_endpoint_url_safe(endpoint_url)?;
        }
        if !draft.needs_secret() {
            return Ok(draft);
        }
        let secret_entered = matches!(
            &draft.credential_type,
            CredentialType::Manual {
                secret_access_key, ..
            } | CredentialType::CustomEndpoint {
                secret_access_key, ..
            } if !secret_access_key.is_empty()
        );
        if secret_entered {
            // Never inherit stored secrets or old cleared session tokens when
            // the user explicitly typed a secret into the test form.
            ensure_profile_credentials_ready(&draft)?;
            return Ok(draft);
        }
        if draft.id.is_empty() {
            return Err(AppError::MissingCredentials(
                "Enter an access key ID and secret access key before testing the connection."
                    .into(),
            ));
        }
        let stored = self
            .data
            .profiles
            .get(&draft.id)
            .ok_or_else(|| AppError::ProfileNotFound(draft.id.clone()))?;
        if stored.credentials_missing || !stored.needs_secret() {
            return Err(AppError::MissingCredentials(
                "Enter a secret access key before testing this connection.".into(),
            ));
        }
        if !credentials_match_for_secret_reuse(stored, &draft) {
            return Err(AppError::MissingCredentials(
                "Enter a secret access key when changing the connection type, endpoint, or access key ID."
                    .into(),
            ));
        }
        draft = self.hydrate_profile(draft);
        ensure_profile_credentials_ready(&draft)?;
        Ok(draft)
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
        profile
            .compat
            .normalize_default_prefix_in_place()
            .map_err(AppError::ConfigError)?;
        if let CredentialType::CustomEndpoint { endpoint_url, .. } = &profile.credential_type {
            validate_endpoint_url_safe(endpoint_url)?;
        }
        // Authoritative flag: newly added connections must supply complete credentials.
        profile.credentials_missing = false;
        if profile.needs_secret() {
            ensure_profile_credentials_ready(&profile)?;
        }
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
        profile.secret_ref = if profile.needs_secret() {
            Some(Uuid::new_v4().to_string())
        } else {
            None
        };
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
        profile
            .compat
            .normalize_default_prefix_in_place()
            .map_err(AppError::ConfigError)?;
        if let CredentialType::CustomEndpoint { endpoint_url, .. } = &profile.credential_type {
            validate_endpoint_url_safe(endpoint_url)?;
        }
        let existing_profile = self
            .data
            .profiles
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::ProfileNotFound(id.to_string()))?;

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
        profile.updated_at = Some(next_updated_at(existing_profile.updated_at));
        // Authoritative: never trust incoming `credentials_missing` from callers.
        profile.credentials_missing = false;

        let previous = self.data.clone();
        let mut wrote_new_secret = false;
        let queue_old_cleanup: bool;

        if !profile.needs_secret() {
            // Case 1: switching to or updating Environment / SharedConfig.
            profile.secret_ref = None;
            profile.session_token = None;
            profile.credentials_missing = false;
            queue_old_cleanup = true;
        } else {
            let secret_entered = matches!(
                &profile.credential_type,
                CredentialType::Manual {
                    secret_access_key, ..
                } | CredentialType::CustomEndpoint {
                    secret_access_key, ..
                } if !secret_access_key.is_empty()
            );

            if secret_entered {
                // Case 2: caller entered a fresh secret; require a non-empty AKID too.
                if profile
                    .access_key_id()
                    .is_none_or(|ak| ak.trim().is_empty())
                {
                    return Err(AppError::MissingCredentials(
                        "Enter an access key ID together with the secret access key.".into(),
                    ));
                }
                profile.secret_ref = Some(Uuid::new_v4().to_string());
                profile.credentials_missing = false;
                self.store_secret(&profile)?;
                wrote_new_secret = true;
                queue_old_cleanup = true;
            } else {
                // Case 3: caller omitted the secret field.
                if !existing_profile.needs_secret() {
                    // Case 3c: switching from non-secret to secret-bearing without a secret.
                    return Err(AppError::MissingCredentials(
                        "Enter a secret access key for this connection.".into(),
                    ));
                }

                // Distinguish genuinely missing secrets from a temporarily locked
                // or unavailable OS keychain: NEVER downgrade an existing saved
                // connection to Missing or queue deletion of its secret_ref when
                // the keychain is merely unavailable!
                let existing_is_missing = if existing_profile.credentials_missing {
                    true
                } else {
                    match self.keychain.probe(secret_key_of(&existing_profile)) {
                        super::keychain::SecretLookup::Saved(_)
                        | super::keychain::SecretLookup::SessionOnly(_) => false,
                        #[cfg(target_os = "linux")]
                        super::keychain::SecretLookup::LegacySessionOnly(_) => false,
                        super::keychain::SecretLookup::NotFound => true,
                        super::keychain::SecretLookup::Unavailable(reason) => {
                            return Err(AppError::KeychainError(format!(
                                "System credential store is temporarily unavailable ({reason}). Unlock it or enter the secret access key before saving."
                            )));
                        }
                    }
                };

                if existing_is_missing {
                    // Case 3a: editing non-secret metadata on an already-Missing profile
                    // (including empty AKID from omit_access_key_ids imports) or a
                    // profile whose secret is confirmed absent (NotFound).
                    profile.session_token = None;
                    profile.credentials_missing = true;
                    profile.secret_ref = Some(Uuid::new_v4().to_string());
                    queue_old_cleanup = false;
                } else {
                    // Case 3b: existing profile has a readable secret. Enforce the
                    // unified strict reuse policy (same type, endpoint, and AKID).
                    if !credentials_match_for_secret_reuse(&existing_profile, &profile) {
                        return Err(AppError::MissingCredentials(
                            "Enter a secret access key when changing the connection type, endpoint, or access key ID."
                                .into(),
                        ));
                    }
                    let hydrated_existing = self.hydrate_profile(existing_profile.clone());
                    let old_secret = match &hydrated_existing.credential_type {
                        CredentialType::Manual {
                            secret_access_key, ..
                        }
                        | CredentialType::CustomEndpoint {
                            secret_access_key, ..
                        } => secret_access_key.clone(),
                        _ => String::new(),
                    };
                    if old_secret.is_empty() {
                        return Err(AppError::MissingCredentials(
                            "Enter a secret access key; the stored secret could not be read."
                                .into(),
                        ));
                    }
                    if profile.session_token.is_none() {
                        // Reuse the existing secret_ref directly so no unnecessary
                        // keychain mutation occurs and SessionOnly/Saved state stays intact.
                        profile.secret_ref = existing_profile.secret_ref.clone();
                        profile.credentials_missing = false;
                        queue_old_cleanup = false;
                    } else {
                        // Caller supplied a new session token to pack with the existing secret.
                        match &mut profile.credential_type {
                            CredentialType::Manual {
                                secret_access_key, ..
                            }
                            | CredentialType::CustomEndpoint {
                                secret_access_key, ..
                            } => *secret_access_key = old_secret,
                            _ => {}
                        }
                        profile.secret_ref = Some(Uuid::new_v4().to_string());
                        profile.credentials_missing = false;
                        self.store_secret(&profile)?;
                        wrote_new_secret = true;
                        queue_old_cleanup = true;
                    }
                }
            }
        }

        if queue_old_cleanup {
            self.queue_secret_cleanup(&existing_profile);
        }
        self.data
            .profiles
            .insert(id.to_string(), profile.without_secrets());
        self.sync_default_flags();
        if let Err(error) = self.commit(previous) {
            if wrote_new_secret {
                self.remove_secret(&profile);
            }
            return Err(error);
        }

        self.cleanup_pending_secrets();
        Ok(self.hydrate_profile(
            self.data
                .profiles
                .get(id)
                .cloned()
                .ok_or_else(|| AppError::ProfileNotFound(id.to_string()))?,
        ))
    }

    /// Atomically applies a validated batch of config-import profile creates
    /// and overwrites, reusing [`Self::commit`], [`Self::sync_default_flags`],
    /// and [`Self::queue_secret_cleanup`]. Callers invoke
    /// [`Self::cleanup_pending_secrets`] after releasing any outer locks.
    pub fn apply_import_batch(
        &mut self,
        ops: Vec<ImportProfileOp>,
    ) -> Result<Vec<ImportedProfileResult>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }

        // Pre-validate every operation and final name uniqueness before mutating state.
        let mut final_names: HashMap<String, String> = self
            .data
            .profiles
            .iter()
            .map(|(id, p)| (id.clone(), p.name.clone()))
            .collect();
        let mut seen_overwrite_ids = std::collections::HashSet::new();
        let mut prepared_ops = Vec::with_capacity(ops.len());

        for op in ops {
            match op {
                ImportProfileOp::Create {
                    export_key,
                    mut profile,
                } => {
                    profile.name = validate_profile_name(&profile.name)?;
                    profile.public_urls.validate()?;
                    crate::s3::client::validate_profile_compat(&profile)?;
                    if let CredentialType::CustomEndpoint { endpoint_url, .. } =
                        &profile.credential_type
                    {
                        validate_endpoint_url_safe(endpoint_url)?;
                    }
                    let new_id = Uuid::new_v4().to_string();
                    final_names.insert(new_id.clone(), profile.name.clone());
                    prepared_ops.push((export_key, new_id, None, false, profile));
                }
                ImportProfileOp::Overwrite {
                    export_key,
                    existing_id,
                    expected_cache_identity,
                    keep_existing_secret,
                    mut profile,
                } => {
                    if !seen_overwrite_ids.insert(existing_id.clone()) {
                        return Err(AppError::ConfigError(
                            "Multiple imported connections cannot overwrite the same existing connection."
                                .into(),
                        ));
                    }
                    let existing = self
                        .data
                        .profiles
                        .get(&existing_id)
                        .ok_or_else(|| {
                            AppError::ConfigError(
                                "Connections changed since preview. Reload the import preview and review again."
                                    .into(),
                            )
                        })?;
                    if existing.cache_identity() != expected_cache_identity {
                        return Err(AppError::ConfigError(
                            "Connections changed since preview. Reload the import preview and review again."
                                .into(),
                        ));
                    }
                    profile.name = validate_profile_name(&profile.name)?;
                    profile.public_urls.validate()?;
                    crate::s3::client::validate_profile_compat(&profile)?;
                    if let CredentialType::CustomEndpoint { endpoint_url, .. } =
                        &profile.credential_type
                    {
                        validate_endpoint_url_safe(endpoint_url)?;
                    }
                    if keep_existing_secret
                        && (!profile.needs_secret()
                            || existing.credentials_missing
                            || !credentials_match_for_secret_reuse(existing, &profile)
                            || !self.has_readable_secret(existing))
                    {
                        return Err(AppError::ConfigError(
                            "Existing credentials can no longer be kept for this overwrite. Reload the import preview and review again."
                                .into(),
                        ));
                    }
                    final_names.insert(existing_id.clone(), profile.name.clone());
                    prepared_ops.push((
                        export_key,
                        existing_id.clone(),
                        Some(existing.clone()),
                        keep_existing_secret,
                        profile,
                    ));
                }
            }
        }

        // Exact name uniqueness check across all existing + imported connections.
        let mut unique_names = std::collections::HashSet::with_capacity(final_names.len());
        for name in final_names.values() {
            if !unique_names.insert(name.as_str()) {
                return Err(AppError::ProfileExists(name.clone()));
            }
        }

        let previous = self.data.clone();
        let was_empty = self.data.active_profile_id.is_none();
        let mut first_created_id: Option<String> = None;
        let mut results = Vec::with_capacity(prepared_ops.len());

        for (export_key, target_id, existing_opt, keep_existing_secret, mut profile) in prepared_ops
        {
            let now = chrono::Utc::now();
            profile = profile.without_secrets();
            profile.id = target_id.clone();

            let overwritten = match existing_opt {
                None => {
                    profile.created_at = Some(now);
                    profile.updated_at = Some(now);
                    if profile.needs_secret() {
                        profile.credentials_missing = true;
                        profile.secret_ref = Some(Uuid::new_v4().to_string());
                    } else {
                        profile.credentials_missing = false;
                        profile.secret_ref = None;
                    }
                    if first_created_id.is_none() {
                        first_created_id = Some(target_id.clone());
                    }
                    false
                }
                Some(existing) => {
                    profile.created_at = existing.created_at;
                    profile.updated_at = Some(next_updated_at(existing.updated_at));
                    if profile.needs_secret() && keep_existing_secret {
                        profile.credentials_missing = false;
                        profile.secret_ref = existing.secret_ref.clone();
                    } else if profile.needs_secret() {
                        profile.credentials_missing = true;
                        profile.secret_ref = Some(Uuid::new_v4().to_string());
                        self.queue_secret_cleanup(&existing);
                    } else {
                        profile.credentials_missing = false;
                        profile.secret_ref = None;
                        self.queue_secret_cleanup(&existing);
                    }
                    true
                }
            };

            let cache_identity = profile.cache_identity();
            let credentials_missing = profile.credentials_missing;
            let profile_name = profile.name.clone();
            self.data.profiles.insert(target_id.clone(), profile);
            results.push(ImportedProfileResult {
                export_key,
                profile_id: target_id,
                profile_name,
                cache_identity,
                credentials_missing,
                overwritten,
            });
        }

        if was_empty {
            if let Some(first_id) = first_created_id {
                self.data.active_profile_id = Some(first_id);
            }
        }
        self.sync_default_flags();
        self.commit(previous)?;
        Ok(results)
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

    /// Get a profile and populate its secret from the keychain if applicable.
    /// When the authoritative stored profile is marked `credentials_missing`,
    /// hydration short-circuits and never falls back to the OS keychain.
    pub fn hydrate_profile(&self, mut profile: Profile) -> Profile {
        let stored = self.data.profiles.get(&profile.id).unwrap_or(&profile);
        if stored.credentials_missing {
            profile.credentials_missing = true;
            return profile.without_secrets();
        }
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
                    return Err(AppError::MissingCredentials(
                        "Enter a secret access key; the stored secret could not be read.".into(),
                    ));
                }
                self.keychain.store(
                    secret_key_of(profile),
                    &pack_secret(secret_access_key, profile.session_token.as_deref()),
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn queue_secret_cleanup(&mut self, profile: &Profile) {
        // Only skip cleanup when persisted metadata authoritatively records
        // that this secret_ref was never written to any secret store. Never
        // base cleanup on whether a read succeeds right now (locked keychains
        // would otherwise leak stale entries permanently).
        if profile.needs_secret() && !profile.credentials_missing {
            self.data
                .pending_secret_deletions
                .push(secret_key_of(profile).to_string());
        }
    }

    pub fn cleanup_pending_secrets(&mut self) {
        if self.data.pending_secret_deletions.is_empty() {
            return;
        }
        let active_refs: std::collections::HashSet<String> = self
            .data
            .profiles
            .values()
            .filter(|p| p.needs_secret() && !p.credentials_missing)
            .map(|p| secret_key_of(p).to_string())
            .collect();
        let before_len = self.data.pending_secret_deletions.len();
        self.data.pending_secret_deletions.retain(|key| {
            if active_refs.contains(key) {
                // Never delete a secret_ref still referenced by an active profile.
                return false;
            }
            if let Err(error) = self.keychain.delete(key) {
                log::error!("Secret cleanup pending; will retry on next startup: {error}");
                true
            } else {
                false
            }
        });
        if self.data.pending_secret_deletions.len() != before_len {
            if let Err(error) = self.save() {
                log::warn!("Could not persist secret cleanup progress: {error}");
            }
        }
    }

    /// Computes both [`SecretState`] and whether a non-empty secret can be read
    /// with a single keychain probe, avoiding redundant OS keychain lookups.
    pub(crate) fn secret_state_and_readable(
        &self,
        profile: &Profile,
    ) -> (super::SecretState, bool) {
        if !profile.needs_secret() {
            return (super::SecretState::NotNeeded, false);
        }
        let stored = self.data.profiles.get(&profile.id).unwrap_or(profile);
        if stored.credentials_missing
            || stored.access_key_id().is_none_or(|ak| ak.trim().is_empty())
        {
            return (super::SecretState::Missing, false);
        }
        match self.keychain.probe(secret_key_of(stored)) {
            super::keychain::SecretLookup::Saved(_) => (super::SecretState::Saved, true),
            super::keychain::SecretLookup::SessionOnly(_) => {
                (super::SecretState::SessionOnly, true)
            }
            #[cfg(target_os = "linux")]
            super::keychain::SecretLookup::LegacySessionOnly(_) => {
                (super::SecretState::SessionOnly, true)
            }
            super::keychain::SecretLookup::NotFound => (super::SecretState::Missing, false),
            super::keychain::SecretLookup::Unavailable(reason) => {
                log::warn!(
                    "Native keychain unavailable while checking state for '{}': {}",
                    secret_key_of(stored),
                    reason
                );
                (super::SecretState::Missing, false)
            }
        }
    }

    fn remove_secret(&self, profile: &Profile) {
        if profile.needs_secret() && !profile.credentials_missing {
            if let Err(error) = self.keychain.delete(secret_key_of(profile)) {
                log::error!("Profile secret cleanup failed: {error}");
            }
        }
    }

    /// Whether the profile's secret is saved, held for this run only, or has
    /// to be entered again (after a restart without a usable keychain, or
    /// after importing a sanitized configuration bundle).
    pub fn secret_state(&self, profile: &Profile) -> super::SecretState {
        if !profile.needs_secret() {
            return super::SecretState::NotNeeded;
        }
        let stored = self.data.profiles.get(&profile.id).unwrap_or(profile);
        if stored.credentials_missing {
            return super::SecretState::Missing;
        }
        if stored.access_key_id().is_none_or(|ak| ak.trim().is_empty()) {
            return super::SecretState::Missing;
        }
        self.keychain.state(secret_key_of(stored))
    }

    pub fn load_secret(&self, profile: &Profile) -> Result<Option<String>> {
        if !profile.needs_secret() {
            return Ok(None);
        }
        let stored = self.data.profiles.get(&profile.id).unwrap_or(profile);
        if stored.credentials_missing {
            return Ok(None);
        }
        Ok(self.keychain.get(secret_key_of(stored)).ok())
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
                credentials_missing: false,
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
    async fn update_rejects_reusing_secret_when_switching_type_endpoint_or_akid() {
        let config_dir = temp_config_dir("strict-secret-reuse");
        let mut manager = ProfileManager::new(config_dir, true).expect("manager should initialize");

        let manual = manager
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

        // Switching Manual -> CustomEndpoint without re-entering the secret must fail.
        let err = manager
            .update_profile(
                &manual.id,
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
            .expect_err("type change must not reuse old secret");
        assert!(matches!(err, crate::error::AppError::MissingCredentials(_)));

        // Changing AKID on the same credential type without re-entering the secret must fail.
        let err = manager
            .update_profile(
                &manual.id,
                Profile::new(
                    "Manual".to_string(),
                    CredentialType::Manual {
                        access_key_id: "different-ak".to_string(),
                        secret_access_key: String::new(),
                    },
                    Some("us-east-1".to_string()),
                ),
            )
            .await
            .expect_err("AKID change must not reuse old secret");
        assert!(matches!(err, crate::error::AppError::MissingCredentials(_)));

        let custom = manager
            .add_profile(Profile::new(
                "CustomBase".to_string(),
                CredentialType::CustomEndpoint {
                    endpoint_url: "https://a.example.com".to_string(),
                    access_key_id: "access".to_string(),
                    secret_access_key: "secret".to_string(),
                },
                Some("auto".to_string()),
            ))
            .await
            .expect("custom profile should be added");

        // Changing endpoint_url without re-entering the secret must fail.
        let err = manager
            .update_profile(
                &custom.id,
                Profile::new(
                    "CustomBase".to_string(),
                    CredentialType::CustomEndpoint {
                        endpoint_url: "https://b.example.com".to_string(),
                        access_key_id: "access".to_string(),
                        secret_access_key: String::new(),
                    },
                    Some("auto".to_string()),
                ),
            )
            .await
            .expect_err("endpoint change must not reuse old secret");
        assert!(matches!(err, crate::error::AppError::MissingCredentials(_)));

        // Switching CustomEndpoint -> Manual without re-entering the secret must fail.
        let err = manager
            .update_profile(
                &custom.id,
                Profile::new(
                    "ManualFromCustom".to_string(),
                    CredentialType::Manual {
                        access_key_id: "access".to_string(),
                        secret_access_key: String::new(),
                    },
                    Some("us-east-1".to_string()),
                ),
            )
            .await
            .expect_err("type change must not reuse old secret");
        assert!(matches!(err, crate::error::AppError::MissingCredentials(_)));

        // Metadata-only edit (same endpoint, same AKID, normalized trailing slash) keeps secret.
        let updated = manager
            .update_profile(
                &custom.id,
                Profile::new(
                    "CustomRenamed".to_string(),
                    CredentialType::CustomEndpoint {
                        endpoint_url: "https://A.EXAMPLE.COM:443/".to_string(),
                        access_key_id: "access".to_string(),
                        secret_access_key: String::new(),
                    },
                    Some("us-west-2".to_string()),
                ),
            )
            .await
            .expect("metadata-only edit should keep stored secret");
        match updated.credential_type {
            CredentialType::CustomEndpoint {
                secret_access_key, ..
            } => assert_eq!(secret_access_key, "secret"),
            _ => panic!("expected custom endpoint credentials"),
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

    #[tokio::test]
    async fn credentials_missing_short_circuits_keychain_allows_metadata_edits_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = ProfileManager::new(dir.path().to_path_buf(), true).unwrap();

        // Import a sanitized profile with omitted AKID (Missing state).
        let imported = manager
            .apply_import_batch(vec![super::ImportProfileOp::Create {
                export_key: "p1".into(),
                profile: Profile::new(
                    "Imported MinIO".into(),
                    CredentialType::CustomEndpoint {
                        endpoint_url: "http://127.0.0.1:9000".into(),
                        access_key_id: String::new(),
                        secret_access_key: String::new(),
                    },
                    Some("us-east-1".into()),
                ),
            }])
            .unwrap();
        let id = imported[0].profile_id.clone();
        assert!(imported[0].credentials_missing);

        // Even if a rogue entry exists under the profile's id or secret_ref,
        // credentials_missing MUST short-circuit load_secret & hydrate_profile.
        let stored = manager.get_stored_profile(&id).unwrap();
        manager.keychain.store(&id, "rogue-legacy-secret").unwrap();
        if let Some(ref sref) = stored.secret_ref {
            manager.keychain.store(sref, "rogue-ref-secret").unwrap();
        }
        assert_eq!(
            manager.secret_state(&stored),
            crate::credentials::SecretState::Missing
        );
        assert!(manager.load_secret(&stored).unwrap().is_none());
        let fetched = manager.get_profile(&id).await.unwrap();
        assert!(fetched.credentials_missing);
        assert!(super::ensure_profile_credentials_ready(&fetched).is_err());

        // Test draft path: omitting secret fails, while newly entered AKID+Secret succeeds!
        assert!(matches!(
            manager.resolve_profile_for_test(fetched.clone()),
            Err(crate::error::AppError::MissingCredentials(_))
        ));
        let mut fresh_test = fetched.clone();
        fresh_test.credential_type = CredentialType::CustomEndpoint {
            endpoint_url: "http://127.0.0.1:9000".into(),
            access_key_id: "new-user".into(),
            secret_access_key: "new-pass".into(),
        };
        let resolved = manager.resolve_profile_for_test(fresh_test).unwrap();
        assert!(!resolved.credentials_missing);
        assert!(super::ensure_profile_credentials_ready(&resolved).is_ok());

        // Metadata-only edit (even with empty AKID) succeeds and stays Missing.
        let mut renamed = fetched.clone();
        renamed.name = "Renamed Missing".into();
        let after_meta = manager.update_profile(&id, renamed).await.unwrap();
        assert_eq!(after_meta.name, "Renamed Missing");
        assert!(after_meta.credentials_missing);
        assert_eq!(
            manager.secret_state(&after_meta),
            crate::credentials::SecretState::Missing
        );

        // Entering secret without AKID is rejected.
        let mut secret_only = after_meta.clone();
        secret_only.credential_type = CredentialType::CustomEndpoint {
            endpoint_url: "http://127.0.0.1:9000".into(),
            access_key_id: String::new(),
            secret_access_key: "only-secret".into(),
        };
        assert!(matches!(
            manager.update_profile(&id, secret_only).await,
            Err(crate::error::AppError::MissingCredentials(_))
        ));

        // Entering BOTH AKID and secret recovers the connection cleanly.
        let mut recovered = after_meta.clone();
        recovered.credential_type = CredentialType::CustomEndpoint {
            endpoint_url: "http://127.0.0.1:9000".into(),
            access_key_id: "real-user".into(),
            secret_access_key: "real-secret".into(),
        };
        let saved = manager.update_profile(&id, recovered).await.unwrap();
        assert!(!saved.credentials_missing);
        assert_eq!(
            manager.secret_state(&saved),
            crate::credentials::SecretState::SessionOnly
        );
        assert!(super::ensure_profile_credentials_ready(&saved).is_ok());
    }

    #[test]
    fn endpoint_validation_rejects_control_chars_and_normalizes_uppercase_scheme() {
        assert!(super::validate_endpoint_url_safe("https://example.com\r\n").is_ok());
        assert!(super::validate_endpoint_url_safe("https://exa\rmple.com").is_err());
        assert!(super::validate_endpoint_url_safe("https://exa\nmple.com").is_err());
        assert!(super::validate_endpoint_url_safe("https://exa\tmple.com").is_err());
        assert_eq!(
            crate::s3::client::normalize_endpoint_url("HTTPS://S3.Example.com"),
            "https://S3.Example.com"
        );
        assert_eq!(
            crate::s3::client::normalize_endpoint_url("HTTP://127.0.0.1:9000"),
            "http://127.0.0.1:9000"
        );
    }
}
