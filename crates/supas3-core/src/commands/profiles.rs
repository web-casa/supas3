use crate::credentials::{CredentialType, Profile, ProfileManager};
use crate::host::{AppHandle, Emitter as _, State};
use crate::s3::S3State;
use aws_credential_types::provider::ProvideCredentials;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{mpsc, watch, RwLock};

pub type ProfileState = Arc<RwLock<ProfileManager>>;

#[derive(Debug, Serialize, Deserialize)]
pub struct TestConnectionResult {
    pub success: bool,
    pub message: String,
    pub region: Option<String>,
    pub bucket_count: Option<usize>,
}

pub async fn list_profiles(state: State<'_, ProfileState>) -> Result<Vec<Profile>, String> {
    let manager = state.read().await;
    manager.list_profiles().await.map_err(|e| e.to_string())
}

pub async fn list_profiles_with_secret_states(
    state: State<'_, ProfileState>,
) -> Result<Vec<(Profile, crate::credentials::SecretState)>, String> {
    let manager = state.read().await;
    Ok(manager.list_profiles_with_secret_states())
}

pub async fn get_profile(id: String, state: State<'_, ProfileState>) -> Result<Profile, String> {
    let manager = state.read().await;
    manager.get_profile(&id).await.map_err(|e| e.to_string())
}

/// Where a profile's secret lives, so the interface can ask for credentials
/// again when they were only kept for an earlier session.
pub async fn get_secret_state(
    id: String,
    state: State<'_, ProfileState>,
) -> Result<crate::credentials::SecretState, String> {
    let manager = state.read().await;
    let profile = manager.get_profile(&id).await.map_err(|e| e.to_string())?;
    Ok(manager.secret_state(&profile))
}

pub async fn add_profile(
    profile: Profile,
    state: State<'_, ProfileState>,
) -> Result<Profile, String> {
    crate::s3::client::validate_profile_compat(&profile).map_err(|e| e.to_string())?;
    let mut manager = state.write().await;
    manager
        .add_profile(profile)
        .await
        .map_err(|e| e.to_string())
}

pub async fn update_profile(
    id: String,
    profile: Profile,
    state: State<'_, ProfileState>,
) -> Result<Profile, String> {
    crate::s3::client::validate_profile_compat(&profile).map_err(|e| e.to_string())?;
    let mut manager = state.write().await;
    manager
        .update_profile(&id, profile)
        .await
        .map_err(|e| e.to_string())
}

pub async fn delete_profile(id: String, state: State<'_, ProfileState>) -> Result<(), String> {
    let mut manager = state.write().await;
    manager.delete_profile(&id).await.map_err(|e| e.to_string())
}

pub async fn set_active_profile(id: String, state: State<'_, ProfileState>) -> Result<(), String> {
    let mut manager = state.write().await;
    manager
        .set_active_profile(&id)
        .await
        .map_err(|e| e.to_string())
}

pub async fn get_active_profile(state: State<'_, ProfileState>) -> Result<Option<Profile>, String> {
    let manager = state.read().await;
    manager
        .get_active_profile()
        .await
        .map_err(|e| e.to_string())
}

/// Checks that a profile can read one bucket, preserving structured
/// [`crate::error::AppError`] variants (such as [`AppError::MissingCredentials`]).
pub async fn test_bucket_access_typed(
    profile: Profile,
    bucket: String,
    prefix: String,
    state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> crate::error::Result<TestConnectionResult> {
    crate::s3::client::validate_profile_compat(&profile)?;
    crate::s3::client::ensure_bucket_allowed(&profile, &bucket)?;
    let profile = state.read().await.resolve_profile_for_test(profile)?;
    super::network::refresh_ca_bundle_if_changed(state.inner(), s3_state.inner()).await?;
    let network = s3_state.read().await.network_runtime();
    let sdk_config =
        crate::s3::client::load_sdk_config_with_network(&profile, None, &network).await?;
    let resolved_region = sdk_config
        .region()
        .map(|region| region.as_ref().to_string())
        .or_else(|| profile.region.clone());
    let client = crate::s3::client::client_from_sdk_config(&sdk_config, &profile);
    let request = client
        .list_objects_v2()
        .bucket(&bucket)
        .prefix(&prefix)
        .max_keys(1);
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::s3::listing::send(&client, request),
    )
    .await;
    Ok(match outcome {
        Ok(Ok(_)) => TestConnectionResult {
            success: true,
            message: format!("Bucket '{bucket}' is reachable."),
            region: resolved_region,
            bucket_count: None,
        },
        Ok(Err(error)) => TestConnectionResult {
            success: false,
            message: aws_sdk_s3::error::DisplayErrorContext(&error).to_string(),
            region: resolved_region,
            bucket_count: None,
        },
        Err(_) => TestConnectionResult {
            success: false,
            message: "The storage service did not answer within 20 seconds.".into(),
            region: resolved_region,
            bucket_count: None,
        },
    })
}

