// SPDX-License-Identifier: AGPL-3.0-or-later
//! Modal global command palette powered by `gpui_kit::component::command`.

use crate::location::Location;
use crate::pane::can_hold_folders;
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::{ActiveTheme as _, IconName};
use gpui_kit::*;
use rust_i18n::t;

/// A concrete action selected from the command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    OpenLocation(Location),
    NewTab,
    FocusLocation,
    NewFolder,
    UploadFiles,
    UploadFolder,
    GlobalSearch,
    OpenMultipartUploads {
        profile_id: String,
        bucket: String,
        prefix: Option<String>,
    },
    OpenStorageStats {
        profile_id: String,
        bucket: String,
        prefix: String,
    },
    EditPolicy {
        profile_id: String,
        bucket: String,
    },
    EditCors {
        profile_id: String,
        bucket: String,
    },
    EditLifecycle {
        profile_id: String,
        bucket: String,
    },
    EditEncryption {
        profile_id: String,
        bucket: String,
    },
    EditPublicAccessBlock {
        profile_id: String,
        bucket: String,
    },
    EditBucketObjectLock {
        profile_id: String,
        bucket: String,
    },
    AddConnection,
    FocusTaskCenter,
    OpenScheduledJobs,
    ExportConfig,
    ImportConfig,
    OpenSettings,
    ToggleSidebar,
    ToggleDetails,
    ToggleTheme,
}

/// Snapshot of workspace state used to build context-aware palette entries.
pub struct PaletteContext {
    pub connections: Vec<(String, Location)>,
    pub favorites: Vec<(String, Location)>,
    pub recent: Vec<(String, Location)>,
    pub active_location: Location,
}

pub enum CommandPaletteEvent {
    Run(PaletteCommand),
}

struct BuiltGroup {
    label: SharedString,
    items: Vec<(CommandItem, PaletteCommand)>,
}

pub struct CommandPaletteView {
    state: Entity<CommandState>,
    groups: Vec<BuiltGroup>,
    focus_pending: bool,
    confirmed: bool,
}

impl EventEmitter<CommandPaletteEvent> for CommandPaletteView {}

impl CommandPaletteView {
    pub fn new(ctx: PaletteContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = cx.new(|cx| CommandState::new(window, cx));
        let groups = Self::build_groups(ctx);
        Self {
            state,
            groups,
            focus_pending: true,
            confirmed: false,
        }
    }

