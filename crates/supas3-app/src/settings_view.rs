// SPDX-License-Identifier: AGPL-3.0-or-later
//! Unified multi-page desktop Settings dialog powered by
//! `gpui_kit::component::setting`.
//!
//! Pages:
//! 1. **General**: Language, appearance theme, layout toggles, preview cache.
//! 2. **Transfers**: Concurrency, per-transfer bandwidth cap, custom staging dir.
//! 3. **Network & TLS**: Global S3 HTTP/HTTPS proxy (`Direct` / `SystemEnv` /
//!    `Manual`), manual `NO_PROXY`, keychain-isolated proxy password with live
//!    `SecretState`, and validated custom CA PEM files (strictly transactional
//!    save; dirty state preserved on error).
//! 4. **Diagnostics**: Sanitized rolling log path, folder openers, dropped-line
//!    / writer status, and copyable sanitized diagnostics summary.

use crate::app_state::AppBackend;
use crate::backend::default_config_dir;
use crate::error_details::ErrorDetails;
use crate::logging;
use crate::settings::{Appearance, Language, Settings, TransferSettings, CONCURRENCY};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::setting::{
    SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage, Settings as SettingsPanel,
};
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, IndexPath, Sizable as _,
    StyledExt as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::path::PathBuf;
use supas3_core::commands::network::ProxyPasswordAction;
use supas3_core::credentials::SecretState;
use supas3_core::s3::network::{NetworkSettings, NetworkSettingsSnapshot, ProxyMode};

pub enum SettingsViewEvent {
    ChangeLanguage(Language),
    ChangeAppearance(Appearance),
    ToggleSidebarDefault(bool),
    ToggleDetailsDefault(bool),
    TransfersSaved(TransferSettings),
    ClearPreviewCache,
}

pub struct SettingsView {
    initial_page: usize,
    // General (mirrored from Workspace so controls reflect live state)
    language: Language,
    appearance: Appearance,
    sidebar_collapsed: bool,
    details_open: bool,

    // Transfers page
    concurrency_input: Entity<InputState>,
    bandwidth_input: Entity<InputState>,
    staging_input: Entity<InputState>,
    transfers_saving: bool,
    transfers_error: Option<String>,
    transfers_saved_notice: bool,

    // Network & TLS page
    network_loading: bool,
    network_saving: bool,
    ca_reloading: bool,
    network_dirty: bool,
    proxy_mode: ProxyMode,
    proxy_mode_select: Entity<SelectState<Vec<SharedString>>>,
    proxy_url_input: Entity<InputState>,
    proxy_username_input: Entity<InputState>,
    proxy_password_input: Entity<InputState>,
    no_proxy_input: Entity<InputState>,
    clear_proxy_password: bool,
    password_state: SecretState,
    custom_ca_paths: Vec<String>,
    ca_cert_count: usize,
    network_load_warning: Option<String>,
    network_error: Option<String>,
    network_status: Option<String>,

    // Diagnostics page
    config_dir: Option<PathBuf>,
    diagnostics_copied: bool,
    diagnostics_error: Option<String>,

    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsViewEvent> for SettingsView {}

fn proxy_mode_row(mode: ProxyMode) -> usize {
    match mode {
        ProxyMode::Direct => 0,
        ProxyMode::SystemEnv => 1,
        ProxyMode::Manual => 2,
    }
}

fn proxy_mode_from_row(row: usize) -> ProxyMode {
    match row {
        1 => ProxyMode::SystemEnv,
        2 => ProxyMode::Manual,
        _ => ProxyMode::Direct,
    }
}

fn proxy_mode_name(mode: ProxyMode) -> &'static str {
    match mode {
        ProxyMode::Direct => "direct",
        ProxyMode::SystemEnv => "system_env",
        ProxyMode::Manual => "manual",
    }
}

