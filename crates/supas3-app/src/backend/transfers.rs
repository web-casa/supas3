// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{bucket_region, set_transfer_limits, Requests};
use crate::settings::TransferSettings;
use crate::transfer_plan::{Plan, Replace};
use std::path::PathBuf;
use supas3_core::commands::cross_copy::{self, CopyItem};
use supas3_core::commands::{
    buckets, operations, profiles, replace, resume as resume_cmd, retry_cleanup, transfer,
    version_ops,
};
use supas3_core::credentials::{with_profile, Profile};
use supas3_core::transfer::resume::ResumeState;
use supas3_core::transfer::{TransferJob, TransferType};
use supas3_core::Core;

/// Where a download from an earlier run may go again: its own file, while
/// the connection is the one it was added with, the folder is there, and
/// no file has appeared under its name (nothing is downloaded over one,
/// including a file it was to replace).
async fn redownload_target(core: &Core, job: &TransferJob) -> Result<PathBuf, String> {
    let profiles = profiles::list_profiles(core.profiles()).await?;
    let current = profiles
        .iter()
        .find(|profile| profile.id == job.profile_id)
        .map(|profile| profile.cache_identity());
    if job.profile_identity.is_none() || current != job.profile_identity {
        return Err(rust_i18n::t!("redownload.connection_changed").into_owned());
    }
    let path = PathBuf::from(&job.local_path);
    let folder = path.parent().unwrap_or(&path);
    if !folder.is_dir() {
        let folder = folder.display().to_string();
        return Err(rust_i18n::t!("redownload.folder_gone", folder = folder).into_owned());
    }
    if path.exists() {
        let file = path.display().to_string();
        return Err(rust_i18n::t!("redownload.exists", file = file).into_owned());
    }
    Ok(path)
}

/// Goes on with a paused transfer, or a failed one that kept what it sent;
/// a download from an earlier run goes back to its own file.
async fn continue_kept(core: &Core, job: &TransferJob) -> Result<bool, String> {
    let destination = if matches!(job.transfer_type, TransferType::Download)
        && job.download_destination.is_none()
    {
        Some(redownload_target(core, job).await?)
    } else {
        None
    };
    resume_cmd::continue_transfer(
        job.id.clone(),
        destination,
        core.profiles(),
        core.s3(),
        core.transfers(),
    )
    .await
    .map_err(|error| error.to_string())
}

/// Lets go of what a stopped transfer kept, through its own connection.
async fn release_kept(core: &Core, id: &str) -> Result<(), String> {
    let Some(job) = core.transfers().get_job(id).await else {
        return Ok(());
    };
    if job.resume.is_none() {
        return Ok(());
    }
    let released = with_profile(
        job.profile_id.clone(),
        resume_cmd::release_kept(id.to_string(), core.profiles(), core.s3(), core.transfers()),
    )
    .await
    .map_err(|error| error.to_string());
    match released {
        Ok(()) => Ok(()),
        // Offline or a busy service: the record keeps it until it can go.
        Err(error) if crate::auto_retry::transient(&error) => {
            Err(rust_i18n::t!("resume.release_failed", error = error).into_owned())
        }
        // Refused for good (the connection was deleted, or the keys may not
        // do this): nothing will ever let go of it from here.
        Err(error) => {
            log::warn!("Gave up letting go of what transfer {id} kept: {error}");
            core.transfers().take_resume(id).await;
            Ok(())
        }
    }
}