    fn build_groups(ctx: PaletteContext) -> Vec<BuiltGroup> {
        let mut groups = Vec::new();

        // 1. Connections & bookmarks & navigation
        let mut nav_items: Vec<(CommandItem, PaletteCommand)> = Vec::new();
        for (name, loc) in ctx.connections {
            nav_items.push((
                CommandItem::new()
                    .label(t!("palette.open_connection", name = name.as_str()).into_owned())
                    .icon(IconName::Globe)
                    .keywords([name, "connection".into(), "connect".into()]),
                PaletteCommand::OpenLocation(loc),
            ));
        }
        for (name, loc) in ctx.favorites {
            nav_items.push((
                CommandItem::new()
                    .label(t!("palette.open_favorite", name = name.as_str()).into_owned())
                    .icon(IconName::Star)
                    .keywords([name, "favorite".into(), "bookmark".into()]),
                PaletteCommand::OpenLocation(loc),
            ));
        }
        for (name, loc) in ctx.recent.into_iter().take(5) {
            nav_items.push((
                CommandItem::new()
                    .label(t!("palette.open_recent", name = name.as_str()).into_owned())
                    .icon(IconName::Folder)
                    .keywords([name, "recent".into()]),
                PaletteCommand::OpenLocation(loc),
            ));
        }
        nav_items.push((
            CommandItem::new()
                .label(t!("palette.new_tab").into_owned())
                .icon(IconName::Plus)
                .keywords(["tab", "new tab"]),
            PaletteCommand::NewTab,
        ));
        nav_items.push((
            CommandItem::new()
                .label(t!("palette.focus_location").into_owned())
                .icon(IconName::Search)
                .keywords(["path", "address", "location", "go to"]),
            PaletteCommand::FocusLocation,
        ));
        groups.push(BuiltGroup {
            label: t!("palette.group_navigation").into_owned().into(),
            items: nav_items,
        });

        // 2. Current bucket & location commands (context-filtered)
        let mut loc_items: Vec<(CommandItem, PaletteCommand)> = Vec::new();
        if can_hold_folders(&ctx.active_location) {
            loc_items.push((
                CommandItem::new()
                    .label(t!("menu.new_folder").into_owned())
                    .icon(IconName::Folder)
                    .keywords(["folder", "mkdir", "directory"]),
                PaletteCommand::NewFolder,
            ));
        }
        if let Location::Objects {
            profile_id,
            bucket,
            prefix,
        } = &ctx.active_location
        {
            loc_items.push((
                CommandItem::new()
                    .label(t!("palette.upload_files").into_owned())
                    .icon(IconName::ArrowUp)
                    .keywords(["upload", "put", "file"]),
                PaletteCommand::UploadFiles,
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("palette.upload_folder").into_owned())
                    .icon(IconName::Folder)
                    .keywords(["upload", "folder", "directory"]),
                PaletteCommand::UploadFolder,
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("palette.global_search").into_owned())
                    .icon(IconName::Search)
                    .keywords(["search", "find", "prefix"]),
                PaletteCommand::GlobalSearch,
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("action.mpu_ellipsis").into_owned())
                    .icon(IconName::Inbox)
                    .keywords(["multipart", "mpu", "orphan", "incomplete", "upload"]),
                PaletteCommand::OpenMultipartUploads {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                    prefix: (!prefix.is_empty()).then(|| prefix.clone()),
                },
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("action.storage_stats_ellipsis").into_owned())
                    .icon(IconName::HardDrive)
                    .keywords(["storage", "usage", "size", "analytics", "stats"]),
                PaletteCommand::OpenStorageStats {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                    prefix: prefix.clone(),
                },
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("bucket.policy_ellipsis").into_owned())
                    .icon(IconName::Settings)
                    .keywords(["bucket", "policy", "json"]),
                PaletteCommand::EditPolicy {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                },
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("bucket.cors_ellipsis").into_owned())
                    .icon(IconName::Settings)
                    .keywords(["bucket", "cors"]),
                PaletteCommand::EditCors {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                },
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("bucket.lifecycle_ellipsis").into_owned())
                    .icon(IconName::Settings)
                    .keywords(["bucket", "lifecycle", "expiration"]),
                PaletteCommand::EditLifecycle {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                },
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("palette.edit_encryption", bucket = bucket.as_str()).into_owned())
                    .icon(IconName::Settings)
                    .keywords(["bucket", "encryption", "sse", "kms", "aes256", "security"]),
                PaletteCommand::EditEncryption {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                },
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("palette.edit_pab", bucket = bucket.as_str()).into_owned())
                    .icon(IconName::Settings)
                    .keywords(["bucket", "public", "access", "block", "acl", "security"]),
                PaletteCommand::EditPublicAccessBlock {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                },
            ));
            loc_items.push((
                CommandItem::new()
                    .label(t!("palette.edit_object_lock", bucket = bucket.as_str()).into_owned())
                    .icon(IconName::Settings)
                    .keywords([
                        "bucket",
                        "object",
                        "lock",
                        "worm",
                        "retention",
                        "compliance",
                    ]),
                PaletteCommand::EditBucketObjectLock {
                    profile_id: profile_id.clone(),
                    bucket: bucket.clone(),
                },
            ));
        }
        if !loc_items.is_empty() {
            groups.push(BuiltGroup {
                label: t!("palette.group_location").into_owned().into(),
                items: loc_items,
            });
        }

        // 3. App & tools
        let app_items = vec![
            (
                CommandItem::new()
                    .label(t!("sidebar.add_connection").into_owned())
                    .icon(IconName::Plus)
                    .keywords(["connection", "profile", "add", "s3", "r2"]),
                PaletteCommand::AddConnection,
            ),
            (
                CommandItem::new()
                    .label(t!("palette.focus_tasks").into_owned())
                    .icon(IconName::Inbox)
                    .keywords(["tasks", "transfers", "queue", "progress"]),
                PaletteCommand::FocusTaskCenter,
            ),
            (
                CommandItem::new()
                    .label(t!("sidebar.scheduled_jobs").into_owned())
                    .icon(IconName::Calendar)
                    .keywords(["jobs", "sync", "schedule", "cron"]),
                PaletteCommand::OpenScheduledJobs,
            ),
            (
                CommandItem::new()
                    .label(t!("settings.open_ellipsis").into_owned())
                    .icon(IconName::Settings)
                    .keywords(["settings", "preferences", "proxy", "tls", "ca", "logs"]),
                PaletteCommand::OpenSettings,
            ),
            (
                CommandItem::new()
                    .label(t!("config.export_menu").into_owned())
                    .icon(IconName::ArrowUp)
                    .keywords(["export", "backup", "config"]),
                PaletteCommand::ExportConfig,
            ),
            (
                CommandItem::new()
                    .label(t!("config.import_menu").into_owned())
                    .icon(IconName::ArrowDown)
                    .keywords(["import", "restore", "config"]),
                PaletteCommand::ImportConfig,
            ),
            (
                CommandItem::new()
                    .label(t!("menu.toggle_sidebar").into_owned())
                    .icon(IconName::LayoutDashboard)
                    .keywords(["sidebar", "panel", "toggle"]),
                PaletteCommand::ToggleSidebar,
            ),
            (
                CommandItem::new()
                    .label(t!("menu.toggle_details").into_owned())
                    .icon(IconName::Info)
                    .keywords(["details", "inspector", "properties"]),
                PaletteCommand::ToggleDetails,
            ),
            (
                CommandItem::new()
                    .label(t!("palette.toggle_theme").into_owned())
                    .icon(IconName::Sun)
                    .keywords(["theme", "dark", "light", "appearance"]),
                PaletteCommand::ToggleTheme,
            ),
        ];
        groups.push(BuiltGroup {
            label: t!("palette.group_app").into_owned().into(),
            items: app_items,
        });

        groups
    }
}

