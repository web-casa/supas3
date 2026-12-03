// SPDX-License-Identifier: AGPL-3.0-or-later
//! supaS3 desktop application.

// Release builds on Windows are GUI programs and must not open a console.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app_jobs;
mod app_state;
mod auto_retry;
mod aws_profiles;
mod backend;
mod batch_properties_view;
mod bucket_config_view;
mod bucket_security_views;
mod bucket_views;
mod buckets;
mod command_palette;
mod config_export_view;
mod config_import_view;
mod conflicts;
mod connection;
mod connection_form;
mod content_type_view;
mod details;
mod details_view;
mod entries_table;
mod error_details;
mod file_ops;
mod folder_access;
mod i18n;
mod import_view;
mod jobs_view;
mod listing;
mod local_copy;
mod location;
mod logging;
mod metadata_view;
mod moves;
mod mpu_view;
mod name_dialog;
mod object_actions;
mod object_view;
mod pane;
mod places;
mod preview_meta;
mod restore_view;
mod search_view;
mod settings;
mod settings_view;
mod share_view;
mod storage_class_view;
mod storage_stats_view;
mod sync_view;
mod syntax;
mod tags_view;
mod task_center;
mod tasks;
mod theme;
mod transfer_plan;
mod transfers_view;
mod version_diff_view;
mod versions_view;
mod workspace;

use app_state::AppBackend;
use gpui_kit::component::WindowExt as _;
use gpui_kit::*;
use settings::Settings;
use workspace::Workspace;

// The default icon set leaves out a few icons used across toolbars and wizards.
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [FolderPlus, KeyRound, FolderSync, Upload, Download, Command, Snowflake, Lock]
);

pub(crate) const BRAND_LEFT_ICON: &str = "brand/supas3-left.svg";
pub(crate) const BRAND_RIGHT_ICON: &str = "brand/supas3-right.svg";

const BRAND_LEFT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><path d="M 9 14.5 H 17.5 L 29.2 28.8 Q 30.2 30.0 30.2 32.0 Q 30.2 34.0 29.2 35.2 L 17.5 49.5 H 9 V 43.2 L 18.2 32.0 L 9 20.8 Z" fill="currentColor"/></svg>"#;
const BRAND_RIGHT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><path d="M 55 14.5 H 46.5 L 34.8 28.8 Q 33.8 30.0 33.8 32.0 Q 33.8 34.0 34.8 35.2 L 46.5 49.5 H 55 V 43.2 L 45.8 32.0 L 55 20.8 Z" fill="currentColor"/></svg>"#;

/// The default icons, the extra ones above, and the bundled supaS3 brand mark.
struct AppAssets;

impl gpui_kit::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match path {
            BRAND_LEFT_ICON => return Ok(Some(std::borrow::Cow::Borrowed(BRAND_LEFT_SVG))),
            BRAND_RIGHT_ICON => return Ok(Some(std::borrow::Cow::Borrowed(BRAND_RIGHT_SVG))),
            _ => {}
        }
        match ExtraIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut found = gpui_kit::assets::Assets.list(path)?;
        found.extend(ExtraIcons.list(path)?);
        if path.is_empty() || path == "brand" {
            found.push(BRAND_LEFT_ICON.into());
            found.push(BRAND_RIGHT_ICON.into());
        }
        Ok(found)
    }
}

rust_i18n::i18n!("locales", fallback = "en");

actions!(
    supas3,
    [
        About,
        Quit,
        CloseWindow,
        Minimize,
        ToggleSidebar,
        ToggleDetails,
        NewFolder,
        RenameSelection,
        FilterRows,
        CopyToOther,
        MoveToOther,
        ExportConfig,
        ImportConfig,
        OpenCommandPalette,
        NewTab,
        FocusLocation,
        OpenGlobalSearch,
        OpenSettings
    ]
);

/// The main window's workspace, for application actions.
struct MainWorkspace(WeakEntity<Workspace>);

impl Global for MainWorkspace {}

/// Guards against triggering concurrent asynchronous shutdowns.
struct Quitting(bool);

impl Global for Quitting {}

/// Pending places/settings snapshots captured right before a window closes so
/// shutdown can flush them reliably even after the `Workspace` entity drops.
#[derive(Default)]
struct PendingFlush {
    places: Option<places::Places>,
    settings: Option<(Settings, u64)>,
}