/// Checks that a profile can read one bucket, for credentials that are not
/// allowed to list buckets. Lists at most one key under `prefix`.
pub async fn test_bucket_access(
    profile: Profile,
    bucket: String,
    prefix: String,
    state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<TestConnectionResult, String> {
    test_bucket_access_typed(profile, bucket, prefix, state, s3_state)
        .await
        .map_err(|e| e.to_string())
}

/// Tests a connection draft, preserving structured [`crate::error::AppError`]
/// variants (such as [`AppError::MissingCredentials`]) before any network I/O.
pub async fn test_connection_typed(
    profile: Profile,
    state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> crate::error::Result<TestConnectionResult> {
    use aws_sdk_s3::error::ProvideErrorMetadata;

    crate::s3::client::validate_profile_compat(&profile)?;
    if profile.compat.addressing == crate::credentials::Addressing::BucketDomain {
        let bucket = profile
            .compat
            .bound_bucket()
            .ok_or_else(|| {
                crate::error::AppError::ConfigError(
                    "Bucket-bound custom domain requires a bucket name.".to_string(),
                )
            })?
            .to_string();
        let prefix = profile.compat.default_prefix.clone().unwrap_or_default();
        return test_bucket_access_typed(profile, bucket, prefix, state, s3_state).await;
    }

    let profile = state.read().await.resolve_profile_for_test(profile)?;
    super::network::refresh_ca_bundle_if_changed(state.inner(), s3_state.inner()).await?;
    let network = s3_state.read().await.network_runtime();
    let sdk_config =
        crate::s3::client::load_sdk_config_with_network(&profile, None, &network).await?;

    if let Some(provider) = sdk_config.credentials_provider() {
        if let Err(err) = provider.provide_credentials().await {
            let message = match &profile.credential_type {
                crate::credentials::CredentialType::SharedConfig { profile_name } => {
                    let name = profile_name.as_deref().unwrap_or("default");
                    format!(
                        "Could not load credentials for AWS profile '{name}': {err}. If this is an IAM Identity Center (SSO) profile, choose Sign in with AWS SSO or run `aws sso login --profile {name}`, then retry."
                    )
                }
                _ => format!("Could not load AWS credentials: {err}"),
            };

            return Ok(TestConnectionResult {
                success: false,
                message,
                region: None,
                bucket_count: None,
            });
        }
    }

    let resolved_region = sdk_config
        .region()
        .map(|region| region.as_ref().to_string())
        .or_else(|| profile.region.clone())
        .unwrap_or_else(|| "us-east-1".to_string());
    let client = crate::s3::client::client_from_sdk_config(&sdk_config, &profile);

    // Test connection by listing buckets
    match client.list_buckets().send().await {
        Ok(response) => {
            let bucket_count = response.buckets().len();
            Ok(TestConnectionResult {
                success: true,
                message: format!("Connected successfully! Found {} bucket(s)", bucket_count),
                region: Some(resolved_region),
                bucket_count: Some(bucket_count),
            })
        }
        Err(e) => {
            let error_string = e.to_string();

            // Check for dispatch failure - common with S3-compatible providers
            // when the endpoint URL is malformed or unreachable
            if error_string.contains("dispatch failure") {
                return Ok(TestConnectionResult {
                    success: false,
                    message: "Connection failed: Could not reach the endpoint. Please verify the endpoint URL is correct (e.g., https://us-east-1.linodeobjects.com) and that your network can reach it.".to_string(),
                    region: None,
                    bucket_count: None,
                });
            }

            let s3_err = e.as_service_error();
            let code = s3_err.and_then(|s| s.code()).unwrap_or("Unknown");
            let message = s3_err.and_then(|s| s.message()).unwrap_or("No message");

            // If it's an AccessDenied, it means the CREDENTIALS are correct, but the user
            // lacks permission to list all buckets. We can still consider this "connected".
            if code == "AccessDenied" || code == "403" {
                return Ok(TestConnectionResult {
                    success: true,
                    message: "Connected! (Note: You are authenticated, but lack permission to list all buckets. You may need to enter bucket names manually or use a direct link.)".to_string(),
                    region: Some(resolved_region),
                    bucket_count: Some(0),
                });
            }

            Ok(TestConnectionResult {
                success: false,
                message: format!("Connection failed: {}: {}", code, message),
                region: None,
                bucket_count: None,
            })
        }
    }
}

pub async fn test_connection(
    profile: Profile,
    state: State<'_, ProfileState>,
    s3_state: State<'_, S3State>,
) -> Result<TestConnectionResult, String> {
    test_connection_typed(profile, state, s3_state)
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DiscoveredProfile {
    pub name: String,
    pub region: Option<String>,
    pub is_sso: bool,
}

#[derive(Debug, Clone, Copy)]
enum ProfileFileKind {
    Credentials,
    Config,
}

#[derive(Debug, Default)]
struct LocalProfileMetadata {
    region: Option<String>,
    is_sso: bool,
}

fn profile_name_from_section(section: &str, kind: ProfileFileKind) -> Option<String> {
    let section = section.trim();
    if section.is_empty() {
        return None;
    }

    match kind {
        ProfileFileKind::Credentials => Some(section.to_string()),
        ProfileFileKind::Config => {
            if section == "default" {
                Some(section.to_string())
            } else if let Some(name) = section.strip_prefix("profile ") {
                let name = name.trim();
                (!name.is_empty()).then(|| name.to_string())
            } else {
                // Sections such as [sso-session name] and [services name]
                // configure profiles but are not themselves selectable profiles.
                None
            }
        }
    }
}

fn parse_profile_file(
    content: &str,
    kind: ProfileFileKind,
    profiles: &mut HashMap<String, LocalProfileMetadata>,
) {
    let mut current_profile: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|value| value.split_once(']'))
            .map(|(section, _)| section)
        {
            current_profile = profile_name_from_section(section, kind);
            if let Some(name) = &current_profile {
                profiles.entry(name.clone()).or_default();
            }
            continue;
        }

        let Some(profile_name) = &current_profile else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let metadata = profiles.entry(profile_name.clone()).or_default();

        match key.as_str() {
            "region" if !value.is_empty() => metadata.region = Some(value.to_string()),
            "sso_session" | "sso_start_url" if !value.is_empty() => metadata.is_sso = true,
            _ => {}
        }
    }
}

fn local_profile_files() -> Result<Vec<(PathBuf, ProfileFileKind)>, String> {
    let home = dirs::home_dir().ok_or("Could not find home directory")?;
    let credentials = std::env::var_os("AWS_SHARED_CREDENTIALS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".aws").join("credentials"));
    let config = std::env::var_os("AWS_CONFIG_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".aws").join("config"));

    Ok(vec![
        (credentials, ProfileFileKind::Credentials),
        (config, ProfileFileKind::Config),
    ])
}

pub async fn discover_local_profiles() -> Result<Vec<DiscoveredProfile>, String> {
    let mut profiles: HashMap<String, LocalProfileMetadata> = HashMap::new();

    for (path, kind) in local_profile_files()? {
        log::info!("Checking AWS credentials path: {:?}", path);
        if !path.exists() {
            log::info!("Path does not exist.");
            continue;
        }

        log::info!("Path exists, reading content...");
        match std::fs::read_to_string(&path) {
            Ok(content) => parse_profile_file(&content, kind, &mut profiles),
            Err(err) => log::warn!("Could not read AWS profile file {:?}: {}", path, err),
        }
    }

    if profiles.is_empty() {
        log::info!("No profiles found, defaulting to 'default'");
        profiles.insert("default".to_string(), LocalProfileMetadata::default());
    }

    let mut result: Vec<DiscoveredProfile> = profiles
        .into_iter()
        .map(|(name, metadata)| DiscoveredProfile {
            name,
            region: metadata.region,
            is_sso: metadata.is_sso,
        })
        .collect();

    result.sort_by(|a, b| a.name.cmp(&b.name));

    log::info!("Found total of {} profiles", result.len());

    Ok(result)
}

const AWS_CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const SSO_LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SSO_CAPTURE_LIMIT_BYTES: usize = 16 * 1024;
const SSO_LINE_LIMIT_BYTES: usize = 4 * 1024;
const SSO_MAX_EVENTS: usize = 200;

/// Live output emitted while `aws sso login` is running, so the interface can
/// display verification URLs and device codes immediately.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SsoLoginEvent {
    pub session_id: String,
    pub profile_name: String,
    pub line: String,
    pub url: Option<String>,
    pub user_code: Option<String>,
}

fn aws_cli_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |path: PathBuf| {
        if seen.insert(path.clone()) {
            candidates.push(path);
        }
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            #[cfg(target_os = "windows")]
            {
                push_unique(dir.join("aws.exe"));
                push_unique(dir.join("aws.cmd"));
            }
            #[cfg(not(target_os = "windows"))]
            {
                push_unique(dir.join("aws"));
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        for variable in ["ProgramFiles", "ProgramW6432"] {
            if let Some(root) = std::env::var_os(variable) {
                push_unique(PathBuf::from(root).join("Amazon/AWSCLIV2/aws.exe"));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        push_unique(PathBuf::from("/opt/homebrew/bin/aws"));
        push_unique(PathBuf::from("/usr/local/bin/aws"));
    }

    #[cfg(target_os = "linux")]
    {
        push_unique(PathBuf::from("/usr/local/bin/aws"));
        push_unique(PathBuf::from("/usr/bin/aws"));
    }

    candidates
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AwsCliProbe {
    V2,
    V1,
    Other,
    Cancelled,
}

async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            break;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn probe_aws_cli_candidate(
    path: &Path,
    timeout: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> AwsCliProbe {
    if *cancel.borrow() {
        return AwsCliProbe::Cancelled;
    }
    if !path.is_file() {
        return AwsCliProbe::Other;
    }
    let mut command = tokio::process::Command::new(path);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return AwsCliProbe::Other;
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read_out = tokio::spawn(async move {
        match stdout {
            Some(s) => read_bounded_stream(s, 4096).await,
            None => Vec::new(),
        }
    });
    let read_err = tokio::spawn(async move {
        match stderr {
            Some(s) => read_bounded_stream(s, 4096).await,
            None => Vec::new(),
        }
    });
    let status = tokio::select! {
        res = child.wait() => match res {
            Ok(status) => status,
            Err(_) => {
                read_out.abort();
                read_err.abort();
                return AwsCliProbe::Other;
            }
        },
        _ = wait_for_cancel(cancel) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            read_out.abort();
            read_err.abort();
            return AwsCliProbe::Cancelled;
        }
        _ = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            read_out.abort();
            read_err.abort();
            return AwsCliProbe::Other;
        }
    };
    let out = tokio::time::timeout(Duration::from_secs(1), read_out)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let err = tokio::time::timeout(Duration::from_secs(1), read_err)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    if !status.success() {
        return AwsCliProbe::Other;
    }
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    if combined.contains("aws-cli/2.") {
        AwsCliProbe::V2
    } else if combined.contains("aws-cli/1.") {
        AwsCliProbe::V1
    } else {
        AwsCliProbe::Other
    }
}

async fn read_bounded_stream<R: AsyncRead + Unpin>(reader: R, limit: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut reader = reader;
    let mut out = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = n.min(limit - out.len());
                    out.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    out
}

async fn find_aws_cli_v2(
    candidates: Vec<PathBuf>,
    timeout: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> Result<PathBuf, String> {
    let mut saw_v1 = false;
    for candidate in candidates {
        match probe_aws_cli_candidate(&candidate, timeout, cancel).await {
            AwsCliProbe::V2 => return Ok(candidate),
            AwsCliProbe::V1 => saw_v1 = true,
            AwsCliProbe::Other => {}
            AwsCliProbe::Cancelled => return Err("AWS SSO sign-in was cancelled".to_string()),
        }
    }
    if saw_v1 {
        Err("AWS CLI v1 was found, but AWS SSO sign-in requires AWS CLI v2. Install AWS CLI v2, then retry.".to_string())
    } else {
        Err("AWS CLI v2 was not found. Install it, then run `aws sso login --profile <name>` or try this button again.".to_string())
    }
}

fn parse_sso_hints(line: &str) -> (Option<String>, Option<String>) {
    let mut url = None;
    let mut user_code = None;
    for raw in line.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | '.' | ';'
            )
        });
        if url.is_none() && (token.starts_with("https://") || token.starts_with("http://")) {
            url = Some(token.to_string());
            if let Some((_, query)) = token.split_once('?') {
                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        if k == "user_code" && is_device_code(v) {
                            user_code = Some(v.to_string());
                        }
                    }
                }
            }
        }
        if user_code.is_none() && is_device_code(token) {
            user_code = Some(token.to_string());
        }
    }
    (url, user_code)
}

