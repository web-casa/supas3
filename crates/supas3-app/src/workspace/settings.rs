// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Side, Workspace, FORM_WIDTH};
use crate::app_state::AppBackend;
use crate::backend::default_config_dir;
use crate::i18n;
use crate::places::{Layout, Places};
use crate::settings::{Appearance, Settings};
use crate::settings_view::{SettingsView, SettingsViewEvent};
use crate::transfers_view::{TransfersDialog, TransfersDialogEvent};
use gpui_kit::component::button::Button;
use gpui_kit::component::link::Link;
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Theme, ThemeMode, WindowExt as _};
use gpui_kit::*;
use rust_i18n::t;

impl Workspace {
    /// Records where the panes are, and the place just opened as recent.
    pub(super) fn remember_layout(&mut self, side: Side, cx: &mut Context<Self>) {
        let layout = Layout {
            left: self.left.read(cx).layout(),
            right: self.right.read(cx).layout(),
            left_active: self.active == Side::Left,
        };
        let visited = self.pane(side).read(cx).location().clone();
        self.places.update(cx, |places, cx| {
            places.visited(&visited);
            places.layout = Some(layout);
            cx.notify();
        });
    }

    /// Schedules a debounced background save of `places.json`.
    pub(super) fn schedule_places_save(&mut self, cx: &mut Context<Self>) {
        self.places_dirty = true;
        self.places_save_task = Some(cx.spawn(async move |workspace, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            let snapshot = workspace
                .read_with(cx, |workspace, cx| {
                    workspace
                        .places_dirty
                        .then(|| workspace.places.read(cx).clone())
                })
                .ok()
                .flatten();
            let Some(places) = snapshot else {
                return;
            };
            let saved = cx
                .background_executor()
                .spawn(async move {
                    let result = default_config_dir()
                        .map_err(|error| error.to_string())
                        .and_then(|dir| places.save(&dir).map_err(|error| error.to_string()));
                    if let Err(error) = &result {
                        log::warn!("could not save places: {error}");
                    }
                    result.is_ok()
                })
                .await;
            let _ = workspace.update(cx, |workspace, cx| {
                if saved {
                    workspace.places_dirty = false;
                    if workspace.places_unsaved {
                        workspace.places_unsaved = false;
                        workspace.notice = None;
                        cx.notify();
                    }
                } else if !workspace.places_unsaved {
                    workspace.places_unsaved = true;
                    workspace.notice = Some(t!("places.not_saved").into_owned());
                    cx.notify();
                }
            });
        }));
    }

    /// Takes any unsaved places snapshot so shutdown can flush it on a
    /// background thread before exiting.
    pub fn take_pending_places(&mut self, cx: &App) -> Option<Places> {
        self.places_save_task = None;
        if !self.places_dirty {
            return None;
        }
        self.places_dirty = false;
        Some(self.places.read(cx).clone())
    }

    /// Records a launch-time viewport that was clamped down to fit the active
    /// display so the initial bounds notification does not overwrite the user's
    /// un-clamped window preference on disk.
    pub fn set_clamped_launch_viewport(&mut self, viewport: Option<(u32, u32)>) {
        self.clamped_launch_viewport = viewport;
    }

    /// Captures the latest window dimensions and maximized state. Normal size
    /// is updated only while not maximized so restoring from a maximized
    /// session keeps the last unmaximized size.
    fn capture_window_placement(&mut self, window: &Window) -> bool {
        let maximized = window.is_maximized();
        let mut next = self.settings.window;
        next.maximized = maximized;
        if !maximized {
            let viewport = window.viewport_size();
            let width = f32::from(viewport.width).round();
            let height = f32::from(viewport.height).round();
            if width.is_finite()
                && height.is_finite()
                && (200.0..=16384.0).contains(&width)
                && (200.0..=16384.0).contains(&height)
            {
                let observed = (width as u32, height as u32);
                if self.clamped_launch_viewport != Some(observed) {
                    self.clamped_launch_viewport = None;
                    next.width = observed.0;
                    next.height = observed.1;
                }
            }
        } else {
            self.clamped_launch_viewport = None;
        }
        if next == self.settings.window {
            false
        } else {
            self.settings.window = next;
            true
        }
    }

    pub(super) fn on_window_bounds_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.capture_window_placement(window) {
            return;
        }
        self.settings_dirty = true;
        self.window_bounds_save_task = Some(cx.spawn_in(window, async move |workspace, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                workspace.window_bounds_save_task = None;
                if workspace.settings_dirty {
                    workspace.save_settings_in_background(window, cx);
                }
            });
        }));
    }

    /// Takes any unsaved settings snapshot (including latest window bounds) so
    /// close/quit can flush it in sequence order before exiting.
    pub fn take_pending_settings(&mut self, window: Option<&Window>) -> Option<(Settings, u64)> {
        self.window_bounds_save_task = None;
        if let Some(window) = window {
            if self.capture_window_placement(window) {
                self.settings_dirty = true;
            }
        }
        if !self.settings_dirty && self.settings_save_task.is_none() {
            return None;
        }
        self.settings_dirty = false;
        Some((self.settings.clone(), Settings::next_save_seq()))
    }

    /// Saves `interface.json` on a background thread using monotonic sequence
    /// ordering so an older debounced resize never overwrites newer preferences.
    fn save_settings_in_background(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window_bounds_save_task = None;
        self.settings_dirty = false;
        let settings = self.settings.clone();
        let seq = Settings::next_save_seq();
        self.settings_save_task = Some(cx.spawn_in(window, async move |workspace, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    default_config_dir()
                        .map_err(|error| error.to_string())
                        .and_then(|dir| {
                            settings
                                .save_ordered(&dir, seq)
                                .map(|_| ())
                                .map_err(|error| error.to_string())
                        })
                })
                .await;
            let _ = workspace.update(cx, |workspace, _| {
                workspace.settings_save_task = None;
            });
            if let Err(error) = result {
                log::warn!("could not save interface preferences: {error}");
                let _ = cx.update(|window, cx| {
                    window.push_notification(
                        (
                            NotificationType::Warning,
                            SharedString::from(t!("preferences.not_saved").into_owned()),
                        ),
                        cx,
                    );
                });
            }
        }));
    }

    /// Changes a preference that only affects the layout and saves it.
    /// Unlike [`Self::change_settings`], the tables are left as they are, so
    /// their column widths stay.
    pub(super) fn store_settings(
        &mut self,
        change: impl FnOnce(&mut Settings),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        change(&mut self.settings);
        self.save_settings_in_background(window, cx);
        cx.notify();
    }

    /// Opens the unified multi-page Settings dialog (General, Transfers,
    /// Network & TLS, Diagnostics).
    pub fn show_settings(
        &mut self,
        initial_page: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let current = self.settings.clone();
        let dialog = cx.new(|cx| SettingsView::new(current, initial_page, window, cx));
        cx.subscribe_in(
            &dialog,
            window,
            |workspace, _, event: &SettingsViewEvent, window, cx| match event {
                SettingsViewEvent::ChangeLanguage(lang) => {
                    let lang = *lang;
                    workspace.change_settings(move |s| s.language = lang, window, cx);
                }
                SettingsViewEvent::ChangeAppearance(appearance) => {
                    let appearance = *appearance;
                    workspace.change_settings(move |s| s.appearance = appearance, window, cx);
                }
                SettingsViewEvent::ToggleSidebarDefault(collapsed) => {
                    let collapsed = *collapsed;
                    workspace.store_settings(move |s| s.sidebar_collapsed = collapsed, window, cx);
                }
                SettingsViewEvent::ToggleDetailsDefault(open) => {
                    let open = *open;
                    workspace.store_settings(move |s| s.details_open = open, window, cx);
                    if open {
                        workspace.refresh_details(cx);
                    }
                }
                SettingsViewEvent::TransfersSaved(limits) => {
                    let limits = limits.clone();
                    workspace.store_settings(move |s| s.transfers = limits, window, cx);
                }
                SettingsViewEvent::ClearPreviewCache => {
                    workspace.clear_preview_cache(window, cx);
                }
            },
        )
        .detach();
        let title: SharedString = t!("settings.title").into_owned().into();
        let width = rems(52.).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, cx| {
            let busy = dialog.read(cx).is_busy();
            modal
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .child(dialog.clone())
        });
    }

    /// Asks for the transfer limits, applies them and saves them.
    pub(super) fn show_transfer_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.settings.transfers.clone();
        let dialog = cx.new(|cx| TransfersDialog::new(current, window, cx));
        cx.subscribe_in(&dialog, window, |_, dialog, event, window, cx| {
            let TransfersDialogEvent::Submitted(limits) = event;
            let limits = limits.clone();
            let Some(requests) = AppBackend::requests(cx) else {
                let message = t!("error.backend_stopped").into_owned();
                dialog.update(cx, |dialog, cx| dialog.failed(message, cx));
                return;
            };
            let dialog = dialog.clone();
            cx.spawn_in(window, async move |workspace, cx| {
                let result = requests.set_transfer_limits(limits.clone()).await;
                let _ = workspace.update_in(cx, |workspace, window, cx| match result {
                    Ok(()) => {
                        window.close_dialog(cx);
                        workspace.store_settings(|s| s.transfers = limits, window, cx);
                    }
                    Err(error) => dialog.update(cx, |dialog, cx| dialog.failed(error, cx)),
                });
            })
            .detach();
        })
        .detach();
        let title: SharedString = t!("transfers.title").into_owned().into();
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |modal, _, cx| {
            let busy = dialog.read(cx).is_busy();
            modal
                .title(title.clone())
                .width(width)
                .keyboard(!busy)
                .overlay_closable(!busy)
                .close_button(!busy)
                .on_ok(|_, _, _| false)
                .child(dialog.clone())
        });
    }

    /// Removes all cached remote preview files in the app-private preview
    /// cache directory and reports the outcome.
    pub(super) fn clear_preview_cache(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let dir = supas3_core::commands::preview::default_preview_cache_dir()
                        .map_err(|error| error.to_string())?;
                    supas3_core::commands::preview::clear_preview_cache(&dir)
                        .map_err(|error| error.to_string())
                })
                .await;
            let _ = cx.update(|window, cx| match result {
                Ok(0) => Self::notify(
                    NotificationType::Info,
                    t!("preferences.preview_cache_empty").into_owned(),
                    window,
                    cx,
                ),
                Ok(count) => Self::notify(
                    NotificationType::Success,
                    t!("preferences.preview_cache_cleared", count = count).into_owned(),
                    window,
                    cx,
                ),
                Err(error) => Self::notify(
                    NotificationType::Error,
                    t!(
                        "view.external_failed",
                        detail = crate::object_actions::brief_error(&error)
                    )
                    .into_owned(),
                    window,
                    cx,
                ),
            });
        })
        .detach();
    }

    pub fn show_about(window: &mut Window, cx: &mut App) {
        const SOURCE: &str = env!("CARGO_PKG_REPOSITORY");
        const UPSTREAM: &str = "https://github.com/rgcsekaraa/brows3";
        const LICENSE_TEXT: &str = "https://www.gnu.org/licenses/agpl-3.0.html";
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            dialog
                .title(t!("about.title").into_owned())
                .width(width)
                .on_ok(|_, _, _| false)
                .child(
                    v_flex()
                        .gap_3()
                        .text_sm()
                        .child(
                            t!("about.version", version = env!("CARGO_PKG_VERSION")).into_owned(),
                        )
                        .child(
                            div()
                                .text_color(muted)
                                .child(t!("app.tagline").into_owned()),
                        )
                        .child(t!("about.copyright").into_owned())
                        .child(t!("about.license").into_owned())
                        .child(
                            h_flex()
                                .gap_4()
                                .child(
                                    Link::new("about-license")
                                        .href(LICENSE_TEXT)
                                        .child(t!("about.license_text").into_owned()),
                                )
                                .child(
                                    Link::new("about-source")
                                        .href(SOURCE)
                                        .child(t!("about.source").into_owned()),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(t!("about.upstream").into_owned())
                                .child(Link::new("about-upstream").href(UPSTREAM).child(UPSTREAM)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("about.notices").into_owned()),
                        ),
                )
                .footer(
                    h_flex().justify_end().child(
                        Button::new("close-about")
                            .outline()
                            .label(t!("action.close").into_owned())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }
    pub(super) fn apply_appearance(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.settings.appearance {
            Appearance::System => Theme::sync_system_appearance(Some(window), cx),
            Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
            Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
        }
    }

    pub(super) fn change_settings(
        &mut self,
        change: impl FnOnce(&mut Settings),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        change(&mut self.settings);
        i18n::apply(self.settings.language);
        crate::set_app_menus(cx);
        self.apply_appearance(window, cx);
        // Column titles are fetched once per table; fetch them again.
        for pane in [self.left.clone(), self.right.clone()] {
            pane.update(cx, |pane, cx| pane.refresh_labels(cx));
        }
        self.save_settings_in_background(window, cx);
        cx.refresh_windows();
    }
}
