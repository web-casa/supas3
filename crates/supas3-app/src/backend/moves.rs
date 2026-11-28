// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{is_not_found, Requests};
use crate::location::Location;
use crate::object_actions::ObjectRef;
use crate::transfer_plan::Plan;
use std::path::Path;
use std::time::Duration;
use supas3_core::commands::{operations, replace, transfer};
use supas3_core::credentials::with_profile;

/// Moves run on an application job's thread; each step waits for its
/// request there.
impl crate::moves::MoveBackend for Requests {
    fn upload(
        &self,
        profile: &str,
        bucket: &str,
        key: &str,
        path: &Path,
    ) -> Result<String, String> {
        let (profile, bucket, key) = (profile.to_string(), bucket.to_string(), key.to_string());
        let path = path.to_string_lossy().into_owned();
        self.wait(self.run(move |core| async move {
            with_profile(
                profile.clone(),
                transfer::queue_upload(
                    bucket,
                    None,
                    key,
                    path,
                    0,
                    profile,
                    core.app(),
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        }))
        // The move waits on it; it is never retried behind its back.
        .inspect(|id| crate::auto_retry::awaited_by_app(id))
    }

    fn download(
        &self,
        profile: &str,
        bucket: &str,
        key: &str,
        path: &Path,
        size: u64,
    ) -> Result<String, String> {
        let (profile, bucket, key) = (profile.to_string(), bucket.to_string(), key.to_string());
        let path = path.to_string_lossy().into_owned();
        self.wait(self.run(move |core| async move {
            with_profile(
                profile.clone(),
                transfer::queue_download(
                    bucket,
                    None,
                    key,
                    path,
                    size,
                    Some(false),
                    profile,
                    core.app(),
                    core.profiles(),
                    core.s3(),
                    core.transfers(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        }))
        // The move waits on it; it is never retried behind its back.
        .inspect(|id| crate::auto_retry::awaited_by_app(id))
    }

    fn copy_across(
        &self,
        (source_profile, bucket, key): (&str, &str, &str),
        (target_profile, target_bucket, target_key): (&str, &str, &str),
    ) -> Result<String, String> {
        let (prefix, name) = match target_key.rsplit_once('/') {
            Some((parent, name)) => (format!("{parent}/"), name),
            None => (String::new(), target_key),
        };
        let plan = Plan::CopyAcross {
            source_profile_id: source_profile.to_string(),
            items: vec![crate::transfer_plan::RemoteItem {
                bucket: bucket.to_string(),
                key: key.to_string(),
                is_folder: false,
                size: None,
                name: name.to_string(),
                replace: None,
            }],
            target: crate::transfer_plan::RemoteTarget {
                profile_id: target_profile.to_string(),
                bucket: target_bucket.to_string(),
                prefix,
            },
        };
        let outcome = self.wait(self.execute(plan))?;
        if let Some(failure) = outcome.failures.first() {
            return Err(failure.clone());
        }
        // Exactly the transfer this request queued, never one found by name.
        match outcome.transfers.as_slice() {
            [id] => {
                crate::auto_retry::awaited_by_app(id);
                Ok(id.clone())
            }
            _ => Err("The copy was not queued.".to_string()),
        }
    }

    fn transfer(&self, id: &str) -> Result<crate::moves::Transfer, String> {
        use crate::moves::Transfer;
        use supas3_core::transfer::TransferStatus;
        let job = self
            .wait(self.transfer_job(id.to_string()))?
            .ok_or_else(|| "The transfer was removed.".to_string())?;
        Ok(match job.status {
            TransferStatus::Pending | TransferStatus::InProgress => Transfer::Running,
            TransferStatus::Paused => Transfer::Paused,
            TransferStatus::Completed => {
                crate::auto_retry::forget(id);
                Transfer::Completed {
                    result_etag: job.result_etag,
                }
            }
            TransferStatus::Failed(error) => Transfer::Failed(error),
            TransferStatus::Cancelled => {
                crate::auto_retry::forget(id);
                Transfer::Cancelled
            }
        })
    }

    fn cancel(&self, id: &str) {
        let _ = self.wait(self.cancel_transfer(id.to_string()));
    }

    fn head(
        &self,
        profile: &str,
        bucket: &str,
        key: &str,
    ) -> Result<Option<crate::moves::Listed>, String> {
        let object = ObjectRef {
            profile_id: profile.to_string(),
            bucket: bucket.to_string(),
            key: key.to_string(),
        };
        match self.wait(self.object_properties(object)) {
            Ok(metadata) => Ok(Some(crate::moves::Listed {
                key: key.to_string(),
                size: u64::try_from(metadata.size).unwrap_or(0),
                etag: metadata.e_tag,
                kms: metadata
                    .server_side_encryption
                    .as_deref()
                    .is_some_and(|sse| sse.contains("kms")),
            })),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn list(
        &self,
        profile: &str,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<crate::moves::Listed>, String> {
        Ok(self
            .wait(self.list_keys(profile.into(), bucket.into(), prefix.into()))?
            .into_iter()
            .map(|listed| crate::moves::Listed {
                key: listed.key,
                size: listed.size,
                etag: listed.etag,
                kms: false,
            })
            .collect())
    }

    fn delete_if_unchanged(
        &self,
        profile: &str,
        bucket: &str,
        key: &str,
        etag: &str,
    ) -> Result<(), String> {
        let (profile, bucket, key, etag) = (
            profile.to_string(),
            bucket.to_string(),
            key.to_string(),
            etag.to_string(),
        );
        self.wait(self.run(move |core| async move {
            with_profile(
                profile.clone(),
                replace::delete_object_if_unchanged(
                    bucket,
                    key,
                    etag,
                    profile,
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        }))
    }

    fn move_within(
        &self,
        profile: &str,
        (from_bucket, from_key): (&str, &str),
        (to_bucket, to_key): (&str, &str),
    ) -> Result<(), String> {
        let profile = profile.to_string();
        let (from_bucket, from_key) = (from_bucket.to_string(), from_key.to_string());
        let (to_bucket, to_key) = (to_bucket.to_string(), to_key.to_string());
        self.wait(self.run(move |core| async move {
            with_profile(
                profile.clone(),
                operations::move_object(
                    from_bucket,
                    None,
                    from_key,
                    to_bucket,
                    None,
                    to_key,
                    Some(profile),
                    core.profiles(),
                    core.s3(),
                ),
            )
            .await
            .map_err(|error| error.to_string())
        }))
    }

    fn create_marker(&self, profile: &str, bucket: &str, key: &str) -> Result<(), String> {
        // Only the one `/` that makes it a marker is taken off.
        let folder = key.strip_suffix('/').unwrap_or(key);
        let Some((parent, name)) = folder.rsplit_once('/') else {
            let location = Location::Objects {
                profile_id: profile.into(),
                bucket: bucket.into(),
                prefix: String::new(),
            };
            return self.wait(self.create_folder(location, folder.into()));
        };
        let location = Location::Objects {
            profile_id: profile.into(),
            bucket: bucket.into(),
            prefix: format!("{parent}/"),
        };
        self.wait(self.create_folder(location, name.into()))
    }

    fn trash(&self, path: &Path) -> Result<(), String> {
        self.wait(self.trash_local(vec![path.to_path_buf()]))
            .map(|_| ())
    }

    fn pause(&self) {
        std::thread::sleep(Duration::from_millis(250));
    }
}