fn is_device_code(token: &str) -> bool {
    let Some((left, right)) = token.split_once('-') else {
        return false;
    };
    left.len() == 4
        && right.len() == 4
        && left
            .bytes()
            .chain(right.bytes())
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && left
            .bytes()
            .chain(right.bytes())
            .any(|b| b.is_ascii_uppercase())
}

async fn drain_sso_pipe<R: AsyncRead + Unpin>(
    reader: R,
    session_id: String,
    profile_name: String,
    app: AppHandle,
    progress_tx: Option<mpsc::UnboundedSender<SsoLoginEvent>>,
    emitted_count: Arc<std::sync::atomic::AtomicUsize>,
) -> Vec<u8> {
    let mut reader = BufReader::new(reader);
    let mut captured = Vec::new();
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let mut eof = false;
        let mut truncated = false;
        loop {
            let available = match reader.fill_buf().await {
                Ok(buf) => buf,
                Err(_) => {
                    eof = true;
                    break;
                }
            };
            if available.is_empty() {
                eof = true;
                break;
            }
            let pos = available.iter().position(|&b| b == b'\n' || b == b'\r');
            let (slice, consumed, done) = match pos {
                Some(idx) => (&available[..idx], idx + 1, true),
                None => (available, available.len(), false),
            };
            if !truncated {
                let remaining = SSO_LINE_LIMIT_BYTES.saturating_sub(line_buf.len());
                if slice.len() <= remaining {
                    line_buf.extend_from_slice(slice);
                } else {
                    line_buf.extend_from_slice(&slice[..remaining]);
                    truncated = true;
                }
            }
            if captured.len() < SSO_CAPTURE_LIMIT_BYTES {
                let cap_rem = SSO_CAPTURE_LIMIT_BYTES - captured.len();
                let take = slice.len().min(cap_rem);
                captured.extend_from_slice(&slice[..take]);
                if done && captured.len() < SSO_CAPTURE_LIMIT_BYTES {
                    captured.push(b'\n');
                }
            }
            reader.consume(consumed);
            if done {
                break;
            }
        }

        let trimmed = String::from_utf8_lossy(&line_buf).trim().to_string();
        if !trimmed.is_empty()
            && emitted_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < SSO_MAX_EVENTS
        {
            let (url, user_code) = parse_sso_hints(&trimmed);
            let event = SsoLoginEvent {
                session_id: session_id.clone(),
                profile_name: profile_name.clone(),
                line: trimmed,
                url,
                user_code,
            };
            let _ = app.emit("sso-login-output", &event);
            if let Some(tx) = &progress_tx {
                let _ = tx.send(event);
            }
        }
        if eof {
            break;
        }
    }

    captured
}

