// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Pane, PaneEvent};
use crate::app_state::Connections;
use crate::entries_table::RowAction;
use crate::listing::{Entry, EntryKind, Page};
use crate::location::Location;
use crate::places::{PaneLayout, Places};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    px, size, AnyWindowHandle, AppContext as _, Bounds, Entity, Modifiers, MouseButton,
    MouseDownEvent, MouseUpEvent, Point, TestAppContext, WindowBounds, WindowOptions,
};
use std::cell::RefCell;
use std::rc::Rc;

fn entry(name: &str, kind: EntryKind) -> Entry {
    Entry {
        name: name.into(),
        kind,
        size: (kind == EntryKind::File).then_some(42),
        modified: None,
        prefix: (kind == EntryKind::Folder).then(|| format!("{name}/")),
    }
}

fn open_pane_with_rows(
    cx: &mut TestAppContext,
    location: Location,
    rows: Vec<Entry>,
) -> (AnyWindowHandle, Entity<Pane>, Rc<RefCell<Vec<String>>>) {
    cx.update(gpui_kit::init);
    let log: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let log_sub = log.clone();
    let (window, pane) = cx.update(|cx| {
        let connections = cx.new(|_| Connections::default());
        let places = cx.new(|_| Places::default());
        let layout = PaneLayout {
            tabs: vec![location.clone()],
            active: 0,
            sorts: vec![Default::default()],
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(720.), px(460.)),
            })),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            let pane = cx.new(|cx| Pane::new("left", layout, connections, places, window, cx));
            cx.subscribe(&pane, move |_, event: &PaneEvent, _| {
                if let PaneEvent::RowActionRequested(RowAction::Open, _, entry) = event {
                    log_sub.borrow_mut().push(format!("open:{}", entry.name));
                }
            })
            .detach();
            pane
        })
        .expect("open pane window")
    });
    cx.run_until_parked();
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            let tab = &mut pane.tabs[0];
            let generation = tab.listing.begin();
            let tab_id = tab.id;
            pane.finish(
                tab_id,
                generation,
                Ok(Page {
                    entries: rows,
                    next_token: None,
                }),
                cx,
            );
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    (window, pane, log)
}

fn click_row_with_modifiers(
    window: &mut gpui_kit::Window,
    row: usize,
    modifiers: Modifiers,
    cx: &mut gpui_kit::App,
) {
    let pos = window.find(("row", row)).bounds().center();
    window.dispatch_event(
        gpui_kit::PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Left,
            position: pos,
            modifiers,
            click_count: 1,
            first_mouse: false,
        }),
        cx,
    );
    window.dispatch_event(
        gpui_kit::PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Left,
            position: pos,
            modifiers,
            click_count: 1,
        }),
        cx,
    );
}

fn selected_names(cx: &mut TestAppContext, pane: &Entity<Pane>) -> Vec<String> {
    cx.update(|cx| {
        pane.read(cx)
            .selection(cx)
            .entries
            .iter()
            .map(|e| e.name.clone())
            .collect()
    })
}

fn focused_row(cx: &mut TestAppContext, pane: &Entity<Pane>) -> Option<usize> {
    cx.update(|cx| pane.read(cx).tabs[0].table.read(cx).selected_row())
}

