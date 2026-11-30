// SPDX-License-Identifier: AGPL-3.0-or-later
//! Dialog for exporting sanitized connections and scheduled sync jobs.

use crate::app_state::AppBackend;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use supas3_core::commands::config_bundle::{ExportBundleResult, ExportOptions};

pub enum ConfigExportEvent {
    Exported(ExportBundleResult),
    Cancelled,
}

pub struct ConfigExportDialog {
    profile_count: usize,
    job_count: Option<usize>,
    include_jobs: bool,
    omit_access_key_ids: bool,
    exporting: bool,
    error: Option<String>,
}

impl EventEmitter<ConfigExportEvent> for ConfigExportDialog {}

impl ConfigExportDialog {
    pub fn new(profile_count: usize, cx: &mut Context<Self>) -> Self {
        let mut dialog = Self {
            profile_count,
            job_count: None,
            include_jobs: true,
            omit_access_key_ids: false,
            exporting: false,
            error: None,
        };
        dialog.load_job_count(cx);
        dialog
    }

    pub fn is_busy(&self) -> bool {
        self.exporting
    }

    fn load_job_count(&mut self, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        cx.spawn(async move |dialog, cx| {
            let count = requests.list_saved_jobs().await.map(|jobs| jobs.len()).ok();
            let _ = dialog.update(cx, |dialog, cx| {
                dialog.job_count = count;
                cx.notify();
            });
        })
        .detach();
    }

