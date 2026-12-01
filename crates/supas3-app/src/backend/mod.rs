// SPDX-License-Identifier: AGPL-3.0-or-later
//! Owns the Tokio runtime and the storage backend, and carries requests from
//! the interface to them.

mod buckets;
mod config_bundle;
mod files;
mod listing;
mod moves;
mod network;
mod objects;
mod profiles;
mod sync_jobs;
mod transfers;

#[cfg(test)]
mod tests;

pub use transfers::AutoRetry;

/// Structured error classification preserved across the core→app boundary so
/// UI surfaces can react to missing credentials or archived objects without
/// matching English text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendErrorKind {
    MissingCredentials,
    ArchiveBlocked,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    pub kind: BackendErrorKind,
    pub message: String,
}

impl BackendError {
    pub fn from_core(error: supas3_core::error::AppError) -> Self {
        let kind = match &error {
            supas3_core::error::AppError::MissingCredentials(_) => {
                BackendErrorKind::MissingCredentials
            }
            supas3_core::error::AppError::ArchiveBlocked(_) => BackendErrorKind::ArchiveBlocked,
            _ => BackendErrorKind::Other,
        };
        Self {
            kind,
            message: error.to_string(),
        }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self {
            kind: BackendErrorKind::Other,
            message: message.into(),
        }
    }

    pub fn is_missing_credentials(&self) -> bool {
        self.kind == BackendErrorKind::MissingCredentials
    }