#[gpui_kit::test]
async fn desktop_multi_selection_interaction_matrix(cx: &mut TestAppContext) {
    let loc = Location::objects("p1", "bucket", "");
    let rows = vec![
        entry("a.txt", EntryKind::File),
        entry("b.txt", EntryKind::File),
        entry("c.txt", EntryKind::File),
        entry("d.txt", EntryKind::File),
        entry("e.txt", EntryKind::File),
    ];
    let (window, pane, log) = open_pane_with_rows(cx, loc, rows);

    let secondary = cx.read(Modifiers::secondary_key);

    // 1. Plain click selects only row 1.
    cx.update_window(window, |_, window, cx| {
        click_row_with_modifiers(window, 1, Modifiers::none(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["b.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(1));

    // 2. Cmd/Ctrl+Click adds row 3.
    cx.update_window(window, |_, window, cx| {
        click_row_with_modifiers(window, 3, secondary, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["b.txt", "d.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(3));

    // 3. Cmd/Ctrl+Click on currently focused row 3 removes it and relocates focus to row 1.
    cx.update_window(window, |_, window, cx| {
        click_row_with_modifiers(window, 3, secondary, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["b.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(1));

    // 4. Shift+Click extends from anchor 1 to 4, then shrinks to 2.
    cx.update_window(window, |_, window, cx| {
        click_row_with_modifiers(window, 4, Modifiers::shift(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        selected_names(cx, &pane),
        ["b.txt", "c.txt", "d.txt", "e.txt"]
    );
    assert_eq!(focused_row(cx, &pane), Some(4));

    cx.update_window(window, |_, window, cx| {
        click_row_with_modifiers(window, 2, Modifiers::shift(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["b.txt", "c.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(2));

    // 5. Right-click on already-selected row 1 preserves multi-selection {1, 2}.
    cx.update_window(window, |_, window, cx| {
        window.right_click(("row", 1usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["b.txt", "c.txt"]);

    // Dismiss the context menu before right-clicking another row; Escape
    // closes the open menu without clearing the multi-selection.
    cx.update_window(window, |_, window, cx| {
        window.press("escape", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["b.txt", "c.txt"]);

    // 6. Right-click on unselected row 4 switches selection to {4} and opens
    // a non-empty context menu on the first right-click.
    cx.update_window(window, |_, window, cx| {
        window.right_click(("row", 4usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["e.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(4));

    // First Escape dismisses the open context menu while keeping {4} selected.
    cx.update_window(window, |_, window, cx| {
        window.press("escape", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["e.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(4));

    // Second Escape (with no menu open) clears the table selection, and
    // clicking row 4 re-establishes anchor 4 for keyboard range tests.
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.focus(window, cx));
        window.press("escape", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(selected_names(cx, &pane).is_empty());

    cx.update_window(window, |_, window, cx| {
        window.click(("row", 4usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["e.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(4));

    // 7. Shift+Up / Shift+Down extends and shrinks keyboard range from anchor 4.
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.focus(window, cx));
        window.press("shift-up", cx);
        window.press("shift-up", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["c.txt", "d.txt", "e.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(2));

    cx.update_window(window, |_, window, cx| {
        window.press("shift-down", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["d.txt", "e.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(3));

    // 8. Space toggles focused row 3 off cleanly (focus moves to remaining row 4).
    cx.update_window(window, |_, window, cx| {
        window.press("space", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["e.txt"]);
    assert_eq!(focused_row(cx, &pane), Some(4));

    // 9. MARK checkbox toggles row 0 without clearing row 4.
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(("mark", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["a.txt", "e.txt"]);

    // 10. Cmd/Ctrl+A selects visible rows only when filtered, and never
    //     intercepts Cmd/Ctrl+A while editing the filter input.
    cx.update(|cx| {
        pane.update(cx, |pane, cx| pane.apply_filter("a", cx));
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        pane.update(cx, |pane, cx| pane.focus(window, cx));
        window.press("secondary-a", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["a.txt"]);

    // Clear filter and verify Cmd/Ctrl+A selects all 5 visible rows.
    cx.update(|cx| {
        pane.update(cx, |pane, cx| pane.apply_filter("", cx));
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        pane.update(cx, |pane, cx| pane.focus(window, cx));
        window.press("secondary-a", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        selected_names(cx, &pane),
        ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]
    );

    // When filter input is focused, secondary-a stays inside the Input
    // and does not change the table's selection.
    cx.update_window(window, |_, window, cx| {
        click_row_with_modifiers(window, 0, Modifiers::none(), cx);
        pane.update(cx, |pane, cx| pane.open_filter(window, cx));
        window.render_frame(cx);
        window.press("secondary-a", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(selected_names(cx, &pane), ["a.txt"]);

    // 11. Double-clicking a file row opens it cleanly.
    cx.update_window(window, |_, window, cx| {
        pane.update(cx, |pane, cx| pane.close_filter(window, cx));
        window.render_frame(cx);
        window.double_click(("row", 2usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(log.borrow().as_slice(), ["open:c.txt"]);
}

#[gpui_kit::test]
async fn row_level_drop_targets_folders_and_buckets_without_double_firing_parent(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{ExternalPaths, FileDropEvent};
    use std::path::PathBuf;

    let root_loc = Location::objects("p1", "bucket-a", "dir/");
    let rows = vec![
        Entry {
            name: "sub".into(),
            kind: EntryKind::Folder,
            size: None,
            modified: None,
            prefix: Some("dir/sub/".into()),
        },
        entry("readme.txt", EntryKind::File),
    ];

    cx.update(gpui_kit::init);
    let drops: Rc<RefCell<Vec<(String, Location)>>> = Rc::new(RefCell::new(Vec::new()));
    let drops_sub = drops.clone();
    let (window, pane) = cx.update(|cx| {
        let connections = cx.new(|_| Connections::default());
        let places = cx.new(|_| Places::default());
        let layout = PaneLayout {
            tabs: vec![root_loc.clone()],
            active: 0,
            sorts: vec![Default::default()],
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(720.), px(460.)),
            })),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            let pane = cx.new(|cx| Pane::new("left", layout, connections, places, window, cx));
            cx.subscribe(&pane, move |_, event: &PaneEvent, _| match event {
                PaneEvent::EntriesDropped {
                    dragged, target, ..
                } => {
                    let names = dragged
                        .entries
                        .iter()
                        .map(|e| e.name.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    drops_sub
                        .borrow_mut()
                        .push((format!("entries:{names}"), target.clone()));
                }
                PaneEvent::FilesDropped { paths, target } => {
                    let names = paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    drops_sub
                        .borrow_mut()
                        .push((format!("files:{names}"), target.clone()));
                }
                _ => {}
            })
            .detach();
            pane
        })
        .expect("open pane window")
    });
    cx.run_until_parked();
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            let tab = &mut pane.tabs[0];
            let generation = tab.listing.begin();
            let tab_id = tab.id;
            pane.finish(
                tab_id,
                generation,
                Ok(Page {
                    entries: rows,
                    next_token: None,
                }),
                cx,
            );
        });
    });
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // 1. Internal DraggedEntries dragged from file row (1) onto folder row (0):
    //    must emit EntriesDropped ONCE targeting dir/sub/, NOT parent dir/.
    cx.update_window(window, |_, window, cx| {
        window.drag_to(("row", 1usize), ("row", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        drops.borrow().as_slice(),
        [(
            "entries:readme.txt".to_string(),
            Location::objects("p1", "bucket-a", "dir/sub/"),
        )],
        "dropping onto folder row must fire once for the folder, never also parent Pane"
    );
    drops.borrow_mut().clear();

    // 2. ExternalPaths dropped onto folder row (0):
    //    must emit FilesDropped ONCE targeting dir/sub/.
    cx.update_window(window, |_, window, cx| {
        let folder_pos = window.find(("row", 0usize)).bounds().center();
        let paths = ExternalPaths([PathBuf::from("/tmp/hello.txt")].into_iter().collect());
        window.dispatch_event(
            gpui_kit::PlatformInput::FileDrop(FileDropEvent::Entered {
                position: folder_pos,
                paths,
            }),
            cx,
        );
        window.dispatch_event(
            gpui_kit::PlatformInput::FileDrop(FileDropEvent::Submit {
                position: folder_pos,
            }),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        drops.borrow().as_slice(),
        [(
            "files:/tmp/hello.txt".to_string(),
            Location::objects("p1", "bucket-a", "dir/sub/"),
        )],
        "OS file drop onto folder row must fire once for the folder, never also parent Pane"
    );
    drops.borrow_mut().clear();

    // 3. ExternalPaths dropped onto plain file row (1):
    //    plain files are NOT drop targets, so drop falls through to parent Pane (dir/).
    cx.update_window(window, |_, window, cx| {
        let file_pos = window.find(("row", 1usize)).bounds().center();
        let paths = ExternalPaths([PathBuf::from("/tmp/plain.txt")].into_iter().collect());
        window.dispatch_event(
            gpui_kit::PlatformInput::FileDrop(FileDropEvent::Entered {
                position: file_pos,
                paths,
            }),
            cx,
        );
        window.dispatch_event(
            gpui_kit::PlatformInput::FileDrop(FileDropEvent::Submit { position: file_pos }),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        drops.borrow().as_slice(),
        [(
            "files:/tmp/plain.txt".to_string(),
            Location::objects("p1", "bucket-a", "dir/"),
        )],
        "dropping onto plain file row must bubble once to parent Pane"
    );
    drops.borrow_mut().clear();

    // 4. Bucket row drop target: switch pane to Buckets list and drop OS file onto bucket row.
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.open(
                Location::Buckets {
                    profile_id: "p2".into(),
                },
                cx,
            );
            let tab = &mut pane.tabs[0];
            let generation = tab.listing.begin();
            let tab_id = tab.id;
            pane.finish(
                tab_id,
                generation,
                Ok(Page {
                    entries: vec![Entry {
                        name: "archive-bucket".into(),
                        kind: EntryKind::Bucket,
                        size: None,
                        modified: None,
                        prefix: None,
                    }],
                    next_token: None,
                }),
                cx,
            );
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let bucket_pos = window.find(("row", 0usize)).bounds().center();
        let paths = ExternalPaths([PathBuf::from("/tmp/up.bin")].into_iter().collect());
        window.dispatch_event(
            gpui_kit::PlatformInput::FileDrop(FileDropEvent::Entered {
                position: bucket_pos,
                paths,
            }),
            cx,
        );
        window.dispatch_event(
            gpui_kit::PlatformInput::FileDrop(FileDropEvent::Submit {
                position: bucket_pos,
            }),
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        drops.borrow().as_slice(),
        [(
            "files:/tmp/up.bin".to_string(),
            Location::objects("p2", "archive-bucket", ""),
        )],
        "dropping onto bucket row must target bucket root once"
    );
}

#[test]
fn row_target_location_plans_cross_profile_cross_bucket_and_refuses_into_itself() {
    use crate::entries_table::row_target_location;
    use crate::transfer_plan::{plan, Plan, Refusal};

    let src_dir = Location::objects("p1", "b1", "a/");
    let sub_entry = Entry {
        name: "sub".into(),
        kind: EntryKind::Folder,
        size: None,
        modified: None,
        prefix: Some("a/sub/".into()),
    };
    let file_entry = entry("doc.txt", EntryKind::File);
    assert_eq!(row_target_location(&src_dir, &file_entry), None);
    let sub_target = row_target_location(&src_dir, &sub_entry).unwrap();
    assert_eq!(sub_target, Location::objects("p1", "b1", "a/sub/"));

    // Dropping folder `sub` onto itself -> Refusal::IntoItself.
    assert_eq!(
        plan(&src_dir, std::slice::from_ref(&sub_entry), &sub_target),
        Err(Refusal::IntoItself)
    );
    // Dropping file onto subfolder -> Plan::CopyWithin.
    assert!(matches!(
        plan(&src_dir, std::slice::from_ref(&file_entry), &sub_target),
        Ok(Plan::CopyWithin { .. })
    ));
    // Dropping onto bucket row in another connection -> Plan::CopyAcross.
    let other_buckets = Location::Buckets {
        profile_id: "p2".into(),
    };
    let bucket_row = Entry {
        name: "b2".into(),
        kind: EntryKind::Bucket,
        size: None,
        modified: None,
        prefix: None,
    };
    let bucket_target = row_target_location(&other_buckets, &bucket_row).unwrap();
    assert_eq!(bucket_target, Location::objects("p2", "b2", ""));
    assert!(matches!(
        plan(&src_dir, &[file_entry], &bucket_target),
        Ok(Plan::CopyAcross { .. })
    ));
}

#[gpui_kit::test]
async fn breadcrumb_ellipsis_dropdown_navigates_to_hidden_ancestors(cx: &mut TestAppContext) {
    let deep = Location::objects("p1", "archive", "2024/q1/reports/final/");
    let (window, pane, _) = open_pane_with_rows(cx, deep, vec![]);

    // Deep path (6 crumbs: root, archive, 2024, q1, reports, final) renders
    // root + ellipsis gap + parent ("reports") + current ("final").
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.find("left-crumbs-gap");
        // Open the ellipsis dropdown menu and navigate to hidden ancestor "2024"
        // (second item in hidden list: [archive, 2024, q1]).
        window.click("left-crumbs-gap", cx);
        window.render_frame(cx);
        window.press("down", cx);
        window.press("down", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let now = cx.update(|cx| pane.read(cx).location().clone());
    assert_eq!(
        now,
        Location::objects("p1", "archive", "2024/"),
        "selecting hidden ancestor from ellipsis dropdown must navigate directly to it"
    );
}

#[gpui_kit::test]
async fn missing_credentials_pane_renders_recovery_and_emits_edit_request(cx: &mut TestAppContext) {
    use crate::backend::{BackendError, BackendErrorKind};
    use crate::listing::LoadState;
    use supas3_core::credentials::{CredentialType, Profile, SecretState};

    cx.update(|cx| {
        gpui_kit::init(cx);
    });
    let edited: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let edited_sub = edited.clone();

    let mut profile = Profile::new(
        "Imported MinIO".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: "http://127.0.0.1:9000".into(),
            access_key_id: "demo-user".into(),
            secret_access_key: String::new(),
        },
        Some("us-east-1".into()),
    );
    profile.id = "p-missing".into();
    profile.credentials_missing = true;

    let connections = cx.update(|cx| {
        let conns = cx.new(|_| Connections::default());
        conns.update(cx, |c, cx| {
            c.set_with_states(vec![(profile.clone(), SecretState::Missing)]);
            cx.notify();
        });
        conns
    });
    let places = cx.update(|cx| cx.new(|_| Places::default()));

    let (window, pane) = cx.update(|cx| {
        let layout = PaneLayout {
            tabs: vec![Location::objects("p-missing", "demo-bucket", "")],
            active: 0,
            sorts: vec![Default::default()],
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(900.), px(600.)),
            })),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            let pane = cx.new(|cx| {
                Pane::new(
                    "left",
                    layout,
                    connections.clone(),
                    places.clone(),
                    window,
                    cx,
                )
            });
            cx.subscribe(&pane, move |_, event, _| {
                if let PaneEvent::EditConnectionRequested(id) = event {
                    edited_sub.borrow_mut().push(id.clone());
                }
            })
            .detach();
            pane
        })
        .expect("open pane window")
    });
    cx.run_until_parked();

    // 1. Opening a connection whose cached SecretState is Missing immediately
    //    enters LoadState::MissingCredentials without hitting the backend.
    let is_missing = cx.update(|cx| {
        matches!(
            pane.read(cx).tabs[0].listing.state(),
            LoadState::MissingCredentials(_)
        )
    });
    assert!(
        is_missing,
        "pane must proactively enter MissingCredentials state"
    );

    // 2. Clicking the primary recovery CTA emits PaneEvent::EditConnectionRequested.
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("left-enter-credentials", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(edited.borrow().as_slice(), ["p-missing"]);

    // 3. Even if rows were already populated (e.g. secret became Missing after an overwrite),
    //    receiving a typed MissingCredentials backend error clears stale rows & listed state.
    cx.update(|cx| {
        connections.update(cx, |c, cx| {
            c.set_with_states(vec![(profile.clone(), SecretState::Saved)]);
            cx.notify();
        });
        pane.update(cx, |pane, cx| {
            let tab_id = pane.tabs[0].id;
            let g1 = pane.tabs[0].listing.begin();
            pane.finish(
                tab_id,
                g1,
                Ok(Page {
                    entries: vec![entry("stale.txt", EntryKind::File)],
                    next_token: None,
                }),
                cx,
            );
            assert_eq!(pane.tabs[0].table.read(cx).delegate().shown_count().1, 1);
            let g2 = pane.tabs[0].listing.begin();
            pane.finish(
                tab_id,
                g2,
                Err(BackendError {
                    kind: BackendErrorKind::MissingCredentials,
                    message: "missing secret".into(),
                }),
                cx,
            );
            assert!(matches!(
                pane.tabs[0].listing.state(),
                LoadState::MissingCredentials(_)
            ));
            assert!(pane.tabs[0].listed.is_none());
            assert_eq!(pane.tabs[0].table.read(cx).delegate().shown_count().1, 0);
        });
    });
}