fn concise_cli_error(output: &[u8]) -> String {
    let message = String::from_utf8_lossy(output).trim().to_string();
    if message.chars().count() > 2_000 {
        format!("{}…", message.chars().take(2_000).collect::<String>())
    } else {
        message
    }
}

fn strip_aws_comment(line: &str) -> &str {
    let trimmed = line.trim_start();
    if trimmed.starts_with('[') {
        return trimmed.split(['#', ';']).next().unwrap_or("");
    }
    let mut prev_space = true;
    for (idx, ch) in line.char_indices() {
        if matches!(ch, '#' | ';') && prev_space {
            return &line[..idx];
        }
        prev_space = ch.is_whitespace();
    }
    line
}

#[derive(Default)]
struct AwsProfileLinks {
    sso_session: Option<String>,
    has_sso_config: bool,
    source_profile: Option<String>,
}

fn parse_aws_profile_links(config: &str, credentials: &str) -> HashMap<String, AwsProfileLinks> {
    let mut metas: HashMap<String, AwsProfileLinks> = HashMap::new();
    for (text, kind) in [
        (config, ProfileFileKind::Config),
        (credentials, ProfileFileKind::Credentials),
    ] {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut current: Option<String> = None;
        for raw_line in text.lines() {
            let line = strip_aws_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(section) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                current = profile_name_from_section(section, kind);
                if let Some(name) = &current {
                    metas.entry(name.clone()).or_default();
                }
                continue;
            }
            let Some(name) = &current else {
                continue;
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            let entry = metas.entry(name.clone()).or_default();
            match key.as_str() {
                "sso_session" => {
                    entry.has_sso_config = true;
                    entry.sso_session.get_or_insert_with(|| value.to_string());
                }
                "sso_start_url" | "sso_account_id" | "sso_role_name" => {
                    entry.has_sso_config = true;
                }
                "source_profile" => {
                    entry
                        .source_profile
                        .get_or_insert_with(|| value.to_string());
                }
                _ => {}
            }
        }
    }
    metas
}

