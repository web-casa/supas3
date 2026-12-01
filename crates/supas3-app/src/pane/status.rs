// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bottom status bar with responsive narrow-width overflow menu.

use super::{can_hold_folders, Pane, PaneEvent};
use crate::error_details::ErrorDetails;
use crate::listing::LoadState;
use crate::location::Location;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{
    h_flex, ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;

impl Pane {
    pub(super) fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = &self.tabs[self.active];
        let count = tab.listing.count();
        let (text, failed) = match tab.listing.state() {
            LoadState::Idle | LoadState::Loading => (t!("status.loading").into_owned(), false),
            LoadState::LoadingMore => {
                (t!("status.loading_more", count = count).into_owned(), false)
            }
            LoadState::Failed(message) if count > 0 => (
                t!(
                    "status.more_failed",
                    count = count,
                    error = crate::error_details::summary(message)
                )
                .into_owned(),
                true,
            ),
            LoadState::MissingCredentials(_) => (
                t!("connection.missing_credentials_title").into_owned(),
                false,
            ),
            LoadState::Failed(_) => (String::new(), false),
            LoadState::Loaded if tab.listing.has_more() => {
                (t!("status.items_more", count = count).into_owned(), false)
            }
            LoadState::Loaded if count == 1 => (t!("status.items_one").into_owned(), false),
            LoadState::Loaded => (t!("status.items", count = count).into_owned(), false),
        };
        let can_load_more = tab.listing.has_more() && !tab.listing.is_busy();
        // A later page failed: the rows stay, and the error is one click away.
        let more_failure = match tab.listing.state() {
            LoadState::Failed(message) if count > 0 => Some(message.clone()),
            _ => None,
        };
        let marked = tab.table.read(cx).delegate().marked_count();
        let has_selection = !self.selection(cx).entries.is_empty();
        let (shown, loaded) = tab.table.read(cx).delegate().shown_count();
        let filtered = !tab.table.read(cx).delegate().filter().is_empty();
        let is_missing_creds = matches!(tab.listing.state(), LoadState::MissingCredentials(_));
        let (text, show_failed) = if is_missing_creds {
            (text, false)
        } else if marked > 1 || (marked == 1 && !failed && !tab.listing.is_busy()) {
            let total = if filtered { shown } else { count };
            (
                t!("status.marked", marked = marked, count = total).into_owned(),
                false,
            )
        } else if filtered && tab.listing.has_more() {
            (
                t!("filter.partial", shown = shown, loaded = loaded).into_owned(),
                false,
            )
        } else if filtered {
            (
                t!("filter.complete", shown = shown, loaded = loaded).into_owned(),
                false,
            )
        } else {
            (text, failed)
        };
        let is_local = matches!(tab.history.current(), Location::Local(_));
        let narrow = self.status_narrow.get();
        let bucket_list = match tab.history.current() {
            Location::Buckets { profile_id }
                if self.connections.read(cx).get(profile_id).is_none_or(|p| {
                    p.compat.addressing != supas3_core::credentials::Addressing::BucketDomain
                }) =>
            {
                Some(profile_id.clone())
            }
            _ => None,
        };
        let in_bucket = matches!(tab.history.current(), Location::Objects { .. });
        let holds_folders = can_hold_folders(tab.history.current());
        // The arrow points at the other pane.
        let copy_icon = if self.side == "left" {
            IconName::ArrowRight
        } else {
            IconName::ArrowLeft
        };
        // Measured as it is drawn: whether everything fits.
        let measured = self.status_narrow.clone();
        let fits = canvas(
            move |bounds, window, _| {
                let narrow = bounds.size.width < rems(28.).to_pixels(window.rem_size());
                if measured.replace(narrow) != narrow {
                    window.refresh();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        h_flex()
            .relative()
            .child(fits)
            .w_full()
            .h_7()
            .px_3()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .text_xs()
            .text_color(if show_failed {
                cx.theme().danger
            } else {
                cx.theme().muted_foreground
            })
            // The count keeps room for itself; the commands give way.
            .child(div().flex_1().min_w(rems(4.5)).truncate().child(text))
            .when_some(more_failure, |this, error| {
                this.child(
                    Button::new(self.id("failure-details"))
                        .ghost()
                        .xsmall()
                        .label(t!("error.show_details").into_owned())
                        .on_click(move |_, window, cx| {
                            let error = error.clone();
                            window.open_dialog(cx, move |dialog, _, _| {
                                dialog
                                    .title(t!("status.more_failed_title").into_owned())
                                    .on_ok(|_, _, _| false)
                                    .child(ErrorDetails::new("more-failed", error.clone()))
                            });
                        }),
                )
            })
            .when(can_load_more, |this| {
                let id = tab.id;
                this.child(
                    Button::new(self.id("load-more"))
                        .ghost()
                        .xsmall()
                        .label(t!("action.load_more").into_owned())
                        .on_click(cx.listener(move |pane, _, _, cx| pane.load_more(id, cx))),
                )
            })
            .when(holds_folders && !narrow, |this| {
                this.child(
                    Button::new(self.id("new-folder"))
                        .ghost()
                        .xsmall()
                        .icon(Icon::default().path("icons/folder-plus.svg"))
                        .tooltip(t!("action.new_folder_ellipsis").into_owned())
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let location = pane.location().clone();
                            cx.emit(PaneEvent::NewFolderRequested(location));
                        })),
                )
            })
            .when_some(
                bucket_list.clone().filter(|_| !narrow),
                |this, profile_id| {
                    this.child(
                        Button::new(self.id("new-bucket"))
                            .ghost()
                            .xsmall()
                            .label(t!("bucket.new_ellipsis").into_owned())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(PaneEvent::NewBucketRequested(profile_id.clone()));
                            })),
                    )
                },
            )
            .when(in_bucket && !narrow, |this| {
                let pane = cx.weak_entity();
                this.child(
                    Button::new(self.id("upload"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::ArrowUp)
                        .label(t!("upload.button").into_owned())
                        .dropdown_menu(move |menu, _, _| {
                            let emit = |directories: bool| {
                                let pane = pane.clone();
                                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                    let _ = pane.update(cx, |pane, cx| {
                                        cx.emit(PaneEvent::UploadRequested {
                                            location: pane.location().clone(),
                                            directories,
                                        });
                                    });
                                }
                            };
                            menu.item(
                                PopupMenuItem::new(t!("upload.files").into_owned())
                                    .on_click(emit(false)),
                            )
                            .item(
                                PopupMenuItem::new(t!("upload.folder").into_owned())
                                    .on_click(emit(true)),
                            )
                        }),
                )
                .child(
                    Button::new(self.id("import"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Globe)
                        .tooltip(t!("import.button").into_owned())
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let location = pane.location().clone();
                            cx.emit(PaneEvent::ImportRequested(location));
                        })),
                )
            })
            .when((is_local || in_bucket) && !narrow, |this| {
                let hint_key = if is_local {
                    "sync.button_hint"
                } else {
                    "sync.dl_button_hint"
                };
                this.child(
                    Button::new(self.id("sync"))
                        .ghost()
                        .xsmall()
                        .label(t!("action.sync_ellipsis").into_owned())
                        .tooltip(t!(hint_key).into_owned())
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let location = pane.location().clone();
                            cx.emit(PaneEvent::SyncRequested(location));
                        })),
                )
            })
            .child(
                Button::new(self.id("copy"))
                    .xsmall()
                    .icon(copy_icon)
                    .label(t!("action.copy_to_other").into_owned())
                    .disabled(!has_selection)
                    .on_click(cx.listener(|pane, _, _, cx| {
                        let rows = pane.selection(cx);
                        cx.emit(PaneEvent::CopyRequested(rows));
                    })),
            )
            .when(!narrow, |this| {
                this.child(
                    Button::new(self.id("delete"))
                        .ghost()
                        .xsmall()
                        .label(t!("action.delete_ellipsis").into_owned())
                        .disabled(!has_selection)
                        .on_click(cx.listener(|pane, _, _, cx| {
                            let rows = pane.selection(cx);
                            cx.emit(PaneEvent::DeleteRequested(rows));
                        })),
                )
            })
            .when(narrow, |this| {
                let pane = cx.weak_entity();
                this.child(
                    Button::new(self.id("status-more"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Ellipsis)
                        .tooltip(t!("details.more").into_owned())
                        .dropdown_menu(move |menu, _, _| {
                            let emit = |make: fn(&Pane, &App) -> Option<PaneEvent>| {
                                let pane = pane.clone();
                                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                    let _ = pane.update(cx, |pane, cx| {
                                        if let Some(event) = make(pane, cx) {
                                            cx.emit(event);
                                        }
                                    });
                                }
                            };
                            menu.when(holds_folders, |menu| {
                                menu.item(
                                    PopupMenuItem::new(
                                        t!("action.new_folder_ellipsis").into_owned(),
                                    )
                                    .on_click(emit(
                                        |pane, _| {
                                            Some(PaneEvent::NewFolderRequested(
                                                pane.location().clone(),
                                            ))
                                        },
                                    )),
                                )
                            })
                            .when(bucket_list.is_some(), |menu| {
                                menu.item(
                                    PopupMenuItem::new(t!("bucket.new_ellipsis").into_owned())
                                        .on_click(emit(|pane, _| match pane.location() {
                                            Location::Buckets { profile_id } => Some(
                                                PaneEvent::NewBucketRequested(profile_id.clone()),
                                            ),
                                            _ => None,
                                        })),
                                )
                            })
                            .when(in_bucket, |menu| {
                                menu.item(
                                    PopupMenuItem::new(t!("upload.files").into_owned()).on_click(
                                        emit(|pane, _| {
                                            Some(PaneEvent::UploadRequested {
                                                location: pane.location().clone(),
                                                directories: false,
                                            })
                                        }),
                                    ),
                                )
                                .item(
                                    PopupMenuItem::new(t!("upload.folder").into_owned()).on_click(
                                        emit(|pane, _| {
                                            Some(PaneEvent::UploadRequested {
                                                location: pane.location().clone(),
                                                directories: true,
                                            })
                                        }),
                                    ),
                                )
                                .item(
                                    PopupMenuItem::new(t!("import.button").into_owned()).on_click(
                                        emit(|pane, _| {
                                            Some(PaneEvent::ImportRequested(
                                                pane.location().clone(),
                                            ))
                                        }),
                                    ),
                                )
                            })
                            .when(is_local || in_bucket, |menu| {
                                menu.item(
                                    PopupMenuItem::new(t!("action.sync_ellipsis").into_owned())
                                        .on_click(emit(|pane, _| {
                                            Some(PaneEvent::SyncRequested(pane.location().clone()))
                                        })),
                                )
                            })
                            .separator()
                            .item(
                                PopupMenuItem::new(t!("action.delete_ellipsis").into_owned())
                                    .disabled(!has_selection)
                                    .on_click(emit(|pane, cx| {
                                        Some(PaneEvent::DeleteRequested(pane.selection(cx)))
                                    })),
                            )
                        }),
                )
            })
    }
}
