// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{bucket_region, Requests};
use crate::object_actions::{SyncFilters, SyncPair};
use std::sync::Arc;
use supas3_core::commands::sync::Preview as SyncPreview;
use supas3_core::commands::{buckets, jobs, sync};
use supas3_core::credentials::with_profile;
use supas3_core::transfer::controls::SyncOptions;
use supas3_core::Core;

/// Resolves a bucket's signing region for a saved sync job without inventing a
/// fallback `"us-east-1"` when region detection fails. Custom endpoints use the
/// connection's configured region; AWS S3 queries `get_bucket_region` and keeps
/// `None` if unavailable so execution uses the profile's default client.
async fn resolve_job_region(core: &Arc<Core>, profile_id: &str, bucket: &str) -> Option<String> {
    let profile = core
        .profiles()
        .read()
        .await
        .get_profile(profile_id)
        .await
        .ok()?;
    if matches!(
        profile.credential_type,
        supas3_core::credentials::CredentialType::CustomEndpoint { .. }
    ) {
        return profile.region.filter(|r| !r.trim().is_empty());
    }
    with_profile(
        profile_id.to_string(),
        buckets::get_bucket_region(bucket.to_string(), core.profiles(), core.s3()),
    )
    .await
    .ok()
    .filter(|r| !r.trim().is_empty())
}

impl Requests {
    /// Compares a local folder with a prefix and keeps the result as a plan
    /// that `start_sync` can carry out for a limited time.
    pub async fn compare_for_sync(
        &self,
        pair: SyncPair,
        filters: SyncFilters,
    ) -> Result<SyncPreview, String> {
        self.run(move |core| async move {
            let SyncPair {
                direction,
                local,
                profile_id,
                bucket,
                prefix,
            } = pair;
            let region = bucket_region(&core, &profile_id, &bucket).await;
            let options = SyncOptions {
                include: filters.include,
                exclude: filters.exclude,
                skip_existing: filters.skip_existing,
            };
            with_profile(
                profile_id.clone(),
                sync::preview_folder_sync(
                    local.to_string_lossy().into_owned(),
                    bucket,
                    Some(region),
                    prefix,
                    direction,
                    profile_id,
                    Some(options),
                    core.profiles(),
                    core.s3(),
                    core.sync_plans(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Immediately releases a cached preview plan when the sync dialog closes
    /// or its settings change.
    pub async fn discard_sync_plan(&self, plan_id: String) {
        let _ = self
            .run(move |core| async move {
                sync::discard_folder_sync_plan(plan_id, core.sync_plans()).await;
                Ok::<(), String>(())
            })
            .await;
    }

    /// Queues the transfers of a compared plan. `replace_existing` is the
    /// user's agreement to replace destination files that differ;
    /// `ack_skip_archived` acknowledges skipping archived objects in Download
    /// Sync. Returns how many transfers were queued.
    pub async fn start_sync(
        &self,
        profile_id: String,
        plan_id: String,
        replace_existing: bool,
        ack_skip_archived: bool,
    ) -> Result<usize, String> {
        self.run(move |core| async move {
            with_profile(
                profile_id.clone(),
                sync::start_folder_sync(
                    plan_id,
                    replace_existing,
                    ack_skip_archived,
                    profile_id,
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                    core.sync_plans(),
                    core.app(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads all saved scheduled sync jobs.
    pub async fn list_saved_jobs(&self) -> Result<Vec<jobs::SavedJob>, String> {
        self.run(|core| async move {
            jobs::list_saved_jobs(core.jobs())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Saves a new scheduled (or manual) sync job after explicit user approval
    /// bound to the reviewed profile identity.
    pub async fn save_sync_job(
        &self,
        mut config: jobs::JobConfig,
        approved: bool,
        expected_profile_identity: Option<String>,
    ) -> Result<jobs::SavedJob, String> {
        self.run(move |core| async move {
            config.region = resolve_job_region(&core, &config.profile_id, &config.bucket).await;
            let profile_id = config.profile_id.clone();
            with_profile(
                profile_id,
                jobs::save_sync_job(
                    config,
                    approved,
                    expected_profile_identity,
                    core.jobs(),
                    core.profiles(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Updates an existing inactive saved sync job atomically.
    pub async fn update_saved_job(
        &self,
        id: String,
        mut config: jobs::JobConfig,
        expected_profile_identity: String,
        approved_profile_identity: Option<String>,
    ) -> Result<jobs::SavedJob, String> {
        self.run(move |core| async move {
            let current_identity = core
                .profiles()
                .read()
                .await
                .profile_cache_identity(&config.profile_id);
            let existing = jobs::list_saved_jobs(core.jobs())
                .await
                .ok()
                .and_then(|all| all.into_iter().find(|job| job.id == id));
            let target_unchanged = existing.as_ref().is_some_and(|job| {
                job.config.profile_id == config.profile_id
                    && job.config.bucket == config.bucket
                    && current_identity.as_deref() == Some(job.profile_identity.as_str())
            });
            if target_unchanged {
                if let Some(job) = existing {
                    config.region = job.config.region;
                }
            } else {
                config.region = resolve_job_region(&core, &config.profile_id, &config.bucket).await;
            }
            jobs::update_saved_job(
                id,
                config,
                expected_profile_identity,
                approved_profile_identity,
                core.jobs(),
                core.profiles(),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Enables or pauses a saved job's schedule.
    pub async fn set_saved_job_enabled(&self, id: String, enabled: bool) -> Result<(), String> {
        self.run(move |core| async move {
            jobs::set_saved_job_enabled(id, enabled, core.jobs(), core.profiles())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Deletes an inactive saved job.
    pub async fn delete_saved_job(&self, id: String) -> Result<(), String> {
        self.run(move |core| async move {
            jobs::delete_saved_job(id, core.jobs())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Triggers an immediate run of a saved job.
    pub async fn run_saved_job(&self, id: String) -> Result<(), String> {
        self.run(move |core| async move {
            jobs::run_saved_job(id, core.jobs(), core.app())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Cancels an active saved job run and pauses its schedule.
    pub async fn cancel_saved_job(&self, id: String) -> Result<(), String> {
        self.run(move |core| async move {
            jobs::cancel_saved_job(id, core.jobs(), core.transfers())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }
}