impl Global for PendingFlush {}

pub(crate) fn stash_pending_flush(
    cx: &mut App,
    places: Option<places::Places>,
    settings: Option<(Settings, u64)>,
) {
    if places.is_none() && settings.is_none() {
        return;
    }
    if cx.try_global::<PendingFlush>().is_none() {
        cx.set_global(PendingFlush::default());
    }
    cx.update_global::<PendingFlush, _>(|pending, _| {
        if let Some(places) = places {
            pending.places = Some(places);
        }
        if let Some((snapshot, seq)) = settings {
            let replace = pending
                .settings
                .as_ref()
                .is_none_or(|(_, prev)| seq >= *prev);
            if replace {
                pending.settings = Some((snapshot, seq));
            }
        }
    });
}

fn take_pending_flush(cx: &mut App) -> (Option<places::Places>, Option<(Settings, u64)>) {
    let mut places = None;
    let mut settings = None;
    if cx.try_global::<PendingFlush>().is_some() {
        cx.update_global::<PendingFlush, _>(|pending, _| {
            places = pending.places.take();
            settings = pending.settings.take();
        });
    }
    if let Some(workspace) = cx
        .try_global::<MainWorkspace>()
        .and_then(|main| main.0.upgrade())
    {
        let (live_places, live_settings) = workspace.update(cx, |workspace, cx| {
            (
                workspace.take_pending_places(cx),
                workspace.take_pending_settings(None),
            )
        });
        if live_places.is_some() {
            places = live_places;
        }
        if let Some((snapshot, seq)) = live_settings {
            let replace = settings.as_ref().is_none_or(|(_, prev)| seq >= *prev);
            if replace {
                settings = Some((snapshot, seq));
            }
        }
    }
    (places, settings)
}

fn shutdown_work(cx: &mut App) -> Task<()> {
    let (pending_places, pending_settings) = take_pending_flush(cx);
    let backend = AppBackend::take(cx);
    if pending_places.is_none() && pending_settings.is_none() && backend.is_none() {
        return Task::ready(());
    }
    cx.background_executor().spawn(async move {
        if let Ok(dir) = backend::default_config_dir() {
            if let Some(places) = pending_places {
                if let Err(error) = places.save(&dir) {
                    log::warn!("could not flush places during shutdown: {error}");
                }
            }
            if let Some((settings, seq)) = pending_settings {
                if let Err(error) = settings.save_ordered(&dir, seq) {
                    log::warn!("could not flush settings during shutdown: {error}");
                }
            }
        }
        if let Some(mut backend) = backend {
            backend.shutdown();
        }
    })
}

/// Runs `action` on the main window's workspace, if it is open.
fn with_workspace(
    cx: &mut App,
    action: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) {
    let Some(workspace) = cx
        .try_global::<MainWorkspace>()
        .and_then(|main| main.0.upgrade())
    else {
        return;
    };
    with_front_window(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| action(workspace, window, cx));
    });
}

/// Leaves through the workspace, which asks about unsaved edits first.
/// Returns false when there is no workspace to ask.
fn leave_workspace(cx: &mut App, how: workspace::Leave) -> bool {
    let open = cx
        .try_global::<MainWorkspace>()
        .is_some_and(|main| main.0.upgrade().is_some());
    if open {
        with_workspace(cx, move |workspace, window, cx| {
            workspace.leave(how, window, cx)
        });
    }
    open
}

/// Stops the backend on a background thread, then ends the program without
/// freezing the UI while active transfers pause or cancel.
pub(crate) fn quit(cx: &mut App) {
    if cx.try_global::<Quitting>().is_some_and(|state| state.0) {
        return;
    }
    cx.set_global(Quitting(true));
    let shutdown = shutdown_work(cx);
    cx.spawn(async move |cx| {
        shutdown.await;
        cx.update(|cx| cx.quit());
    })
    .detach();
}

/// Whether a dialog is open in any window. A dialog may hold unsaved edits
/// and guards its own closing, so the app is not closed behind it.
fn dialog_open(cx: &mut App) -> bool {
    cx.windows().into_iter().any(|window| {
        window
            .update(cx, |_, window, cx| window.has_active_dialog(cx))
            .unwrap_or(false)
    })
}