fn read_local_aws_files() -> (String, String) {
    match local_profile_files() {
        Ok(files) => {
            let mut config = String::new();
            let mut creds = String::new();
            for (path, kind) in files {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    match kind {
                        ProfileFileKind::Config => config = content,
                        ProfileFileKind::Credentials => creds = content,
                    }
                }
            }
            (config, creds)
        }
        Err(_) => (String::new(), String::new()),
    }
}

/// Resolves the profile to pass to `aws sso login --profile`.
///
/// AWS CLI v2 does not follow `source_profile` on `aws sso login` (aws/aws-cli#7632),
/// so a role-assuming profile chaining through an SSO `source_profile` must sign in
/// using the ancestor profile that actually carries the SSO configuration.
fn resolve_sso_login_profile(target: &str, config: &str, credentials: &str) -> String {
    let metas = parse_aws_profile_links(config, credentials);
    let mut visited = HashSet::new();
    let mut current = target.to_string();
    while visited.insert(current.clone()) {
        let Some(meta) = metas.get(&current) else {
            break;
        };
        if meta.has_sso_config {
            return current;
        }
        let Some(next) = &meta.source_profile else {
            break;
        };
        current = next.clone();
    }
    target.to_string()
}

/// Computes every AWS profile name affected when `target` finishes `aws sso login`:
/// `target` itself, any profile sharing its `sso_session`, its `source_profile`
/// ancestors, and any profile that chains through `source_profile` to any of them.
fn related_aws_profiles(target: &str, config: &str, credentials: &str) -> HashSet<String> {
    let metas = parse_aws_profile_links(config, credentials);

    let mut affected = HashSet::new();
    affected.insert(target.to_string());
    let mut sessions: HashSet<String> = HashSet::new();

    // Propagate across shared sso_session and source_profile links in both
    // directions until a fixed point is reached.
    loop {
        let before = affected.len() + sessions.len();
        let snapshot: Vec<String> = affected.iter().cloned().collect();
        for name in snapshot {
            if let Some(meta) = metas.get(&name) {
                if let Some(session) = &meta.sso_session {
                    sessions.insert(session.clone());
                }
                if let Some(source) = &meta.source_profile {
                    affected.insert(source.clone());
                }
            }
        }
        for (name, meta) in &metas {
            if meta
                .sso_session
                .as_ref()
                .is_some_and(|s| sessions.contains(s))
                || meta
                    .source_profile
                    .as_ref()
                    .is_some_and(|src| affected.contains(src))
            {
                affected.insert(name.clone());
            }
        }
        if affected.len() + sessions.len() == before {
            break;
        }
    }

    affected
}

