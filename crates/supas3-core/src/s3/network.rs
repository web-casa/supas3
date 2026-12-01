// SPDX-License-Identifier: AGPL-3.0-or-later
//! S3 transport network and TLS configuration (HTTP/HTTPS proxy + additive
//! custom CA root certificates).
//!
//! Security invariants:
//! - Strictly scoped to S3 / AWS SDK clients (`aws_config::defaults`). Never
//!   shared with `transfer::web` (public URL import), which maintains its own
//!   SSRF-hardened `reqwest::ClientBuilder::no_proxy()` + public-IP boundary.
//! - Never disables TLS certificate verification; custom CA PEMs are strictly
//!   additive on top of platform native root certificates.
//! - `aws-smithy-http-client` panics via `.expect(...)` if invalid PEM/DER
//!   bytes reach `TlsContext::rustls_root_certs()`. Every custom CA path MUST
//!   pass through [`load_and_validate_ca_pems`] into the opaque
//!   [`ValidatedCaBundle`] newtype, which reads each file once into bounded
//!   memory, validates every PEM block and `rustls::RootCertStore::add`, and
//!   never performs a second disk read (zero TOCTOU).
//! - Proxy credentials are never stored in `network.json` or `ConfigBundle`;
//!   proxy passwords live exclusively in `KeychainStorage` under a
//!   `config_dir`-scoped key.

use crate::credentials::{write_private_file, KeychainStorage, SecretState};
use crate::error::{AppError, Result};
use crate::fsutil::read_bounded_file;
use aws_sdk_s3::config::SharedHttpClient;
use aws_smithy_http_client::pool::{self, ConnectionPool};
use aws_smithy_http_client::proxy::ProxyConfig;
use aws_smithy_http_client::tls::{self, TlsContext, TrustStore};
use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

/// Persisted file inside the application data directory.
pub const NETWORK_SETTINGS_FILE: &str = "network.json";
/// Maximum size of `network.json`.
const MAX_NETWORK_SETTINGS_BYTES: usize = 256 * 1024;
/// Maximum byte length of a single proxy URL.
const MAX_PROXY_URL_BYTES: usize = 2048;
/// Maximum byte length of proxy username.
const MAX_PROXY_USERNAME_BYTES: usize = 256;
/// Maximum byte length of `no_proxy` rules.
const MAX_NO_PROXY_BYTES: usize = 4096;
/// Maximum comma-separated entries in `no_proxy`.
const MAX_NO_PROXY_ENTRIES: usize = 64;
/// Maximum number of custom CA PEM files allowed.
pub const MAX_CA_FILES: usize = 16;
/// Maximum size of a single custom CA PEM file (2 MiB).
pub const MAX_CA_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum total parsed X.509 certificates across all custom CA files.
pub const MAX_CA_CERTIFICATES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    /// Direct connection (default, matching pre-Phase-6 behavior so upgrading
    /// never silently routes traffic through unexpected environment variables).
    #[default]
    Direct,
    /// Read `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` from the
    /// process environment.
    SystemEnv,
    /// Explicit HTTP or HTTPS proxy server (SOCKS5 is not supported).
    Manual,
}

/// Persisted S3 network settings stored in `<data_dir>/network.json`.
///
/// Proxy passwords are never stored here and `SecretState` is always derived
/// live from `KeychainStorage`.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkSettings {
    pub proxy_mode: ProxyMode,
    /// Explicit proxy URL (`http://host[:port]` or `https://host[:port]`).
    /// Embedded credentials (`userinfo`), queries, and fragments are rejected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// Optional Basic authentication username for `ProxyMode::Manual`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_username: Option<String>,
    /// Comma-separated bypass rules for `ProxyMode::Manual`
    /// (e.g. `localhost,127.0.0.1,*.internal`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_proxy: Option<String>,
    /// File paths of additional trusted CA PEM bundles (additive on top of
    /// platform native roots).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub custom_ca_paths: Vec<String>,
}

impl fmt::Debug for NetworkSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_proxy = self.proxy_url.as_deref().map(redact_proxy_url_for_debug);
        f.debug_struct("NetworkSettings")
            .field("proxy_mode", &self.proxy_mode)
            .field("proxy_url", &redacted_proxy)
            .field(
                "proxy_username",
                &self.proxy_username.as_ref().map(|_| "[redacted]"),
            )
            .field("no_proxy", &self.no_proxy)
            .field("custom_ca_count", &self.custom_ca_paths.len())
            .finish()
    }
}

