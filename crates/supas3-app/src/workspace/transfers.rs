// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Workspace, FORM_WIDTH};
use crate::app_jobs::{AppJobs, JobError, JobLabel};
use crate::app_state::AppBackend;
use crate::conflicts::{conflicts, resolve, Choice, Existing};
use crate::listing::Entry;
use crate::local_copy;
use crate::location::Location;
use crate::tasks::TaskKind;
use crate::transfer_plan::{plan, plan_drop, LocalItem, Plan, Replace};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::path::PathBuf;

impl Workspace {
    /// Starts a planned copy, or says why it cannot be done. A copy between two connections is confirmed first,
    /// because it runs through this computer.
    pub(super) fn start_copy(
        &mut self,
        planned: Result<Plan, crate::transfer_plan::Refusal>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let planned = match planned {
            Ok(planned) => planned,
            Err(refusal) => {
                let message = t!(refusal.message_key()).into_owned();
                Self::notify(NotificationType::Info, message, window, cx);
                return;
            }
        };
        let Plan::CopyAcross {
            source_profile_id,
            items,
            target,
        } = &planned
        else {
            self.run_copy(planned, window, cx);
            return;
        };
        let source = match items.first() {
            Some(item) => format!(
                "{} / {}",
                self.connections.read(cx).name_of(source_profile_id),
                item.bucket
            ),
            None => String::new(),
        };
        let target_name = format!(
            "{} / {}/{}",
            self.connections.read(cx).name_of(&target.profile_id),
            target.bucket,
            target.prefix
        );
        let title: SharedString = if items.len() == 1 {
            t!("copy.across_title_one", target = target_name)
        } else {
            t!(
                "copy.across_title",
                count = items.len(),
                target = target_name
            )
        }
        .into_owned()
        .into();
        let body: SharedString = t!("copy.across_body", source = source).into_owned().into();
        let workspace = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let (workspace, planned) = (workspace.clone(), planned.clone());
            let (enter_workspace, enter_planned) = (workspace.clone(), planned.clone());
            dialog
                .title(title.clone())
                .child(body.clone())
                // Enter does what the primary button does.
                .on_ok(move |_, window, cx| {
                    let planned = enter_planned.clone();
                    let _ = enter_workspace.update(cx, |workspace, cx| {
                        workspace.run_copy(planned, window, cx);
                    });
                    true
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-copy")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-copy")
                                .primary()
                                .label(t!("action.copy").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let planned = planned.clone();
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.run_copy(planned, window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    /// Copies files on this computer as a job of the application's own.
    fn start_local_copy(&mut self, items: Vec<LocalItem>, folder: PathBuf, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        let items: Vec<local_copy::CopyItem> = items
            .into_iter()
            .map(|item| local_copy::CopyItem {
                from: item.path,
                name: item.name,
                replace: match item.replace {
                    Some(Replace::File(identity)) => Some(identity),
                    _ => None,
                },
            })
            .collect();
        let name = match paths.as_slice() {
            [only] => only
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            many => t!("drag.items", count = many.len()).into_owned(),
        };
        let label = JobLabel {
            kind: TaskKind::LocalCopy,
            name,
            source: paths
                .first()
                .and_then(|path| path.parent())
                .map(|parent| parent.display().to_string())
                .unwrap_or_default(),
            target: folder.display().to_string(),
        };
        cx.global::<AppJobs>().start(label, 0, move |job| {
            let total = local_copy::total_size(&paths)
                .map_err(|error| JobError::Failed(error.to_string()))?;
            job.progress(0, total);
            local_copy::copy_into(
                &items,
                &folder,
                |done| job.progress(done, total),
                || job.cancelled(),
            )
            .map_err(|error| match error {
                local_copy::CopyError::Cancelled => JobError::Cancelled,
                local_copy::CopyError::Exists(path) => JobError::Failed(
                    t!("copy.local_exists", path = path.display().to_string()).into_owned(),
                ),
                local_copy::CopyError::Changed(path) => JobError::Failed(
                    t!("copy.replace_changed", name = path.display().to_string()).into_owned(),
                ),
                other => JobError::Failed(other.to_string()),
            })
        });
    }

    fn run_copy(&mut self, planned: Plan, window: &mut Window, cx: &mut Context<Self>) {
        self.check_targets(planned, None, window, cx);
    }

    /// Checks the target for names the copy or move would use, asks what to
    /// do about any it finds, then carries it out. `moving` names the source
    /// of a move.
    fn check_targets(
        &mut self,
        planned: Plan,
        moving: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        let (target, names) = (planned.target(), planned.target_names());
        cx.spawn_in(window, async move |workspace, cx| {
            let profile_id = target.profile_id().map(str::to_string);
            let found = requests.existing(target, names).await;
            // Whether the service itself refuses a replacement of a changed
            // object, read from the client the backend builds.
            let atomic = match (&found, profile_id) {
                (Ok(found), Some(profile_id)) if !found.is_empty() => requests
                    .write_traits(profile_id)
                    .await
                    .is_ok_and(|traits| traits.refuses_changed_saves),
                _ => false,
            };
            let _ = workspace.update_in(cx, |workspace, window, cx| match found {
                Err(error) => {
                    let message = t!("copy.check_failed", detail = error).into_owned();
                    Self::notify(NotificationType::Error, message, window, cx);
                }
                Ok(found) if conflicts(&planned, &found).is_empty() => match moving {
                    Some(source) => workspace.run_move_now(planned, source, window, cx),
                    None => workspace.run_copy_now(planned, window, cx),
                },
                Ok(found) => {
                    workspace.ask_about_conflicts(planned, found, atomic, moving, window, cx);
                }
            });
        })
        .detach();
    }

    /// Asks whether to skip, replace or keep both for names already taken.
    /// A move offers no replacing: it would delete two things at once.
    fn ask_about_conflicts(
        &mut self,
        planned: Plan,
        found: Vec<Existing>,
        atomic: bool,
        moving: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let taken: Vec<String> = conflicts(&planned, &found)
            .iter()
            .map(|found| found.name.clone())
            .collect();
        let title: SharedString = match taken.as_slice() {
            [only] => t!("conflict.title_one", name = only.as_str())
                .into_owned()
                .into(),
            many => t!("conflict.title_many", count = many.len())
                .into_owned()
                .into(),
        };
        let listed: SharedString = {
            let mut shown: Vec<String> = taken.iter().take(8).cloned().collect();
            if taken.len() > 8 {
                shown.push(t!("conflict.more", count = taken.len() - 8).into_owned());
            }
            shown.join("\n").into()
        };
        let note: SharedString = if atomic {
            t!("conflict.replace_note_atomic").into_owned().into()
        } else {
            t!("conflict.replace_note").into_owned().into()
        };
        let workspace = cx.weak_entity();
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            let choose = |choice: Choice| {
                let (workspace, planned, found) =
                    (workspace.clone(), planned.clone(), found.clone());
                let moving = moving.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    let (planned, found, moving) = (planned.clone(), found.clone(), moving.clone());
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.apply_choice(planned, found, choice, moving, window, cx);
                    });
                }
            };
            dialog
                .title(title.clone())
                .width(width)
                // The choice matters; Enter alone does not make it.
                .on_ok(|_, _, _| false)
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_sm().child(t!("conflict.body").into_owned()))
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .whitespace_normal()
                                .child(listed.clone()),
                        )
                        .when(moving.is_none(), |this| {
                            this.child(div().text_xs().text_color(muted).child(note.clone()))
                        }),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("conflict-cancel")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .when(moving.is_none(), |this| {
                            this.child(
                                Button::new("conflict-replace")
                                    .danger()
                                    .label(t!("conflict.replace").into_owned())
                                    .on_click(choose(Choice::Replace)),
                            )
                        })
                        .child(
                            Button::new("conflict-both")
                                .outline()
                                .label(t!("conflict.keep_both").into_owned())
                                .on_click(choose(Choice::KeepBoth)),
                        )
                        .child(
                            Button::new("conflict-skip")
                                .primary()
                                .label(t!("conflict.skip").into_owned())
                                .on_click(choose(Choice::Skip)),
                        ),
                )
        });
    }

    /// Carries out the user's choice about names already taken. New names
    /// for "keep both" are checked at the target too, and chosen again if
    /// one of them is taken by something not seen before.
    fn apply_choice(
        &mut self,
        planned: Plan,
        mut found: Vec<Existing>,
        choice: Choice,
        moving: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        cx.spawn_in(window, async move |workspace, cx| {
            let (mut plan, mut left_out) = resolve(planned.clone(), &found, choice);
            let mut settled = choice != Choice::KeepBoth;
            for _ in 0..5 {
                if settled {
                    break;
                }
                match requests.existing(plan.target(), plan.target_names()).await {
                    Ok(more) if conflicts(&plan, &more).is_empty() => settled = true,
                    Ok(more) => {
                        found.extend(more);
                        (plan, left_out) = resolve(planned.clone(), &found, choice);
                    }
                    Err(error) => {
                        let _ = workspace.update_in(cx, |_, window, cx| {
                            let message = t!("copy.check_failed", detail = error).into_owned();
                            Self::notify(NotificationType::Error, message, window, cx);
                        });
                        return;
                    }
                }
            }
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                if !settled {
                    let message = t!("conflict.names_taken").into_owned();
                    Self::notify(NotificationType::Error, message, window, cx);
                    return;
                }
                if !left_out.is_empty() {
                    let message = t!("conflict.left_out", names = left_out.join(", ")).into_owned();
                    Self::notify(NotificationType::Info, message, window, cx);
                }
                if plan.is_empty() {
                    return;
                }
                match moving {
                    Some(source) => workspace.run_move_now(plan, source, window, cx),
                    None => workspace.run_copy_now(plan, window, cx),
                }
            });
        })
        .detach();
    }

    /// Confirms a move, which removes each source once its copy is checked.
    pub(super) fn start_move(
        &mut self,
        planned: Result<Plan, crate::transfer_plan::Refusal>,
        source: &Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let planned = match planned {
            Ok(planned) => planned,
            Err(refusal) => {
                let message = t!(refusal.message_key()).into_owned();
                Self::notify(NotificationType::Info, message, window, cx);
                return;
            }
        };
        let source = self.describe(source, cx);
        let target = self.describe(&planned.target(), cx);
        let names = planned.target_names();
        let title: SharedString = match names.as_slice() {
            [(only, _)] => t!("move.title_one", name = only.as_str()),
            many => t!("move.title_many", count = many.len()),
        }
        .into_owned()
        .into();
        let mut body = t!("move.body").into_owned();
        if matches!(planned, Plan::CopyAcross { .. }) {
            body.push(' ');
            body.push_str(&t!("move.body_across"));
        }
        let body: SharedString = body.into();
        let destination: SharedString = t!("move.to", target = target).into_owned().into();
        let workspace = cx.weak_entity();
        let width = rems(FORM_WIDTH).to_pixels(window.rem_size());
        window.open_dialog(cx, move |dialog, _, cx| {
            let muted = cx.theme().muted_foreground;
            let (workspace, planned, source) = (workspace.clone(), planned.clone(), source.clone());
            dialog
                .title(title.clone())
                .width(width)
                // Moving removes the sources; Enter alone does not start it.
                .on_ok(|_, _, _| false)
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .whitespace_normal()
                                .child(destination.clone()),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .whitespace_normal()
                                .child(body.clone()),
                        ),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel-move")
                                .outline()
                                .label(t!("action.cancel").into_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-move")
                                .primary()
                                .label(t!("action.move").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let (planned, source) = (planned.clone(), source.clone());
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        workspace.check_targets(planned, Some(source), window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    /// Runs a move as a job of the application's own; the panes are
    /// reloaded when it ends.
    fn run_move_now(
        &mut self,
        planned: Plan,
        source: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        let names = planned.target_names();
        let label = JobLabel {
            kind: TaskKind::Move,
            name: match names.as_slice() {
                [(only, _)] => only.clone(),
                many => t!("drag.items", count = many.len()).into_owned(),
            },
            source,
            target: self.describe(&planned.target(), cx),
        };
        let id = cx.global::<AppJobs>().start(label, 0, move |job| {
            match crate::moves::run(&planned, &requests, job) {
                Ok(report) if report.kept.is_empty() => Ok(()),
                Ok(report) => Err(JobError::Failed(crate::moves::describe(&report))),
                Err(crate::moves::Stopped::Cancelled(_)) => Err(JobError::Cancelled),
            }
        });
        self.pending_moves.insert(id);
        Self::notify(
            NotificationType::Info,
            t!("move.started").into_owned(),
            window,
            cx,
        );
    }

    fn run_copy_now(&mut self, planned: Plan, window: &mut Window, cx: &mut Context<Self>) {
        if let Plan::CopyLocal { items, folder } = planned {
            self.start_local_copy(items, folder, cx);
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            let message = t!("error.backend_stopped").into_owned();
            Self::notify(NotificationType::Error, message, window, cx);
            return;
        };
        // A copy within one connection is done by the service before the
        // request returns, object by object. It can fail part-way, so the
        // target is reloaded whatever the outcome.
        let direct = matches!(planned, Plan::CopyWithin { .. });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = requests.execute(planned).await;
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                if direct {
                    for pane in [workspace.left.clone(), workspace.right.clone()] {
                        pane.update(cx, |pane, cx| pane.location_changed(None, false, cx));
                    }
                }
                match result {
                    Ok(outcome) => {
                        if outcome.copied > 0 {
                            let message = t!("copy.copied", count = outcome.copied).into_owned();
                            Self::notify(NotificationType::Success, message, window, cx);
                        }
                        if !outcome.failures.is_empty() {
                            let mut message = t!(
                                "copy.some_failed",
                                count = outcome.failures.len(),
                                detail = outcome.failures.join("; ")
                            )
                            .into_owned();
                            if direct {
                                message.push(' ');
                                message.push_str(&t!("copy.maybe_partial"));
                            }
                            Self::notify(NotificationType::Error, message, window, cx);
                        }
                    }
                    Err(error) => {
                        let message = t!("copy.failed", detail = error).into_owned();
                        Self::notify(NotificationType::Error, message, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Opens a native file or folder picker and routes selected paths through
    /// the standard conflict-checked upload pipeline into `target`.
    pub(super) fn prompt_upload(
        &mut self,
        target: Location,
        directories: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(target, Location::Objects { .. }) {
            return;
        }
        let prompt: SharedString = if directories {
            t!("upload.choose_folder")
        } else {
            t!("upload.choose_files")
        }
        .into_owned()
        .into();
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: true,
            prompt: Some(prompt),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let classified = cx
                .background_executor()
                .spawn(async move {
                    paths
                        .into_iter()
                        .map(|path| {
                            let is_dir = path.is_dir();
                            (path, is_dir)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                workspace.start_copy(plan_drop(classified, &target), window, cx);
            });
        })
        .detach();
    }

    /// Downloads one row: into the other pane when it shows a folder on
    /// this computer, otherwise into a folder the user picks.
    pub(super) fn download(
        &mut self,
        source: Location,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let other = self
            .pane(Self::other(self.active))
            .read(cx)
            .location()
            .clone();
        if let Location::Local(_) = other {
            self.start_copy(
                plan(&source, std::slice::from_ref(&entry), &other),
                window,
                cx,
            );
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("details.download_here").into_owned().into()),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let _ = workspace.update_in(cx, |workspace, window, cx| {
                let target = Location::Local(folder);
                workspace.start_copy(
                    plan(&source, std::slice::from_ref(&entry), &target),
                    window,
                    cx,
                );
            });
        })
        .detach();
    }
}