impl Render for CommandPaletteView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            let state = self.state.clone();
            window.defer(cx, move |window, cx| {
                state.update(cx, |state, cx| state.focus(window, cx));
            });
        }

        let mut command = Command::new(&self.state)
            .bordered(false)
            .highlight_matches(true)
            .max_h(rems(22.))
            .placeholder(t!("palette.placeholder").into_owned())
            .empty(|_, _, cx| {
                div()
                    .py_6()
                    .text_center()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("palette.empty").into_owned())
            });

        let mut actions_by_section: Vec<Vec<PaletteCommand>> =
            Vec::with_capacity(self.groups.len());
        for group in &self.groups {
            let mut cg = CommandGroup::new().label(group.label.clone());
            let mut section_actions = Vec::with_capacity(group.items.len());
            for (item, cmd) in &group.items {
                cg = cg.item(item.clone());
                section_actions.push(cmd.clone());
            }
            command = command.group(cg);
            actions_by_section.push(section_actions);
        }

        let view = cx.weak_entity();
        command = command.on_confirm(move |path, _, cx| {
            if let Some(cmd) = actions_by_section
                .get(path.section)
                .and_then(|section| section.get(path.row))
                .cloned()
            {
                let _ = view.update(cx, |palette, cx| {
                    if palette.confirmed {
                        return;
                    }
                    palette.confirmed = true;
                    cx.emit(CommandPaletteEvent::Run(cmd));
                });
            }
        });

        div().w_full().child(command)
    }
}

#[cfg(test)]
mod tests {
    use super::{CommandPaletteEvent, CommandPaletteView, PaletteCommand, PaletteContext};
    use crate::location::Location;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, Subscription, TestAppContext, Window, WindowBounds,
        WindowOptions,
    };

    struct Host {
        palette: Entity<CommandPaletteView>,
        ran: Vec<PaletteCommand>,
        _sub: Subscription,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.palette.clone())
        }
    }

    #[gpui_kit::test]
    async fn palette_context_filters_bucket_commands_and_confirms_selection(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(520.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let palette = cx.new(|cx| {
                        CommandPaletteView::new(
                            PaletteContext {
                                connections: vec![(
                                    "Prod".into(),
                                    Location::Buckets {
                                        profile_id: "p1".into(),
                                    },
                                )],
                                favorites: Vec::new(),
                                recent: Vec::new(),
                                active_location: Location::objects("p1", "assets", "img/"),
                            },
                            window,
                            cx,
                        )
                    });
                    let sub = cx.subscribe(&palette, |host: &mut Host, _, ev, _| match ev {
                        CommandPaletteEvent::Run(cmd) => host.ran.push(cmd.clone()),
                    });
                    Host {
                        palette,
                        ran: Vec::new(),
                        _sub: sub,
                    }
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let palette = host.read(cx).palette.clone();
            assert_eq!(palette.read(cx).groups.len(), 3);
            let state = palette.read(cx).state.clone();
            state.update(cx, |s, cx| {
                s.set_query("multipart", window, cx);
            });
            window.render_frame(cx);
            assert!(
                state.read(cx).matched_count() >= 1,
                "querying multipart must match the bucket MPU action"
            );
            let selected = state
                .read(cx)
                .selected_index()
                .expect("matching item must be highlighted");
            let selected_cmd = palette
                .read(cx)
                .groups
                .get(selected.section)
                .and_then(|g| g.items.get(selected.row))
                .map(|(_, cmd)| cmd.clone());
            assert_eq!(
                selected_cmd,
                Some(PaletteCommand::OpenMultipartUploads {
                    profile_id: "p1".into(),
                    bucket: "assets".into(),
                    prefix: Some("img/".into()),
                }),
                "CommandState must report original un-filtered (section, row) coordinates"
            );
        })
        .unwrap();
    }
}