fn redact_proxy_url_for_debug(raw: &str) -> String {
    match url::Url::parse(raw.trim()) {
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or("<missing-host>");
            match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            }
        }
        Err(_) => "<invalid-proxy-url>".to_string(),
    }
}

/// Validates and normalizes an explicit HTTP/HTTPS proxy URL.
/// Rejects embedded credentials, queries, fragments, control characters, and
/// unsupported schemes (including `socks5://`).
pub fn validate_proxy_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::ConfigError("Enter a proxy URL.".into()));
    }
    if trimmed.len() > MAX_PROXY_URL_BYTES || trimmed.chars().any(char::is_control) {
        return Err(AppError::ConfigError(
            "Proxy URL contains invalid characters or exceeds the maximum length.".into(),
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        AppError::ConfigError(
            "Proxy URL must be a valid http:// or https:// URL (for example http://proxy.corp:8080)."
                .into(),
        )
    })?;
    match parsed.scheme() {
        "http" | "https" => {}
        scheme if scheme.starts_with("socks") => {
            return Err(AppError::ConfigError(
                "SOCKS proxies are not supported for S3 connections. Use an http:// or https:// proxy URL."
                    .into(),
            ));
        }
        _ => {
            return Err(AppError::ConfigError(
                "Proxy URL must use the http:// or https:// scheme.".into(),
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::ConfigError(
            "Proxy URL cannot contain embedded credentials. Enter the proxy username and password in the dedicated fields."
                .into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(AppError::ConfigError(
            "Proxy URL cannot contain a query string or fragment.".into(),
        ));
    }
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err(AppError::ConfigError(
            "Proxy URL must include a host name.".into(),
        ));
    };
    if !matches!(parsed.path(), "" | "/") {
        return Err(AppError::ConfigError(
            "Proxy URL cannot include a path (use only scheme://host[:port]).".into(),
        ));
    }
    let mut normalized = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        normalized.push_str(&format!(":{port}"));
    }
    Ok(normalized)
}

impl NetworkSettings {
    /// Validates and normalizes all fields without performing disk I/O.
    pub fn validated(&self) -> Result<Self> {
        let proxy_url = match self
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(url) => Some(validate_proxy_url(url)?),
            None => None,
        };
        if self.proxy_mode == ProxyMode::Manual && proxy_url.is_none() {
            return Err(AppError::ConfigError(
                "Manual proxy mode requires an http:// or https:// proxy URL.".into(),
            ));
        }

        let proxy_username = match self
            .proxy_username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(user) => {
                if user.len() > MAX_PROXY_USERNAME_BYTES || user.chars().any(char::is_control) {
                    return Err(AppError::ConfigError(
                        "Proxy username contains invalid characters or exceeds 256 bytes.".into(),
                    ));
                }
                Some(user.to_string())
            }
            None => None,
        };

        let no_proxy = match self
            .no_proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(rules) => {
                if rules.len() > MAX_NO_PROXY_BYTES || rules.chars().any(char::is_control) {
                    return Err(AppError::ConfigError(
                        "NO_PROXY rules contain invalid characters or exceed 4 KiB.".into(),
                    ));
                }
                let entries: Vec<&str> = rules
                    .split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .collect();
                if entries.len() > MAX_NO_PROXY_ENTRIES {
                    return Err(AppError::ConfigError(format!(
                        "NO_PROXY supports at most {MAX_NO_PROXY_ENTRIES} comma-separated entries."
                    )));
                }
                if entries.is_empty() {
                    None
                } else {
                    Some(entries.join(","))
                }
            }
            None => None,
        };

        let mut custom_ca_paths = Vec::new();
        let mut seen = HashSet::new();
        for raw in &self.custom_ca_paths {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.chars().any(char::is_control) {
                return Err(AppError::ConfigError(
                    "Custom CA file path contains invalid control characters.".into(),
                ));
            }
            if seen.insert(trimmed.to_string()) {
                custom_ca_paths.push(trimmed.to_string());
            }
        }
        if custom_ca_paths.len() > MAX_CA_FILES {
            return Err(AppError::ConfigError(format!(
                "At most {MAX_CA_FILES} custom CA certificate files are supported."
            )));
        }

        Ok(Self {
            proxy_mode: self.proxy_mode,
            proxy_url,
            proxy_username,
            no_proxy,
            custom_ca_paths,
        })
    }

    /// Whether explicit Manual proxy credentials are active for this config.
    pub fn uses_manual_proxy_auth(&self) -> bool {
        self.proxy_mode == ProxyMode::Manual
            && self.proxy_url.is_some()
            && self.proxy_username.is_some()
    }

    /// Whether these settings require a custom `SharedHttpClient` instead of
    /// the SDK's default direct transport.
    pub fn needs_custom_http_client(&self) -> bool {
        self.proxy_mode != ProxyMode::Direct || !self.custom_ca_paths.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaFileDigest {
    path: PathBuf,
    len: u64,
    sha256: [u8; 32],
}

/// Opaque, pre-validated custom CA PEM bundle.
///
/// Guaranteed to contain only PEM bytes whose X.509 certificates were already
/// parsed by `rustls-pki-types` and accepted by `rustls::RootCertStore::add`,
/// ensuring `aws-smithy-http-client`'s internal `.expect(...)` cannot panic.
#[derive(Clone, Default)]
pub struct ValidatedCaBundle {
    pem_blobs: Vec<Vec<u8>>,
    digests: Vec<CaFileDigest>,
    certificate_count: usize,
}

impl fmt::Debug for ValidatedCaBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedCaBundle")
            .field("file_count", &self.pem_blobs.len())
            .field("certificate_count", &self.certificate_count)
            .finish()
    }
}

