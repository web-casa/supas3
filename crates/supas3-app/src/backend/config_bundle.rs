// SPDX-License-Identifier: AGPL-3.0-or-later

use super::Requests;
use std::path::PathBuf;
use supas3_core::commands::config_bundle::{
    self, ConfigImportPreview, ConfigImportReport, ExportBundleResult, ExportOptions, ImportPlan,
    VerifiedImportFolder,
};

impl Requests {
    /// Exports connections (and optionally scheduled sync jobs) into a
    /// sanitized JSON configuration bundle without reading or exporting secrets.
    pub async fn export_config_bundle(
        &self,
        options: ExportOptions,
    ) -> Result<ExportBundleResult, String> {
        let app_version = env!("CARGO_PKG_VERSION").to_string();
        self.run(move |core| async move {
            config_bundle::export_config_bundle(options, app_version, core.profiles(), core.jobs())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Reads a configuration bundle file on the backend thread pool using
    /// bounded regular-file I/O (4 MiB limit) and builds an immutable preview
    /// session bound to a single-use token.
    pub async fn preview_config_import_file(
        &self,
        path: PathBuf,
    ) -> Result<ConfigImportPreview, String> {
        self.run(move |core| async move {
            config_bundle::preview_config_import_file(
                path,
                core.profiles(),
                core.jobs(),
                core.transfers(),
                core.import_previews(),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Previews a configuration bundle from an in-memory JSON string.
    #[cfg(test)]
    pub async fn preview_config_import_json(
        &self,
        json: String,
    ) -> Result<ConfigImportPreview, String> {
        self.run(move |core| async move {
            config_bundle::preview_config_import_json(
                json,
                core.profiles(),
                core.jobs(),
                core.transfers(),
                core.import_previews(),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Validates a user-selected local folder for an imported scheduled job
    /// and captures its verifiable `FolderIdentity`.
    pub async fn verify_import_folder(&self, path: String) -> Result<VerifiedImportFolder, String> {
        self.run(move |_core| async move {
            config_bundle::verify_import_folder(path)
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Applies an approved import plan in two phases (profiles first, then
    /// approved paused jobs under canonical lock order `JobState -> ProfileState`).
    pub async fn apply_config_import(
        &self,
        plan: ImportPlan,
    ) -> Result<ConfigImportReport, String> {
        self.run(move |core| async move {
            config_bundle::apply_config_import(
                plan,
                core.profiles(),
                core.jobs(),
                core.transfers(),
                core.s3(),
                core.import_previews(),
            )
            .await
            .map_err(|error| error.to_string())
        })
        .await
    }

    /// Releases a pending preview session when the user cancels or closes the
    /// import preview dialog.
    pub async fn cancel_import_preview(&self, token: String) {
        let _ = self
            .run(move |core| async move {
                config_bundle::cancel_import_preview(token, core.import_previews()).await;
                Ok(())
            })
            .await;
    }
}