async fn invalidate_matching_sso_profiles(
    aws_profile_name: &str,
    profile_state: &ProfileState,
    s3_state: &S3State,
) {
    let (config_text, creds_text) = read_local_aws_files();

    let affected = related_aws_profiles(aws_profile_name, &config_text, &creds_text);
    let saved_profiles = match profile_state.read().await.list_profiles().await {
        Ok(profiles) => profiles,
        Err(_) => return,
    };

    let s3 = s3_state.read().await;
    for profile in saved_profiles {
        if let CredentialType::SharedConfig { profile_name } = &profile.credential_type {
            let aws_name = profile_name.as_deref().unwrap_or("default");
            if affected.contains(aws_name) {
                s3.invalidate_profile(&profile.id);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_sso_login_command(
    cli_path: &Path,
    args: &[&str],
    profile_name: &str,
    session_id: &str,
    app: AppHandle,
    progress_tx: Option<mpsc::UnboundedSender<SsoLoginEvent>>,
    mut cancel: watch::Receiver<bool>,
    timeout: Duration,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err("AWS SSO sign-in was cancelled".to_string());
    }

    let mut command = tokio::process::Command::new(cli_path);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = command.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            "AWS CLI v2 was not found. Install it, then run `aws sso login --profile <name>` or try this button again.".to_string()
        } else {
            format!("Could not start AWS CLI: {err}")
        }
    })?;

    let emitted_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stdout_task = child.stdout.take().map(|pipe| {
        tokio::spawn(drain_sso_pipe(
            pipe,
            session_id.to_string(),
            profile_name.to_string(),
            app.clone(),
            progress_tx.clone(),
            emitted_count.clone(),
        ))
    });
    let stderr_task = child.stderr.take().map(|pipe| {
        tokio::spawn(drain_sso_pipe(
            pipe,
            session_id.to_string(),
            profile_name.to_string(),
            app,
            progress_tx,
            emitted_count,
        ))
    });

    let wait_cancel = async {
        loop {
            if *cancel.borrow() {
                break;
            }
            if cancel.changed().await.is_err() {
                // Sender dropped without cancelling: wait indefinitely so select
                // finishes via child exit or timeout.
                std::future::pending::<()>().await;
            }
        }
    };

    let status = tokio::select! {
        res = child.wait() => res.map_err(|err| format!("Could not wait for AWS CLI: {err}"))?,
        _ = wait_cancel => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            if let Some(t) = stdout_task { t.abort(); }
            if let Some(t) = stderr_task { t.abort(); }
            return Err("AWS SSO sign-in was cancelled".to_string());
        }
        _ = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            if let Some(t) = stdout_task { t.abort(); }
            if let Some(t) = stderr_task { t.abort(); }
            return Err("AWS SSO sign-in timed out after 10 minutes".to_string());
        }
    };

    let stdout = match stdout_task {
        Some(t) => tokio::time::timeout(Duration::from_secs(2), t)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr = match stderr_task {
        Some(t) => tokio::time::timeout(Duration::from_secs(2), t)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
        None => Vec::new(),
    };

    if status.success() {
        Ok(format!(
            "AWS SSO sign-in completed for profile '{profile_name}'"
        ))
    } else {
        let stderr = concise_cli_error(&stderr);
        let stdout = concise_cli_error(&stdout);
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(if detail.is_empty() {
            format!("AWS SSO sign-in failed with status {status}")
        } else {
            format!("AWS SSO sign-in failed: {detail}")
        })
    }
}

pub async fn login_sso_with_progress(
    profile_name: String,
    session_id: String,
    app: AppHandle,
    progress_tx: Option<mpsc::UnboundedSender<SsoLoginEvent>>,
    mut cancel: watch::Receiver<bool>,
    profile_state: Option<State<'_, ProfileState>>,
    s3_state: Option<State<'_, S3State>>,
) -> Result<String, String> {
    let profile_name = profile_name.trim().to_string();
    if profile_name.is_empty() {
        return Err("AWS profile name is required".to_string());
    }

    let cli_path =
        find_aws_cli_v2(aws_cli_candidates(), AWS_CLI_PROBE_TIMEOUT, &mut cancel).await?;
    let (config_text, creds_text) = read_local_aws_files();
    let login_profile = resolve_sso_login_profile(&profile_name, &config_text, &creds_text);
    let args = ["sso", "login", "--profile", login_profile.as_str()];
    let message = run_sso_login_command(
        &cli_path,
        &args,
        &profile_name,
        &session_id,
        app,
        progress_tx,
        cancel,
        SSO_LOGIN_TIMEOUT,
    )
    .await?;

    if let (Some(profiles), Some(s3)) = (profile_state, s3_state) {
        invalidate_matching_sso_profiles(&profile_name, profiles.inner(), s3.inner()).await;
    }

    Ok(message)
}