impl ValidatedCaBundle {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn certificate_count(&self) -> usize {
        self.certificate_count
    }

    pub fn is_empty(&self) -> bool {
        self.pem_blobs.is_empty()
    }

    /// Builds a `TlsContext` from the already-validated in-memory PEM bytes
    /// (zero second disk read). Platform native roots always remain enabled.
    fn build_tls_context(&self) -> Result<TlsContext> {
        let mut trust_store = TrustStore::default().with_native_roots(true);
        for blob in &self.pem_blobs {
            trust_store.add_pem_certificate(blob.clone());
        }
        TlsContext::builder()
            .with_trust_store(trust_store)
            .build()
            .map_err(|err| AppError::ConfigError(format!("Failed to build TLS context: {err}")))
    }

    /// Checks whether any configured CA file on disk changed since this bundle
    /// was loaded (for detecting enterprise PKI CA rotation).
    pub fn disk_changed(&self) -> Result<bool> {
        for digest in &self.digests {
            let bytes = read_bounded_file(&digest.path, MAX_CA_FILE_BYTES).map_err(|err| {
                AppError::ConfigError(format!(
                    "Custom CA certificate file '{}' could not be read (check that the disk or synced folder is available): {err}",
                    digest.path.display()
                ))
            })?;
            let current_hash: [u8; 32] = Sha256::digest(&bytes).into();
            if bytes.len() as u64 != digest.len || current_hash != digest.sha256 {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Reads and strictly pre-validates custom CA PEM files into a
/// [`ValidatedCaBundle`]. Fails closed if any path is missing, non-regular,
/// oversized, malformed PEM, or contains unparseable X.509 certificates.
pub fn load_and_validate_ca_pems(paths: &[String]) -> Result<ValidatedCaBundle> {
    if paths.len() > MAX_CA_FILES {
        return Err(AppError::ConfigError(format!(
            "At most {MAX_CA_FILES} custom CA certificate files are supported."
        )));
    }
    let mut pem_blobs = Vec::with_capacity(paths.len());
    let mut digests = Vec::with_capacity(paths.len());
    let mut total_certs = 0usize;
    let mut verification_store = rustls::RootCertStore::empty();

    for raw in paths {
        let path = PathBuf::from(raw.trim());
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                log::warn!(
                    "Custom CA certificate path '{}' is a symbolic link; validating its target content once in memory.",
                    path.display()
                );
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(AppError::ConfigError(format!(
                    "Custom CA certificate file not found: '{}'. Verify the file path or remove it in Network & TLS settings.",
                    path.display()
                )));
            }
            Err(err) => {
                return Err(AppError::ConfigError(format!(
                    "Cannot inspect custom CA certificate file '{}': {err}",
                    path.display()
                )));
            }
        }

        let bytes = read_bounded_file(&path, MAX_CA_FILE_BYTES).map_err(|err| {
            AppError::ConfigError(format!(
                "Cannot read custom CA certificate file '{}': {err}",
                path.display()
            ))
        })?;
        let parsed = validate_pem_bytes_into_store(&bytes, &mut verification_store, &path)?;
        total_certs = total_certs.saturating_add(parsed);
        if total_certs > MAX_CA_CERTIFICATES {
            return Err(AppError::ConfigError(format!(
                "Custom CA bundles contain more than the maximum of {MAX_CA_CERTIFICATES} certificates."
            )));
        }
        let sha256: [u8; 32] = Sha256::digest(&bytes).into();
        digests.push(CaFileDigest {
            path,
            len: bytes.len() as u64,
            sha256,
        });
        pem_blobs.push(bytes);
    }

    Ok(ValidatedCaBundle {
        pem_blobs,
        digests,
        certificate_count: total_certs,
    })
}

fn validate_pem_bytes_into_store(
    bytes: &[u8],
    store: &mut rustls::RootCertStore,
    path: &Path,
) -> Result<usize> {
    let mut count = 0usize;
    for item in CertificateDer::pem_slice_iter(bytes) {
        let cert = item.map_err(|err| {
            AppError::ConfigError(format!(
                "Custom CA file '{}' contains invalid PEM data: {err}",
                path.display()
            ))
        })?;
        store.add(cert).map_err(|err| {
            AppError::ConfigError(format!(
                "Custom CA file '{}' contains an unparseable or unsupported X.509 certificate: {err}",
                path.display()
            ))
        })?;
        count += 1;
    }
    if count == 0 {
        return Err(AppError::ConfigError(format!(
            "Custom CA file '{}' does not contain any PEM-encoded X.509 certificates (BEGIN CERTIFICATE).",
            path.display()
        )));
    }
    Ok(count)
}

#[derive(Clone)]
enum TransportState {
    Default,
    Custom(SharedHttpClient),
    Invalid(String),
}

/// Active immutable S3 network/TLS runtime snapshot held by [`crate::s3::S3ClientManager`].
pub struct NetworkRuntime {
    revision: u64,
    settings: NetworkSettings,
    ca_bundle: ValidatedCaBundle,
    transport: TransportState,
}

impl fmt::Debug for NetworkRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkRuntime")
            .field("revision", &self.revision)
            .field("settings", &self.settings)
            .field("ca_bundle", &self.ca_bundle)
            .field(
                "transport",
                &match &self.transport {
                    TransportState::Default => "Default",
                    TransportState::Custom(_) => "Custom",
                    TransportState::Invalid(_) => "Invalid",
                },
            )
            .finish()
    }
}

