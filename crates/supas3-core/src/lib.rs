// SPDX-License-Identifier: AGPL-3.0-or-later
//! supaS3 storage and transfer backend.
//!
//! Derived from the Brows3 backend (MIT); see `UPSTREAM.md` in the repository
//! root. This crate has no UI dependency: a host application creates a
//! [`Core`], calls the functions in [`commands`], and receives progress
//! through the [`host::EventSink`] it supplied.

pub mod commands;
pub mod credentials;
pub mod error;
pub mod fsutil;
pub mod host;
pub mod s3;
pub mod transfer;

use commands::config_bundle::ImportPreviewStore;
use commands::jobs::{JobState, JobStore};
use commands::profiles::ProfileState;
use commands::sync::SyncPlans;
use commands::transfer::TransferState;
use host::async_runtime::{JoinHandle, Registration};
use host::{AppHandle, EventSink, State};
use s3::{S3ClientManager, S3State};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use transfer::TransferManager;

/// What a host application supplies to start the backend.
pub struct CoreOptions {
    /// Directory for profiles, the transfer journal and saved jobs. Portable
    /// mode overrides it with a `data` directory next to the executable.
    pub config_dir: PathBuf,
    /// Receives backend events. See [`EventSink`] for the non-blocking contract.
    pub events: EventSink,
}

/// The running backend: shared state plus the handle used to emit events.
///
/// The command functions keep their upstream signatures and take
/// [`State`] arguments; the accessors here produce them.
///
/// Run one `Core` per process. End it with [`Core::shutdown`]; dropping it
/// without that still releases its resources but does not wait for transfers
/// to clean up.
pub struct Core {
    // Held until shutdown or drop; released when the file is closed.
    instance_lock: std::sync::Mutex<Option<std::fs::File>>,
    runtime: Registration,
    // Taken by `shutdown`, so it can run through a shared reference.
    scheduler: std::sync::Mutex<Option<JoinHandle<()>>>,
    app: AppHandle,
    data_dir: PathBuf,
    profiles: ProfileState,
    s3: S3State,
    transfers: TransferState,
    sync_plans: SyncPlans,
    import_previews: ImportPreviewStore,
    jobs: JobState,
}

impl Core {
    /// Starts the backend. Must be awaited on the Tokio runtime that backend
    /// tasks should run on; that runtime is remembered for work started later
    /// from other threads.
    pub async fn init(options: CoreOptions) -> error::Result<Self> {
        let instance_lock = lock_data_dir(&options.config_dir)?;
        let runtime = host::async_runtime::register(tokio::runtime::Handle::current());
        let app = AppHandle::new(options.events);
        let transfers: TransferState = Arc::new(TransferManager::new());

        match Self::start(&app, &transfers, options.config_dir).await {
            Ok((data_dir, profiles, s3, jobs, scheduler)) => Ok(Self {
                instance_lock: std::sync::Mutex::new(Some(instance_lock)),
                runtime,
                scheduler: std::sync::Mutex::new(Some(scheduler)),
                app,
                data_dir,
                profiles,
                s3,
                transfers,
                sync_plans: SyncPlans::default(),
                import_previews: ImportPreviewStore::default(),
                jobs,
            }),
            Err(error) => {
                // No `Core` exists to clean up in `Drop`, so undo the
                // registrations made so far.
                transfers.clear_app_handle().await;
                app.clear_managed();
                host::async_runtime::unregister(runtime);
                Err(error)
            }
        }
    }