    pub fn start_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.exporting || self.profile_count == 0 {
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        let options = ExportOptions {
            include_jobs: self.include_jobs,
            omit_access_key_ids: self.omit_access_key_ids,
        };
        self.exporting = true;
        self.error = None;
        cx.notify();

        let default_dir = dirs::document_dir()
            .filter(|p| p.is_dir())
            .or_else(|| dirs::home_dir().filter(|p| p.is_dir()))
            .unwrap_or_else(|| std::path::PathBuf::from("."));

        cx.spawn_in(window, async move |dialog, cx| {
            let bundle = match requests.export_config_bundle(options).await {
                Ok(bundle) => bundle,
                Err(error) => {
                    let _ = dialog.update(cx, |dialog, cx| {
                        dialog.exporting = false;
                        dialog.error = Some(error);
                        cx.notify();
                    });
                    return;
                }
            };

            let picked = match cx
                .update(|_, cx| cx.prompt_for_new_path(&default_dir, Some("supas3-config.json")))
            {
                Ok(rx) => rx,
                Err(_) => return,
            };

            let destination = match picked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => {
                    let _ = dialog.update(cx, |dialog, cx| {
                        dialog.exporting = false;
                        cx.notify();
                    });
                    return;
                }
                Ok(Err(error)) => {
                    let _ = dialog.update(cx, |dialog, cx| {
                        dialog.exporting = false;
                        dialog.error = Some(
                            t!("config.export_picker_failed", detail = error.to_string())
                                .into_owned(),
                        );
                        cx.notify();
                    });
                    return;
                }
                Err(error) => {
                    let _ = dialog.update(cx, |dialog, cx| {
                        dialog.exporting = false;
                        dialog.error = Some(
                            t!("config.export_picker_failed", detail = error.to_string())
                                .into_owned(),
                        );
                        cx.notify();
                    });
                    return;
                }
            };

            let content = bundle.json.clone();
            let write_result = cx
                .background_executor()
                .spawn(async move { write_exported_file(&destination, content.as_bytes()) })
                .await;

            let _ = dialog.update(cx, |dialog, cx| {
                dialog.exporting = false;
                match write_result {
                    Ok(()) => cx.emit(ConfigExportEvent::Exported(bundle)),
                    Err(error) => {
                        dialog.error = Some(
                            t!("config.export_write_failed", detail = error.to_string())
                                .into_owned(),
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

fn write_exported_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();

    let mut tmp_path = None;
    let mut tmp_file = None;
    for attempt in 0u32..32 {
        let candidate = parent.join(format!(".supas3-export-{pid}-{stamp}-{attempt}.tmp"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => {
                tmp_path = Some(candidate);
                tmp_file = Some(file);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let tmp_path = tmp_path.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "Could not allocate a temporary file for export.",
        )
    })?;
    let mut file = tmp_file.expect("tmp_file matches tmp_path");

    let write_res = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

impl Render for ConfigExportDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let bg = theme.secondary;
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let radius = theme.radius;
        let busy = self.exporting;
        let empty = self.profile_count == 0;

        let summary = match self.job_count {
            Some(jobs) if self.include_jobs => t!(
                "config.export_summary_with_jobs",
                connections = self.profile_count,
                jobs = jobs
            )
            .into_owned(),
            _ => t!(
                "config.export_summary_connections",
                connections = self.profile_count
            )
            .into_owned(),
        };

        v_flex()
            .w_full()
            .gap_4()
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .whitespace_normal()
                    .child(if empty {
                        t!("config.export_empty").into_owned()
                    } else {
                        summary
                    }),
            )
            .when(!empty, |this| {
                this.child(
                    v_flex()
                        .gap_3()
                        .child(
                            Checkbox::new("export-include-jobs")
                                .checked(self.include_jobs)
                                .disabled(busy)
                                .label(t!("config.export_include_jobs").into_owned())
                                .on_click(cx.listener(|dialog, checked: &bool, _, cx| {
                                    dialog.include_jobs = *checked;
                                    dialog.error = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Checkbox::new("export-omit-akid")
                                .checked(self.omit_access_key_ids)
                                .disabled(busy)
                                .label(t!("config.export_omit_akid").into_owned())
                                .on_click(cx.listener(|dialog, checked: &bool, _, cx| {
                                    dialog.omit_access_key_ids = *checked;
                                    dialog.error = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .p_2p5()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .child(
                        Icon::new(IconName::Info)
                            .size_4()
                            .mt_0p5()
                            .flex_shrink_0()
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted)
                            .whitespace_normal()
                            .child(t!("config.export_security_note").into_owned()),
                    ),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(danger)
                        .whitespace_normal()
                        .child(error),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-config-export")
                            .outline()
                            .label(t!("action.cancel").into_owned())
                            .disabled(busy)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(ConfigExportEvent::Cancelled);
                            })),
                    )
                    .child(
                        Button::new("confirm-config-export")
                            .primary()
                            .label(t!("config.export_button").into_owned())
                            .loading(busy)
                            .disabled(busy || empty)
                            .on_click(cx.listener(|dialog, _, window, cx| {
                                dialog.start_export(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::ConfigExportDialog;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        div, px, size, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
        Point, Render, Styled as _, TestAppContext, Window, WindowBounds, WindowOptions,
    };

    struct Host {
        dialog: Entity<ConfigExportDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p_4().child(self.dialog.clone())
        }
    }

    #[gpui_kit::test]
    async fn export_dialog_toggles_options_and_disables_empty_export(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(560.), px(460.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |_window, cx| {
                cx.new(|cx| Host {
                    dialog: cx.new(|cx| ConfigExportDialog::new(2, cx)),
                })
            })
            .expect("open test window")
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("export-omit-akid", cx);
            window.click("export-include-jobs", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let d = host.read(cx).dialog.read(cx);
            assert!(d.omit_access_key_ids);
            assert!(!d.include_jobs);
            assert!(!d.is_busy());
        });

        // Empty profile count renders cleanly and stays non-busy when clicked.
        let (empty_window, empty_host) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(560.), px(460.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |_window, cx| {
                cx.new(|cx| Host {
                    dialog: cx.new(|cx| ConfigExportDialog::new(0, cx)),
                })
            })
            .expect("open empty test window")
        });
        cx.update_window(empty_window, |_, window, cx| {
            window.render_frame(cx);
            window.click("confirm-config-export", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(!empty_host.read(cx).dialog.read(cx).is_busy());
        });
    }
}