impl Default for NetworkRuntime {
    fn default() -> Self {
        Self {
            revision: 0,
            settings: NetworkSettings::default(),
            ca_bundle: ValidatedCaBundle::empty(),
            transport: TransportState::Default,
        }
    }
}

impl NetworkRuntime {
    /// Builds a validated transport runtime from `settings`, an already-loaded
    /// [`ValidatedCaBundle`], and an optional proxy password (for Manual mode).
    pub fn build(
        settings: NetworkSettings,
        ca_bundle: ValidatedCaBundle,
        proxy_password: Option<&str>,
        revision: u64,
    ) -> Result<Self> {
        let settings = settings.validated()?;
        if !settings.needs_custom_http_client() {
            return Ok(Self {
                revision,
                settings,
                ca_bundle,
                transport: TransportState::Default,
            });
        }

        let proxy_config = match settings.proxy_mode {
            ProxyMode::Direct => ProxyConfig::disabled(),
            ProxyMode::SystemEnv => ProxyConfig::from_env(),
            ProxyMode::Manual => {
                let url = settings.proxy_url.as_deref().ok_or_else(|| {
                    AppError::ConfigError(
                        "Manual proxy mode requires an http:// or https:// proxy URL.".into(),
                    )
                })?;
                let mut cfg = ProxyConfig::all(url).map_err(|err| {
                    AppError::ConfigError(format!("Invalid proxy URL configuration: {err}"))
                })?;
                if let (Some(username), Some(password)) = (
                    settings.proxy_username.as_deref(),
                    proxy_password.filter(|p| !p.is_empty()),
                ) {
                    cfg = cfg.with_basic_auth(username, password);
                }
                if let Some(no_proxy) = settings.no_proxy.as_deref() {
                    cfg = cfg.no_proxy(no_proxy);
                }
                cfg
            }
        };

        let tls_context = ca_bundle.build_tls_context()?;
        let pool = ConnectionPool::builder()
            .proxy_config(proxy_config)
            .tls_provider(tls::Provider::Rustls(
                tls::rustls_provider::CryptoMode::AwsLc,
            ))
            .tls_context(tls_context)
            .build_https()
            .map_err(|err| {
                AppError::ConfigError(format!("Failed to initialize S3 HTTP/TLS client: {err}"))
            })?;
        let client = pool::Client::new(&pool).map_err(|err| {
            AppError::ConfigError(format!("Failed to bind S3 HTTP connection pool: {err}"))
        })?;
        Ok(Self {
            revision,
            settings,
            ca_bundle,
            transport: TransportState::Custom(SharedHttpClient::new(client)),
        })
    }