impl SettingsView {
    pub fn new(
        current: Settings,
        initial_page: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let concurrency_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(current.transfers.concurrency.to_string())
        });
        let bandwidth_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("transfers.unlimited").into_owned())
                .default_value(current.transfers.bandwidth_text())
        });
        let staging_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("transfers.staging_default").into_owned())
                .default_value(current.transfers.staging_dir.clone().unwrap_or_default())
        });

        let proxy_modes: Vec<SharedString> = vec![
            t!("network.mode_direct").into_owned().into(),
            t!("network.mode_system_env").into_owned().into(),
            t!("network.mode_manual").into_owned().into(),
        ];
        let proxy_mode_select = cx
            .new(|cx| SelectState::new(proxy_modes, Some(IndexPath::default().row(0)), window, cx));
        let proxy_url_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("http://proxy.corp.local:8080"));
        let proxy_username_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("network.username_placeholder").into_owned())
        });
        let proxy_password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("network.password_placeholder").into_owned())
        });
        let no_proxy_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("localhost,127.0.0.1,.corp.local"));

        let mut subscriptions = Vec::new();
        for input in [&concurrency_input, &bandwidth_input, &staging_input] {
            subscriptions.push(cx.subscribe(
                input,
                |view: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        view.transfers_error = None;
                        view.transfers_saved_notice = false;
                        cx.notify();
                    }
                },
            ));
        }
        for input in [&proxy_url_input, &proxy_username_input, &no_proxy_input] {
            subscriptions.push(cx.subscribe(
                input,
                |view: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        view.network_dirty = true;
                        view.network_error = None;
                        view.network_status = None;
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe(
            &proxy_password_input,
            |view: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    view.clear_proxy_password = false;
                    view.network_dirty = true;
                    view.network_error = None;
                    view.network_status = None;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &proxy_mode_select,
            |view: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, cx| {
                if let Some(row) = select.read(cx).selected_index(cx).map(|i| i.row) {
                    view.proxy_mode = proxy_mode_from_row(row);
                    view.network_dirty = true;
                    view.network_error = None;
                    view.network_status = None;
                    cx.notify();
                }
            },
        ));

        let mut view = Self {
            initial_page: initial_page.min(3),
            language: current.language,
            appearance: current.appearance,
            sidebar_collapsed: current.sidebar_collapsed,
            details_open: current.details_open,
            concurrency_input,
            bandwidth_input,
            staging_input,
            transfers_saving: false,
            transfers_error: None,
            transfers_saved_notice: false,
            network_loading: false,
            network_saving: false,
            ca_reloading: false,
            network_dirty: false,
            proxy_mode: ProxyMode::Direct,
            proxy_mode_select,
            proxy_url_input,
            proxy_username_input,
            proxy_password_input,
            no_proxy_input,
            clear_proxy_password: false,
            password_state: SecretState::NotNeeded,
            custom_ca_paths: Vec::new(),
            ca_cert_count: 0,
            network_load_warning: None,
            network_error: None,
            network_status: None,
            config_dir: default_config_dir().ok(),
            diagnostics_copied: false,
            diagnostics_error: None,
            _subscriptions: subscriptions,
        };
        view.load_network_settings(window, cx);
        view
    }

    pub fn is_busy(&self) -> bool {
        self.transfers_saving || self.network_saving || self.ca_reloading
    }

    fn apply_network_snapshot(
        &mut self,
        snapshot: NetworkSettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.proxy_mode = snapshot.settings.proxy_mode;
        self.proxy_mode_select.update(cx, |select, cx| {
            select.set_selected_index(
                Some(IndexPath::default().row(proxy_mode_row(self.proxy_mode))),
                window,
                cx,
            );
        });
        let url = snapshot.settings.proxy_url.unwrap_or_default();
        self.proxy_url_input
            .update(cx, |input, cx| input.set_value(url, window, cx));
        let user = snapshot.settings.proxy_username.unwrap_or_default();
        self.proxy_username_input
            .update(cx, |input, cx| input.set_value(user, window, cx));
        let no_proxy = snapshot.settings.no_proxy.unwrap_or_default();
        self.no_proxy_input
            .update(cx, |input, cx| input.set_value(no_proxy, window, cx));
        self.proxy_password_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.clear_proxy_password = false;
        self.password_state = snapshot.password_state;
        self.custom_ca_paths = snapshot.settings.custom_ca_paths;
        self.ca_cert_count = snapshot.ca_certificate_count;
        self.network_load_warning = snapshot.load_warning;
        self.network_dirty = false;
    }

    /// Applies only CA bundle reload results without clobbering any unsaved proxy
    /// URL/username/password/`no_proxy` edits or pending clear-password intent.
    fn apply_ca_reload_snapshot(&mut self, snapshot: NetworkSettingsSnapshot) {
        self.ca_cert_count = snapshot.ca_certificate_count;
        self.network_load_warning = snapshot.load_warning;
    }

    fn load_network_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        self.network_loading = true;
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.get_network_settings().await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.network_loading = false;
                match result {
                    Ok(snapshot) => view.apply_network_snapshot(snapshot, window, cx),
                    Err(error) => view.network_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_transfers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.transfers_saving {
            return;
        }
        let concurrency = self.concurrency_input.read(cx).value().to_string();
        let bandwidth = self.bandwidth_input.read(cx).value().to_string();
        let staging = self.staging_input.read(cx).value().to_string();
        let parsed = match TransferSettings::parse_with_staging(&concurrency, &bandwidth, &staging)
        {
            Ok(limits) => limits,
            Err(problem) => {
                self.transfers_error = Some(t!(problem.message_key()).into_owned());
                self.transfers_saved_notice = false;
                cx.notify();
                return;
            }
        };
        let Some(requests) = AppBackend::requests(cx) else {
            self.transfers_error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.transfers_saving = true;
        self.transfers_error = None;
        self.transfers_saved_notice = false;
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.set_transfer_limits(parsed.clone()).await;
            let _ = view.update(cx, |view, cx| {
                view.transfers_saving = false;
                match result {
                    Ok(()) => {
                        view.transfers_saved_notice = true;
                        cx.emit(SettingsViewEvent::TransfersSaved(parsed));
                    }
                    Err(error) => view.transfers_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn browse_staging_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("transfers.staging_choose_title").into_owned().into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let _ = view.update_in(cx, |view, window, cx| {
                view.staging_input.update(cx, |input, cx| {
                    input.set_value(folder.display().to_string(), window, cx);
                });
                view.transfers_saved_notice = false;
                view.transfers_error = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn add_ca_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(t!("network.ca_pick_prompt").into_owned().into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let _ = view.update(cx, |view, cx| {
                for path in paths {
                    let s = path.display().to_string();
                    if !view.custom_ca_paths.contains(&s) {
                        view.custom_ca_paths.push(s);
                    }
                }
                view.network_dirty = true;
                view.network_error = None;
                view.network_status = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn save_network(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.network_saving || self.ca_reloading {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.network_error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        let opt_trim = |input: &Entity<InputState>, cx: &App| -> Option<String> {
            let v = input.read(cx).value().trim().to_string();
            (!v.is_empty()).then_some(v)
        };
        let settings = NetworkSettings {
            proxy_mode: self.proxy_mode,
            proxy_url: if self.proxy_mode == ProxyMode::Manual {
                opt_trim(&self.proxy_url_input, cx)
            } else {
                None
            },
            proxy_username: if self.proxy_mode == ProxyMode::Manual {
                opt_trim(&self.proxy_username_input, cx)
            } else {
                None
            },
            no_proxy: if self.proxy_mode == ProxyMode::Manual {
                opt_trim(&self.no_proxy_input, cx)
            } else {
                None
            },
            custom_ca_paths: self.custom_ca_paths.clone(),
        };
        let typed_pw = self.proxy_password_input.read(cx).value().to_string();
        if self.proxy_mode == ProxyMode::Manual
            && settings.proxy_username.is_none()
            && !typed_pw.is_empty()
            && !self.clear_proxy_password
        {
            self.network_error = Some(t!("network.password_requires_username").into_owned());
            self.network_status = None;
            cx.notify();
            return;
        }
        let password_action = if self.clear_proxy_password {
            ProxyPasswordAction::Clear
        } else if self.proxy_mode == ProxyMode::Manual
            && settings.proxy_username.is_some()
            && !typed_pw.is_empty()
        {
            ProxyPasswordAction::Set { password: typed_pw }
        } else {
            ProxyPasswordAction::Keep
        };

        self.network_saving = true;
        self.network_error = None;
        self.network_status = None;
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests
                .save_network_settings(settings, password_action)
                .await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.network_saving = false;
                match result {
                    Ok(snapshot) => {
                        let certs = snapshot.ca_certificate_count;
                        view.apply_network_snapshot(snapshot, window, cx);
                        view.network_status =
                            Some(t!("network.saved_notice", certs = certs).into_owned());
                    }
                    Err(error) => {
                        // Preserve dirty inputs so user can fix without losing work.
                        view.network_error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reload_ca_bundle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.network_saving || self.ca_reloading {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.network_error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.ca_reloading = true;
        self.network_error = None;
        self.network_status = None;
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.reload_network_certificates().await;
            let _ = view.update(cx, |view, cx| {
                view.ca_reloading = false;
                match result {
                    Ok(snapshot) => {
                        let certs = snapshot.ca_certificate_count;
                        view.apply_ca_reload_snapshot(snapshot);
                        view.network_status =
                            Some(t!("network.ca_reloaded", certs = certs).into_owned());
                    }
                    Err(error) => view.network_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.config_dir.clone() else {
            self.diagnostics_error = Some(t!("diagnostics.no_config_dir").into_owned());
            cx.notify();
            return;
        };
        let mode_name = proxy_mode_name(self.proxy_mode);
        let ca_count = self.ca_cert_count;
        let warn = self.network_load_warning.clone();
        cx.spawn(async move |view, cx| {
            let summary = cx
                .background_executor()
                .spawn(async move {
                    logging::build_diagnostics_summary(&dir, mode_name, ca_count, warn.as_deref())
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(summary));
                view.diagnostics_copied = true;
                view.diagnostics_error = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn open_folder(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(path) = path else {
            self.diagnostics_error = Some(t!("diagnostics.no_config_dir").into_owned());
            cx.notify();
            return;
        };
        if let Err(err) = logging::open_directory_in_file_manager(&path) {
            self.diagnostics_error = Some(err);
        } else {
            self.diagnostics_error = None;
        }
        cx.notify();
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let busy = self.is_busy();

        // --- Page 1: General ---
        let lang_options: Vec<(SharedString, SharedString)> = vec![
            (
                "system".into(),
                t!("preferences.follow_system").into_owned().into(),
            ),
            ("en".into(), "English".into()),
            ("zh-CN".into(), "简体中文".into()),
        ];
        let lang_value = {
            let view = view.clone();
            move |cx: &App| -> SharedString {
                match view.read(cx).language {
                    Language::System => "system".into(),
                    Language::English => "en".into(),
                    Language::SimplifiedChinese => "zh-CN".into(),
                }
            }
        };
        let lang_set = {
            let view = view.clone();
            move |val: SharedString, cx: &mut App| {
                let next = match val.as_ref() {
                    "en" => Language::English,
                    "zh-CN" => Language::SimplifiedChinese,
                    _ => Language::System,
                };
                view.update(cx, |v, cx| {
                    v.language = next;
                    cx.emit(SettingsViewEvent::ChangeLanguage(next));
                    cx.notify();
                });
            }
        };

        let appearance_options: Vec<(SharedString, SharedString)> = vec![
            (
                "system".into(),
                t!("preferences.follow_system").into_owned().into(),
            ),
            ("light".into(), t!("preferences.light").into_owned().into()),
            ("dark".into(), t!("preferences.dark").into_owned().into()),
        ];
        let appearance_value = {
            let view = view.clone();
            move |cx: &App| -> SharedString {
                match view.read(cx).appearance {
                    Appearance::System => "system".into(),
                    Appearance::Light => "light".into(),
                    Appearance::Dark => "dark".into(),
                }
            }
        };
        let appearance_set = {
            let view = view.clone();
            move |val: SharedString, cx: &mut App| {
                let next = match val.as_ref() {
                    "light" => Appearance::Light,
                    "dark" => Appearance::Dark,
                    _ => Appearance::System,
                };
                view.update(cx, |v, cx| {
                    v.appearance = next;
                    cx.emit(SettingsViewEvent::ChangeAppearance(next));
                    cx.notify();
                });
            }
        };

        let sidebar_get = {
            let view = view.clone();
            move |cx: &App| !view.read(cx).sidebar_collapsed
        };
        let sidebar_set = {
            let view = view.clone();
            move |expanded: bool, cx: &mut App| {
                view.update(cx, |v, cx| {
                    v.sidebar_collapsed = !expanded;
                    cx.emit(SettingsViewEvent::ToggleSidebarDefault(!expanded));
                    cx.notify();
                });
            }
        };
        let details_get = {
            let view = view.clone();
            move |cx: &App| view.read(cx).details_open
        };
        let details_set = {
            let view = view.clone();
            move |open: bool, cx: &mut App| {
                view.update(cx, |v, cx| {
                    v.details_open = open;
                    cx.emit(SettingsViewEvent::ToggleDetailsDefault(open));
                    cx.notify();
                });
            }
        };

        let clear_cache_view = view.clone();
        let general_page = SettingPage::new(t!("settings.page_general").into_owned())
            .icon(IconName::Settings)
            .resettable(false)
            .group(
                SettingGroup::new()
                    .title(t!("settings.group_interface").into_owned())
                    .item(
                        SettingItem::new(
                            t!("preferences.language").into_owned(),
                            SettingField::dropdown(lang_options, lang_value, lang_set),
                        )
                        .keywords(["language", "locale", "english", "chinese"]),
                    )
                    .item(
                        SettingItem::new(
                            t!("preferences.appearance").into_owned(),
                            SettingField::dropdown(
                                appearance_options,
                                appearance_value,
                                appearance_set,
                            ),
                        )
                        .keywords(["theme", "appearance", "dark", "light"]),
                    )
                    .item(
                        SettingItem::new(
                            t!("settings.show_sidebar").into_owned(),
                            SettingField::switch(sidebar_get, sidebar_set),
                        )
                        .keywords(["sidebar", "layout"]),
                    )
                    .item(
                        SettingItem::new(
                            t!("settings.show_details").into_owned(),
                            SettingField::switch(details_get, details_set),
                        )
                        .keywords(["details", "inspector", "layout"]),
                    ),
            )
            .group(
                SettingGroup::new()
                    .title(t!("settings.group_cache").into_owned())
                    .item(
                        SettingItem::new(
                            t!("preferences.clear_preview_cache").into_owned(),
                            SettingField::render(move |_, _, _| {
                                let v = clear_cache_view.clone();
                                Button::new("settings-clear-preview-cache")
                                    .outline()
                                    .small()
                                    .label(t!("settings.clear_cache_button").into_owned())
                                    .on_click(move |_, _, cx| {
                                        v.update(cx, |_, cx| {
                                            cx.emit(SettingsViewEvent::ClearPreviewCache);
                                        });
                                    })
                            }),
                        )
                        .description(t!("settings.clear_cache_help").into_owned())
                        .keywords(["cache", "preview", "temp"]),
                    ),
            );

        // --- Page 2: Transfers ---
        let transfers_view = view.clone();
        let transfers_page = SettingPage::new(t!("settings.page_transfers").into_owned())
            .icon(IconName::ArrowUp)
            .resettable(false)
            .group(
                SettingGroup::new()
                    .title(t!("transfers.title").into_owned())
                    .item(
                        SettingItem::render(move |_, _, cx| {
                            let state = transfers_view.read(cx);
                            let muted = cx.theme().muted_foreground;
                            let concurrency_input = state.concurrency_input.clone();
                            let bandwidth_input = state.bandwidth_input.clone();
                            let staging_input = state.staging_input.clone();
                            let saving = state.transfers_saving;
                            let error = state.transfers_error.clone();
                            let saved = state.transfers_saved_notice;
                            let v_browse = transfers_view.clone();
                            let v_clear = transfers_view.clone();
                            let v_save = transfers_view.clone();
                            let border = cx.theme().border;
                            let radius_lg = cx.theme().radius_lg;
                            let card_bg = cx.theme().muted.opacity(0.26);
                            v_flex()
                                .w_full()
                                .gap_3()
                                .p_3p5()
                                .rounded(radius_lg)
                                .border_1()
                                .border_color(border)
                                .bg(card_bg)
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div().text_sm().child(
                                                t!(
                                                    "transfers.concurrency",
                                                    min = *CONCURRENCY.start(),
                                                    max = *CONCURRENCY.end()
                                                )
                                                .into_owned(),
                                            ),
                                        )
                                        .child(Input::new(&concurrency_input).disabled(saving)),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_sm()
                                                .child(t!("transfers.bandwidth").into_owned()),
                                        )
                                        .child(Input::new(&bandwidth_input).disabled(saving))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(t!("transfers.note").into_owned()),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_sm()
                                                .child(t!("transfers.staging_dir").into_owned()),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(div().flex_1().child(
                                                    Input::new(&staging_input).disabled(saving),
                                                ))
                                                .child(
                                                    Button::new("settings-staging-browse")
                                                        .outline()
                                                        .small()
                                                        .label(
                                                            t!("transfers.staging_browse")
                                                                .into_owned(),
                                                        )
                                                        .disabled(saving)
                                                        .on_click(move |_, window, cx| {
                                                            v_browse.update(cx, |v, cx| {
                                                                v.browse_staging_dir(window, cx)
                                                            });
                                                        }),
                                                )
                                                .child(
                                                    Button::new("settings-staging-clear")
                                                        .ghost()
                                                        .small()
                                                        .label(
                                                            t!("transfers.staging_reset")
                                                                .into_owned(),
                                                        )
                                                        .disabled(saving)
                                                        .on_click(move |_, window, cx| {
                                                            v_clear.update(cx, |v, cx| {
                                                                v.staging_input.update(
                                                                    cx,
                                                                    |i, cx| {
                                                                        i.set_value("", window, cx)
                                                                    },
                                                                );
                                                                v.transfers_saved_notice = false;
                                                                v.transfers_error = None;
                                                                cx.notify();
                                                            });
                                                        }),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(t!("transfers.staging_note").into_owned()),
                                        ),
                                )
                                .when_some(error, |this, err| {
                                    this.child(
                                        ErrorDetails::new("settings-transfers-error", err).danger(),
                                    )
                                })
                                .when(saved, |this| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().success)
                                            .child(t!("settings.saved").into_owned()),
                                    )
                                })
                                .child(
                                    h_flex().justify_end().child(
                                        Button::new("settings-save-transfers")
                                            .primary()
                                            .small()
                                            .label(t!("settings.apply_transfers").into_owned())
                                            .loading(saving)
                                            .disabled(saving)
                                            .on_click(move |_, window, cx| {
                                                v_save.update(cx, |v, cx| {
                                                    v.save_transfers(window, cx)
                                                });
                                            }),
                                    ),
                                )
                        })
                        .keywords([
                            "concurrency",
                            "bandwidth",
                            "speed",
                            "staging",
                            "transfer",
                        ]),
                    ),
            );

        // --- Page 3: Network & TLS ---
        let net_view = view.clone();
        let network_page = SettingPage::new(t!("settings.page_network").into_owned())
            .icon(IconName::Globe)
            .resettable(false)
            .group(
                SettingGroup::new()
                    .title(t!("network.group_title").into_owned())
                    .item(
                        SettingItem::render(move |_, _, cx| {
                            let state = net_view.read(cx);
                            let muted = cx.theme().muted_foreground;
                            let mono = cx.theme().mono_font_family.clone();
                            let border = cx.theme().border;
                            let secondary_bg = cx.theme().secondary;
                            let radius = cx.theme().radius;
                            let radius_lg = cx.theme().radius_lg;
                            let card_bg = cx.theme().muted.opacity(0.26);
                            let net_busy =
                                state.network_loading || state.network_saving || state.ca_reloading;
                            let mode = state.proxy_mode;
                            let mode_select = state.proxy_mode_select.clone();
                            let url_input = state.proxy_url_input.clone();
                            let user_input = state.proxy_username_input.clone();
                            let pw_input = state.proxy_password_input.clone();
                            let no_proxy_input = state.no_proxy_input.clone();
                            let pw_state = state.password_state;
                            let clearing_pw = state.clear_proxy_password;
                            let ca_paths = state.custom_ca_paths.clone();
                            let ca_count = state.ca_cert_count;
                            let load_warn = state.network_load_warning.clone();
                            let net_err = state.network_error.clone();
                            let net_status = state.network_status.clone();
                            let net_dirty = state.network_dirty;
                            let saving = state.network_saving;
                            let reloading = state.ca_reloading;

                            let pw_badge: Option<(TagVariant, String)> = if clearing_pw {
                                Some((
                                    TagVariant::Warning,
                                    t!("network.pw_will_clear").into_owned(),
                                ))
                            } else {
                                match pw_state {
                                    SecretState::Saved => Some((
                                        TagVariant::Success,
                                        t!("network.pw_saved").into_owned(),
                                    )),
                                    SecretState::SessionOnly => Some((
                                        TagVariant::Warning,
                                        t!("network.pw_session_only").into_owned(),
                                    )),
                                    SecretState::Missing => Some((
                                        TagVariant::Secondary,
                                        t!("network.pw_missing").into_owned(),
                                    )),
                                    SecretState::NotNeeded => None,
                                }
                            };

                            let v_clear_pw = net_view.clone();
                            let v_add_ca = net_view.clone();
                            let v_reload_ca = net_view.clone();
                            let v_save = net_view.clone();
                            let v_remove_base = net_view.clone();

                            v_flex()
                                .w_full()
                                .gap_3()
                                .when_some(load_warn, |this, warn| {
                                    this.child(
                                        div()
                                            .p_2()
                                            .rounded(radius)
                                            .border_1()
                                            .border_color(cx.theme().warning)
                                            .bg(secondary_bg)
                                            .text_xs()
                                            .whitespace_normal()
                                            .child(warn),
                                    )
                                })
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap_2p5()
                                        .p_3p5()
                                        .rounded(radius_lg)
                                        .border_1()
                                        .border_color(border)
                                        .bg(card_bg)
                                        .child(
                                            v_flex()
                                                .gap_1()
                                                .child(
                                                    div().text_sm().font_semibold().child(
                                                        t!("network.proxy_mode").into_owned(),
                                                    ),
                                                )
                                                .child(Select::new(&mode_select).disabled(net_busy))
                                                .when(mode == ProxyMode::SystemEnv, |this| {
                                                    this.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .whitespace_normal()
                                                            .child(
                                                                t!("network.system_env_help")
                                                                    .into_owned(),
                                                            ),
                                                    )
                                                })
                                                .when(mode == ProxyMode::Direct, |this| {
                                                    this.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .whitespace_normal()
                                                            .child(
                                                                t!("network.direct_help")
                                                                    .into_owned(),
                                                            ),
                                                    )
                                                }),
                                        )
                                        .when(mode == ProxyMode::Manual, |this| {
                                            this.child(
                                        v_flex()
                                            .gap_2()
                                            .p_2p5()
                                            .rounded(radius)
                                            .border_1()
                                            .border_color(border)
                                            .bg(secondary_bg)
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .child(div().text_sm().child(
                                                        t!("network.proxy_url").into_owned(),
                                                    ))
                                                    .child(
                                                        Input::new(&url_input).disabled(net_busy),
                                                    )
                                                    .child(
                                                        div().text_xs().text_color(muted).child(
                                                            t!("network.proxy_url_help")
                                                                .into_owned(),
                                                        ),
                                                    ),
                                            )
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .child(
                                                        div().text_sm().child(
                                                            t!("network.no_proxy").into_owned(),
                                                        ),
                                                    )
                                                    .child(
                                                        Input::new(&no_proxy_input)
                                                            .disabled(net_busy),
                                                    )
                                                    .child(
                                                        div().text_xs().text_color(muted).child(
                                                            t!("network.no_proxy_help")
                                                                .into_owned(),
                                                        ),
                                                    ),
                                            )
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .child(div().text_sm().child(
                                                        t!("network.proxy_username").into_owned(),
                                                    ))
                                                    .child(
                                                        Input::new(&user_input).disabled(net_busy),
                                                    ),
                                            )
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .child(
                                                        h_flex()
                                                            .items_center()
                                                            .justify_between()
                                                            .child(
                                                                div().text_sm().child(
                                                                    t!("network.proxy_password")
                                                                        .into_owned(),
                                                                ),
                                                            )
                                                            .when_some(
                                                                pw_badge,
                                                                |b, (variant, text)| {
                                                                    b.child(
                                                                        Tag::new()
                                                                            .with_variant(variant)
                                                                            .small()
                                                                            .child(text),
                                                                    )
                                                                },
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .child(
                                                                div().flex_1().child(
                                                                    Input::new(&pw_input)
                                                                        .disabled(net_busy),
                                                                ),
                                                            )
                                                            .child(
                                                                Button::new(
                                                                    "settings-clear-proxy-pw",
                                                                )
                                                                .ghost()
                                                                .small()
                                                                .label(
                                                                    t!("network.clear_password")
                                                                        .into_owned(),
                                                                )
                                                                .disabled(net_busy)
                                                                .on_click(move |_, window, cx| {
                                                                    v_clear_pw.update(
                                                                        cx,
                                                                        |v, cx| {
                                                                            v.proxy_password_input
                                                                                .update(
                                                                                    cx,
                                                                                    |i, cx| {
                                                                                        i.set_value(
                                                                                            "",
                                                                                            window,
                                                                                            cx,
                                                                                        )
                                                                                    },
                                                                                );
                                                                            v.clear_proxy_password =
                                                                                true;
                                                                            v.network_dirty = true;
                                                                            cx.notify();
                                                                        },
                                                                    );
                                                                }),
                                                            ),
                                                    ),
                                            ),
                                    )
                                        }),
                                )
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap_2p5()
                                        .p_3p5()
                                        .rounded(radius_lg)
                                        .border_1()
                                        .border_color(border)
                                        .bg(card_bg)
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .child(div().text_sm().font_semibold().child(
                                                    t!("network.custom_ca_title").into_owned(),
                                                ))
                                                .child(
                                                    div().text_xs().text_color(muted).child(
                                                        t!(
                                                            "network.ca_loaded_count",
                                                            count = ca_count
                                                        )
                                                        .into_owned(),
                                                    ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .whitespace_normal()
                                                .child(t!("network.custom_ca_help").into_owned()),
                                        )
                                        .when(ca_paths.is_empty(), |this| {
                                            this.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(t!("network.ca_none").into_owned()),
                                            )
                                        })
                                        .children(ca_paths.into_iter().enumerate().map(
                                            |(idx, path)| {
                                                let v_rem = v_remove_base.clone();
                                                h_flex()
                                                    .w_full()
                                                    .items_center()
                                                    .gap_2()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded(radius)
                                                    .border_1()
                                                    .border_color(border)
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_xs()
                                                            .font_family(mono.clone())
                                                            .child(path),
                                                    )
                                                    .child(
                                                        Button::new(("ca-remove", idx))
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::Close)
                                                            .disabled(net_busy)
                                                            .on_click(move |_, _, cx| {
                                                                v_rem.update(cx, |v, cx| {
                                                                    if idx < v.custom_ca_paths.len()
                                                                    {
                                                                        v.custom_ca_paths
                                                                            .remove(idx);
                                                                        v.network_dirty = true;
                                                                        v.network_error = None;
                                                                        v.network_status = None;
                                                                        cx.notify();
                                                                    }
                                                                });
                                                            }),
                                                    )
                                            },
                                        ))
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(
                                                    Button::new("settings-add-ca")
                                                        .outline()
                                                        .small()
                                                        .label(
                                                            t!("network.add_ca_ellipsis")
                                                                .into_owned(),
                                                        )
                                                        .disabled(net_busy)
                                                        .on_click(move |_, window, cx| {
                                                            v_add_ca.update(cx, |v, cx| {
                                                                v.add_ca_file(window, cx)
                                                            });
                                                        }),
                                                )
                                                .child(
                                                    Button::new("settings-reload-ca")
                                                        .ghost()
                                                        .small()
                                                        .label(t!("network.reload_ca").into_owned())
                                                        .loading(reloading)
                                                        .disabled(net_busy)
                                                        .on_click(move |_, window, cx| {
                                                            v_reload_ca.update(cx, |v, cx| {
                                                                v.reload_ca_bundle(window, cx)
                                                            });
                                                        }),
                                                ),
                                        ),
                                )
                                .when_some(net_err, |this, err| {
                                    this.child(
                                        ErrorDetails::new("settings-network-error", err).danger(),
                                    )
                                })
                                .when_some(net_status, |this, status| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().success)
                                            .child(status),
                                    )
                                })
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_end()
                                        .gap_2()
                                        .when(net_dirty, |this| {
                                            this.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().warning)
                                                    .child(
                                                        t!("network.unsaved_changes").into_owned(),
                                                    ),
                                            )
                                        })
                                        .child(
                                            Button::new("settings-save-network")
                                                .primary()
                                                .small()
                                                .label(t!("network.save_apply").into_owned())
                                                .loading(saving)
                                                .disabled(net_busy)
                                                .on_click(move |_, window, cx| {
                                                    v_save.update(cx, |v, cx| {
                                                        v.save_network(window, cx)
                                                    });
                                                }),
                                        ),
                                )
                        })
                        .keywords([
                            "proxy", "http", "https", "no_proxy", "tls", "ca", "pem", "ssl",
                        ]),
                    ),
            );

        // --- Page 4: Diagnostics ---
        let diag_view = view.clone();
        let diagnostics_page = SettingPage::new(t!("settings.page_diagnostics").into_owned())
            .icon(IconName::Info)
            .resettable(false)
            .group(
                SettingGroup::new()
                    .title(t!("diagnostics.group_title").into_owned())
                    .item(
                        SettingItem::render(move |_, _, cx| {
                            let state = diag_view.read(cx);
                            let muted = cx.theme().muted_foreground;
                            let mono = cx.theme().mono_font_family.clone();
                            let border = cx.theme().border;
                            let secondary_bg = cx.theme().secondary;
                            let radius = cx.theme().radius;
                            let radius_lg = cx.theme().radius_lg;
                            let card_bg = cx.theme().muted.opacity(0.26);
                            let cfg_dir = state.config_dir.clone();
                            let logs_dir = cfg_dir.as_deref().map(logging::log_dir);
                            let log_file = cfg_dir
                                .as_deref()
                                .map(logging::log_file_path)
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "-".into());
                            let cfg_text = cfg_dir
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "-".into());
                            let dropped = logging::dropped_log_count();
                            let writer_warn = logging::log_writer_warning();
                            let copied = state.diagnostics_copied;
                            let err = state.diagnostics_error.clone();

                            let v_logs = diag_view.clone();
                            let v_cfg = diag_view.clone();
                            let v_copy = diag_view.clone();
                            let logs_dir_click = logs_dir.clone();
                            let cfg_dir_click = cfg_dir.clone();

                            v_flex()
                                .w_full()
                                .gap_3()
                                .p_3p5()
                                .rounded(radius_lg)
                                .border_1()
                                .border_color(border)
                                .bg(card_bg)
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(t!("diagnostics.log_file").into_owned()),
                                        )
                                        .child(
                                            div()
                                                .p_2()
                                                .rounded(radius)
                                                .border_1()
                                                .border_color(border)
                                                .bg(secondary_bg)
                                                .text_xs()
                                                .font_family(mono.clone())
                                                .truncate()
                                                .child(log_file),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(t!("diagnostics.config_dir").into_owned()),
                                        )
                                        .child(
                                            div()
                                                .p_2()
                                                .rounded(radius)
                                                .border_1()
                                                .border_color(border)
                                                .bg(secondary_bg)
                                                .text_xs()
                                                .font_family(mono)
                                                .truncate()
                                                .child(cfg_text),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .whitespace_normal()
                                        .child(t!("diagnostics.privacy_note").into_owned()),
                                )
                                .when(dropped > 0, |this| {
                                    this.child(
                                        div().text_xs().text_color(cx.theme().warning).child(
                                            t!("diagnostics.dropped_lines", count = dropped)
                                                .into_owned(),
                                        ),
                                    )
                                })
                                .when_some(writer_warn, |this, warn| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().warning)
                                            .whitespace_normal()
                                            .child(warn),
                                    )
                                })
                                .when_some(err, |this, err| {
                                    this.child(
                                        ErrorDetails::new("settings-diag-error", err).danger(),
                                    )
                                })
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_2()
                                        .child(
                                            Button::new("diag-open-logs")
                                                .outline()
                                                .small()
                                                .label(t!("diagnostics.open_logs").into_owned())
                                                .on_click(move |_, _, cx| {
                                                    v_logs.update(cx, |v, cx| {
                                                        v.open_folder(logs_dir_click.clone(), cx)
                                                    });
                                                }),
                                        )
                                        .child(
                                            Button::new("diag-open-config")
                                                .outline()
                                                .small()
                                                .label(t!("diagnostics.open_config").into_owned())
                                                .on_click(move |_, _, cx| {
                                                    v_cfg.update(cx, |v, cx| {
                                                        v.open_folder(cfg_dir_click.clone(), cx)
                                                    });
                                                }),
                                        )
                                        .child(
                                            Button::new("diag-copy-summary")
                                                .primary()
                                                .small()
                                                .label(
                                                    if copied {
                                                        t!("diagnostics.copied")
                                                    } else {
                                                        t!("diagnostics.copy_summary")
                                                    }
                                                    .into_owned(),
                                                )
                                                .on_click(move |_, _, cx| {
                                                    v_copy
                                                        .update(cx, |v, cx| v.copy_diagnostics(cx));
                                                }),
                                        ),
                                )
                        })
                        .keywords([
                            "logs",
                            "diagnostics",
                            "debug",
                            "panic",
                            "privacy",
                        ]),
                    ),
            );

        let panel_h = (window.viewport_size().height - rems(10.).to_pixels(window.rem_size()))
            .max(rems(22.).to_pixels(window.rem_size()))
            .min(rems(36.).to_pixels(window.rem_size()));

        v_flex()
            .w_full()
            .gap_3()
            .child(
                div().w_full().h(panel_h).child(
                    SettingsPanel::new("supas3-settings-panel")
                        .sidebar_width(rems(12.).to_pixels(window.rem_size()))
                        .default_selected_index(SelectIndex {
                            page_ix: self.initial_page,
                            group_ix: None,
                        })
                        .page(general_page)
                        .page(transfers_page)
                        .page(network_page)
                        .page(diagnostics_page),
                ),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("settings-close")
                        .outline()
                        .label(t!("action.close").into_owned())
                        .disabled(busy)
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}
