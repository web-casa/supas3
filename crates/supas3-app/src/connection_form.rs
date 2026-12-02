// SPDX-License-Identifier: AGPL-3.0-or-later
//! The form for adding or editing a connection.

use crate::app_state::AppBackend;
use crate::aws_profiles::{self, LocalProfile};
use crate::connection::{AwsAuthMode, Draft, DraftValidationMode, Problem, Service};
use crate::error_details::ErrorDetails;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _,
    StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::credentials::{Addressing, ListVersion, Profile, SecretState};

/// What the form asks its owner to do.
pub enum ConnectionFormEvent {
    /// A connection was stored.
    Saved(Box<Profile>),
    /// The user backed out without saving.
    Cancelled,
}

/// The outcome of a connection test, together with the values it tested. A
/// result is only shown while the form still holds those values, so an old
/// "connected" never vouches for settings that were edited afterwards.
enum Check {
    NotRun,
    Passed(Draft),
    Failed(Draft, String),
}

pub struct ConnectionForm {
    /// The connection being edited; `None` when adding one.
    existing: Option<Profile>,
    /// Secret storage state of `existing` when editing (`NotNeeded` when adding).
    secret_state: SecretState,
    service: Service,
    service_select: Entity<SelectState<Vec<SharedString>>>,
    name: Entity<InputState>,
    region: Entity<InputState>,
    endpoint: Entity<InputState>,
    bucket: Entity<InputState>,
    default_prefix: Entity<InputState>,
    bucket_domain: bool,
    generic_addressing: Addressing,
    generic_list_version: ListVersion,
    addressing_select: Entity<SelectState<Vec<SharedString>>>,
    list_version_select: Entity<SelectState<Vec<SharedString>>>,
    advanced_open: bool,
    access_key: Entity<InputState>,
    secret_key: Entity<InputState>,
    session_token: Entity<InputState>,
    /// For AWS: typed keys, environment variables, or one of the shared profiles.
    credential_select: Entity<SelectState<Vec<SharedString>>>,
    /// The profiles of this computer's AWS configuration, `None` when it has
    /// none; the usable ones follow "typed keys" and "environment" in the select.
    local_profiles: Option<Vec<LocalProfile>>,
    /// The AWS authentication mode chosen in the select.
    aws_auth: AwsAuthMode,
    /// Shown once the user has tried to save or test.
    problems: Vec<Problem>,
    /// Whether a connection test request is currently in flight (tracked
    /// independently of `check` so input edits never unlock an active test).
    testing: bool,
    /// Monotonic counter so a stale test response never overwrites newer state.
    check_generation: u64,
    check: Check,
    /// Whether `aws sso login` is currently running from this form.
    sso_logging_in: bool,
    sso_generation: u64,
    sso_cancel: Option<tokio::sync::watch::Sender<bool>>,
    sso_url: Option<String>,
    sso_code: Option<String>,
    sso_status: Option<String>,
    sso_error: Option<String>,
    sso_code_copied: bool,
    saving: bool,
    save_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for ConnectionForm {
    fn drop(&mut self) {
        if let Some(cancel) = self.sso_cancel.take() {
            let _ = cancel.send(true);
        }
    }
}

impl EventEmitter<ConnectionFormEvent> for ConnectionForm {}

impl ConnectionForm {
    pub fn new(
        existing: Option<Profile>,
        secret_state: SecretState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft = existing
            .as_ref()
            .map_or_else(|| Draft::new(Service::Aws), Draft::from_profile);
        let mut input = |value: &str, masked: bool| {
            let value = value.to_string();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .masked(masked)
            })
        };
        let name = input(&draft.name, false);
        let region = input(&draft.region, false);
        let endpoint = input(&draft.endpoint, false);
        let bucket = input(&draft.bucket, false);
        let default_prefix = input(&draft.default_prefix, false);
        let access_key = input(&draft.access_key, false);
        let secret_key = input("", true);
        let session_token = input("", true);

        let addressing_items: Vec<SharedString> = vec![
            t!("form.addressing_path").into_owned().into(),
            t!("form.addressing_virtual").into_owned().into(),
        ];
        let addressing_row = match draft.generic_addressing {
            Addressing::Virtual => 1,
            _ => 0,
        };
        let addressing_select = cx.new(|cx| {
            SelectState::new(
                addressing_items,
                Some(IndexPath::default().row(addressing_row)),
                window,
                cx,
            )
        });

        let list_version_items: Vec<SharedString> = vec![
            t!("form.list_version_v2").into_owned().into(),
            t!("form.list_version_v1").into_owned().into(),
        ];
        let list_version_row = match draft.generic_list_version {
            ListVersion::V1 => 1,
            ListVersion::V2 => 0,
        };
        let list_version_select = cx.new(|cx| {
            SelectState::new(
                list_version_items,
                Some(IndexPath::default().row(list_version_row)),
                window,
                cx,
            )
        });
        let advanced_open = draft.service == Service::Generic
            && (draft.generic_addressing == Addressing::Virtual
                || draft.generic_list_version == ListVersion::V1);

        let services: Vec<SharedString> = Service::ALL
            .iter()
            .map(|service| t!(service.label_key()).into_owned().into())
            .collect();
        let selected = Service::ALL
            .iter()
            .position(|service| *service == draft.service)
            .map(|row| IndexPath::default().row(row));
        let service_select = cx.new(|cx| SelectState::new(services, selected, window, cx));