/// Queues a download from an earlier run again, from the start, to the
/// file it was going to, if the connection is still the one it was added
/// with. The old record goes once the new one is queued.
async fn redownload(core: &Core, job: TransferJob) -> Result<String, String> {
    let path = redownload_target(core, &job).await?;
    let profile_id = job.profile_id.clone();
    let queued = match job.version_id.clone() {
        Some(version_id) => {
            with_profile(
                profile_id.clone(),
                version_ops::queue_version_download(
                    job.bucket.clone(),
                    job.bucket_region.clone().unwrap_or_default(),
                    job.key.clone(),
                    version_id,
                    path,
                    job.total_bytes,
                    profile_id,
                    core.app(),
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
        }
        None => {
            with_profile(
                profile_id.clone(),
                transfer::queue_download(
                    job.bucket.clone(),
                    job.bucket_region.clone(),
                    job.key.clone(),
                    job.local_path.clone(),
                    job.total_bytes,
                    Some(false),
                    profile_id,
                    core.app(),
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
        }
    }
    .map_err(|error| error.to_string())?;
    if job.resumable {
        core.transfers()
            .mark_resumable(std::slice::from_ref(&queued))
            .await;
    }
    let old_id = job.id;
    let _ = transfer::remove_transfer(old_id.clone(), core.transfers()).await;
    crate::auto_retry::forget(&old_id);
    Ok(queued)
}

/// Whether a failed transfer is one the app may retry on its own: not one
/// a sync, an import, a restore or a move waits on.
fn retry_on_its_own(job: &TransferJob) -> bool {
    job.sync_source.is_none()
        && job.download_sync.is_none()
        && job.url_import.is_none()
        && job.restore_guard.is_none()
        && !crate::auto_retry::is_awaited_by_app(&job.id)
}

/// What an automatic retry did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRetry {
    /// Queued again, as this transfer.
    Queued(String),
    /// The target changed since the transfer began; the cut-off attempt
    /// may have written it, so nothing was sent.
    MaybeWritten,
    /// Not one to retry on its own.
    NotEligible,
}

/// What carrying out a copy plan did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Transfers queued; their progress arrives through events.
    pub queued: usize,
    /// The ids of the transfers queued for a copy between connections.
    pub transfers: Vec<String>,
    /// Items the service copied before the request returned.
    pub copied: usize,
    /// Items that could not be started, each with the reason.
    pub failures: Vec<String>,
}

impl Outcome {
    fn record(&mut self, name: &str, result: Result<usize, String>, queued: bool) {
        match result {
            Ok(count) if queued => self.queued += count,
            Ok(count) => self.copied += count,
            Err(error) => self.failures.push(format!("{name}: {error}")),
        }
    }
}

impl Requests {
    /// Carries out a copy plan. Uploads, downloads and copies between
    /// connections are queued as transfers and reported through events;
    /// copies within one connection are done by the service before this
    /// returns.
    pub async fn execute(&self, plan: Plan) -> Result<Outcome, String> {
        self.run(move |core| async move {
            let mut outcome = Outcome::default();
            // Uploads and downloads the user starts may keep what they sent
            // when they stop, to go on later; see `transfer::resume`.
            let direct = matches!(plan, Plan::Upload { .. } | Plan::Download { .. });
            // What the plan's transfers look like, to tell them from others
            // queued meanwhile (by a move, a retry, another window).
            let (sources, targets): (Vec<PathBuf>, Vec<(String, String)>) = match &plan {
                Plan::Upload { items, target } => (
                    items.iter().map(|item| item.path.clone()).collect(),
                    vec![(target.bucket.clone(), target.prefix.clone())],
                ),
                Plan::Download { items, folder, .. } => (
                    vec![folder.clone()],
                    items
                        .iter()
                        .map(|item| (item.bucket.clone(), item.key.clone()))
                        .collect(),
                ),
                _ => Default::default(),
            };
            let before: std::collections::HashSet<String> = if direct {
                core.transfers()
                    .list_jobs()
                    .await
                    .into_iter()
                    .map(|job| job.id)
                    .collect()
            } else {
                Default::default()
            };
            match plan {
                // Run by the application itself, as a job; see the workspace.
                Plan::CopyLocal { .. } => {
                    return Err("A copy on this computer is not a backend request.".into());
                }
                Plan::Upload { items, target } => {
                    for item in items {
                        let key = target.key_for(&item.name, item.is_folder);
                        let path = item.path.to_string_lossy().into_owned();
                        let queued = with_profile(target.profile_id.clone(), async {
                            if item.is_folder {
                                // The backend names the uploaded folder
                                // itself, under the prefix it is given.
                                transfer::queue_folder_upload(
                                    target.bucket.clone(),
                                    None,
                                    target.prefix.clone(),
                                    path,
                                    target.profile_id.clone(),
                                    core.app(),
                                    core.profiles(),
                                    core.s3(),
                                    core.transfers(),
                                )
                                .await
                                .map(|count| count as usize)
                            } else if let Some(Replace::Object(etag)) = &item.replace {
                                replace::queue_upload_replacing(
                                    target.bucket.clone(),
                                    key,
                                    item.path.clone(),
                                    etag.clone(),
                                    target.profile_id.clone(),
                                    core.app(),
                                    core.profiles(),
                                    core.s3(),
                                    core.transfers(),
                                )
                                .await
                                .map(|_| 1)
                            } else {
                                transfer::queue_upload(
                                    target.bucket.clone(),
                                    None,
                                    key,
                                    path,
                                    0,
                                    target.profile_id.clone(),
                                    core.app(),
                                    core.profiles(),
                                    core.s3(),
                                    core.transfers(),
                                )
                                .await
                                .map(|_| 1)
                            }
                        })
                        .await;
                        outcome.record(&item.name, queued.map_err(|e| e.to_string()), true);
                    }
                }
                Plan::Download {
                    profile_id,
                    items,
                    folder,
                } => {
                    for item in items {
                        let path = folder.join(&item.name).to_string_lossy().into_owned();
                        let queued = with_profile(profile_id.clone(), async {
                            if item.is_folder {
                                transfer::queue_folder_download(
                                    item.bucket.clone(),
                                    None,
                                    item.key.clone(),
                                    path,
                                    profile_id.clone(),
                                    core.app(),
                                    core.profiles(),
                                    core.s3(),
                                    core.transfers(),
                                )
                                .await
                                .map(|count| count as usize)
                            } else if let Some(Replace::File(identity)) = &item.replace {
                                replace::queue_download_replacing(
                                    item.bucket.clone(),
                                    item.key.clone(),
                                    folder.join(&item.name),
                                    item.size.unwrap_or(0),
                                    *identity,
                                    profile_id.clone(),
                                    core.app(),
                                    core.profiles(),
                                    core.s3(),
                                    core.transfers(),
                                )
                                .await
                                .map(|_| 1)
                            } else {
                                transfer::queue_download(
                                    item.bucket.clone(),
                                    None,
                                    item.key.clone(),
                                    path,
                                    item.size.unwrap_or(0),
                                    Some(false),
                                    profile_id.clone(),
                                    core.app(),
                                    core.profiles(),
                                    core.s3(),
                                    core.transfers(),
                                )
                                .await
                                .map(|_| 1)
                            }
                        })
                        .await;
                        outcome.record(&item.name, queued.map_err(|e| e.to_string()), true);
                    }
                }
                Plan::CopyWithin { items, target } => {
                    for item in items {
                        let destination = target.key_for(&item.name, item.is_folder);
                        let copied = match &item.replace {
                            Some(Replace::Object(etag)) => {
                                with_profile(
                                    target.profile_id.clone(),
                                    operations::copy_object_replacing(
                                        item.bucket.clone(),
                                        item.key.clone(),
                                        target.bucket.clone(),
                                        destination,
                                        etag.clone(),
                                        target.profile_id.clone(),
                                        core.profiles(),
                                        core.s3(),
                                    ),
                                )
                                .await
                            }
                            _ => {
                                with_profile(
                                    target.profile_id.clone(),
                                    operations::copy_object(
                                        item.bucket.clone(),
                                        None,
                                        item.key.clone(),
                                        target.bucket.clone(),
                                        None,
                                        destination,
                                        Some(target.profile_id.clone()),
                                        core.profiles(),
                                        core.s3(),
                                    ),
                                )
                                .await
                            }
                        };
                        outcome.record(
                            &item.name,
                            copied.map(|()| 1).map_err(|e| e.to_string()),
                            false,
                        );
                    }
                }
                Plan::CopyAcross {
                    source_profile_id,
                    items,
                    target,
                } => {
                    // The backend wants each side's signing region.
                    let region_of = |id: &str, profiles: &[Profile]| {
                        profiles
                            .iter()
                            .find(|profile| profile.id == id)
                            .and_then(|profile| profile.region.clone())
                            .unwrap_or_else(|| "us-east-1".to_string())
                    };
                    let profiles = profiles::list_profiles(core.profiles()).await?;
                    // Prefer the region each bucket is known to be in: a
                    // connection's default region is wrong for a bucket that
                    // lives elsewhere. Custom endpoints answer with their
                    // configured region.
                    let bucket_region = |profile_id: String, bucket: String| {
                        let core = core.clone();
                        let fallback = region_of(&profile_id, &profiles);
                        async move {
                            with_profile(
                                profile_id,
                                buckets::get_bucket_region(bucket, core.profiles(), core.s3()),
                            )
                            .await
                            .unwrap_or(fallback)
                        }
                    };
                    let source_bucket = items.first().map(|item| item.bucket.clone());
                    let source_region = match source_bucket {
                        Some(bucket) => bucket_region(source_profile_id.clone(), bucket).await,
                        None => region_of(&source_profile_id, &profiles),
                    };
                    let target_region =
                        bucket_region(target.profile_id.clone(), target.bucket.clone()).await;
                    let count = items.len();
                    let copy_items = items
                        .into_iter()
                        .map(|item| CopyItem {
                            profile_id: source_profile_id.clone(),
                            bucket: item.bucket,
                            region: source_region.clone(),
                            key: item.key,
                            is_folder: item.is_folder,
                            target_name: Some(item.name),
                            replace_etag: match item.replace {
                                Some(Replace::Object(etag)) => Some(etag),
                                _ => None,
                            },
                        })
                        .collect();
                    let queued = with_profile(
                        target.profile_id.clone(),
                        cross_copy::queue_between_profiles(
                            copy_items,
                            target.bucket.clone(),
                            target_region,
                            target.prefix.clone(),
                            target.profile_id.clone(),
                            core.profiles(),
                            core.s3(),
                            core.transfers(),
                            core.app(),
                        ),
                    )
                    .await;
                    match queued {
                        Ok(ids) => {
                            outcome.queued += ids.len();
                            outcome.transfers.extend(ids);
                        }
                        Err(error) => outcome.failures.push(format!("{count} items: {error}")),
                    }
                }
            }
            if direct {
                let added: Vec<String> = core
                    .transfers()
                    .list_jobs()
                    .await
                    .into_iter()
                    .filter(|job| {
                        !before.contains(&job.id)
                            && job.remote_source.is_none()
                            && sources.iter().any(|source| {
                                std::path::Path::new(&job.local_path).starts_with(source)
                            })
                            && targets.iter().any(|(bucket, key)| {
                                job.bucket == *bucket && job.key.starts_with(key.as_str())
                            })
                    })
                    .map(|job| job.id)
                    .collect();
                core.transfers().mark_resumable(&added).await;
            }
            Ok(outcome)
        })
        .await
    }

    /// Changes the transfer limits; transfers already queued keep their
    /// speed limit.
    pub async fn set_transfer_limits(&self, limits: TransferSettings) -> Result<(), String> {
        self.run(move |core| async move { set_transfer_limits(&core, limits) })
            .await
    }

    /// Every transfer the backend knows about, including those journaled in
    /// an earlier run.
    pub async fn transfers(&self) -> Result<Vec<TransferJob>, String> {
        self.run(|core| async move {
            transfer::list_transfers(core.transfers())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// One transfer, if the backend still has it.
    pub async fn transfer_job(&self, id: String) -> Result<Option<TransferJob>, String> {
        self.run(move |core| async move { Ok(core.transfers().get_job(&id).await) })
            .await
    }

    pub async fn cancel_transfer(&self, id: String) -> Result<bool, String> {
        self.run(move |core| async move {
            let cancelled = transfer::cancel_transfer(id.clone(), core.transfers())
                .await
                .map_err(|error| error.to_string())?;
            // A paused transfer held on to what it sent; it goes now.
            release_kept(&core, &id).await?;
            Ok(cancelled)
        })
        .await
    }

    /// Pauses a transfer that can go on later, keeping what it sent.
    pub async fn pause_transfer(&self, id: String) -> Result<bool, String> {
        self.run(move |core| async move {
            resume_cmd::pause_transfer(id, core.transfers())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Goes on with a paused transfer from where it stopped.
    pub async fn continue_transfer(&self, id: String) -> Result<bool, String> {
        self.run(move |core| async move {
            match core.transfers().get_job(&id).await {
                Some(job) => continue_kept(&core, &job).await,
                None => Ok(false),
            }
        })
        .await
    }

    /// Queues a failed or cancelled transfer again. Returns the new
    /// transfer's id, or `None` if it could not be retried.
    pub async fn retry_transfer(&self, id: String) -> Result<Option<String>, String> {
        self.run(move |core| async move {
            // A download from an earlier run lost where it was going; it is
            // queued afresh to the same file, never over one.
            if let Some(job) = core.transfers().get_job(&id).await {
                if job
                    .download_sync
                    .as_ref()
                    .is_some_and(|ds| !ds.current_session)
                {
                    return Err(
                        "Folder download sync transfers from an earlier session must be re-compared before retrying."
                            .to_string(),
                    );
                }
                if matches!(job.transfer_type, TransferType::Download)
                    && job.download_destination.is_none()
                    && job.download_sync.is_none()
                {
                    // One that kept part of the file goes on with it; if it
                    // cannot, what it kept goes and it starts afresh.
                    if job.resume.as_ref().is_some_and(ResumeState::is_download) {
                        if continue_kept(&core, &job).await? {
                            return Ok(Some(id));
                        }
                        release_kept(&core, &id).await?;
                    }
                    return redownload(&core, job).await.map(Some);
                }
            }
            transfer::retry_transfer(id, core.app(), core.profiles(), core.s3(), core.transfers())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Retries, on its own, a transfer the network cut short: only one the
    /// user started directly; an upload only while its target is still as
    /// it was before (otherwise the cut-off attempt may have written it),
    /// after aborting the multipart uploads that attempt left unfinished.
    /// Which of these failed transfers may be retried on their own: not
    /// those a sync, an import, a restore or a move of the app waits on.
    pub async fn auto_retry_eligible(&self, ids: Vec<String>) -> Result<Vec<String>, String> {
        self.run(move |core| async move {
            let mut eligible = Vec::new();
            for id in ids {
                if let Some(job) = core.transfers().get_job(&id).await {
                    if retry_on_its_own(&job) {
                        eligible.push(id);
                    }
                }
            }
            Ok(eligible)
        })
        .await
    }

    pub async fn auto_retry(&self, id: String) -> Result<AutoRetry, String> {
        self.run(move |core| async move {
            let Some(job) = core.transfers().get_job(&id).await else {
                return Ok(AutoRetry::NotEligible);
            };
            // Retried by hand meanwhile, perhaps going on under its own id.
            if !retry_on_its_own(&job)
                || !matches!(job.status, supas3_core::transfer::TransferStatus::Failed(_))
            {
                return Ok(AutoRetry::NotEligible);
            }
            if matches!(job.transfer_type, TransferType::Upload) {
                let profile_id = job.profile_id.clone();
                let region = bucket_region(&core, &profile_id, &job.bucket).await;
                let now = with_profile(
                    profile_id.clone(),
                    retry_cleanup::object_etag(
                        job.bucket.clone(),
                        Some(region.clone()),
                        job.key.clone(),
                        profile_id.clone(),
                        core.profiles(),
                        core.s3(),
                    ),
                )
                .await
                .map_err(|error| error.to_string())?;
                let as_before = match (&job.replace_etag, &now) {
                    (None, None) => true,
                    (Some(expected), Some(now)) => supas3_core::s3::same_etag(expected, now),
                    _ => false,
                };
                if !as_before {
                    return Ok(AutoRetry::MaybeWritten);
                }
                // Parts of the attempt that failed are removed first. Only
                // a large file was sent in parts; credentials that may not
                // list unfinished uploads leave them to the bucket's rules.
                let in_parts = job.total_bytes == 0
                    || job.total_bytes >= supas3_core::s3::MULTIPART_UPLOAD_THRESHOLD;
                // The upload the transfer kept to go on with stays.
                let kept = match &job.resume {
                    Some(ResumeState::Upload(kept)) => Some(kept.upload_id.clone()),
                    _ => None,
                };
                if in_parts {
                    let cleaned = with_profile(
                        profile_id.clone(),
                        retry_cleanup::abort_unfinished_uploads(
                            job.bucket.clone(),
                            Some(region),
                            job.key.clone(),
                            job.created_at,
                            kept,
                            profile_id,
                            core.profiles(),
                            core.s3(),
                            core.transfers(),
                        ),
                    )
                    .await
                    .map_err(|error| error.to_string());
                    if let Err(error) = cleaned {
                        if crate::auto_retry::transient(&error) {
                            return Err(error);
                        }
                    }
                }
            }
            let retried = transfer::retry_transfer(
                id.clone(),
                core.app(),
                core.profiles(),
                core.s3(),
                core.transfers(),
            )
            .await
            .map_err(|error| error.to_string())?;
            let Some(new_id) = retried else {
                return Ok(AutoRetry::NotEligible);
            };
            // The new transfer stands for the old one, which goes, so a
            // later start does not list both. One that kept what it sent
            // goes on under its own id.
            if new_id != id {
                let _ = transfer::remove_transfer(id.clone(), core.transfers()).await;
                crate::auto_retry::forget(&id);
            }
            Ok(AutoRetry::Queued(new_id))
        })
        .await
    }

    /// How many unfinished multipart uploads a bucket holds, aborting
    /// them: for tests, to tell that none was left behind.
    #[cfg(test)]
    pub async fn unfinished_uploads(
        &self,
        profile_id: String,
        bucket: String,
    ) -> Result<usize, String> {
        self.run(move |core| async move {
            let region = bucket_region(&core, &profile_id, &bucket).await;
            with_profile(
                profile_id.clone(),
                retry_cleanup::abort_unfinished_uploads(
                    bucket,
                    Some(region),
                    String::new(),
                    0,
                    None,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Cancels every listed transfer that is still waiting or running.
    /// Returns how many were cancelled.
    pub async fn cancel_transfers(&self, ids: Vec<String>) -> Result<usize, String> {
        self.run(move |core| async move {
            let mut cancelled = 0;
            let mut unreleased = None;
            for id in ids {
                let done = transfer::cancel_transfer(id.clone(), core.transfers())
                    .await
                    .map_err(|error| error.to_string())?;
                cancelled += usize::from(done);
                if let Err(error) = release_kept(&core, &id).await {
                    unreleased = Some(error);
                }
            }
            match unreleased {
                Some(error) => Err(error),
                None => Ok(cancelled),
            }
        })
        .await
    }

    /// Removes the listed transfers from the backend's list. Used to clear
    /// completed and cancelled transfers while keeping failed ones, which the
    /// backend's own "clear completed" would remove too.
    /// Returns the transfers removed, and why any were kept.
    pub async fn remove_transfers(
        &self,
        ids: Vec<String>,
    ) -> Result<(Vec<String>, Option<String>), String> {
        self.run(move |core| async move {
            let mut removed = Vec::new();
            let mut unreleased = None;
            for id in ids {
                // What a record kept goes with it; one that cannot let go
                // of it yet stays listed.
                if let Err(error) = release_kept(&core, &id).await {
                    unreleased = Some(error);
                    continue;
                }
                transfer::remove_transfer(id.clone(), core.transfers())
                    .await
                    .map_err(|error| error.to_string())?;
                crate::auto_retry::forget(&id);
                removed.push(id);
            }
            Ok((removed, unreleased))
        })
        .await
    }

    pub async fn remove_transfer(&self, id: String) -> Result<bool, String> {
        self.run(move |core| async move {
            release_kept(&core, &id).await?;
            let removed = transfer::remove_transfer(id.clone(), core.transfers())
                .await
                .map_err(|error| error.to_string())?;
            crate::auto_retry::forget(&id);
            Ok(removed)
        })
        .await
    }
}