    #[allow(clippy::type_complexity)]
    async fn start(
        app: &AppHandle,
        transfers: &TransferState,
        config_dir: PathBuf,
    ) -> error::Result<(PathBuf, ProfileState, S3State, JobState, JoinHandle<()>)> {
        let s3: S3State = Arc::new(RwLock::new(S3ClientManager::new()));
        s3.read()
            .await
            .set_upload_registry(transfers.upload_registry());
        app.manage(s3.clone());
        app.manage(transfers.clone());
        transfers.set_app_handle(app.clone()).await;

        // Credentials must be ready before any profile command can run.
        let data_dir = credentials::init(app, config_dir)?;
        let profiles = app.state::<ProfileState>().inner().clone();

        // Load persisted S3 proxy / custom CA configuration before any request runs.
        {
            let pm = profiles.read().await;
            let startup_net = Arc::new(s3::network::load_startup_network_runtime(
                pm.config_dir(),
                pm.keychain(),
            ));
            s3.read().await.set_network_runtime(startup_net);
        }

        if let Err(error) = transfers
            .configure_journal(data_dir.join("transfers.json"))
            .await
        {
            log::error!("Transfer recovery is unavailable: {error}");
        }

        let jobs_path = data_dir.join("saved-jobs.json");
        let mut jobs = JobStore::open(jobs_path.clone(), chrono::Utc::now().timestamp())
            .unwrap_or_else(|error| {
                log::error!("Saved jobs unavailable: {error}");
                JobStore::unavailable(jobs_path, error.to_string())
            });
        jobs.set_app_handle(app.clone());
        let jobs: JobState = Arc::new(tokio::sync::Mutex::new(jobs));
        app.manage(jobs.clone());
        let scheduler = commands::jobs::start_scheduler(app.clone(), jobs.clone());

        log::info!(
            "supaS3 core started: version={}, platform={}-{}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        Ok((data_dir, profiles, s3, jobs, scheduler))
    }

    /// Stops the backend in order: no new scheduled runs, cancel transfers
    /// that are queued or running, wait up to `grace` for them to wind down
    /// (a multipart upload finishes its current part so the upload can be
    /// aborted on the server), then release shared state.
    ///
    /// Cancelled transfers are recorded in the journal as cancelled. Returns
    /// how many transfers were still running when `grace` ran out. The backend
    /// must not be used afterwards.
    pub async fn shutdown(&self, grace: Duration) -> usize {
        let scheduler = self
            .scheduler
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(scheduler) = scheduler {
            scheduler.abort();
            let _ = scheduler.await;
        }
        commands::jobs::abort_launches(&self.jobs).await;
        self.jobs.lock().await.clear_app_handle();

        // Stop dispatching new queued work before pausing/cancelling active jobs.
        self.transfers.begin_shutdown().await;

        // Transfers that can go on later are paused, keeping what they sent;
        // the rest are cancelled.
        for job in self.transfers.list_jobs().await {
            // Paused ones stay paused, keeping what they sent.
            if !matches!(
                job.status,
                crate::transfer::TransferStatus::Pending
                    | crate::transfer::TransferStatus::InProgress
            ) {
                continue;
            }
            if !self.transfers.pause_job(&job.id).await {
                self.transfers.cancel_job(&job.id).await;
            }
        }
        let deadline = tokio::time::Instant::now() + grace;
        let unfinished = loop {
            let running = self.transfers.running_count();
            if running == 0 || tokio::time::Instant::now() >= deadline {
                break running;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        if unfinished > 0 {
            log::warn!("{unfinished} transfers were still winding down at shutdown");
        }
        // Flush debounced transfer and sync-state journals once workers have
        // settled (or at the grace deadline). Only stop the background flushers
        // when no transfer is still winding down and writing checkpoints.
        if let Err(error) = self.transfers.flush_journal().await {
            log::error!("Could not flush journals during shutdown: {error}");
        }
        if unfinished == 0 {
            self.transfers.stop_background_flushers().await;
        }
        self.transfers.clear_app_handle().await;
        // Shared state can hold handles back to this backend; release it now
        // so files and locks are free even while other references to the
        // `Core` are still alive.
        self.app.clear_managed();
        credentials::keychain::clear_session_secrets(&self.data_dir);
        // The saved-jobs store holds its own file lock; let go of it too, so
        // the data can be reopened while this `Core` value is still alive.
        *self.jobs.lock().await = JobStore::unavailable(
            self.data_dir.join("saved-jobs.json"),
            "The backend has been shut down.".into(),
        );
        // Only release the instance lock early when no background transfer is
        // still winding down and writing to the journal; otherwise keep it
        // until the process exits or `Core` is dropped.
        if unfinished == 0 {
            self.instance_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        }
        unfinished
    }

    /// The handle commands use to emit events and reach shared state.
    pub fn app(&self) -> AppHandle {
        self.app.clone()
    }

    /// Where profiles, the transfer journal and saved jobs are stored.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn profiles(&self) -> State<'_, ProfileState> {
        State::new(&self.profiles)
    }

    pub fn s3(&self) -> State<'_, S3State> {
        State::new(&self.s3)
    }

    pub fn transfers(&self) -> State<'_, TransferState> {
        State::new(&self.transfers)
    }

    pub fn sync_plans(&self) -> State<'_, SyncPlans> {
        State::new(&self.sync_plans)
    }

    pub fn import_previews(&self) -> State<'_, ImportPreviewStore> {
        State::new(&self.import_previews)
    }

    pub fn jobs(&self) -> State<'_, JobState> {
        State::new(&self.jobs)
    }
}

/// Takes the exclusive lock that keeps a second backend out of the same data.
/// Profiles and the transfer journal are whole-file JSON: two writers would
/// silently overwrite each other.
fn lock_data_dir(default_config_dir: &Path) -> error::Result<std::fs::File> {
    let data_dir = credentials::data_dir(default_config_dir.to_path_buf());
    std::fs::create_dir_all(&data_dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(data_dir.join("instance.lock"))?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => error::AppError::ConfigError(format!(
            "supaS3 is already running with the data in {}. Close the other window first.",
            data_dir.display()
        )),
        std::fs::TryLockError::Error(io_error) => {
            error::AppError::IoError(format!("Could not lock {}: {io_error}", data_dir.display()))
        }
    })?;
    Ok(file)
}

impl Drop for Core {
    fn drop(&mut self) {
        let scheduler = self
            .scheduler
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(scheduler) = scheduler.take() {
            scheduler.abort();
        }
        // Managed state holds the transfer manager, which holds this handle
        // back; clearing it breaks the cycle so files and locks are released.
        self.app.clear_managed();
        host::async_runtime::unregister(self.runtime);
    }
}