/// Says why quitting or closing did nothing.
fn explain_dialog_open(cx: &mut App) {
    with_front_window(cx, |window, cx| {
        window.push_notification(
            (
                gpui_kit::component::notification::NotificationType::Info,
                SharedString::from(rust_i18n::t!("menu.close_dialog_first").into_owned()),
            ),
            cx,
        );
    });
}

/// The application menu. macOS shows it in the menu bar, and it is what gives
/// the program its Quit command there; the labels follow the chosen language.
pub fn set_app_menus(cx: &mut App) {
    use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
    use rust_i18n::t;
    cx.set_menus([
        Menu::new("supaS3").items([
            MenuItem::action(t!("about.menu").into_owned(), About),
            MenuItem::action(t!("settings.open_ellipsis").into_owned(), OpenSettings),
            MenuItem::separator(),
            MenuItem::action(t!("menu.quit").into_owned(), Quit),
        ]),
        Menu::new(t!("menu.file").into_owned()).items([
            MenuItem::action(t!("palette.new_tab").into_owned(), NewTab),
            MenuItem::action(t!("menu.new_folder").into_owned(), NewFolder),
            MenuItem::action(t!("menu.rename").into_owned(), RenameSelection),
            MenuItem::separator(),
            MenuItem::action(t!("action.copy_to_other").into_owned(), CopyToOther),
            MenuItem::action(t!("action.move_to_other").into_owned(), MoveToOther),
            MenuItem::separator(),
            MenuItem::action(t!("config.export_menu").into_owned(), ExportConfig),
            MenuItem::action(t!("config.import_menu").into_owned(), ImportConfig),
        ]),
        Menu::new(t!("menu.edit").into_owned()).items([
            MenuItem::os_action(t!("menu.undo").into_owned(), Undo, OsAction::Undo),
            MenuItem::os_action(t!("menu.redo").into_owned(), Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action(t!("menu.cut").into_owned(), Cut, OsAction::Cut),
            MenuItem::os_action(t!("menu.copy").into_owned(), Copy, OsAction::Copy),
            MenuItem::os_action(t!("menu.paste").into_owned(), Paste, OsAction::Paste),
            MenuItem::os_action(
                t!("menu.select_all").into_owned(),
                SelectAll,
                OsAction::SelectAll,
            ),
        ]),
        Menu::new(t!("menu.view").into_owned()).items([
            MenuItem::action(t!("palette.title").into_owned(), OpenCommandPalette),
            MenuItem::action(t!("palette.focus_location").into_owned(), FocusLocation),
            MenuItem::separator(),
            MenuItem::action(t!("menu.toggle_sidebar").into_owned(), ToggleSidebar),
            MenuItem::action(t!("menu.toggle_details").into_owned(), ToggleDetails),
            MenuItem::separator(),
            MenuItem::action(t!("menu.filter").into_owned(), FilterRows),
            MenuItem::action(t!("palette.global_search").into_owned(), OpenGlobalSearch),
        ]),
        Menu::new(t!("menu.window").into_owned()).items([
            MenuItem::action(t!("menu.minimize").into_owned(), Minimize),
            MenuItem::action(t!("menu.close_window").into_owned(), CloseWindow),
        ]),
    ]);
}

/// Runs `action` on the window in front, if there is one. It runs once the
/// current event is handled: an action from a key press arrives while the
/// window is being updated, when it cannot be updated again.
fn with_front_window(cx: &mut App, action: impl FnOnce(&mut Window, &mut App) + 'static) {
    cx.defer(move |cx| {
        if let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) {
            let _ = window.update(cx, |_, window, cx| action(window, cx));
        }
    });
}