    #[allow(dead_code)]
    pub fn is_archive_blocked(&self) -> bool {
        self.kind == BackendErrorKind::ArchiveBlocked
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

use crate::settings::TransferSettings;
use anyhow::{Context as _, Result};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use supas3_core::commands::{buckets as buckets_cmd, profiles as profiles_cmd};
use supas3_core::credentials::with_profile;
use supas3_core::host::EventSink;
use supas3_core::{Core, CoreOptions};

/// How long quitting waits for transfers to pause or cancel and clean up.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// The running backend: the Tokio runtime plus the storage core.
///
/// Call [`Backend::shutdown`] before the process exits. Dropping it does the
/// same, but some platforms end the process without running destructors.
pub struct Backend {
    // `None` only after shutdown.
    runtime: Option<tokio::runtime::Runtime>,
    core: Arc<Core>,
    /// Set when shutdown begins; requests made afterwards are refused.
    closing: Arc<AtomicBool>,
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Backend {
    /// Starts the backend. `events` receives transfer events; see
    /// [`EventSink`] for what it may and may not do.
    pub fn start(config_dir: PathBuf, events: EventSink) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("supas3-backend")
            .build()
            .context("could not start the backend runtime")?;
        let shown = config_dir.display().to_string();
        let options = CoreOptions { config_dir, events };
        // The folder is named: it is what the user can do something about.
        let core = runtime
            .block_on(Core::init(options))
            .map_err(|error| anyhow::anyhow!("{error} ({shown})"))?;
        Ok(Self {
            runtime: Some(runtime),
            core: Arc::new(core),
            closing: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Applies the saved transfer limits before anything is queued. If a
    /// previously configured staging directory disappeared while the app was
    /// closed, warn and fall back to the system temp dir without blocking startup.
    pub fn apply_transfer_limits(&self, limits: TransferSettings) {
        let manager = self.core.transfers();
        if let Err(error) = manager.set_bandwidth_limit(limits.bandwidth_bytes()) {
            log::warn!("could not apply the saved bandwidth limit: {error}");
        }
        manager.set_max_concurrency(limits.concurrency as usize);
        if let Err(error) = manager.set_staging_dir(limits.staging_path()) {
            log::warn!(
                "could not apply the saved staging directory; falling back to system default: {error}"
            );
            let _ = manager.set_staging_dir(None);
        }
    }

    /// A handle views use to send requests. `None` after shutdown.
    pub fn requests(&self) -> Option<Requests> {
        self.runtime.as_ref().map(|runtime| Requests {
            runtime: runtime.handle().clone(),
            core: self.core.clone(),
            closing: self.closing.clone(),
        })
    }

    /// Stops scheduled work, pauses the transfers that can go on later and
    /// cancels the rest, waits briefly for them to stop, then stops the
    /// runtime. Safe to call more than once.
    pub fn shutdown(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        // Refuse new requests first, so nothing starts writing while the
        // backend releases its files.
        self.closing.store(true, Ordering::Release);
        runtime.block_on(self.core.shutdown(SHUTDOWN_GRACE));
        // A plain runtime drop waits for blocking tasks without limit, which
        // could keep the process alive after the window is gone.
        runtime.shutdown_timeout(Duration::from_secs(2));
    }
}

/// Sets how many transfers run at once, the speed of each transfer, and the
/// optional staging directory used for large temporary files.
fn set_transfer_limits(core: &Core, limits: TransferSettings) -> Result<(), String> {
    let manager = core.transfers();
    manager
        .set_staging_dir(limits.staging_path())
        .map_err(|error| error.to_string())?;
    manager
        .set_bandwidth_limit(limits.bandwidth_bytes())
        .map_err(|error| error.to_string())?;
    manager.set_max_concurrency(limits.concurrency as usize);
    Ok(())
}

/// Tests that start a backend run one at a time: its runtime is registered
/// for the whole process, so work queued by one could land on another's.
#[cfg(test)]
pub(crate) fn one_backend_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The per-user configuration directory, for example `~/.config/supas3`.
pub fn default_config_dir() -> Result<PathBuf> {
    // Tests never read or write the user's own configuration.
    #[cfg(test)]
    return Ok(std::env::temp_dir().join(format!("supas3-test-config-{}", std::process::id())));
    #[cfg(not(test))]
    Ok(dirs::config_dir()
        .context("this system does not report a configuration directory")?
        .join("supas3"))
}

/// Whether a HEAD failed because the object is not there.
fn is_not_found(error: &str) -> bool {
    let error = error.to_lowercase();
    error.contains("notfound") || error.contains("not found") || error.contains("404")
}

/// The region a bucket is in, falling back to the connection's own region.
async fn bucket_region(core: &Arc<Core>, profile_id: &str, bucket: &str) -> String {
    let known = with_profile(
        profile_id.to_string(),
        buckets_cmd::get_bucket_region(bucket.to_string(), core.profiles(), core.s3()),
    )
    .await;
    if let Ok(region) = known {
        return region;
    }
    profiles_cmd::list_profiles(core.profiles())
        .await
        .ok()
        .and_then(|profiles| {
            profiles
                .into_iter()
                .find(|profile| profile.id == profile_id)
                .and_then(|profile| profile.region)
        })
        .unwrap_or_else(|| "us-east-1".to_string())
}

/// Sends requests to the backend. Cheap to clone; every request runs on the
/// backend runtime and can be awaited from the interface thread.
#[derive(Clone)]
pub struct Requests {
    runtime: tokio::runtime::Handle,
    core: Arc<Core>,
    closing: Arc<AtomicBool>,
}

/// The error of a request made while the backend is shutting down.
const CLOSING: &str = "The storage backend is shutting down.";

impl Requests {
    /// Runs `work` on the backend runtime. A request that cannot complete
    /// because the backend is shutting down reports that as its error.
    async fn run<T, F, Fut>(&self, work: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Core>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send,
    {
        if self.closing.load(Ordering::Acquire) {
            return Err(CLOSING.to_string());
        }
        let core = self.core.clone();
        self.runtime
            .spawn(async move { work(core).await })
            .await
            .map_err(|error| format!("The request was interrupted: {error}"))?
    }

    async fn run_typed<T, F, Fut>(&self, work: F) -> Result<T, BackendError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Core>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, BackendError>> + Send,
    {
        if self.closing.load(Ordering::Acquire) {
            return Err(BackendError::other(CLOSING));
        }
        let core = self.core.clone();
        self.runtime
            .spawn(async move { work(core).await })
            .await
            .map_err(|error| BackendError::other(format!("The request was interrupted: {error}")))?
    }

    /// Waits for a request from a thread outside the backend runtime, such
    /// as an application job.
    pub fn wait<T>(&self, request: impl Future<Output = T>) -> T {
        self.runtime.block_on(request)
    }
}