        let local_profiles = aws_profiles::discover();
        // The usable profiles, and the one being edited even if it is gone
        // from the files, so the form shows what the connection uses.
        let mut usable: Vec<(String, bool)> = local_profiles
            .iter()
            .flatten()
            .filter(|profile| profile.unusable.is_none())
            .map(|profile| (profile.name.clone(), profile.is_sso))
            .collect();
        let initial_shared_name = match &draft.aws_auth {
            AwsAuthMode::SharedConfig(name) => Some(name.clone()),
            _ => None,
        };
        if let Some(opt_name) = &initial_shared_name {
            let display = opt_name.as_deref().unwrap_or("default");
            if !usable
                .iter()
                .any(|(existing_name, _)| existing_name == display)
            {
                let is_sso = local_profiles
                    .iter()
                    .flatten()
                    .find(|profile| profile.name == display)
                    .is_some_and(|profile| profile.is_sso);
                usable.push((display.to_string(), is_sso));
            }
        }
        let mut sources: Vec<SharedString> = vec![
            t!("form.credentials_typed").into_owned().into(),
            t!("form.credentials_env").into_owned().into(),
        ];
        sources.extend(usable.iter().map(|(name, is_sso)| {
            if *is_sso {
                SharedString::from(t!("form.credentials_profile_sso", name = name).into_owned())
            } else {
                SharedString::from(t!("form.credentials_profile", name = name).into_owned())
            }
        }));
        let selected_source = match &draft.aws_auth {
            AwsAuthMode::AccessKeys => 0,
            AwsAuthMode::Environment => 1,
            AwsAuthMode::SharedConfig(opt_name) => {
                let target = opt_name.as_deref().unwrap_or("default");
                usable
                    .iter()
                    .position(|(usable_name, _)| usable_name == target)
                    .map_or(0, |index| index + 2)
            }
        };
        let usable_names: Vec<String> = usable.into_iter().map(|(name, _)| name).collect();
        let credential_select = cx.new(|cx| {
            SelectState::new(
                sources,
                Some(IndexPath::default().row(selected_source)),
                window,
                cx,
            )
        });
        let mut subscriptions = Vec::new();
        for field in [
            &name,
            &region,
            &endpoint,
            &bucket,
            &default_prefix,
            &access_key,
            &secret_key,
            &session_token,
        ] {
            subscriptions.push(cx.subscribe(
                field,
                |form: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        form.problems.clear();
                        form.save_error = None;
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &credential_select,
            window,
            move |form, select, _: &SelectEvent<Vec<SharedString>>, window, cx| {
                let row = select.read(cx).selected_index(cx).map(|index| index.row);
                form.aws_auth = match row {
                    Some(0) | None => AwsAuthMode::AccessKeys,
                    Some(1) => AwsAuthMode::Environment,
                    Some(r) => usable_names
                        .get(r - 2)
                        .cloned()
                        .map(|name| AwsAuthMode::SharedConfig(Some(name)))
                        .unwrap_or(AwsAuthMode::AccessKeys),
                };
                form.problems.clear();
                form.save_error = None;
                form.clear_sso_feedback();
                // Fill what the profile tells, without replacing anything typed.
                if let AwsAuthMode::SharedConfig(Some(name)) = form.aws_auth.clone() {
                    let region = form
                        .local_profiles
                        .iter()
                        .flatten()
                        .find(|profile| profile.name == name)
                        .and_then(|profile| profile.region.clone());
                    for (input, value) in [(&form.name, Some(name)), (&form.region, region)] {
                        if let Some(value) = value {
                            input.update(cx, |input, cx| {
                                if input.value().trim().is_empty() {
                                    input.set_value(value, window, cx);
                                }
                            });
                        }
                    }
                }
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe(
            &service_select,
            |form, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                let row = select.read(cx).selected_index(cx).map(|index| index.row);
                if let Some(service) = row.and_then(|row| Service::ALL.get(row)) {
                    form.service = *service;
                    if form.service != Service::Oss {
                        form.bucket_domain = false;
                    }
                    if form.service != Service::Generic {
                        form.advanced_open = false;
                    }
                    form.problems.clear();
                    form.save_error = None;
                    form.clear_sso_feedback();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &addressing_select,
            |form, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                let row = select.read(cx).selected_index(cx).map(|index| index.row);
                form.generic_addressing = match row {
                    Some(1) => Addressing::Virtual,
                    _ => Addressing::Path,
                };
                form.problems.clear();
                form.save_error = None;
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe(
            &list_version_select,
            |form, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                let row = select.read(cx).selected_index(cx).map(|index| index.row);
                form.generic_list_version = match row {
                    Some(1) => ListVersion::V1,
                    _ => ListVersion::V2,
                };
                form.problems.clear();
                form.save_error = None;
                cx.notify();
            },
        ));

        Self {
            service: draft.service,
            service_select,
            name,
            region,
            endpoint,
            bucket,
            default_prefix,
            bucket_domain: draft.bucket_domain,
            generic_addressing: draft.generic_addressing,
            generic_list_version: draft.generic_list_version,
            addressing_select,
            list_version_select,
            advanced_open,
            access_key,
            secret_key,
            session_token,
            credential_select,
            local_profiles,
            aws_auth: draft.aws_auth.clone(),
            secret_state: if existing.is_some() {
                secret_state
            } else {
                SecretState::NotNeeded
            },
            existing,
            problems: Vec::new(),
            testing: false,
            check_generation: 0,
            check: Check::NotRun,
            sso_logging_in: false,
            sso_generation: 0,
            sso_cancel: None,
            sso_url: None,
            sso_code: None,
            sso_status: None,
            sso_error: None,
            sso_code_copied: false,
            saving: false,
            save_error: None,
            _subscriptions: subscriptions,
        }
    }

    fn draft(&self, cx: &App) -> Draft {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        Draft {
            service: self.service,
            name: text(&self.name),
            region: text(&self.region),
            endpoint: text(&self.endpoint),
            access_key: text(&self.access_key),
            secret_key: text(&self.secret_key),
            session_token: text(&self.session_token),
            bucket: text(&self.bucket),
            default_prefix: text(&self.default_prefix),
            bucket_domain: self.bucket_domain,
            generic_addressing: self.generic_addressing,
            generic_list_version: self.generic_list_version,
            aws_auth: self.aws_auth.clone(),
        }
    }

    fn selected_aws_profile_name(&self) -> Option<&str> {
        if self.service != Service::Aws {
            return None;
        }
        match &self.aws_auth {
            AwsAuthMode::SharedConfig(name) => Some(name.as_deref().unwrap_or("default")),
            _ => None,
        }
    }

    /// What the credential select's help says: where profiles come from,
    /// and which were left out and why.
    fn credentials_help(&self) -> String {
        if matches!(self.aws_auth, AwsAuthMode::Environment) {
            return t!("form.credentials_env_help").into_owned();
        }
        // The profile this connection uses, if it is no longer usable.
        if let Some(name) = self.selected_aws_profile_name() {
            let found = self
                .local_profiles
                .iter()
                .flatten()
                .find(|profile| profile.name == name);
            match found {
                None => return t!("form.aws_profile_gone", name = name).into_owned(),
                Some(profile) => {
                    if let Some(why) = profile.unusable {
                        return t!(
                            "form.aws_profile_unusable",
                            name = name,
                            why = t!(why.message_key())
                        )
                        .into_owned();
                    }
                }
            }
        }
        let Some(profiles) = &self.local_profiles else {
            return t!("form.aws_config_missing").into_owned();
        };
        let left_out: Vec<String> = profiles
            .iter()
            .filter_map(|profile| {
                let why = profile.unusable?;
                Some(
                    t!(
                        "form.aws_profile_left_out",
                        name = profile.name,
                        why = t!(why.message_key())
                    )
                    .into_owned(),
                )
            })
            .collect();
        if left_out.is_empty() {
            t!("form.aws_config_help").into_owned()
        } else {
            let separator = t!("form.list_separator");
            t!(
                "form.aws_config_left_out",
                profiles = left_out.join(&separator)
            )
            .into_owned()
        }
    }

    /// The profile to save or test, or `None` after recording what is missing.
    fn validated_for_save(&mut self, cx: &mut Context<Self>) -> Option<Profile> {
        let draft = self.draft(cx);
        let mode = match &self.existing {
            Some(existing) => DraftValidationMode::Edit {
                existing,
                secret_state: self.secret_state,
            },
            None => DraftValidationMode::Create,
        };
        self.problems = draft.problems_for(mode);
        cx.notify();
        self.problems
            .is_empty()
            .then(|| draft.to_profile(self.existing.as_ref()))
    }

    fn validated_for_test(&mut self, cx: &mut Context<Self>) -> Option<Profile> {
        let draft = self.draft(cx);
        self.problems = draft.problems_for(DraftValidationMode::Test {
            existing: self.existing.as_ref(),
            secret_state: self.secret_state,
        });
        cx.notify();
        self.problems
            .is_empty()
            .then(|| draft.to_profile(self.existing.as_ref()))
    }

    /// Whether a test, save, or SSO sign-in is in flight; other actions are refused meanwhile.
    pub fn is_busy(&self) -> bool {
        self.saving || self.testing || self.sso_logging_in
    }

    fn selected_aws_profile_is_sso(&self) -> bool {
        let Some(name) = self.selected_aws_profile_name() else {
            return false;
        };
        self.local_profiles
            .iter()
            .flatten()
            .find(|profile| profile.name == name)
            .is_some_and(|profile| profile.is_sso)
    }

    fn clear_sso_feedback(&mut self) {
        self.sso_url = None;
        self.sso_code = None;
        self.sso_status = None;
        self.sso_error = None;
        self.sso_code_copied = false;
    }

    fn start_sso_login(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(profile_name) = self.selected_aws_profile_name().map(str::to_string) else {
            return;
        };
        let Some(requests) = AppBackend::requests(cx) else {
            self.sso_error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.sso_generation += 1;
        let generation = self.sso_generation;
        let session_id = format!("form-sso-{generation}");
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel::<
            supas3_core::commands::profiles::SsoLoginEvent,
        >();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

        self.sso_logging_in = true;
        self.sso_cancel = Some(cancel_tx);
        self.sso_url = None;
        self.sso_code = None;
        self.sso_status = Some(t!("sso.signing_in").into_owned());
        self.sso_error = None;
        self.sso_code_copied = false;
        self.check = Check::NotRun;
        cx.notify();

        cx.spawn(async move |form, cx| {
            while let Some(event) = progress_rx.recv().await {
                let keep_going = form
                    .update(cx, |form, cx| {
                        if form.sso_generation != generation {
                            return false;
                        }
                        if let Some(url) = event.url {
                            form.sso_url = Some(url);
                        }
                        if let Some(code) = event.user_code {
                            form.sso_code = Some(code);
                        }
                        if !event.line.is_empty() {
                            form.sso_status = Some(event.line);
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |form, cx| {
            let result = requests
                .login_sso(profile_name, session_id, progress_tx, cancel_rx)
                .await;
            let _ = form.update(cx, |form, cx| {
                if form.sso_generation == generation {
                    form.sso_logging_in = false;
                    form.sso_cancel = None;
                    match result {
                        Ok(_) => {
                            form.sso_status = Some(t!("sso.signed_in").into_owned());
                            form.sso_error = None;
                            form.check = Check::NotRun;
                        }
                        Err(message) => {
                            if message.contains("cancelled") {
                                form.sso_status = Some(t!("sso.cancelled").into_owned());
                                form.sso_error = None;
                            } else {
                                form.sso_status = None;
                                form.sso_error = Some(message);
                            }
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn cancel_sso_login(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.sso_cancel.take() {
            let _ = cancel.send(true);
            cx.notify();
        }
    }

    fn test(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(profile) = self.validated_for_test(cx) else {
            return;
        };
        let tested = self.draft(cx);
        let Some(requests) = AppBackend::requests(cx) else {
            self.check = Check::Failed(tested, t!("error.backend_stopped").into_owned());
            return;
        };
        self.check_generation += 1;
        let generation = self.check_generation;
        self.testing = true;
        self.check = Check::NotRun;
        cx.notify();
        cx.spawn(async move |form, cx| {
            let result = requests.check_profile_typed(profile).await;
            let _ = form.update(cx, |form, cx| {
                if form.check_generation == generation {
                    form.testing = false;
                    form.check = match result {
                        Ok(()) => Check::Passed(tested),
                        Err(error) => {
                            if error.is_missing_credentials() {
                                form.secret_state = SecretState::Missing;
                            }
                            Check::Failed(tested, error.message)
                        }
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(profile) = self.validated_for_save(cx) else {
            return;
        };
        let Some(requests) = AppBackend::requests(cx) else {
            self.save_error = Some(t!("error.backend_stopped").into_owned());
            return;
        };
        self.saving = true;
        self.save_error = None;
        let editing = self.existing.is_some();
        cx.spawn(async move |form, cx| {
            let result = requests.save_profile(profile, editing).await;
            let _ = form.update(cx, |form, cx| {
                form.saving = false;
                match result {
                    Ok(saved) => cx.emit(ConnectionFormEvent::Saved(Box::new(saved))),
                    Err(message) => form.save_error = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The message for a field's problem, if it has one.
    fn problem(&self, among: &[Problem]) -> Option<String> {
        self.problems
            .iter()
            .find(|problem| among.contains(problem))
            .map(|problem| t!(problem.message_key()).into_owned())
    }

    fn field(
        &self,
        label: &str,
        input: &Entity<InputState>,
        help: Option<String>,
        problems: &[Problem],
        cx: &App,
    ) -> Field {
        let problem = self.problem(problems);
        let danger = cx.theme().danger;
        let field = Field::new()
            .label(t!(label).into_owned())
            .child(Input::new(input).disabled(self.is_busy()));
        match (problem, help) {
            (Some(problem), _) => {
                field.description_fn(move |_, _| div().text_color(danger).child(problem.clone()))
            }
            (None, Some(help)) => field.description(help),
            (None, None) => field,
        }
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let draft = self.draft(cx);
        let is_aws = self.service == Service::Aws;
        let is_oss = self.service == Service::Oss;
        let uses_bucket_domain = draft.uses_bucket_domain();
        let typed_keys = draft.uses_access_keys();
        let editing_missing = self.existing.as_ref().is_some_and(|ex| {
            ex.needs_secret()
                && (self.secret_state == SecretState::Missing || ex.credentials_missing)
        });
        let editing_session_only =
            self.existing.is_some() && self.secret_state == SecretState::SessionOnly && typed_keys;
        let requires_reentry = self
            .existing
            .as_ref()
            .is_some_and(|ex| !editing_missing && draft.requires_secret_reentry_on_change(ex));
        let missing_banner = (editing_missing && typed_keys).then(|| {
            let ak_empty = draft.access_key.trim().is_empty();
            let sk_empty = draft.secret_key.is_empty();
            if ak_empty && sk_empty {
                t!("form.missing_both_banner").into_owned()
            } else if ak_empty {
                t!("form.missing_akid_banner").into_owned()
            } else {
                t!("form.missing_secret_banner").into_owned()
            }
        });
        let endpoint_help = if uses_bucket_domain {
            Some(t!("form.endpoint_bucket_domain_help").into_owned())
        } else {
            match self.service.endpoint_for(&draft.region) {
                Some(endpoint) => {
                    Some(t!("form.endpoint_default", endpoint = endpoint).into_owned())
                }
                None if self.service == Service::Minio => {
                    Some(t!("form.endpoint_minio_example").into_owned())
                }
                None if self.service == Service::R2 => {
                    Some(t!("form.endpoint_r2_example").into_owned())
                }
                None if self.service == Service::Generic => None,
                None => Some(t!("form.endpoint_from_region").into_owned()),
            }
        };
        let secret_help = if self.existing.is_some() {
            if editing_missing {
                Some(t!("form.secret_missing_help").into_owned())
            } else if requires_reentry {
                Some(t!("form.secret_reenter_help").into_owned())
            } else {
                Some(t!("form.secret_keep").into_owned())
            }
        } else {
            None
        };
        let busy = self.is_busy();

        // A finished result is shown only for the values it was run against.
        let (check_text, check_error) = if self.testing {
            (Some(t!("form.testing").into_owned()), None)
        } else {
            match &self.check {
                Check::Passed(tested) if *tested == draft => {
                    (Some(t!("form.test_passed").into_owned()), None)
                }
                Check::Failed(tested, message) if *tested == draft => (
                    Some(t!("form.test_failed_title").into_owned()),
                    Some(message.clone()),
                ),
                _ => (None, None),
            }
        };
        let check_passed =
            !self.testing && matches!(&self.check, Check::Passed(tested) if *tested == draft);
        let check_failed = check_error.is_some();
        // The fields take what the window leaves after the dialog's title,
        // its actions, margins and any result shown under the fields, so
        // the actions stay in view.
        let below = 15.
            + if missing_banner.is_some() { 4. } else { 0. }
            + if editing_session_only { 2.5 } else { 0. }
            + if check_text.is_some() { 3. } else { 0. }
            + if check_error.is_some() { 5. } else { 0. }
            + if self.save_error.is_some() { 3. } else { 0. };
        let fields_height = (window.viewport_size().height
            - rems(below).to_pixels(window.rem_size()))
        .max(rems(10.).to_pixels(window.rem_size()))
        .min(rems(32.).to_pixels(window.rem_size()));

        let warning_color = cx.theme().warning;
        let success_color = cx.theme().success;
        let danger_color = cx.theme().danger;
        let primary_color = cx.theme().primary;
        let border_color = cx.theme().border;
        let secondary_bg = cx.theme().secondary;
        let muted_fg = cx.theme().muted_foreground;
        let radius = cx.theme().radius;
        let radius_lg = cx.theme().radius_lg;

        v_flex()
            .gap_4()
            .when_some(missing_banner, |this, text| {
                this.child(
                    h_flex()
                        .items_start()
                        .gap_2()
                        .p_2p5()
                        .rounded(radius)
                        .border_1()
                        .border_color(warning_color)
                        .bg(secondary_bg)
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .size_4()
                                .mt_0p5()
                                .flex_shrink_0()
                                .text_color(warning_color),
                        )
                        .child(div().flex_1().min_w_0().text_sm().child(text)),
                )
            })
            .when(editing_session_only, |this| {
                this.child(
                    div()
                        .p_2()
                        .rounded(radius)
                        .border_1()
                        .border_color(border_color)
                        .bg(secondary_bg)
                        .text_xs()
                        .text_color(muted_fg)
                        .child(t!("form.session_only_note").into_owned()),
                )
            })
            .child(
                // The fields scroll inside the dialog so the actions below
                // stay reachable in a short window.
                v_flex()
                    .max_h(fields_height)
                    .overflow_y_scrollbar()
                    .pr_3()
                    .gap_3()
                    .child(
                        Form::new()
                            .child(
                                Field::new().label(t!("form.service").into_owned()).child(
                                    v_flex()
                                        .gap_2()
                                        .child(Select::new(&self.service_select).disabled(busy))
                                        .when(!self.service.is_verified(), |this| {
                                            this.child(
                                                div()
                                                    .text_sm()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(t!("form.unverified").into_owned()),
                                            )
                                        })
                                        .when(self.service == Service::R2, |this| {
                                            this.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(t!("form.r2_note").into_owned()),
                                            )
                                        }),
                                ),
                            )
                            .child(self.field(
                                "form.name",
                                &self.name,
                                None,
                                &[Problem::NameMissing],
                                cx,
                            ))
                            .child(
                                self.field(
                                    "form.region",
                                    &self.region,
                                    Some(
                                        t!(
                                            "form.region_example",
                                            example = self.service.region_example()
                                        )
                                        .into_owned(),
                                    ),
                                    &[Problem::RegionMissing],
                                    cx,
                                ),
                            )
                            .child(
                                Field::new()
                                    .label(t!("form.oss_custom_domain").into_owned())
                                    .description(t!("form.oss_custom_domain_help").into_owned())
                                    .child(
                                        Checkbox::new("oss-bucket-domain")
                                            .checked(self.bucket_domain)
                                            .disabled(busy)
                                            .label(
                                                t!("form.oss_custom_domain_toggle").into_owned(),
                                            )
                                            .on_click(cx.listener(|form, checked: &bool, _, cx| {
                                                form.bucket_domain = *checked;
                                                form.problems.clear();
                                                form.save_error = None;
                                                cx.notify();
                                            })),
                                    )
                                    .visible(is_oss),
                            )
                            .child(
                                self.field(
                                    "form.endpoint",
                                    &self.endpoint,
                                    endpoint_help,
                                    &[
                                        Problem::EndpointMissing,
                                        Problem::EndpointUnsafe,
                                        Problem::BucketDomainEndpointInvalid,
                                    ],
                                    cx,
                                )
                                .visible(!is_aws),
                            )
                            .child(
                                Field::new()
                                    .label(t!("form.credentials").into_owned())
                                    .child(Select::new(&self.credential_select).disabled(busy))
                                    .description(self.credentials_help())
                                    .visible(is_aws),
                            )
                            .child({
                                let show_sso = self.selected_aws_profile_is_sso();
                                let theme = cx.theme();
                                let border = theme.border;
                                let bg = theme.secondary;
                                let muted = theme.muted_foreground;
                                let sso_url = self.sso_url.clone();
                                let sso_code = self.sso_code.clone();
                                let sso_status = self.sso_status.clone();
                                let sso_error = self.sso_error.clone();
                                let sso_code_copied = self.sso_code_copied;
                                Field::new()
                                    .label("AWS SSO")
                                    .description(t!("sso.help").into_owned())
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .child(
                                                        Button::new("sso-sign-in")
                                                            .outline()
                                                            .label(t!("sso.sign_in").into_owned())
                                                            .loading(self.sso_logging_in)
                                                            .disabled(busy)
                                                            .on_click(cx.listener(
                                                                |form, _, _, cx| {
                                                                    form.start_sso_login(cx)
                                                                },
                                                            )),
                                                    )
                                                    .when(self.sso_logging_in, |this| {
                                                        this.child(
                                                            Button::new("sso-cancel")
                                                                .ghost()
                                                                .label(
                                                                    t!("sso.cancel").into_owned(),
                                                                )
                                                                .on_click(cx.listener(
                                                                    |form, _, _, cx| {
                                                                        form.cancel_sso_login(cx)
                                                                    },
                                                                )),
                                                        )
                                                    }),
                                            )
                                            .when(
                                                sso_url.is_some()
                                                    || sso_code.is_some()
                                                    || sso_status.is_some(),
                                                |this| {
                                                    this.child(
                                                        v_flex()
                                                            .gap_1p5()
                                                            .p_2()
                                                            .rounded(theme.radius)
                                                            .border_1()
                                                            .border_color(border)
                                                            .bg(bg)
                                                            .when_some(
                                                                sso_code.clone(),
                                                                |box_el, code| {
                                                                    let copy_code = code.clone();
                                                                    box_el.child(
                                                                        h_flex()
                                                                            .gap_2()
                                                                            .items_center()
                                                                            .justify_between()
                                                                            .child(
                                                                                h_flex()
                                                                                    .gap_2()
                                                                                    .child(
                                                                                        div()
                                                                                            .text_xs()
                                                                                            .text_color(muted)
                                                                                            .child(t!("sso.device_code").into_owned()),
                                                                                    )
                                                                                    .child(
                                                                                        div()
                                                                                            .text_sm()
                                                                                            .font_semibold()
                                                                                            .child(code),
                                                                                    ),
                                                                            )
                                                                            .child(
                                                                                Button::new(
                                                                                    "sso-copy-code",
                                                                                )
                                                                                .ghost()
                                                                                .xsmall()
                                                                                .label(
                                                                                    if sso_code_copied {
                                                                                        t!("sso.code_copied")
                                                                                    } else {
                                                                                        t!("sso.copy_code")
                                                                                    }
                                                                                    .into_owned(),
                                                                                )
                                                                                .on_click(cx.listener(
                                                                                    move |form, _, _, cx| {
                                                                                        cx.write_to_clipboard(
                                                                                            ClipboardItem::new_string(copy_code.clone()),
                                                                                        );
                                                                                        form.sso_code_copied = true;
                                                                                        cx.notify();
                                                                                    },
                                                                                )),
                                                                            ),
                                                                    )
                                                                },
                                                            )
                                                            .when_some(
                                                                sso_url.clone(),
                                                                |box_el, url| {
                                                                    let open_url = url.clone();
                                                                    box_el.child(
                                                                        h_flex()
                                                                            .gap_2()
                                                                            .items_center()
                                                                            .justify_between()
                                                                            .child(
                                                                                div()
                                                                                    .flex_1()
                                                                                    .min_w_0()
                                                                                    .truncate()
                                                                                    .text_xs()
                                                                                    .text_color(muted)
                                                                                    .child(url),
                                                                            )
                                                                            .child(
                                                                                Button::new(
                                                                                    "sso-open-url",
                                                                                )
                                                                                .ghost()
                                                                                .xsmall()
                                                                                .label(
                                                                                    t!("sso.open_browser")
                                                                                        .into_owned(),
                                                                                )
                                                                                .on_click(
                                                                                    move |_, _, cx| {
                                                                                        cx.open_url(&open_url);
                                                                                    },
                                                                                ),
                                                                            ),
                                                                    )
                                                                },
                                                            )
                                                            .when_some(
                                                                sso_status.clone(),
                                                                |box_el, status| {
                                                                    box_el.child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(muted)
                                                                            .child(status),
                                                                    )
                                                                },
                                                            ),
                                                    )
                                                },
                                            )
                                            .when_some(sso_error, |this, error| {
                                                this.child(
                                                    ErrorDetails::new("sso-error", error).danger(),
                                                )
                                            }),
                                    )
                                    .visible(show_sso)
                            }),
                    )
                    .when(typed_keys, |this| {
                        this.child(
                            v_flex()
                                .gap_3()
                                .p_3()
                                .rounded(radius_lg)
                                .border_1()
                                .border_color(border_color)
                                .bg(secondary_bg.opacity(0.45))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::default()
                                                .path("icons/key-round.svg")
                                                .small()
                                                .text_color(primary_color),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .child(t!("form.credentials_section").into_owned()),
                                        ),
                                )
                                .child(
                                    Form::new()
                                        .child(self.field(
                                            "form.access_key",
                                            &self.access_key,
                                            None,
                                            &[Problem::AccessKeyMissing],
                                            cx,
                                        ))
                                        .child(self.field(
                                            "form.secret_key",
                                            &self.secret_key,
                                            secret_help,
                                            &[
                                                Problem::SecretKeyMissing,
                                                Problem::SecretRequiredForCredentialChange,
                                            ],
                                            cx,
                                        ))
                                        .child(self.field(
                                            "form.session_token",
                                            &self.session_token,
                                            Some(
                                                if self.existing.is_some()
                                                    && !editing_missing
                                                    && !requires_reentry
                                                {
                                                    t!("form.session_token_keep")
                                                } else {
                                                    t!("form.session_token_help")
                                                }
                                                .into_owned(),
                                            ),
                                            &[],
                                            cx,
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .child(
                                            Icon::default()
                                                .path("icons/lock.svg")
                                                .xsmall()
                                                .flex_shrink_0(),
                                        )
                                        .child(t!("form.keychain_note").into_owned()),
                                ),
                        )
                    })
                    .child(
                        Form::new()
                            .child(self.field(
                                "form.bucket",
                                &self.bucket,
                                Some(
                                    if uses_bucket_domain {
                                        t!("form.bucket_bound_help")
                                    } else {
                                        t!("form.bucket_help")
                                    }
                                    .into_owned(),
                                ),
                                &[
                                    Problem::BucketMissing,
                                    Problem::CosBucketNeedsAppId,
                                    Problem::OssBucketHasUnderscore,
                                    Problem::BucketHasDot,
                                ],
                                cx,
                            ))
                            .child(
                                self.field(
                                    "form.default_prefix",
                                    &self.default_prefix,
                                    Some(t!("form.default_prefix_help").into_owned()),
                                    &[Problem::DefaultPrefixInvalid],
                                    cx,
                                )
                                .visible(!draft.bucket.trim().is_empty() || uses_bucket_domain),
                            )
                            .child(
                                Field::new()
                                    .label(t!("form.advanced_compat").into_owned())
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                Button::new("toggle-advanced-compat")
                                                    .ghost()
                                                    .small()
                                                    .icon(if self.advanced_open {
                                                        IconName::ChevronDown
                                                    } else {
                                                        IconName::ChevronRight
                                                    })
                                                    .label(
                                                        if self.advanced_open {
                                                            t!("form.advanced_hide")
                                                        } else {
                                                            t!("form.advanced_show")
                                                        }
                                                        .into_owned(),
                                                    )
                                                    .disabled(busy)
                                                    .on_click(cx.listener(|form, _, _, cx| {
                                                        form.advanced_open = !form.advanced_open;
                                                        cx.notify();
                                                    })),
                                            )
                                            .when(self.advanced_open, |this| {
                                                this.child(
                                                    v_flex()
                                                        .gap_2()
                                                        .p_2()
                                                        .rounded(radius)
                                                        .border_1()
                                                        .border_color(border_color)
                                                        .bg(secondary_bg)
                                                        .child(
                                                            v_flex()
                                                                .gap_1()
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(muted_fg)
                                                                        .child(
                                                                            t!("form.addressing")
                                                                                .into_owned(),
                                                                        ),
                                                                )
                                                                .child(
                                                                    Select::new(
                                                                        &self.addressing_select,
                                                                    )
                                                                    .small()
                                                                    .disabled(busy),
                                                                ),
                                                        )
                                                        .child(
                                                            v_flex()
                                                                .gap_1()
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(muted_fg)
                                                                        .child(
                                                                            t!("form.list_version")
                                                                                .into_owned(),
                                                                        ),
                                                                )
                                                                .child(
                                                                    Select::new(
                                                                        &self.list_version_select,
                                                                    )
                                                                    .small()
                                                                    .disabled(busy),
                                                                ),
                                                        ),
                                                )
                                            }),
                                    )
                                    .visible(self.service == Service::Generic),
                            ),
                    ),
            )
            .when_some(check_text, |this, text| {
                let (banner_border, banner_text, banner_icon) = if check_failed {
                    (danger_color, danger_color, IconName::TriangleAlert)
                } else if check_passed {
                    (success_color, success_color, IconName::CircleCheck)
                } else {
                    (border_color, muted_fg, IconName::RotateCw)
                };
                this.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded(radius)
                        .border_1()
                        .border_color(banner_border)
                        .bg(secondary_bg)
                        .child(
                            Icon::new(banner_icon)
                                .small()
                                .flex_shrink_0()
                                .text_color(banner_text),
                        )
                        .child(div().text_sm().text_color(banner_text).child(text)),
                )
            })
            .when_some(check_error, |this, error| {
                this.child(ErrorDetails::new("check-error", error))
            })
            .when_some(self.save_error.clone(), |this, error| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(danger_color)
                        .child(t!("form.save_failed", detail = error).into_owned()),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("test-connection")
                            .outline()
                            .label(t!("form.test").into_owned())
                            .loading(self.testing)
                            .disabled(busy)
                            .on_click(cx.listener(|form, _, _, cx| form.test(cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel-connection")
                            .ghost()
                            .label(t!("action.cancel").into_owned())
                            .disabled(busy)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(ConnectionFormEvent::Cancelled);
                            })),
                    )
                    .child(
                        Button::new("save-connection")
                            .primary()
                            .label(
                                if self.existing.is_some() {
                                    t!("action.save")
                                } else {
                                    t!("action.add")
                                }
                                .into_owned(),
                            )
                            .loading(self.saving)
                            .disabled(busy)
                            .on_click(cx.listener(|form, _, _, cx| form.save(cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::ConnectionForm;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, TestAppContext, Window, WindowBounds, WindowOptions,
    };

    struct Host {
        form: Entity<ConnectionForm>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.form.clone())
        }
    }

    #[gpui_kit::test]
    async fn editing_a_field_clears_validation_problems_without_unlocking_active_test(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let form = cx.new(|cx| {
                        ConnectionForm::new(
                            None,
                            supas3_core::credentials::SecretState::NotNeeded,
                            window,
                            cx,
                        )
                    });
                    Host { form }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("save-connection", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let form = host.read(cx).form.read(cx);
            assert!(
                !form.problems.is_empty(),
                "saving an empty form must report validation problems"
            );
            assert!(!form.is_busy());
        });

        // Typing into a field clears validation problems immediately.
        cx.update_window(window, |_, window, cx| {
            let form = host.read(cx).form.clone();
            let name = form.read(cx).name.clone();
            name.update(cx, |input, cx| input.focus(window, cx));
            window.input("Production", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let form = host.read(cx).form.read(cx);
            assert!(
                form.problems.is_empty(),
                "editing an input must clear stale validation problems"
            );
        });

        // An active connection test locks the form even if an input event arrives.
        cx.update_window(window, |_, window, cx| {
            let form = host.read(cx).form.clone();
            form.update(cx, |form, cx| {
                form.testing = true;
                cx.notify();
            });
            let name = form.read(cx).name.clone();
            name.update(cx, |input, cx| input.focus(window, cx));
            window.input("Edited", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let form = host.read(cx).form.read(cx);
            assert!(form.is_busy(), "testing flag must stay locked across edits");
        });

        // Active SSO sign-in also keeps the form busy and cancellation signals the channel.
        let (tx, rx) = tokio::sync::watch::channel(false);
        cx.update(|cx| {
            let form = host.read(cx).form.clone();
            form.update(cx, |form, cx| {
                form.testing = false;
                form.sso_logging_in = true;
                form.sso_cancel = Some(tx);
                assert!(form.is_busy());
                form.cancel_sso_login(cx);
            });
        });
        assert!(*rx.borrow(), "cancel_sso_login must signal cancellation");
    }

    #[gpui_kit::test]
    async fn missing_secret_form_allows_metadata_save_blocks_empty_test_and_enforces_strict_reuse(
        cx: &mut TestAppContext,
    ) {
        use crate::connection::Problem;
        use supas3_core::credentials::{CredentialType, Profile, SecretState};

        cx.update(gpui_kit::init);
        let mut missing_profile = Profile::new(
            "Imported MinIO".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "http://127.0.0.1:9000".into(),
                access_key_id: String::new(),
                secret_access_key: String::new(),
            },
            Some("us-east-1".into()),
        );
        missing_profile.credentials_missing = true;

        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| Host {
                    form: cx.new(|cx| {
                        ConnectionForm::new(
                            Some(missing_profile.clone()),
                            SecretState::Missing,
                            window,
                            cx,
                        )
                    }),
                })
            })
            .expect("open missing-secret form window")
        });

        // Metadata-only save (even with empty AKID from omit_access_key_ids) validates cleanly,
        // whereas Test blocks with AccessKeyMissing + SecretKeyMissing!
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let form = host.read(cx).form.clone();
            form.update(cx, |form, cx| {
                assert!(form.validated_for_save(cx).is_some());
                assert!(form.validated_for_test(cx).is_none());
                assert!(form.problems.contains(&Problem::AccessKeyMissing));
                assert!(form.problems.contains(&Problem::SecretKeyMissing));
            });
        })
        .unwrap();

        // Editing a complete Saved profile and changing endpoint without entering secret fails.
        let saved_profile = Profile::new(
            "Saved MinIO".into(),
            CredentialType::CustomEndpoint {
                endpoint_url: "http://127.0.0.1:9000".into(),
                access_key_id: "user".into(),
                secret_access_key: String::new(),
            },
            Some("us-east-1".into()),
        );
        let (window2, host2) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(720.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| Host {
                    form: cx.new(|cx| {
                        ConnectionForm::new(
                            Some(saved_profile.clone()),
                            SecretState::Saved,
                            window,
                            cx,
                        )
                    }),
                })
            })
            .expect("open saved form window")
        });
        cx.update_window(window2, |_, window, cx| {
            let form = host2.read(cx).form.clone();
            form.update(cx, |form, cx| {
                form.endpoint.update(cx, |input, cx| {
                    input.set_value("http://127.0.0.1:9001", window, cx);
                });
                assert!(form.validated_for_save(cx).is_none());
                assert!(form
                    .problems
                    .contains(&Problem::SecretRequiredForCredentialChange));
            });
        })
        .unwrap();
    }
}