fn main() {
    let config_dir = backend::default_config_dir();
    logging::init_logging(config_dir.as_deref().ok());
    logging::install_panic_log(config_dir.as_ref().ok().cloned());

    let settings = config_dir
        .as_ref()
        .map(|dir| Settings::load(dir))
        .unwrap_or_default();
    // Transfer events wait here until the task center collects them.
    let events = std::sync::Arc::new(tasks::EventQueue::default());
    let sink = events.sink();
    let started = config_dir.and_then(|dir| backend::Backend::start(dir, sink));
    if let Ok(backend) = &started {
        backend.apply_transfer_limits(settings.transfers.clone());
    }
    // Sweep stale (>24h) cached remote files opened with external system apps
    // on startup off the UI thread. Active preview files are never deleted on
    // app exit because external apps may still hold them open.
    std::thread::spawn(|| {
        if let Ok(cache_dir) = supas3_core::commands::preview::default_preview_cache_dir() {
            let removed = supas3_core::commands::preview::sweep_stale_preview_cache(
                &cache_dir,
                supas3_core::commands::preview::PREVIEW_CACHE_MAX_AGE,
            );
            if removed > 0 {
                log::info!("swept {removed} stale preview cache file(s)");
            }
        }
    });

    let application = gpui_kit::application().with_assets(AppAssets);
    // macOS keeps a program in the Dock while it is ending. If its icon is
    // clicked while no window is left, show the window again when the backend
    // still runs, and otherwise finish quitting so the next click starts anew.
    let reopen_events = events.clone();
    let fallback_settings = settings.clone();
    application.on_reopen(move |cx| {
        if !cx.windows().is_empty() {
            return;
        }
        if AppBackend::requests(cx).is_some() {
            // Preferences changed since launch are on disk.
            let settings = backend::default_config_dir()
                .map(|dir| Settings::load(&dir))
                .unwrap_or_else(|_| fallback_settings.clone());
            open_main_window(settings, reopen_events.clone(), cx);
        } else {
            cx.quit();
        }
    });
    application.run(move |cx| {
        gpui_kit::init(cx);
        theme::install(cx);
        theme::apply_appearance(settings.appearance, None, cx);
        i18n::apply(settings.language);
        cx.set_global(AppBackend::new(started));
        cx.set_global(app_jobs::AppJobs::default());

        // Keys are bound before the menus are built, so the menus show them.
        bind_keys(cx);
        set_app_menus(cx);
        // Both checks read the windows, which a key press is still updating;
        // they run once it has been handled.
        cx.on_action(|_: &Quit, cx| {
            cx.defer(|cx| {
                if dialog_open(cx) {
                    explain_dialog_open(cx);
                } else if !leave_workspace(cx, workspace::Leave::Quit) {
                    quit(cx);
                }
            });
        });
        // Quitting from the Dock or when the session ends does not go
        // through the Quit action; stop the backend off the UI thread there too.
        cx.on_app_quit(|cx| {
            let shutdown = shutdown_work(cx);
            async move {
                shutdown.await;
            }
        })
        .detach();
        cx.on_action(|_: &About, cx| with_front_window(cx, Workspace::show_about));
        cx.on_action(|_: &CloseWindow, cx| {
            cx.defer(|cx| {
                if dialog_open(cx) {
                    explain_dialog_open(cx);
                } else if cx
                    .try_global::<MainWorkspace>()
                    .is_some_and(|main| main.0.upgrade().is_some())
                {
                    with_workspace(cx, |workspace, window, cx| {
                        workspace.close_active_tab_or_window(window, cx);
                    });
                } else {
                    with_front_window(cx, |window, _| window.remove_window());
                }
            });
        });
        cx.on_action(|_: &ToggleSidebar, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.toggle_sidebar(window, cx)
            });
        });
        cx.on_action(|_: &ToggleDetails, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.toggle_details(window, cx)
            });
        });
        fn on_pane(cx: &mut App, command: workspace::PaneCommand) {
            with_workspace(cx, move |workspace, window, cx| {
                workspace.pane_command(command, window, cx)
            });
        }
        cx.on_action(|_: &NewFolder, cx| on_pane(cx, workspace::PaneCommand::NewFolder));
        cx.on_action(|_: &RenameSelection, cx| on_pane(cx, workspace::PaneCommand::Rename));
        cx.on_action(|_: &FilterRows, cx| on_pane(cx, workspace::PaneCommand::Filter));
        cx.on_action(|_: &CopyToOther, cx| on_pane(cx, workspace::PaneCommand::Copy));
        cx.on_action(|_: &MoveToOther, cx| on_pane(cx, workspace::PaneCommand::Move));
        cx.on_action(|_: &ExportConfig, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.show_export_config(window, cx)
            });
        });
        cx.on_action(|_: &ImportConfig, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.start_import_config(window, cx)
            });
        });
        cx.on_action(|_: &OpenCommandPalette, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.open_command_palette(window, cx)
            });
        });
        cx.on_action(|_: &NewTab, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.new_tab_in_active(window, cx)
            });
        });
        cx.on_action(|_: &FocusLocation, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.focus_active_location(window, cx)
            });
        });
        cx.on_action(|_: &OpenGlobalSearch, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.open_global_search(window, cx)
            });
        });
        cx.on_action(|_: &OpenSettings, cx| {
            with_workspace(cx, |workspace, window, cx| {
                workspace.open_settings(window, cx)
            });
        });
        cx.on_action(|_: &Minimize, cx| {
            with_front_window(cx, |window, _| window.minimize_window());
        });
        // Come to the front when started from the Dock or a launcher.
        cx.activate(true);

        // The app has one window; closing it ends the program on every
        // platform. The backend is stopped here rather than left to a
        // destructor, because not every platform returns from `run`.
        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                quit(cx);
            }
        })
        .detach();

        open_main_window(settings, events.clone(), cx);

        // For launch checks: with SUPAS3_EXIT_AFTER_LAUNCH set to "close" or
        // "quit", the program ends itself that way a few seconds after its
        // window opened, so a check can tell a clean exit from a hang.
        let how = std::env::var("SUPAS3_EXIT_AFTER_LAUNCH").ok();
        if let Some(how) = how.filter(|how| how == "close" || how == "quit") {
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(5))
                    .await;
                cx.update(|cx| {
                    if how == "close" {
                        with_front_window(cx, |window, _| window.remove_window());
                    } else {
                        quit(cx);
                    }
                });
            })
            .detach();
        }
    });
}

