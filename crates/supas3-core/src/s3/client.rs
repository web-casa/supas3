use crate::credentials::{Addressing, CredentialType, Profile};
use crate::error::{AppError, Result};
use aws_config::Region;
use aws_sdk_s3::config::{RequestChecksumCalculation, ResponseChecksumValidation};
use aws_sdk_s3::Client;
use serde::{Deserialize, Serialize};

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

type SortedFolderCacheKey = (String, String, String, String, String);

const MAX_SORTED_CACHE_ENTRIES: usize = 32;
const MAX_SORTED_CACHE_ITEMS: usize = 100_000;

/// Normalize an endpoint URL to ensure it has a scheme.
/// Many S3-compatible providers (Linode, DigitalOcean, etc.) may be configured
/// without a scheme, causing the AWS SDK to fail with "dispatch failure".
pub(crate) fn normalize_endpoint_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("http://").or_else(|| {
        trimmed
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("http://"))
            .and_then(|_| trimmed.get(7..))
    }) {
        format!("http://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("https://").or_else(|| {
        trimmed
            .get(..8)
            .filter(|p| p.eq_ignore_ascii_case("https://"))
            .and_then(|_| trimmed.get(8..))
    }) {
        format!("https://{rest}")
    } else {
        format!("https://{trimmed}")
    }
}

/// Whether the environment or shared configuration points S3 at a custom
/// endpoint, through the global setting or the S3-specific one
/// (`AWS_ENDPOINT_URL_S3`, or `endpoint_url` in a profile's `s3` service
/// section). Mirrors how the SDK resolves the endpoint it will use.
fn has_configured_endpoint(sdk_config: &aws_config::SdkConfig) -> bool {
    let service_endpoint = sdk_config.service_config().and_then(|config| {
        let key = aws_types::service_config::ServiceConfigKey::builder()
            .service_id("S3")
            .env("AWS_ENDPOINT_URL")
            .profile("endpoint_url")
            .build()
            .ok()?;
        config.load_config(key)
    });
    sdk_config.endpoint_url().is_some() || service_endpoint.is_some()
}

/// The write guard of a client sent to a custom endpoint. An endpoint set
/// in the environment or the AWS configuration rather than in the
/// connection belongs to a service nothing is known about, and may change
/// after the connection was made: its conditional headers are not trusted,
/// and every write is checked first.
fn write_guard(profile: &Profile) -> crate::credentials::WriteGuard {
    match profile.credential_type {
        CredentialType::CustomEndpoint { .. } => profile.compat.write_guard,
        _ => crate::credentials::WriteGuard::CheckFirst,
    }
}

/// Validates compatibility invariants for a profile before saving or building
/// an S3 client.
pub fn validate_profile_compat(profile: &Profile) -> Result<()> {
    crate::credentials::normalize_default_prefix(profile.compat.default_prefix.as_deref())
        .map_err(AppError::ConfigError)?;
    if profile.compat.addressing != Addressing::BucketDomain {
        return Ok(());
    }
    let endpoint_url = match &profile.credential_type {
        CredentialType::CustomEndpoint { endpoint_url, .. } => Some(endpoint_url.as_str()),
        _ => {
            return Err(AppError::ConfigError(
                "Bucket-bound custom domain is only supported for custom-endpoint connections."
                    .into(),
            ))
        }
    };
    profile
        .compat
        .validate_for_endpoint(endpoint_url)
        .map_err(AppError::ConfigError)
}

/// Ensures `bucket` is permitted for `profile`. For [`Addressing::BucketDomain`],
/// only the configured bound bucket is allowed; all other buckets are refused.
pub fn ensure_bucket_allowed(profile: &Profile, bucket: &str) -> Result<()> {
    if profile.compat.addressing != Addressing::BucketDomain {
        return Ok(());
    }
    let bound = profile.compat.bound_bucket().ok_or_else(|| {
        AppError::ConfigError(
            "Bucket-bound custom domain requires a configured bucket name.".into(),
        )
    })?;
    if bucket != bound {
        return Err(AppError::ConfigError(format!(
            "This connection is bound to bucket '{bound}' via a custom domain and cannot access bucket '{bucket}'."
        )));
    }
    Ok(())
}

fn build_s3_config(sdk_config: &aws_config::SdkConfig, profile: &Profile) -> aws_sdk_s3::Config {
    let mut builder = aws_sdk_s3::config::Builder::from(sdk_config);

    if let CredentialType::CustomEndpoint { endpoint_url, .. } = &profile.credential_type {
        let normalized = if profile.compat.addressing == Addressing::BucketDomain {
            crate::credentials::compat::validate_bucket_domain_endpoint(endpoint_url)
                .unwrap_or_else(|_| normalize_endpoint_url(endpoint_url))
        } else {
            normalize_endpoint_url(endpoint_url)
        };
        builder = builder.endpoint_url(normalized);
    }

    // A global endpoint_url loaded from an environment variable or shared
    // profile is a custom S3 endpoint just as much as one entered in the UI.
    // Path-style addressing is required by common providers such as MinIO
    // unless they have explicitly configured wildcard bucket DNS; providers
    // that refuse it (OSS, COS, OBS) select virtual-hosted addressing.
    // BucketDomain uses path-style serialization internally and strips the
    // exact leading `/{bucket}` segment before signing.
    if matches!(
        profile.credential_type,
        CredentialType::CustomEndpoint { .. }
    ) || has_configured_endpoint(sdk_config)
    {
        builder = builder
            .force_path_style(matches!(
                profile.compat.addressing,
                Addressing::Path | Addressing::BucketDomain
            ))
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            // Marks the client as a custom endpoint and adapts conditional
            // write headers to what the service accepts.
            .interceptor(super::guard::WriteGuardInterceptor::new(write_guard(
                profile,
            )));
        if profile.compat.addressing == Addressing::BucketDomain {
            if let Some(bound_bucket) = profile.compat.bound_bucket() {
                builder =
                    builder.interceptor(super::guard::BucketDomainInterceptor::new(bound_bucket));
            }
        }
        if profile.compat.list_version == crate::credentials::ListVersion::V1 {
            builder = builder.interceptor(super::listing::ListVersionMarker);
        }
    }

    builder = builder.request_checksum_calculation(RequestChecksumCalculation::WhenRequired);

    // supaS3: the SDK gives up on a stream that moves nothing for 5 s by
    // default. Uploads of 128 MiB parts to OSS from a distant link tripped
    // it again and again, even with 30 s, failing the whole file; uploads
    // have their own time limit per part instead. Downloads keep it, with
    // more patience for a slow link.
    builder = builder.stalled_stream_protection(
        aws_sdk_s3::config::StalledStreamProtectionConfig::enabled()
            .upload_enabled(false)
            .grace_period(std::time::Duration::from_secs(30))
            .build(),
    );

    builder.build()
}

