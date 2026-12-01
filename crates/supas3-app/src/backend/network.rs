// SPDX-License-Identifier: AGPL-3.0-or-later

use super::Requests;
use supas3_core::commands::network::{self, ProxyPasswordAction};
use supas3_core::s3::network::{NetworkSettings, NetworkSettingsSnapshot};

impl Requests {
    /// Returns the current S3 network/proxy & custom CA settings together with
    /// live proxy-password keychain state.
    pub async fn get_network_settings(&self) -> Result<NetworkSettingsSnapshot, String> {
        self.run(move |core| async move {
            network::get_network_settings(core.profiles(), core.s3())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Transactionally validates, persists, and activates S3 network/proxy &
    /// custom CA settings.
    pub async fn save_network_settings(
        &self,
        settings: NetworkSettings,
        password_action: ProxyPasswordAction,
    ) -> Result<NetworkSettingsSnapshot, String> {
        self.run(move |core| async move {
            network::save_network_settings(settings, password_action, core.profiles(), core.s3())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }

    /// Re-reads and validates configured custom CA files from disk (PKI rotation).
    pub async fn reload_network_certificates(&self) -> Result<NetworkSettingsSnapshot, String> {
        self.run(move |core| async move {
            network::reload_network_certificates(core.profiles(), core.s3())
                .await
                .map_err(|error| error.to_string())
        })
        .await
    }
}
