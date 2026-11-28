// SPDX-License-Identifier: AGPL-3.0-or-later
//! The form for adding or editing a connection.

use crate::app_state::AppBackend;
use crate::aws_profiles::{self, LocalProfile};
use crate::connection::{Draft, Problem, Service};
use crate::error_details::ErrorDetails;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::credentials::Profile;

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
    service: Service,
    service_select: Entity<SelectState<Vec<SharedString>>>,
    name: Entity<InputState>,
    region: Entity<InputState>,
    endpoint: Entity<InputState>,
    bucket: Entity<InputState>,
    bucket_domain: bool,
    access_key: Entity<InputState>,
    secret_key: Entity<InputState>,
    session_token: Entity<InputState>,
    /// For AWS: typed keys, or one of the profiles below.
    credential_select: Entity<SelectState<Vec<SharedString>>>,
    /// The profiles of this computer's AWS configuration, `None` when it has
    /// none; the usable ones follow "typed keys" in the select.
    local_profiles: Option<Vec<LocalProfile>>,
    /// The profile chosen in the select, if any.
    aws_profile: Option<String>,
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
    pub fn new(existing: Option<Profile>, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
        let access_key = input(&draft.access_key, false);
        let secret_key = input("", true);
        let session_token = input("", true);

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
        if let Some(name) = &draft.aws_profile {
            if !usable
                .iter()
                .any(|(existing_name, _)| existing_name == name)
            {
                let is_sso = local_profiles
                    .iter()
                    .flatten()
                    .find(|profile| &profile.name == name)
                    .is_some_and(|profile| profile.is_sso);
                usable.push((name.clone(), is_sso));
            }
        }
        let mut sources: Vec<SharedString> = vec![t!("form.credentials_typed").into_owned().into()];
        sources.extend(usable.iter().map(|(name, is_sso)| {
            if *is_sso {
                SharedString::from(t!("form.credentials_profile_sso", name = name).into_owned())
            } else {
                SharedString::from(t!("form.credentials_profile", name = name).into_owned())
            }
        }));
        let selected_source = draft
            .aws_profile
            .as_ref()
            .and_then(|name| {
                usable
                    .iter()
                    .position(|(usable_name, _)| usable_name == name)
            })
            .map_or(0, |index| index + 1);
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
                form.aws_profile = row
                    .and_then(|row| row.checked_sub(1))
                    .and_then(|index| usable_names.get(index).cloned());
                form.problems.clear();
                form.save_error = None;
                form.clear_sso_feedback();
                // Fill what the profile tells, without replacing anything typed.
                if let Some(name) = form.aws_profile.clone() {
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
                    form.problems.clear();
                    form.save_error = None;
                    form.clear_sso_feedback();
                    cx.notify();
                }
            },
        ));

        Self {
            service: draft.service,
            service_select,
            name,
            region,
            endpoint,
            bucket,
            bucket_domain: draft.bucket_domain,
            access_key,
            secret_key,
            session_token,
            credential_select,
            local_profiles,
            aws_profile: draft.aws_profile.clone(),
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
            bucket_domain: self.bucket_domain,
            aws_profile: self.aws_profile.clone(),
        }
    }

    /// What the credential select's help says: where profiles come from,
    /// and which were left out and why.
    fn credentials_help(&self) -> String {
        // The profile this connection uses, if it is no longer usable.
        if let Some(name) = &self.aws_profile {
            let found = self
                .local_profiles
                .iter()
                .flatten()
                .find(|profile| &profile.name == name);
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

    /// The profile to test or save, or `None` after recording what is missing.
    fn validated(&mut self, cx: &mut Context<Self>) -> Option<Profile> {
        let draft = self.draft(cx);
        self.problems = draft.problems(self.existing.is_some());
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
        if self.service != Service::Aws {
            return false;
        }
        let Some(name) = &self.aws_profile else {
            return false;
        };
        self.local_profiles
            .iter()
            .flatten()
            .find(|profile| &profile.name == name)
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
        let Some(profile_name) = self.aws_profile.clone() else {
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
        let Some(profile) = self.validated(cx) else {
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
            let result = requests.check_profile(profile).await;
            let _ = form.update(cx, |form, cx| {
                if form.check_generation == generation {
                    form.testing = false;
                    form.check = match result {
                        Ok(()) => Check::Passed(tested),
                        Err(message) => Check::Failed(tested, message),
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
        let Some(profile) = self.validated(cx) else {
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
        let typed_keys = !draft.uses_aws_profile();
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
                None if self.service == Service::Generic => None,
                None => Some(t!("form.endpoint_from_region").into_owned()),
            }
        };
        let secret_help = self
            .existing
            .is_some()
            .then(|| t!("form.secret_keep").into_owned());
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
        let check_failed = check_error.is_some();
        // The fields take what the window leaves after the dialog's title,
        // its actions, margins and any result shown under the fields, so
        // the actions stay in view.
        let below = 14.
            + if check_text.is_some() { 2. } else { 0. }
            + if check_error.is_some() { 5. } else { 0. }
            + if self.save_error.is_some() { 3. } else { 0. };
        let fields_height = (window.viewport_size().height
            - rems(below).to_pixels(window.rem_size()))
        .max(rems(10.).to_pixels(window.rem_size()))
        .min(rems(32.).to_pixels(window.rem_size()));

        v_flex()
            .gap_4()
            .child(
                // The fields scroll inside the dialog so the actions below
                // stay reachable in a short window.
                v_flex()
                    .max_h(fields_height)
                    .overflow_y_scrollbar()
                    .pr_3()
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
                            })
                            .child(
                                self.field(
                                    "form.access_key",
                                    &self.access_key,
                                    None,
                                    &[Problem::AccessKeyMissing],
                                    cx,
                                )
                                .visible(typed_keys),
                            )
                            .child(
                                self.field(
                                    "form.secret_key",
                                    &self.secret_key,
                                    secret_help,
                                    &[Problem::SecretKeyMissing],
                                    cx,
                                )
                                .visible(typed_keys),
                            )
                            .child(
                                self.field(
                                    "form.session_token",
                                    &self.session_token,
                                    Some(
                                        if self.existing.is_some() {
                                            t!("form.session_token_keep")
                                        } else {
                                            t!("form.session_token_help")
                                        }
                                        .into_owned(),
                                    ),
                                    &[],
                                    cx,
                                )
                                .visible(typed_keys),
                            )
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
                            )),
                    ),
            )
            .when_some(check_text, |this, text| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(if check_failed {
                            cx.theme().danger
                        } else {
                            cx.theme().muted_foreground
                        })
                        .child(text),
                )
            })
            .when_some(check_error, |this, error| {
                this.child(ErrorDetails::new("check-error", error))
            })
            .when_some(self.save_error.clone(), |this, error| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(t!("form.save_failed", detail = error).into_owned()),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("test-connection")
                            .label(t!("form.test").into_owned())
                            .loading(self.testing)
                            .disabled(busy)
                            .on_click(cx.listener(|form, _, _, cx| form.test(cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel-connection")
                            .outline()
                            .label(t!("action.cancel").into_owned())
                            .disabled(busy)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(ConnectionFormEvent::Cancelled);
                            })),
                    )
                    .child(
                        Button::new("save-connection")
                            .primary()
                            // A new connection is added; an existing one saved.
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
                    let form = cx.new(|cx| ConnectionForm::new(None, window, cx));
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
}