pub async fn login_sso(profile_name: String) -> Result<String, String> {
    let (_tx, cancel) = watch::channel(false);
    login_sso_with_progress(
        profile_name,
        String::new(),
        AppHandle::detached(),
        None,
        cancel,
        None,
        None,
    )
    .await
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EnvironmentCheck {
    pub has_access_key: bool,
    pub has_secret_key: bool,
    pub has_session_token: bool,
    pub region: Option<String>,
}

pub async fn check_aws_environment() -> Result<EnvironmentCheck, String> {
    Ok(EnvironmentCheck {
        has_access_key: std::env::var("AWS_ACCESS_KEY_ID").is_ok(),
        has_secret_key: std::env::var("AWS_SECRET_ACCESS_KEY").is_ok(),
        has_session_token: std::env::var("AWS_SESSION_TOKEN").is_ok(),
        region: std::env::var("AWS_REGION")
            .ok()
            .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_profile_file, LocalProfileMetadata, ProfileFileKind};
    use std::collections::HashMap;

    #[test]
    fn discovery_marks_sso_profiles_and_skips_support_sections() {
        let config = r#"
            [profile engineering]
            sso_session = company
            sso_account_id = 123456789012
            sso_role_name = Developer
            region = ap-southeast-2

            [sso-session company]
            sso_start_url = https://example.awsapps.com/start
            sso_region = us-east-1

            [services local]
            s3 =
              endpoint_url = http://localhost:9000
        "#;
        let mut profiles: HashMap<String, LocalProfileMetadata> = HashMap::new();

        parse_profile_file(config, ProfileFileKind::Config, &mut profiles);

        assert_eq!(profiles.len(), 1);
        let engineering = profiles.get("engineering").unwrap();
        assert!(engineering.is_sso);
        assert_eq!(engineering.region.as_deref(), Some("ap-southeast-2"));
        assert!(!profiles.contains_key("sso-session company"));
        assert!(!profiles.contains_key("services local"));
    }

    #[test]
    fn discovery_merges_credentials_and_config_profile_data() {
        let mut profiles: HashMap<String, LocalProfileMetadata> = HashMap::new();
        parse_profile_file(
            "[archive]\naws_access_key_id = test",
            ProfileFileKind::Credentials,
            &mut profiles,
        );
        parse_profile_file(
            "[profile archive]\nregion = eu-west-1",
            ProfileFileKind::Config,
            &mut profiles,
        );

        assert_eq!(profiles.len(), 1);
        assert_eq!(
            profiles.get("archive").unwrap().region.as_deref(),
            Some("eu-west-1")
        );
    }

    #[test]
    fn parse_sso_hints_extracts_url_and_device_code() {
        assert_eq!(
            super::parse_sso_hints(
                "https://device.sso.us-east-1.amazonaws.com/?user_code=WXYZ-1234"
            ),
            (
                Some("https://device.sso.us-east-1.amazonaws.com/?user_code=WXYZ-1234".into()),
                Some("WXYZ-1234".into())
            )
        );
        assert_eq!(
            super::parse_sso_hints("Then enter the code: ABCD-EFGH."),
            (None, Some("ABCD-EFGH".into()))
        );
        // Pure dates like 2026-1128 must not be misidentified as device codes.
        assert_eq!(super::parse_sso_hints("Date 2026-1128"), (None, None));
    }

    #[test]
    fn related_aws_profiles_includes_shared_session_and_source_chains() {
        let config = "\
[profile corp]
sso_session = company
region = ap-northeast-1

[profile prod]
sso_session = company

[profile admin]
role_arn = arn:aws:iam::123456789012:role/Admin
source_profile = corp

[profile sub-admin]
role_arn = arn:aws:iam::123456789012:role/Sub
source_profile = admin

[profile unrelated]
region = us-east-1
";
        let related = super::related_aws_profiles("corp", config, "");
        assert!(related.contains("corp"));
        assert!(related.contains("prod"));
        assert!(related.contains("admin"));
        assert!(related.contains("sub-admin"));
        assert!(!related.contains("unrelated"));

        // Logging in via the chained role profile also invalidates the root & siblings.
        let via_admin = super::related_aws_profiles("admin", config, "");
        assert!(via_admin.contains("corp"));
        assert!(via_admin.contains("prod"));
        assert!(via_admin.contains("admin"));
        assert!(via_admin.contains("sub-admin"));
        assert!(!via_admin.contains("unrelated"));

        // Chained role profiles must resolve to the ancestor carrying SSO settings.
        assert_eq!(
            super::resolve_sso_login_profile("sub-admin", config, ""),
            "corp"
        );
        assert_eq!(
            super::resolve_sso_login_profile("admin", config, ""),
            "corp"
        );
        assert_eq!(super::resolve_sso_login_profile("corp", config, ""), "corp");
        // Cyclic source_profile references terminate safely.
        let cyclic = "[profile a]\nsource_profile = b\n[profile b]\nsource_profile = a\n";
        assert_eq!(super::resolve_sso_login_profile("a", cyclic, ""), "a");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aws_cli_probe_skips_v1_and_selects_v2() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let v1 = dir.path().join("aws-v1");
        let bad = dir.path().join("aws-nonexec");
        let v2 = dir.path().join("aws-v2");
        let hang = dir.path().join("aws-hang");
        std::fs::write(&v1, "#!/bin/sh\necho 'aws-cli/1.32.0 Python/3.11' >&2\n").unwrap();
        std::fs::write(&bad, "#!/bin/sh\necho 'aws-cli/2.15.0'\n").unwrap();
        std::fs::write(&v2, "#!/bin/sh\necho 'aws-cli/2.17.1 Python/3.12'\n").unwrap();
        std::fs::write(&hang, "#!/bin/sh\nsleep 10\n").unwrap();
        std::fs::set_permissions(&v1, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&v2, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        let chosen = super::find_aws_cli_v2(
            vec![v1.clone(), bad.clone(), v2.clone()],
            std::time::Duration::from_secs(3),
            &mut rx,
        )
        .await
        .unwrap();
        assert_eq!(chosen, v2);

        // Only v1 present -> actionable v1 error.
        let err = super::find_aws_cli_v2(vec![v1], std::time::Duration::from_secs(3), &mut rx)
            .await
            .unwrap_err();
        assert!(err.contains("v1") && err.contains("v2"), "{err}");

        // Cancellation interrupts a slow/hanging CLI probe promptly.
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            super::find_aws_cli_v2(
                vec![hang],
                std::time::Duration::from_secs(10),
                &mut cancel_rx,
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let _ = cancel_tx.send(true);
        let cancelled = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("probe cancellation must finish promptly")
            .unwrap()
            .unwrap_err();
        assert!(cancelled.contains("cancelled"), "{cancelled}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sso_login_streams_output_drains_large_pipes_and_supports_cancel() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-aws");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             echo 'Open https://device.sso.us-east-1.amazonaws.com/'\n\
             echo 'Then enter the code: ABCD-EFGH' >&2\n\
             # Write >128 KiB to both stdout and stderr to ensure no pipe deadlock.\n\
             i=0; while [ $i -lt 200 ]; do\n\
               printf '%0800d\\n' $i\n\
               printf '%0800d\\n' $i >&2\n\
               i=$((i+1))\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let msg = super::run_sso_login_command(
            &script,
            &[],
            "corp",
            "sess-1",
            crate::host::AppHandle::detached(),
            Some(tx),
            cancel_rx,
            std::time::Duration::from_secs(15),
        )
        .await
        .unwrap();
        assert!(msg.contains("corp"), "{msg}");
        let mut saw_url = false;
        let mut saw_code = false;
        while let Ok(ev) = rx.try_recv() {
            if ev.url.as_deref() == Some("https://device.sso.us-east-1.amazonaws.com/") {
                saw_url = true;
            }
            if ev.user_code.as_deref() == Some("ABCD-EFGH") {
                saw_code = true;
            }
        }
        assert!(saw_url && saw_code, "url={saw_url} code={saw_code}");

        // Cancellation must kill and reap a long-running login child promptly.
        let sleeper = dir.path().join("fake-aws-slow");
        std::fs::write(&sleeper, "#!/bin/sh\necho 'Waiting...'\nsleep 30\n").unwrap();
        std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn({
            let sleeper = sleeper.clone();
            async move {
                super::run_sso_login_command(
                    &sleeper,
                    &[],
                    "corp",
                    "sess-2",
                    crate::host::AppHandle::detached(),
                    None,
                    cancel_rx,
                    std::time::Duration::from_secs(30),
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let _ = cancel_tx.send(true);
        let err = tokio::time::timeout(std::time::Duration::from_secs(3), handle)
            .await
            .expect("cancellation must complete promptly")
            .unwrap()
            .unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
    }

    #[tokio::test]
    async fn sso_invalidation_targets_internal_profile_ids_for_all_matching_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::credentials::ProfileManager::new(dir.path().to_path_buf(), true).unwrap(),
        ));
        let s3 = std::sync::Arc::new(tokio::sync::RwLock::new(crate::s3::S3ClientManager::new()));

        let p_corp = profiles
            .write()
            .await
            .add_profile(crate::credentials::Profile::new(
                "Corp".into(),
                crate::credentials::CredentialType::SharedConfig {
                    profile_name: Some("corp".into()),
                },
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();
        let p_other = profiles
            .write()
            .await
            .add_profile(crate::credentials::Profile::new(
                "Other".into(),
                crate::credentials::CredentialType::SharedConfig {
                    profile_name: Some("other".into()),
                },
                Some("us-east-1".into()),
            ))
            .await
            .unwrap();

        {
            let mgr = s3.read().await;
            mgr.set_bucket_region(&p_corp, "b1", "ap-northeast-1".into());
            mgr.set_bucket_region(&p_other, "b2", "eu-west-1".into());
        }

        // Invalidate using AWS profile name "corp": must invalidate p_corp.id (UUID), NOT p_other.
        super::invalidate_matching_sso_profiles("corp", &profiles, &s3).await;
        let mgr = s3.read().await;
        assert!(mgr.get_bucket_region(&p_corp, "b1").is_none());
        assert_eq!(
            mgr.get_bucket_region(&p_other, "b2").as_deref(),
            Some("eu-west-1")
        );
    }
}