/// The app's shortcuts. Primary shortcuts use Command on macOS and Control
/// elsewhere.
fn bind_keys(cx: &mut App) {
    let is_mac = cx.platform_info().is_mac();
    let primary = |mac: &'static str, other: &'static str| if is_mac { mac } else { other };
    cx.bind_keys([
        KeyBinding::new(primary("cmd-q", "ctrl-q"), Quit, None),
        KeyBinding::new(primary("cmd-w", "ctrl-w"), CloseWindow, None),
        KeyBinding::new(primary("cmd-b", "ctrl-b"), ToggleSidebar, None),
        KeyBinding::new(primary("cmd-i", "ctrl-i"), ToggleDetails, None),
        KeyBinding::new(
            primary("cmd-shift-n", "ctrl-shift-n"),
            NewFolder,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new("f2", RenameSelection, Some("Workspace && !Input")),
        KeyBinding::new(
            primary("cmd-f", "ctrl-f"),
            FilterRows,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new(
            primary("cmd-shift-c", "ctrl-shift-c"),
            CopyToOther,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new(
            primary("cmd-shift-m", "ctrl-shift-m"),
            MoveToOther,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new(
            primary("cmd-k", "ctrl-k"),
            OpenCommandPalette,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new(
            primary("cmd-t", "ctrl-t"),
            NewTab,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new(
            primary("cmd-l", "ctrl-l"),
            FocusLocation,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new(
            primary("cmd-shift-f", "ctrl-shift-f"),
            OpenGlobalSearch,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new(
            primary("cmd-,", "ctrl-,"),
            OpenSettings,
            Some("Workspace && !Input"),
        ),
        KeyBinding::new("f6", workspace::FocusNextRegion, Some("Workspace")),
        KeyBinding::new(
            "shift-f6",
            workspace::FocusPreviousRegion,
            Some("Workspace"),
        ),
        // Tables would take Tab to move between columns; in a pane it leaves
        // the table for the next region instead, while Tab inside the details
        // panel and transfer strip stays free to reach their controls.
        KeyBinding::new(
            "tab",
            workspace::FocusNextRegion,
            Some("Workspace > DataTable"),
        ),
        KeyBinding::new(
            "shift-tab",
            workspace::FocusPreviousRegion,
            Some("Workspace > DataTable"),
        ),
    ]);
    if is_mac {
        cx.bind_keys([
            KeyBinding::new("cmd-m", Minimize, None),
            KeyBinding::new("ctrl-tab", workspace::FocusNextRegion, Some("Workspace")),
            KeyBinding::new(
                "ctrl-shift-tab",
                workspace::FocusPreviousRegion,
                Some("Workspace"),
            ),
        ]);
    }
}

fn open_main_window(settings: Settings, events: std::sync::Arc<tasks::EventQueue>, cx: &mut App) {
    let available = cx.primary_display().map(|display| {
        let size = display.visible_bounds().size;
        settings::WindowPlacement::usable_display_area(
            (f32::from(size.width), f32::from(size.height)),
            cfg!(target_os = "windows"),
        )
    });
    let unclamped = settings.window.sanitized();
    let (width, height) = settings.window.resolved_size(available);
    let (min_w, min_h) = settings::WindowPlacement::resolved_min_size(available);
    let opened_w = width.round() as u32;
    let opened_h = height.round() as u32;
    let clamped_viewport =
        (opened_w < unclamped.width || opened_h < unclamped.height).then_some((opened_w, opened_h));
    let restored = Bounds::centered(None, size(px(width), px(height)), cx);
    let window_bounds = if settings.window.maximized {
        WindowBounds::Maximized(restored)
    } else {
        WindowBounds::Windowed(restored)
    };
    let options = WindowOptions {
        window_bounds: Some(window_bounds),
        window_min_size: Some(size(px(min_w), px(min_h))),
        // Matches the installed desktop entry, so the running window is
        // shown under the application's own icon and launcher.
        app_id: Some("supas3".into()),
        titlebar: Some(TitlebarOptions {
            title: Some("supaS3".into()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let (_, workspace) = gpui_kit::open_window(options, cx, move |window, cx| {
        window.activate_window();
        cx.new(|cx| {
            let mut workspace = Workspace::new(settings, events.clone(), window, cx);
            workspace.set_clamped_launch_viewport(clamped_viewport);
            workspace
        })
    })
    .expect("failed to open the main window");
    cx.set_global(MainWorkspace(workspace.downgrade()));
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;

    /// Every icon the sources name by path is one the program carries.
    #[test]
    fn the_icons_named_by_path_are_bundled() {
        fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect_rs_files(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }

        let sources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&sources, &mut files);
        let mut named = Vec::new();
        for file in files {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            for (at, _) in text.match_indices("\"icons/") {
                let rest = &text[at + 1..];
                let path = &rest[..rest.find('"').unwrap()];
                if path.ends_with(".svg") {
                    named.push(path.to_string());
                }
            }
        }
        assert!(!named.is_empty());
        for path in named {
            assert!(
                matches!(super::AppAssets.load(&path), Ok(Some(_))),
                "{path} is not bundled"
            );
        }
    }

    /// Startup keybindings parse cleanly on the host OS without panicking.
    #[gpui_kit::test]
    async fn bind_keys_registers_shortcuts_without_panicking(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            super::bind_keys(cx);
            let is_mac = cx.platform_info().is_mac();
            let bindings = cx.key_bindings();
            let keymap = bindings.borrow();
            let quit = keymap
                .bindings_for_action(&super::Quit)
                .next()
                .expect("Quit binding must be registered");
            let mods = quit.keystrokes()[0].inner().modifiers;
            assert_eq!(mods.platform, is_mac);
            assert_eq!(mods.control, !is_mac);
            assert!(keymap
                .bindings_for_action(&super::CloseWindow)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::ToggleSidebar)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::ToggleDetails)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::NewFolder)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::RenameSelection)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::FilterRows)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::CopyToOther)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::MoveToOther)
                .next()
                .is_some());
            for (name, binding) in [
                (
                    "OpenCommandPalette",
                    keymap
                        .bindings_for_action(&super::OpenCommandPalette)
                        .next(),
                ),
                ("NewTab", keymap.bindings_for_action(&super::NewTab).next()),
                (
                    "FocusLocation",
                    keymap.bindings_for_action(&super::FocusLocation).next(),
                ),
                (
                    "OpenGlobalSearch",
                    keymap.bindings_for_action(&super::OpenGlobalSearch).next(),
                ),
                (
                    "OpenSettings",
                    keymap.bindings_for_action(&super::OpenSettings).next(),
                ),
            ] {
                let binding =
                    binding.unwrap_or_else(|| panic!("{name} binding must be registered"));
                let mods = binding.keystrokes()[0].inner().modifiers;
                assert_eq!(mods.platform, is_mac, "{name} platform modifier");
                assert_eq!(mods.control, !is_mac, "{name} control modifier");
            }
            assert!(keymap
                .bindings_for_action(&super::workspace::FocusNextRegion)
                .next()
                .is_some());
            assert!(keymap
                .bindings_for_action(&super::workspace::FocusPreviousRegion)
                .next()
                .is_some());
        });
    }
}