/// Normalize an optional region string, treating blank strings as absent.
fn non_empty_region(region: Option<String>) -> Option<String> {
    region
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Shared AWS SDK config loader injecting the active S3 [`super::network::NetworkRuntime`]
/// consistently across all four credential branches (covering STS/SSO as well as S3).
fn base_sdk_loader(network: &super::network::NetworkRuntime) -> Result<aws_config::ConfigLoader> {
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
    if let Some(http_client) = network.http_client()? {
        loader = loader.http_client(http_client);
    }
    Ok(loader)
}

/// Build an S3 client for both production operations and connection tests so
/// profile, endpoint, and compatibility behavior cannot drift between them.
///
/// Region resolution precedence:
/// - `SharedConfig`: `override_region > profile.region > env (AWS_REGION/AWS_DEFAULT_REGION) > ~/.aws/config profile region > "us-east-1"`.
/// - `Environment`: `override_region > profile.region > env (AWS_REGION/AWS_DEFAULT_REGION) > "us-east-1"`.
/// - `Manual` / `CustomEndpoint`: `override_region > profile.region > "us-east-1"`.
pub(crate) async fn load_sdk_config_with_network(
    profile: &Profile,
    override_region: Option<String>,
    network: &super::network::NetworkRuntime,
) -> Result<aws_config::SdkConfig> {
    crate::credentials::ensure_profile_credentials_ready(profile)?;
    let explicit_region =
        non_empty_region(override_region).or_else(|| non_empty_region(profile.region.clone()));

    let ensure_region = |sdk: aws_config::SdkConfig| {
        if sdk.region().is_some() {
            sdk
        } else {
            sdk.into_builder().region(Region::new("us-east-1")).build()
        }
    };

    let base = base_sdk_loader(network)?;
    let config = match &profile.credential_type {
        CredentialType::Environment => {
            let mut loader = base;
            if let Some(region) = explicit_region {
                loader = loader.region(Region::new(region));
            }
            ensure_region(loader.load().await)
        }
        CredentialType::SharedConfig { profile_name } => {
            let name = profile_name.as_deref().unwrap_or("default");
            let region_provider = aws_config::meta::region::RegionProviderChain::first_try(
                explicit_region.map(Region::new),
            )
            .or_else(aws_config::environment::region::EnvironmentVariableRegionProvider::new())
            .or_else(
                aws_config::profile::region::ProfileFileRegionProvider::builder()
                    .profile_name(name)
                    .build(),
            )
            .or_else(Region::new("us-east-1"));
            base.profile_name(name).region(region_provider).load().await
        }
        CredentialType::Manual {
            access_key_id,
            secret_access_key,
        } => {
            let region = Region::new(explicit_region.unwrap_or_else(|| "us-east-1".to_string()));
            let creds = aws_credential_types::Credentials::new(
                access_key_id,
                secret_access_key,
                profile.session_token.clone(),
                None,
                "manual",
            );
            base.region(region).credentials_provider(creds).load().await
        }
        CredentialType::CustomEndpoint {
            access_key_id,
            secret_access_key,
            ..
        } => {
            let region = Region::new(explicit_region.unwrap_or_else(|| "us-east-1".to_string()));
            let creds = aws_credential_types::Credentials::new(
                access_key_id,
                secret_access_key,
                profile.session_token.clone(),
                None,
                "custom_endpoint",
            );
            base.region(region).credentials_provider(creds).load().await
        }
    };
    Ok(config)
}

#[cfg(test)]
pub(crate) async fn load_sdk_config(
    profile: &Profile,
    override_region: Option<String>,
) -> Result<aws_config::SdkConfig> {
    let default_net = super::network::NetworkRuntime::default();
    load_sdk_config_with_network(profile, override_region, &default_net).await
}

pub(crate) fn client_from_sdk_config(
    sdk_config: &aws_config::SdkConfig,
    profile: &Profile,
) -> Client {
    Client::from_conf(build_s3_config(sdk_config, profile))
}

pub(crate) async fn build_s3_client_with_provider(
    profile: &Profile,
    override_region: Option<String>,
    network: &super::network::NetworkRuntime,
) -> Result<(
    Client,
    Option<aws_credential_types::provider::SharedCredentialsProvider>,
)> {
    validate_profile_compat(profile)?;
    crate::credentials::ensure_profile_credentials_ready(profile)?;
    let sdk_config = load_sdk_config_with_network(profile, override_region, network).await?;
    let provider = sdk_config.credentials_provider();
    Ok((client_from_sdk_config(&sdk_config, profile), provider))
}

#[cfg(test)]
pub(crate) async fn build_s3_client(
    profile: &Profile,
    override_region: Option<String>,
) -> Result<Client> {
    let default_net = super::network::NetworkRuntime::default();
    build_s3_client_with_provider(profile, override_region, &default_net)
        .await
        .map(|(client, _)| client)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct S3Object {
    pub key: String,
    pub last_modified: Option<String>,
    pub size: i64,
    pub storage_class: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FolderContent {
    pub generation: String,
    pub objects: Vec<S3Object>,
    pub common_prefixes: Vec<String>,
}

#[derive(Clone)]
struct CachedClient {
    client: Client,
    /// Retained from `SdkConfig::credentials_provider()` because
    /// `aws_sdk_s3::Config::credentials_provider()` is deprecated and always returns `None`.
    credentials_provider: Option<aws_credential_types::provider::SharedCredentialsProvider>,
    network_revision: u64,
}

#[derive(Default)]
struct ClientCache {
    clients: HashMap<(String, String), CachedClient>,
    /// Tracks which profile ID owns each cached `(cache_identity, region)` key.
    owners: HashMap<(String, String), String>,
    profile_generations: HashMap<String, u64>,
    global_generation: u64,
    network_revision: u64,
}

#[derive(Default)]
struct RegionCache {
    regions: HashMap<(String, String), String>,
    owners: HashMap<(String, String), String>,
    profile_generations: HashMap<String, u64>,
    global_generation: u64,
}

#[derive(Default)]
struct FolderCache {
    entries: HashMap<SortedFolderCacheKey, Arc<FolderContent>>,
    order: VecDeque<SortedFolderCacheKey>,
    items: usize,
    generation: u64,
}

#[derive(Clone)]
enum ClientBuildError {
    MissingCredentials(String),
    InvalidCredentials(String),
    Config(String),
    S3(String),
}

impl ClientBuildError {
    fn from_app_error(error: AppError) -> Self {
        match error {
            AppError::MissingCredentials(m) => Self::MissingCredentials(m),
            AppError::InvalidCredentials(m) => Self::InvalidCredentials(m),
            AppError::ConfigError(m) => Self::Config(m),
            AppError::S3Error(m) => Self::S3(m),
            other => Self::S3(other.to_string()),
        }
    }

    fn into_app_error(self) -> AppError {
        match self {
            Self::MissingCredentials(m) => AppError::MissingCredentials(m),
            Self::InvalidCredentials(m) => AppError::InvalidCredentials(m),
            Self::Config(m) => AppError::ConfigError(m),
            Self::S3(m) => AppError::S3Error(m),
        }
    }
}

type InFlightKey = (String, String, u64, u64, u64);
type InFlightCell = Arc<tokio::sync::OnceCell<std::result::Result<CachedClient, ClientBuildError>>>;

/// S3 Client Manager - creates and caches S3 clients per profile and region.
///
/// Uses separated internal locks for clients, bucket regions, and sorted
/// folder listings, with single-flight off-lock client construction and
/// generation checks so stale builds or stale listings never overwrite or
/// evict newer revisions.
pub struct S3ClientManager {
    clients: RwLock<ClientCache>,
    in_flight: Mutex<HashMap<InFlightKey, InFlightCell>>,
    regions: RwLock<RegionCache>,
    folder_cache: RwLock<FolderCache>,
    network: RwLock<Arc<super::network::NetworkRuntime>>,
    next_network_revision: std::sync::atomic::AtomicU64,
    upload_registry: RwLock<Arc<super::multipart::ActiveUploadRegistry>>,
}

impl S3ClientManager {
    pub fn new() -> Self {
        Self {
            clients: RwLock::new(ClientCache::default()),
            in_flight: Mutex::new(HashMap::new()),
            regions: RwLock::new(RegionCache::default()),
            folder_cache: RwLock::new(FolderCache::default()),
            network: RwLock::new(Arc::new(super::network::NetworkRuntime::default())),
            next_network_revision: std::sync::atomic::AtomicU64::new(1),
            upload_registry: RwLock::new(Arc::new(super::multipart::ActiveUploadRegistry::new())),
        }
    }

    /// Allocates a strictly monotonic network revision number safe across
    /// concurrent `save_network_settings` / CA reload invocations.
    pub fn allocate_network_revision(&self) -> u64 {
        self.next_network_revision
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
    }

    pub(crate) fn upload_registry(&self) -> Arc<super::multipart::ActiveUploadRegistry> {
        self.upload_registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn set_upload_registry(
        &self,
        registry: Arc<super::multipart::ActiveUploadRegistry>,
    ) {
        *self
            .upload_registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = registry;
    }

    /// Returns the active immutable S3 network/TLS runtime snapshot.
    pub fn network_runtime(&self) -> Arc<super::network::NetworkRuntime> {
        self.network
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Atomically installs a new [`super::network::NetworkRuntime`], advancing
    /// `network_revision` and evicting cached S3 clients under consistent lock
    /// ordering (`network` -> `clients`) so readers can never observe a stale
    /// runtime/revision mismatch.
    pub fn set_network_runtime(&self, runtime: Arc<super::network::NetworkRuntime>) {
        let rev = runtime.revision();
        // Keep the monotonic generator at least `rev + 1` in case a startup or
        // test runtime was installed with an explicit revision.
        self.next_network_revision
            .fetch_max(rev.saturating_add(1), std::sync::atomic::Ordering::AcqRel);
        let mut slot = self
            .network
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut cache = self
            .clients
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = runtime;
        cache.network_revision = rev;
        cache.clients.clear();
        cache.owners.clear();
    }

    /// Conditionally swaps the active [`super::network::NetworkRuntime`] only if
    /// the currently installed runtime still has `expected_revision` (CAS).
    /// Prevents background CA auto-reloads from overwriting a concurrent
    /// user `save_network_settings` call.
    pub fn compare_and_swap_network_runtime(
        &self,
        expected_revision: u64,
        runtime: Arc<super::network::NetworkRuntime>,
    ) -> bool {
        let rev = runtime.revision();
        let mut slot = self
            .network
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.revision() != expected_revision {
            return false;
        }
        self.next_network_revision
            .fetch_max(rev.saturating_add(1), std::sync::atomic::Ordering::AcqRel);
        let mut cache = self
            .clients
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = runtime;
        cache.network_revision = rev;
        cache.clients.clear();
        cache.owners.clear();
        true
    }

    fn default_region_key(profile: &Profile) -> String {
        match &profile.credential_type {
            // Preserve None so SharedConfig / Environment can resolve region from
            // AWS_REGION / ~/.aws/config before falling back to us-east-1.
            CredentialType::SharedConfig { .. } | CredentialType::Environment => {
                non_empty_region(profile.region.clone()).unwrap_or_default()
            }
            _ => {
                non_empty_region(profile.region.clone()).unwrap_or_else(|| "us-east-1".to_string())
            }
        }
    }

    /// Get or create an S3 client for the given profile's default region.
    pub async fn get_client(&self, profile: &Profile) -> Result<Client> {
        let region = Self::default_region_key(profile);
        self.get_client_for_region(profile, &region).await
    }

    /// Get or create an S3 client and its underlying credentials provider for
    /// the given profile's default region.
    pub(crate) async fn get_client_with_provider(
        &self,
        profile: &Profile,
    ) -> Result<(
        Client,
        Option<aws_credential_types::provider::SharedCredentialsProvider>,
    )> {
        let region = Self::default_region_key(profile);
        self.get_client_with_provider_for_region(profile, &region)
            .await
    }

    #[cfg(test)]
    pub(crate) fn insert_test_client(&self, profile: &Profile, region: &str, client: Client) {
        self.insert_test_client_entry(profile, region, client, None);
    }

    #[cfg(test)]
    pub(crate) fn insert_test_client_with_provider(
        &self,
        profile: &Profile,
        region: &str,
        client: Client,
        provider: aws_credential_types::provider::SharedCredentialsProvider,
    ) {
        self.insert_test_client_entry(profile, region, client, Some(provider));
    }

    #[cfg(test)]
    fn insert_test_client_entry(
        &self,
        profile: &Profile,
        region: &str,
        client: Client,
        credentials_provider: Option<aws_credential_types::provider::SharedCredentialsProvider>,
    ) {
        let key = (profile.cache_identity(), region.to_string());
        let mut cache = self
            .clients
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let network_revision = cache.network_revision;
        cache.clients.insert(
            key.clone(),
            CachedClient {
                client,
                credentials_provider,
                network_revision,
            },
        );
        cache.owners.insert(key, profile.id.clone());
    }

    /// Get or create an S3 client for the given profile and specific region.
    /// Fast path holds only a short read lock; misses build off-lock using
    /// per-`(identity, region, generation, network_revision)` single-flight coalescing.
    pub async fn get_client_for_region(&self, profile: &Profile, region: &str) -> Result<Client> {
        self.get_client_with_provider_for_region(profile, region)
            .await
            .map(|(client, _)| client)
    }

    /// Get or create an S3 client together with its retained credentials provider.
    pub(crate) async fn get_client_with_provider_for_region(
        &self,
        profile: &Profile,
        region: &str,
    ) -> Result<(
        Client,
        Option<aws_credential_types::provider::SharedCredentialsProvider>,
    )> {
        // Fail closed BEFORE touching the client cache so a profile whose
        // secret was removed externally (or marked missing) can never reuse a
        // warm cached client.
        if let Err(err) = crate::credentials::ensure_profile_credentials_ready(profile) {
            self.invalidate_profile(&profile.id);
            return Err(err);
        }
        let identity = profile.cache_identity();
        let key = (identity.clone(), region.to_string());

        for attempt in 0..2 {
            let network = self.network_runtime();
            let observed_net_rev = network.revision();

            let (profile_gen, global_gen) = {
                let cache = self
                    .clients
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(cached) = cache.clients.get(&key) {
                    if cached.network_revision == observed_net_rev {
                        return Ok((cached.client.clone(), cached.credentials_provider.clone()));
                    }
                }
                (
                    cache
                        .profile_generations
                        .get(&profile.id)
                        .copied()
                        .unwrap_or(0),
                    cache.global_generation,
                )
            };

            let flight_key = (
                identity.clone(),
                region.to_string(),
                profile_gen,
                global_gen,
                observed_net_rev,
            );
            let cell = {
                let mut flights = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                flights
                    .entry(flight_key.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                    .clone()
            };

            struct InFlightCleanupGuard<'a> {
                in_flight: &'a Mutex<HashMap<InFlightKey, InFlightCell>>,
                key: InFlightKey,
                cell: InFlightCell,
            }
            impl Drop for InFlightCleanupGuard<'_> {
                fn drop(&mut self) {
                    let mut flights = self
                        .in_flight
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if flights
                        .get(&self.key)
                        .is_some_and(|existing| Arc::ptr_eq(existing, &self.cell))
                    {
                        flights.remove(&self.key);
                    }
                }
            }
            let _flight_cleanup = InFlightCleanupGuard {
                in_flight: &self.in_flight,
                key: flight_key.clone(),
                cell: cell.clone(),
            };

            let override_region = non_empty_region(Some(region.to_string()));
            let built = cell
                .get_or_init(|| async {
                    self.build_client_entry(profile, override_region, &network)
                        .await
                        .map_err(ClientBuildError::from_app_error)
                })
                .await
                .clone();

            drop(_flight_cleanup);

            let cached = built.map_err(ClientBuildError::into_app_error)?;
            let accepted = self.store_built_client(
                profile,
                key.clone(),
                profile_gen,
                global_gen,
                observed_net_rev,
                cached.clone(),
            );
            if accepted {
                return Ok((cached.client, cached.credentials_provider));
            }
            if attempt == 0 {
                // Network settings or profile generation changed mid-flight;
                // discard the stale client and rebuild once against the new snapshot.
                continue;
            }
            return Err(AppError::ConfigError(
                "Connection or network settings changed while initializing the S3 client. Retry the operation.".into(),
            ));
        }
        unreachable!("loop returns on attempt 0 or 1")
    }

    fn store_built_client(
        &self,
        profile: &Profile,
        key: (String, String),
        observed_profile_gen: u64,
        observed_global_gen: u64,
        observed_net_rev: u64,
        cached: CachedClient,
    ) -> bool {
        let mut cache = self
            .clients
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current_profile_gen = cache
            .profile_generations
            .get(&profile.id)
            .copied()
            .unwrap_or(0);
        if cache.global_generation != observed_global_gen
            || current_profile_gen != observed_profile_gen
            || cache.network_revision != observed_net_rev
        {
            // A newer invalidation, cache clear, or network update happened
            // while building: reject this stale client.
            return false;
        }
        // Evict older cached revisions of the same profile ID once this build
        // is verified to belong to the current generation.
        let stale_keys: Vec<(String, String)> = cache
            .owners
            .iter()
            .filter(|((cached_identity, _), owner)| {
                owner.as_str() == profile.id && cached_identity.as_str() != key.0
            })
            .map(|(k, _)| k.clone())
            .collect();
        for stale in stale_keys {
            cache.clients.remove(&stale);
            cache.owners.remove(&stale);
        }
        cache.clients.entry(key.clone()).or_insert(cached);
        cache.owners.insert(key, profile.id.clone());
        true
    }

    /// Build a new S3 client + credentials provider entry for the given profile.
    async fn build_client_entry(
        &self,
        profile: &Profile,
        override_region: Option<String>,
        network: &super::network::NetworkRuntime,
    ) -> Result<CachedClient> {
        let (client, credentials_provider) =
            build_s3_client_with_provider(profile, override_region, network).await?;
        Ok(CachedClient {
            client,
            credentials_provider,
            network_revision: network.revision(),
        })
    }

    /// Evicts cached clients, bucket regions, and sorted listings for a
    /// profile after it is edited or deleted, and bumps its generation so any
    /// in-flight build for an older revision cannot backfill the cache.
    pub fn invalidate_profile(&self, profile_id: &str) {
        {
            let mut cache = self
                .clients
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let gen = cache
                .profile_generations
                .entry(profile_id.to_string())
                .or_insert(0);
            *gen += 1;
            let doomed: Vec<_> = cache
                .owners
                .iter()
                .filter(|(_, owner)| owner.as_str() == profile_id)
                .map(|(k, _)| k.clone())
                .collect();
            for key in doomed {
                cache.clients.remove(&key);
                cache.owners.remove(&key);
            }
        }
        {
            let mut cache = self
                .regions
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let gen = cache
                .profile_generations
                .entry(profile_id.to_string())
                .or_insert(0);
            *gen += 1;
            let doomed: Vec<_> = cache
                .owners
                .iter()
                .filter(|(_, owner)| owner.as_str() == profile_id)
                .map(|(k, _)| k.clone())
                .collect();
            for key in doomed {
                cache.regions.remove(&key);
                cache.owners.remove(&key);
            }
        }
        {
            let mut cache = self
                .folder_cache
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.generation += 1;
            let pid = profile_id;
            let revision_prefix = format!("{profile_id}:");
            cache
                .entries
                .retain(|(p, _, _, _, _), _| p != pid && !p.starts_with(&revision_prefix));
            cache
                .order
                .retain(|(p, _, _, _, _)| p != pid && !p.starts_with(&revision_prefix));
            cache.items = cache
                .entries
                .values()
                .map(|content| {
                    content
                        .objects
                        .len()
                        .saturating_add(content.common_prefixes.len())
                })
                .sum();
        }
    }

    /// Clear cached clients, sorted folder results, and discovered regions.
    pub fn clear_cache(&self) {
        {
            let mut cache = self
                .clients
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.global_generation += 1;
            cache.clients.clear();
            cache.owners.clear();
        }
        {
            let mut cache = self
                .regions
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.global_generation += 1;
            cache.regions.clear();
            cache.owners.clear();
        }
        {
            let mut cache = self
                .folder_cache
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.generation += 1;
            cache.entries.clear();
            cache.order.clear();
            cache.items = 0;
        }
    }

    /// Snapshot of the current generation for a profile's region cache.
    pub fn region_generation(&self, profile_id: &str) -> (u64, u64) {
        let cache = self
            .regions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            cache
                .profile_generations
                .get(profile_id)
                .copied()
                .unwrap_or(0),
            cache.global_generation,
        )
    }

    /// Get cached region for a bucket.
    pub fn get_bucket_region(&self, profile: &Profile, bucket_name: &str) -> Option<String> {
        let cache = self
            .regions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .regions
            .get(&(profile.cache_identity(), bucket_name.to_string()))
            .cloned()
    }

    /// Forgets what is cached about a deleted bucket: its region, under any
    /// connection revision, and its listings. A bucket of the same name
    /// made later may be elsewhere.
    pub fn forget_bucket_region(&self, profile_id: &str, bucket_name: &str) {
        {
            let mut cache = self
                .regions
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let gen = cache
                .profile_generations
                .entry(profile_id.to_string())
                .or_insert(0);
            *gen += 1;
            cache.regions.retain(|(_, bucket), _| bucket != bucket_name);
            cache.owners.retain(|(_, bucket), _| bucket != bucket_name);
        }
        self.remove_bucket_cache(profile_id, bucket_name);
    }

    /// Cache the region for a bucket.
    pub fn set_bucket_region(&self, profile: &Profile, bucket_name: &str, region: String) {
        let mut cache = self
            .regions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (profile.cache_identity(), bucket_name.to_string());
        cache.regions.insert(key.clone(), region);
        cache.owners.insert(key, profile.id.clone());
    }

    /// Cache the region for a bucket only if no profile/global invalidation
    /// occurred since `observed_gen`.
    pub fn set_bucket_region_if_current(
        &self,
        profile: &Profile,
        bucket_name: &str,
        region: String,
        observed_gen: (u64, u64),
    ) {
        let mut cache = self
            .regions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = (
            cache
                .profile_generations
                .get(&profile.id)
                .copied()
                .unwrap_or(0),
            cache.global_generation,
        );
        if current != observed_gen {
            return;
        }
        let key = (profile.cache_identity(), bucket_name.to_string());
        cache.regions.insert(key.clone(), region);
        cache.owners.insert(key, profile.id.clone());
    }

    /// Cache the same region for a set of buckets.
    pub fn set_bucket_regions<I>(&self, profile: &Profile, bucket_names: I, region: &str)
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let mut cache = self
            .regions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let identity = profile.cache_identity();
        for bucket_name in bucket_names {
            let key = (identity.clone(), bucket_name.as_ref().to_string());
            cache.regions.insert(key.clone(), region.to_string());
            cache.owners.insert(key, profile.id.clone());
        }
    }

    /// Current generation of the sorted folder cache, used to prevent slow
    /// listings from backfilling stale results after an invalidation.
    pub fn folder_cache_generation(&self) -> u64 {
        self.folder_cache
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .generation
    }

    pub fn get_sorted_folder_content(
        &self,
        profile_id: &str,
        bucket_name: &str,
        prefix: &str,
        sort_field: &str,
        sort_direction: &str,
    ) -> Option<Arc<FolderContent>> {
        let cache = self
            .folder_cache
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .entries
            .get(&(
                profile_id.to_string(),
                bucket_name.to_string(),
                prefix.to_string(),
                sort_field.to_string(),
                sort_direction.to_string(),
            ))
            .cloned()
    }

    pub fn set_sorted_folder_content(
        &self,
        profile_id: &str,
        bucket_name: &str,
        prefix: &str,
        sort_field: &str,
        sort_direction: &str,
        content: FolderContent,
    ) {
        self.insert_sorted_folder_content(
            None,
            profile_id,
            bucket_name,
            prefix,
            sort_field,
            sort_direction,
            Arc::new(content),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_sorted_folder_content_if_current(
        &self,
        expected_generation: u64,
        profile_id: &str,
        bucket_name: &str,
        prefix: &str,
        sort_field: &str,
        sort_direction: &str,
        content: Arc<FolderContent>,
    ) {
        self.insert_sorted_folder_content(
            Some(expected_generation),
            profile_id,
            bucket_name,
            prefix,
            sort_field,
            sort_direction,
            content,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_sorted_folder_content(
        &self,
        expected_generation: Option<u64>,
        profile_id: &str,
        bucket_name: &str,
        prefix: &str,
        sort_field: &str,
        sort_direction: &str,
        content: Arc<FolderContent>,
    ) {
        let mut cache = self
            .folder_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(expected) = expected_generation {
            if cache.generation != expected {
                return;
            }
        }
        let key = (
            profile_id.to_string(),
            bucket_name.to_string(),
            prefix.to_string(),
            sort_field.to_string(),
            sort_direction.to_string(),
        );
        let item_count = content
            .objects
            .len()
            .saturating_add(content.common_prefixes.len());

        if let Some(previous) = cache.entries.remove(&key) {
            cache.items = cache.items.saturating_sub(
                previous
                    .objects
                    .len()
                    .saturating_add(previous.common_prefixes.len()),
            );
            cache.order.retain(|cached_key| cached_key != &key);
        }

        if item_count > MAX_SORTED_CACHE_ITEMS {
            return;
        }

        while cache.entries.len() >= MAX_SORTED_CACHE_ENTRIES
            || cache.items.saturating_add(item_count) > MAX_SORTED_CACHE_ITEMS
        {
            let Some(oldest_key) = cache.order.pop_front() else {
                break;
            };
            if let Some(evicted) = cache.entries.remove(&oldest_key) {
                cache.items = cache.items.saturating_sub(
                    evicted
                        .objects
                        .len()
                        .saturating_add(evicted.common_prefixes.len()),
                );
            }
        }

        cache.items = cache.items.saturating_add(item_count);
        cache.order.push_back(key.clone());
        cache.entries.insert(key, content);
    }

    /// Remove cached sorted results for a specific profile and bucket.
    pub fn remove_bucket_cache(&self, profile_id: &str, bucket_name: &str) {
        let mut cache = self
            .folder_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.generation += 1;
        let pid = profile_id;
        let revision_prefix = format!("{profile_id}:");
        let bname = bucket_name;

        cache.entries.retain(|(p, b, _, _, _), _| {
            (p != pid && !p.starts_with(&revision_prefix)) || b != bname
        });
        cache
            .order
            .retain(|(p, b, _, _, _)| (p != pid && !p.starts_with(&revision_prefix)) || b != bname);
        cache.items = cache
            .entries
            .values()
            .map(|content| {
                content
                    .objects
                    .len()
                    .saturating_add(content.common_prefixes.len())
            })
            .sum();
    }
}

impl Default for S3ClientManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Bucket information returned from S3
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketInfo {
    pub name: String,
    pub region: Option<String>,
    pub creation_date: Option<String>,
    pub object_count: Option<u64>,
    pub total_size: Option<u64>,
    pub total_size_formatted: Option<String>,
}

/// List all buckets accessible by the current credentials
pub async fn list_buckets(client: &Client) -> Result<Vec<BucketInfo>> {
    let response =
        client.list_buckets().send().await.map_err(|e| {
            AppError::S3Error(aws_sdk_s3::error::DisplayErrorContext(&e).to_string())
        })?;

    let buckets = response
        .buckets()
        .iter()
        .map(|b| BucketInfo {
            name: b.name().unwrap_or_default().to_string(),
            region: None, // Will be fetched separately if needed
            creation_date: b.creation_date().map(|d| d.to_string()),
            object_count: None,
            total_size: None,
            total_size_formatted: None,
        })
        .collect();

    Ok(buckets)
}

/// Get the region for a specific bucket.
/// Note: GetBucketLocation is not supported by all S3-compatible providers
/// (e.g., Linode Object Storage, DigitalOcean Spaces). Callers should handle
/// errors gracefully and fall back to the profile's configured region.
pub async fn get_bucket_region(client: &Client, bucket_name: &str) -> Result<String> {
    // A custom endpoint is one service in one place: the configured region is
    // authoritative. Its GetBucketLocation answer is not an AWS region (OSS
    // returns "oss-cn-hongkong", R2 returns "APAC"), and retrying a failed
    // request "in the detected region" only repeats it against the same host.
    if super::guard::Protection::of(client) != super::guard::Protection::Native {
        return Err(AppError::S3Error(format!(
            "Region detection is not used for custom endpoints ('{bucket_name}')"
        )));
    }
    // Use a timeout to prevent hanging on providers that don't support this API
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.get_bucket_location().bucket(bucket_name).send(),
    )
    .await;

    let response = match result {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => {
            return Err(AppError::S3Error(format!(
                "GetBucketLocation failed for '{}': {}",
                bucket_name, e
            )));
        }
        Err(_) => {
            return Err(AppError::S3Error(format!(
                "GetBucketLocation timed out for '{}'",
                bucket_name
            )));
        }
    };

    // Empty string means us-east-1
    let region = response
        .location_constraint()
        .map(|l| l.as_str().to_string())
        .unwrap_or_else(|| "us-east-1".to_string());

    let region = if region.is_empty() {
        "us-east-1".to_string()
    } else {
        region
    };

    Ok(region)
}

/// Format bytes to human-readable size using binary (IEC) units
pub fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;

    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.2} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_s3_config, normalize_endpoint_url, FolderContent, S3ClientManager, S3Object,
        MAX_SORTED_CACHE_ENTRIES,
    };
    use crate::credentials::{CredentialType, Profile};
    use aws_config::{Region, SdkConfig};
    use aws_sdk_s3::presigning::PresigningConfig;
    use std::time::Duration;

    #[test]
    fn bucket_regions_are_isolated_by_profile_and_revision() {
        let manager = S3ClientManager::new();
        let a = Profile::new("A".into(), CredentialType::Environment, None);
        let b = Profile::new("B".into(), CredentialType::Environment, None);
        manager.set_bucket_region(&a, "shared", "region-a".into());
        manager.set_bucket_region(&b, "shared", "region-b".into());
        assert_eq!(
            manager.get_bucket_region(&a, "shared").as_deref(),
            Some("region-a")
        );
        assert_eq!(
            manager.get_bucket_region(&b, "shared").as_deref(),
            Some("region-b")
        );
        let mut edited = a.clone();
        edited.updated_at = a.updated_at.map(|date| date + chrono::Duration::seconds(1));
        assert!(manager.get_bucket_region(&edited, "shared").is_none());
    }

    #[test]
    fn normalize_endpoint_url_preserves_existing_scheme() {
        assert_eq!(
            normalize_endpoint_url("https://us-east-1.linodeobjects.com"),
            "https://us-east-1.linodeobjects.com"
        );
        assert_eq!(
            normalize_endpoint_url("http://localhost:9000"),
            "http://localhost:9000"
        );
    }

    #[test]
    fn normalize_endpoint_url_defaults_to_https() {
        assert_eq!(
            normalize_endpoint_url("us-east-1.linodeobjects.com"),
            "https://us-east-1.linodeobjects.com"
        );
    }

    #[test]
    fn normalize_endpoint_url_trims_whitespace() {
        assert_eq!(
            normalize_endpoint_url("  us-east-1.linodeobjects.com  "),
            "https://us-east-1.linodeobjects.com"
        );
    }

    #[tokio::test]
    async fn shared_config_endpoint_uses_path_style_addressing() {
        let sdk_config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url("http://localhost:9100")
            .credentials_provider(
                aws_credential_types::provider::SharedCredentialsProvider::new(
                    aws_credential_types::Credentials::new(
                        "access-key",
                        "secret-key",
                        None,
                        None,
                        "test",
                    ),
                ),
            )
            .build();
        let profile = Profile::new(
            "MinIO shared profile".to_string(),
            CredentialType::SharedConfig {
                profile_name: Some("minio-local".to_string()),
            },
            Some("us-east-1".to_string()),
        );
        let client = aws_sdk_s3::Client::from_conf(build_s3_config(&sdk_config, &profile));

        let request = client
            .get_object()
            .bucket("test-bucket")
            .key("folder/file.txt")
            .presigned(PresigningConfig::expires_in(Duration::from_secs(60)).unwrap())
            .await
            .unwrap();

        assert!(
            request
                .uri()
                .starts_with("http://localhost:9100/test-bucket/folder/file.txt?"),
            "unexpected presigned URI: {}",
            request.uri()
        );

        // Nothing is known about such an endpoint: writes are checked first,
        // whatever the profile's own compatibility settings say.
        assert_eq!(
            crate::s3::guard::Protection::of(&client),
            crate::s3::guard::Protection::Custom(crate::credentials::WriteGuard::CheckFirst)
        );
    }

    #[test]
    fn aws_upload_compatibility_preserves_download_checksum_validation() {
        let config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .response_checksum_validation(
                aws_sdk_s3::config::ResponseChecksumValidation::WhenSupported,
            )
            .build();
        let profile = Profile::new("AWS".into(), CredentialType::Environment, None);
        let result = build_s3_config(&config, &profile);
        assert_eq!(
            result.request_checksum_calculation(),
            Some(&aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired)
        );
        assert_eq!(
            result.response_checksum_validation(),
            Some(&aws_sdk_s3::config::ResponseChecksumValidation::WhenSupported)
        );
    }

    #[test]
    fn sorted_folder_cache_evicts_the_oldest_entry_at_its_limit() {
        let manager = S3ClientManager::new();

        for index in 0..=MAX_SORTED_CACHE_ENTRIES {
            manager.set_sorted_folder_content(
                "profile",
                "bucket",
                &format!("prefix-{index}/"),
                "size",
                "desc",
                FolderContent {
                    objects: vec![S3Object {
                        key: format!("object-{index}"),
                        last_modified: None,
                        size: index as i64,
                        storage_class: None,
                    }],
                    common_prefixes: Vec::new(),
                    generation: index.to_string(),
                },
            );
        }

        assert!(manager
            .get_sorted_folder_content("profile", "bucket", "prefix-0/", "size", "desc")
            .is_none());
        assert!(manager
            .get_sorted_folder_content(
                "profile",
                "bucket",
                &format!("prefix-{MAX_SORTED_CACHE_ENTRIES}/"),
                "size",
                "desc"
            )
            .is_some());
        assert_eq!(
            manager.folder_cache.read().unwrap().entries.len(),
            MAX_SORTED_CACHE_ENTRIES
        );
    }

    #[test]
    fn stale_client_and_folder_generations_cannot_evict_or_backfill_newer_state() {
        let manager = S3ClientManager::new();
        let mut p1 = Profile::new(
            "A".into(),
            CredentialType::Environment,
            Some("us-east-1".into()),
        );
        let mut p2 = p1.clone();
        p2.updated_at = p1.updated_at.map(|d| d + chrono::Duration::seconds(5));

        let dummy_client = |region: &str| {
            let sdk = SdkConfig::builder()
                .behavior_version(aws_config::BehaviorVersion::latest())
                .region(Region::new(region.to_string()))
                .build();
            super::client_from_sdk_config(&sdk, &p1)
        };

        // Simulate p1 starting a slow build at generation 0, then profile is
        // edited (invalidate_profile bumps generation to 1) and p2 is stored.
        let stale_gen = 0;
        let global_gen = 0;
        let net_rev = 0;
        manager.invalidate_profile(&p1.id);
        assert!(manager.store_built_client(
            &p2,
            (p2.cache_identity(), "us-east-1".into()),
            1,
            global_gen,
            net_rev,
            super::CachedClient {
                client: dummy_client("us-east-1"),
                credentials_provider: None,
                network_revision: net_rev,
            },
        ));
        // Late completion of p1 at stale_gen=0 must NOT insert p1 or evict p2.
        assert!(!manager.store_built_client(
            &p1,
            (p1.cache_identity(), "us-east-1".into()),
            stale_gen,
            global_gen,
            net_rev,
            super::CachedClient {
                client: dummy_client("us-east-1"),
                credentials_provider: None,
                network_revision: net_rev,
            },
        ));
        {
            let cache = manager.clients.read().unwrap();
            assert!(cache
                .clients
                .contains_key(&(p2.cache_identity(), "us-east-1".into())));
            assert!(!cache
                .clients
                .contains_key(&(p1.cache_identity(), "us-east-1".into())));
        }

        // Folder cache generation prevents stale listing backfill after invalidation.
        let before_invalidation = manager.folder_cache_generation();
        manager.remove_bucket_cache(&p2.id, "bucket");
        manager.set_sorted_folder_content_if_current(
            before_invalidation,
            &p2.cache_identity(),
            "bucket",
            "",
            "name",
            "asc",
            std::sync::Arc::new(FolderContent::default()),
        );
        assert!(manager
            .get_sorted_folder_content(&p2.cache_identity(), "bucket", "", "name", "asc")
            .is_none());

        // Region generation prevents stale region backfill after invalidation.
        let reg_gen = manager.region_generation(&p2.id);
        manager.forget_bucket_region(&p2.id, "bucket");
        manager.set_bucket_region_if_current(&p2, "bucket", "ap-east-1".into(), reg_gen);
        assert!(manager.get_bucket_region(&p2, "bucket").is_none());
        let _ = &mut p1;
    }

    #[tokio::test]
    async fn shared_config_region_precedence_matches_contract() {
        static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = ENV_LOCK.lock().await;

        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
        let keys = [
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_EC2_METADATA_DISABLED",
        ];
        let _restore = RestoreEnv(keys.iter().map(|&k| (k, std::env::var_os(k))).collect());

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config");
        let creds_path = dir.path().join("credentials");
        std::fs::write(
            &config_path,
            "[profile sso-ap]\nregion = ap-northeast-1\n\n[profile sso-noregion]\noutput = json\n",
        )
        .unwrap();
        std::fs::write(&creds_path, "").unwrap();

        std::env::set_var("AWS_CONFIG_FILE", &config_path);
        std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", &creds_path);
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
        std::env::remove_var("AWS_REGION");
        std::env::remove_var("AWS_DEFAULT_REGION");

        let mut profile = Profile::new(
            "SSO".into(),
            CredentialType::SharedConfig {
                profile_name: Some("sso-ap".into()),
            },
            Some("us-west-2".into()),
        );

        // 1. override_region > profile.region
        let sdk = super::load_sdk_config(&profile, Some("eu-west-1".into()))
            .await
            .unwrap();
        assert_eq!(sdk.region().map(|r| r.as_ref()), Some("eu-west-1"));

        // 2. profile.region > env > shared config
        std::env::set_var("AWS_REGION", "ca-central-1");
        let sdk = super::load_sdk_config(&profile, None).await.unwrap();
        assert_eq!(sdk.region().map(|r| r.as_ref()), Some("us-west-2"));

        // 3. env > shared config when profile.region is None
        profile.region = None;
        let sdk = super::load_sdk_config(&profile, None).await.unwrap();
        assert_eq!(sdk.region().map(|r| r.as_ref()), Some("ca-central-1"));

        // 4. ~/.aws/config profile region when env is absent
        std::env::remove_var("AWS_REGION");
        let sdk = super::load_sdk_config(&profile, None).await.unwrap();
        assert_eq!(sdk.region().map(|r| r.as_ref()), Some("ap-northeast-1"));

        // 5. Fallback to us-east-1 when config profile has no region
        let no_region = Profile::new(
            "NoRegion".into(),
            CredentialType::SharedConfig {
                profile_name: Some("sso-noregion".into()),
            },
            None,
        );
        let sdk = super::load_sdk_config(&no_region, None).await.unwrap();
        assert_eq!(sdk.region().map(|r| r.as_ref()), Some("us-east-1"));
    }

    #[tokio::test]
    async fn warm_client_cache_is_evicted_and_rejected_when_credentials_become_missing() {
        let manager = super::S3ClientManager::new();
        let mut profile = Profile::new(
            "Warm".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "http://127.0.0.1:9000".into(),
                access_key_id: "user".into(),
                secret_access_key: "pass".into(),
            },
            Some("us-east-1".into()),
        );
        // Populate the warm cache with valid credentials.
        let _ = manager.get_client(&profile).await.unwrap();
        assert!(!manager.clients.read().unwrap().clients.is_empty());

        // Simulate external keychain deletion: same cache_identity, empty secret.
        profile.credential_type = CredentialType::CustomEndpoint {
            endpoint_url: "http://127.0.0.1:9000".into(),
            access_key_id: "user".into(),
            secret_access_key: String::new(),
        };
        let err = manager
            .get_client(&profile)
            .await
            .expect_err("warm cache must reject missing credentials");
        assert!(matches!(err, crate::error::AppError::MissingCredentials(_)));
        assert!(
            manager.clients.read().unwrap().clients.is_empty(),
            "stale cached client must be evicted"
        );
    }

    #[tokio::test]
    async fn custom_network_runtime_injects_into_all_four_credential_branches_and_evicts_cache() {
        use super::super::network::{
            NetworkRuntime, NetworkSettings, ProxyMode, ValidatedCaBundle,
        };
        use aws_sdk_s3::config::HttpClient as _;
        use std::sync::Arc;

        let settings = NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some("http://127.0.0.1:8888".into()),
            proxy_username: None,
            no_proxy: Some("localhost".into()),
            custom_ca_paths: Vec::new(),
        };
        let runtime =
            Arc::new(NetworkRuntime::build(settings, ValidatedCaBundle::empty(), None, 7).unwrap());
        let expected_client = runtime.http_client().unwrap().expect("custom client");

        let profiles = [
            Profile::new(
                "Env".into(),
                CredentialType::Environment,
                Some("us-east-1".into()),
            ),
            Profile::new(
                "Shared".into(),
                CredentialType::SharedConfig {
                    profile_name: Some("default".into()),
                },
                Some("us-east-1".into()),
            ),
            Profile::new(
                "Manual".into(),
                CredentialType::Manual {
                    access_key_id: "AKIA1".into(),
                    secret_access_key: "secret1".into(),
                },
                Some("us-east-1".into()),
            ),
            Profile::new(
                "Custom".into(),
                CredentialType::CustomEndpoint {
                    endpoint_url: "https://s3.example.com".into(),
                    access_key_id: "AKIA2".into(),
                    secret_access_key: "secret2".into(),
                },
                Some("us-east-1".into()),
            ),
        ];

        for profile in &profiles {
            let sdk = super::load_sdk_config_with_network(profile, None, &runtime)
                .await
                .unwrap();
            let attached = sdk
                .http_client()
                .expect("every credential branch must inherit custom http client");
            assert_eq!(
                attached.connector_metadata(),
                expected_client.connector_metadata()
            );
        }

        // Verify set_network_runtime evicts warm clients and advances revision.
        let manager = super::S3ClientManager::new();
        let _ = manager.get_client(&profiles[3]).await.unwrap();
        assert_eq!(manager.clients.read().unwrap().clients.len(), 1);
        assert_eq!(manager.clients.read().unwrap().network_revision, 0);

        manager.set_network_runtime(runtime.clone());
        assert!(manager.clients.read().unwrap().clients.is_empty());
        assert_eq!(manager.clients.read().unwrap().network_revision, 7);

        let _ = manager.get_client(&profiles[3]).await.unwrap();
        let cached = manager
            .clients
            .read()
            .unwrap()
            .clients
            .values()
            .next()
            .unwrap()
            .network_revision;
        assert_eq!(cached, 7);
    }
}
