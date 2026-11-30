// SPDX-License-Identifier: AGPL-3.0-or-later
//! Application-wide state shared by the views.

use crate::backend::{Backend, Requests};
use gpui_kit::{App, Global};
use std::collections::HashMap;
use supas3_core::credentials::{Profile, SecretState};

/// The backend for the whole application.
pub struct AppBackend {
    backend: Option<Backend>,
    /// Why the backend is unavailable, when it failed to start.
    start_error: Option<String>,
}

impl Global for AppBackend {}

impl Global for crate::app_jobs::AppJobs {}

impl AppBackend {
    pub fn new(started: anyhow::Result<Backend>) -> Self {
        match started {
            Ok(backend) => Self {
                backend: Some(backend),
                start_error: None,
            },
            Err(error) => {
                log::error!("backend start failed: {error:#}");
                Self {
                    backend: None,
                    start_error: Some(format!("{error:#}")),
                }
            }
        }
    }

    /// A handle for sending requests; `None` when the backend is not running.
    pub fn requests(cx: &App) -> Option<Requests> {
        cx.try_global::<Self>()?.backend.as_ref()?.requests()
    }

    pub fn start_error(cx: &App) -> Option<String> {
        cx.try_global::<Self>()?.start_error.clone()
    }

    /// Stops the backend synchronously. Kept for tests that tear down a
    /// backend inside a single test turn.
    #[cfg(test)]
    pub fn shutdown(cx: &mut App) {
        if let Some(mut backend) = Self::take(cx) {
            backend.shutdown();
        }
    }

    /// Takes ownership of the running backend, leaving `None` so subsequent
    /// requests and duplicate shutdowns are no-ops.
    pub fn take(cx: &mut App) -> Option<Backend> {
        cx.try_global::<Self>()
            .is_some()
            .then(|| cx.global_mut::<Self>().backend.take())
            .flatten()
    }
}

/// The saved connections, shared by the sidebar and both panes.
#[derive(Default)]
pub struct Connections {
    profiles: Vec<Profile>,
    secret_states: HashMap<String, SecretState>,
}

impl Connections {
    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    pub fn get(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    /// Current secret storage state for `id`. Defaults to `NotNeeded` when not
    /// present or for non-secret credential types, and falls back to `Missing`
    /// if the profile itself is marked `credentials_missing`.
    pub fn secret_state(&self, id: &str) -> SecretState {
        if let Some(state) = self.secret_states.get(id) {
            return *state;
        }
        match self.get(id) {
            Some(profile) if profile.credentials_missing => SecretState::Missing,
            _ => SecretState::NotNeeded,
        }
    }

    pub fn is_secret_missing(&self, id: &str) -> bool {
        self.secret_state(id) == SecretState::Missing
    }

    /// The name shown for a connection, or its id if it has been removed.
    pub fn name_of(&self, id: &str) -> String {
        self.get(id)
            .map_or_else(|| id.to_string(), |profile| profile.name.clone())
    }

    /// Replaces the list together with each profile's [`SecretState`], ordered
    /// by name without regard to case.
    pub fn set_with_states(&mut self, items: Vec<(Profile, SecretState)>) {
        self.secret_states.clear();
        let mut profiles = Vec::with_capacity(items.len());
        for (profile, state) in items {
            self.secret_states.insert(profile.id.clone(), state);
            profiles.push(profile);
        }
        profiles.sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.id.cmp(&right.id))
        });
        self.profiles = profiles;
    }

    /// Optimistically updates one saved profile's entry and secret state so
    /// immediate pane reloads see the new credential readiness before the
    /// asynchronous full refresh completes. Strips any hydrated secret fields
    /// so plaintext credentials are never held in UI state.
    pub fn update_saved_profile(&mut self, mut profile: Profile) {
        let state = if !profile.needs_secret() {
            SecretState::NotNeeded
        } else if profile.credentials_missing {
            SecretState::Missing
        } else {
            SecretState::Saved
        };
        profile.session_token = None;
        match &mut profile.credential_type {
            supas3_core::credentials::CredentialType::Manual {
                secret_access_key, ..
            }
            | supas3_core::credentials::CredentialType::CustomEndpoint {
                secret_access_key, ..
            } => {
                secret_access_key.clear();
            }
            _ => {}
        }
        self.secret_states.insert(profile.id.clone(), state);
        if let Some(slot) = self.profiles.iter_mut().find(|p| p.id == profile.id) {
            *slot = profile;
        } else {
            self.profiles.push(profile);
        }
        self.profiles.sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.id.cmp(&right.id))
        });
    }

    /// Replaces the list, ordered by name without regard to case.
    #[cfg(test)]
    pub fn set(&mut self, profiles: Vec<Profile>) {
        let items = profiles
            .into_iter()
            .map(|p| {
                let st = if p.credentials_missing {
                    SecretState::Missing
                } else if p.needs_secret() {
                    SecretState::Saved
                } else {
                    SecretState::NotNeeded
                };
                (p, st)
            })
            .collect();
        self.set_with_states(items);
    }
}

#[cfg(test)]
mod tests {
    use super::Connections;
    use supas3_core::credentials::{CredentialType, Profile};

    fn profile(name: &str) -> Profile {
        Profile::new(name.into(), CredentialType::Environment, None)
    }

    #[test]
    fn connections_are_ordered_by_name_and_found_by_id() {
        let mut connections = Connections::default();
        let (beta, alpha) = (profile("beta"), profile("Alpha"));
        let beta_id = beta.id.clone();
        connections.set(vec![beta, alpha]);

        let names: Vec<_> = connections
            .profiles()
            .iter()
            .map(|profile| profile.name.as_str())
            .collect();
        assert_eq!(names, ["Alpha", "beta"]);
        assert_eq!(connections.name_of(&beta_id), "beta");
        assert_eq!(connections.name_of("gone"), "gone");
        assert!(connections.get("gone").is_none());
    }
}