    /// Creates a fail-closed runtime when startup loading of persisted network
    /// or CA settings failed (e.g., an external CA file was removed), keeping
    /// the app launchable so the user can fix it in Settings while refusing
    /// insecure silent fallback for S3 requests.
    pub fn invalid(settings: NetworkSettings, reason: String, revision: u64) -> Self {
        Self {
            revision,
            settings,
            ca_bundle: ValidatedCaBundle::empty(),
            transport: TransportState::Invalid(reason),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn settings(&self) -> &NetworkSettings {
        &self.settings
    }

    pub fn ca_bundle(&self) -> &ValidatedCaBundle {
        &self.ca_bundle
    }

    pub fn load_warning(&self) -> Option<&str> {
        match &self.transport {
            TransportState::Invalid(reason) => Some(reason.as_str()),
            _ => None,
        }
    }

    /// Returns the `SharedHttpClient` to inject into `aws_config::defaults`, or
    /// `Ok(None)` when default direct transport should be used. Fails closed if
    /// the persisted network/CA configuration is currently invalid.
    pub fn http_client(&self) -> Result<Option<SharedHttpClient>> {
        match &self.transport {
            TransportState::Default => Ok(None),
            TransportState::Custom(client) => Ok(Some(client.clone())),
            TransportState::Invalid(reason) => Err(AppError::ConfigError(format!(
                "S3 network/TLS configuration is invalid: {reason}"
            ))),
        }
    }
}

/// Snapshot returned to the UI Settings dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSettingsSnapshot {
    pub settings: NetworkSettings,
    pub password_state: SecretState,
    pub ca_certificate_count: usize,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_warning: Option<String>,
}

/// Derives a stable `config_dir`-scoped keychain key for the S3 proxy password
/// so portable and multi-directory instances never overwrite each other.
pub fn proxy_password_key(data_dir: &Path) -> String {
    let canonical = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("network-proxy-password-{hex}")
}

/// Reads `<data_dir>/network.json`, returning defaults when absent.
pub fn load_network_settings_file(data_dir: &Path) -> Result<NetworkSettings> {
    let path = data_dir.join(NETWORK_SETTINGS_FILE);
    if !path.exists() {
        return Ok(NetworkSettings::default());
    }
    let bytes = read_bounded_file(&path, MAX_NETWORK_SETTINGS_BYTES).map_err(|err| {
        AppError::ConfigError(format!("Could not read {}: {err}", path.display()))
    })?;
    let raw: NetworkSettings = serde_json::from_slice(&bytes).map_err(|err| {
        AppError::ConfigError(format!("Could not parse {}: {err}", path.display()))
    })?;
    raw.validated()
}

/// Atomically writes `<data_dir>/network.json` with private file permissions.
pub fn save_network_settings_file(data_dir: &Path, settings: &NetworkSettings) -> Result<()> {
    let validated = settings.validated()?;
    let json = serde_json::to_string_pretty(&validated)?;
    write_private_file(&data_dir.join(NETWORK_SETTINGS_FILE), json.as_bytes())
}

/// Loads persisted network settings and builds the initial [`NetworkRuntime`]
/// at startup. Startup errors degrade to a fail-closed [`NetworkRuntime::invalid`]
/// rather than aborting app launch.
pub fn load_startup_network_runtime(data_dir: &Path, keychain: &KeychainStorage) -> NetworkRuntime {
    let settings = match load_network_settings_file(data_dir) {
        Ok(settings) => settings,
        Err(err) => {
            log::error!("Failed to load saved network settings: {err}");
            return NetworkRuntime::invalid(NetworkSettings::default(), err.to_string(), 1);
        }
    };
    let ca_bundle = match load_and_validate_ca_pems(&settings.custom_ca_paths) {
        Ok(bundle) => bundle,
        Err(err) => {
            log::error!("Failed to load saved custom CA certificates: {err}");
            return NetworkRuntime::invalid(settings, err.to_string(), 1);
        }
    };
    let proxy_password = if settings.uses_manual_proxy_auth() {
        let key = proxy_password_key(data_dir);
        match keychain.get(&key) {
            Ok(secret) => Some(secret),
            Err(err) => {
                log::warn!("Proxy password unavailable at startup ({err}); continuing without proxy basic auth until re-entered.");
                None
            }
        }
    } else {
        None
    };
    match NetworkRuntime::build(settings.clone(), ca_bundle, proxy_password.as_deref(), 1) {
        Ok(runtime) => runtime,
        Err(err) => {
            log::error!("Failed to build S3 network runtime at startup: {err}");
            NetworkRuntime::invalid(settings, err.to_string(), 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_url_validation_rejects_userinfo_socks_query_and_path() {
        assert_eq!(
            validate_proxy_url("http://proxy.internal:8080/").unwrap(),
            "http://proxy.internal:8080"
        );
        assert_eq!(
            validate_proxy_url("https://proxy.corp.example:8443").unwrap(),
            "https://proxy.corp.example:8443"
        );
        assert!(validate_proxy_url("http://user:pass@proxy.internal:8080").is_err());
        assert!(validate_proxy_url("socks5://127.0.0.1:1080").is_err());
        assert!(validate_proxy_url("http://proxy.internal:8080?foo=1").is_err());
        assert!(validate_proxy_url("http://proxy.internal:8080#frag").is_err());
        assert!(validate_proxy_url("http://proxy.internal:8080/subpath").is_err());
        assert!(validate_proxy_url("ftp://proxy.internal:21").is_err());
    }

    #[test]
    fn network_settings_debug_redacts_username_and_does_not_leak_secrets() {
        let settings = NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some("http://proxy.example:8080".into()),
            proxy_username: Some("corp-alice".into()),
            no_proxy: Some("localhost,127.0.0.1".into()),
            custom_ca_paths: vec!["/etc/ssl/corp-ca.pem".into()],
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("corp-alice"));
        assert!(debug.contains("[redacted]"));
        assert!(debug.contains("http://proxy.example:8080"));
    }

    #[test]
    fn ca_pem_validation_fails_closed_without_panicking_on_malformed_empty_or_missing() {
        let dir = tempfile::tempdir().unwrap();

        // Missing file -> ConfigError (fail closed)
        let missing = dir.path().join("does-not-exist.pem");
        assert!(load_and_validate_ca_pems(&[missing.display().to_string()]).is_err());

        // Empty file -> ConfigError
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, b"").unwrap();
        assert!(load_and_validate_ca_pems(&[empty.display().to_string()]).is_err());

        // Garbage text -> ConfigError
        let garbage = dir.path().join("garbage.pem");
        std::fs::write(&garbage, b"not a pem certificate").unwrap();
        assert!(load_and_validate_ca_pems(&[garbage.display().to_string()]).is_err());

        // Malformed DER inside BEGIN CERTIFICATE -> ConfigError (must NOT panic!)
        let bad_der = dir.path().join("bad-der.pem");
        std::fs::write(
            &bad_der,
            b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        assert!(load_and_validate_ca_pems(&[bad_der.display().to_string()]).is_err());
    }

    #[test]
    fn proxy_password_key_is_scoped_per_config_dir() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let key_a1 = proxy_password_key(a.path());
        let key_a2 = proxy_password_key(a.path());
        let key_b = proxy_password_key(b.path());
        assert_eq!(key_a1, key_a2);
        assert_ne!(key_a1, key_b);
        assert!(key_a1.starts_with("network-proxy-password-"));
    }

    #[test]
    fn invalid_startup_runtime_fails_closed_on_http_client() {
        let runtime = NetworkRuntime::invalid(
            NetworkSettings {
                custom_ca_paths: vec!["/missing/ca.pem".into()],
                ..Default::default()
            },
            "missing file".into(),
            1,
        );
        assert!(runtime.http_client().is_err());
        assert!(runtime.load_warning().is_some());
    }
}
