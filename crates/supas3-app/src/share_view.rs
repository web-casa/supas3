// SPDX-License-Identifier: AGPL-3.0-or-later
//! Makes presigned download links for one or many (`1..=1,000`) objects in a
//! bucket. Single-object mode also shows the object's plain address; batch
//! mode supports format switching, cancellation on expiry change or close,
//! clipboard copy, raw `.txt` export, and formula-safe `.csv` export.

use crate::app_state::AppBackend;
use crate::object_actions::{
    brief_error, format_presigned_csv, format_presigned_txt, Expiry, ObjectRef, ShareTextFormat,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::NotificationType;
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _,
    StyledExt as _, WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use supas3_core::commands::objects::BatchPresignedResult;

enum Link {
    Loading,
    Ready(SharedString),
    Failed(String),
}

enum BatchState {
    Loading,
    Ready(BatchPresignedResult),
    Failed(String),
}

pub struct ShareView {
    objects: Vec<ObjectRef>,
    skipped_folders: usize,
    expiry: Expiry,
    batch_state: BatchState,
    text_format: ShareTextFormat,
    /// `None` for batch mode or when the address cannot be worked out for this connection.
    plain: Option<Link>,
    /// Fallback warning when profile uses temporary/SSO credentials whose expiry is unknown.
    may_expire_early: bool,
    /// Counts signing requests so stale results never overwrite newer ones.
    generation: u64,
    /// Cancels an in-flight batch signing loop immediately on expiry change or dialog drop.
    active_cancel: Option<Arc<AtomicBool>>,
}

impl Drop for ShareView {
    fn drop(&mut self) {
        if let Some(cancel) = self.active_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl ShareView {
    pub fn new(
        object: ObjectRef,
        may_expire_early: bool,
        plain_address: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_many(vec![object], 0, may_expire_early, plain_address, cx)
    }

    pub fn new_many(
        objects: Vec<ObjectRef>,
        skipped_folders: usize,
        may_expire_early: bool,
        plain_address: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let single = objects.len() == 1 && skipped_folders == 0;
        let show_plain = single && plain_address;
        let mut view = Self {
            objects,
            skipped_folders,
            expiry: Expiry::Hour,
            batch_state: BatchState::Loading,
            text_format: ShareTextFormat::UrlsOnly,
            plain: show_plain.then_some(Link::Loading),
            may_expire_early,
            generation: 0,
            active_cancel: None,
        };
        view.sign(cx);
        if show_plain {
            view.load_plain(cx);
        }
        view
    }

    fn is_single(&self) -> bool {
        self.objects.len() == 1 && self.skipped_folders == 0
    }

    fn cancel_in_flight(&mut self) {
        if let Some(cancel) = self.active_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
    }

    fn sign(&mut self, cx: &mut Context<Self>) {
        self.cancel_in_flight();
        self.generation += 1;
        let generation = self.generation;
        self.batch_state = BatchState::Loading;
        cx.notify();

        let Some(requests) = AppBackend::requests(cx) else {
            self.batch_state = BatchState::Failed(t!("error.backend_stopped").into_owned());
            return;
        };
        let Some(first) = self.objects.first() else {
            self.batch_state = BatchState::Failed(t!("share.no_objects").into_owned());
            return;
        };

        let profile_id = first.profile_id.clone();
        let bucket = first.bucket.clone();
        let keys: Vec<String> = self.objects.iter().map(|o| o.key.clone()).collect();
        let seconds = self.expiry.seconds();
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(cancel.clone());

        cx.spawn(async move |view, cx| {
            let result = requests
                .signed_links_batch(profile_id, bucket, keys, seconds, Some(cancel))
                .await;
            let _ = view.update(cx, |view, cx| {
                if view.generation == generation {
                    view.active_cancel = None;
                    view.batch_state = match result {
                        Ok(batch) => BatchState::Ready(batch),
                        Err(error) => BatchState::Failed(error),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn load_plain(&mut self, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            self.plain = Some(Link::Failed(t!("error.backend_stopped").into_owned()));
            return;
        };
        let Some(object) = self.objects.first().cloned() else {
            return;
        };
        cx.spawn(async move |view, cx| {
            let result = requests.plain_link(object).await;
            let _ = view.update(cx, |view, cx| {
                view.plain = Some(match result {
                    Ok(link) => Link::Ready(link.into()),
                    Err(error) => Link::Failed(error),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn export_file(
        &self,
        suggested_name: &'static str,
        content: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dir = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let picked = cx.prompt_for_new_path(&dir, Some(suggested_name));
        cx.spawn_in(window, async move |_, cx| {
            let path = match picked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                Ok(Err(error)) => {
                    let _ = cx.update(|window, cx| {
                        window.push_notification(
                            (
                                NotificationType::Error,
                                SharedString::from(
                                    t!("share.export_failed", detail = error.to_string())
                                        .into_owned(),
                                ),
                            ),
                            cx,
                        );
                    });
                    return;
                }
                Err(_) => return,
            };
            let write_path = path.clone();
            let write_result = cx
                .background_executor()
                .spawn(async move { std::fs::write(&write_path, content.as_bytes()) })
                .await;
            let _ = cx.update(|window, cx| match write_result {
                Ok(()) => window.push_notification(
                    (
                        NotificationType::Success,
                        SharedString::from(
                            t!("share.exported", path = path.display().to_string()).into_owned(),
                        ),
                    ),
                    cx,
                ),
                Err(error) => window.push_notification(
                    (
                        NotificationType::Error,
                        SharedString::from(
                            t!("share.export_failed", detail = error.to_string()).into_owned(),
                        ),
                    ),
                    cx,
                ),
            });
        })
        .detach();
    }

    fn render_link(
        &self,
        id: &'static str,
        link: &Link,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (text, color, ready) = match link {
            Link::Loading => (
                SharedString::from(t!("share.preparing").into_owned()),
                cx.theme().muted_foreground,
                None,
            ),
            Link::Ready(link) => (link.clone(), cx.theme().foreground, Some(link.clone())),
            Link::Failed(error) => (
                SharedString::from(t!("share.failed", detail = brief_error(error)).into_owned()),
                cx.theme().danger,
                None,
            ),
        };
        h_flex()
            .w_full()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .text_sm()
                    .text_color(color)
                    .truncate()
                    .child(text),
            )
            .child(
                Button::new(id)
                    .outline()
                    .small()
                    .label(t!("share.copy").into_owned())
                    .disabled(ready.is_none())
                    .on_click(move |_, window, cx| {
                        if let Some(link) = &ready {
                            cx.write_to_clipboard(ClipboardItem::new_string(link.to_string()));
                            window.push_notification(
                                (
                                    NotificationType::Success,
                                    SharedString::from(t!("share.copied").into_owned()),
                                ),
                                cx,
                            );
                        }
                    }),
            )
    }

    fn expiry_warning(&self) -> Option<String> {
        if let BatchState::Ready(batch) = &self.batch_state {
            if batch.expires_before_requested {
                if let Some(at) = &batch.credentials_expires_at {
                    let display = format!("{} UTC", crate::listing::format_modified(at));
                    return Some(
                        t!("share.early_expiry_exact", at = display.as_str()).into_owned(),
                    );
                }
                return Some(t!("share.early_expiry").into_owned());
            }
            if batch.credentials_expires_at.is_some() {
                return None;
            }
        }
        self.may_expire_early
            .then(|| t!("share.early_expiry").into_owned())
    }
}

impl Render for ShareView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let warning = cx.theme().warning;
        let danger = cx.theme().danger;
        let expiry = self.expiry;
        let single = self.is_single();
        let early_warning = self.expiry_warning();

        let header = if single {
            self.objects
                .first()
                .map(ObjectRef::display)
                .unwrap_or_default()
        } else {
            let bucket = self
                .objects
                .first()
                .map(|o| o.bucket.as_str())
                .unwrap_or("");
            t!(
                "share.batch_header",
                count = self.objects.len(),
                bucket = bucket
            )
            .into_owned()
        };

        let expiry_bar = h_flex()
            .gap_2()
            .flex_wrap()
            .items_center()
            .child(
                div()
                    .text_sm()
                    .child(t!("share.expires_after").into_owned()),
            )
            .children(Expiry::ALL.into_iter().enumerate().map(|(index, choice)| {
                Button::new(("expiry", index))
                    .outline()
                    .small()
                    .label(t!(choice.label_key()).into_owned())
                    .selected(choice == expiry)
                    .on_click(cx.listener(move |view, _, _, cx| {
                        if view.expiry != choice {
                            view.expiry = choice;
                            view.sign(cx);
                        }
                    }))
            }));

        let single_link = if single {
            Some(match &self.batch_state {
                BatchState::Loading => Link::Loading,
                BatchState::Failed(err) => Link::Failed(err.clone()),
                BatchState::Ready(batch) => match batch.items.first() {
                    Some(item) => match (&item.url, &item.error) {
                        (Some(url), _) => Link::Ready(url.clone().into()),
                        (None, Some(err)) => Link::Failed(err.clone()),
                        (None, None) => Link::Failed(t!("share.no_objects").into_owned()),
                    },
                    None => Link::Failed(t!("share.no_objects").into_owned()),
                },
            })
        } else {
            None
        };

        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(muted)
                            .truncate()
                            .child(header),
                    )
                    .when(self.skipped_folders > 0, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(warning)
                                .child(
                                    t!("share.skipped_folders", count = self.skipped_folders)
                                        .into_owned(),
                                ),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t!("share.signed_title").into_owned()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("share.signed_note").into_owned()),
                    )
                    .child(expiry_bar)
                    .when_some(single_link.as_ref(), |this, link| {
                        this.child(self.render_link("copy-signed", link, cx))
                    })
                    .when(!single, |this| {
                        let format = self.text_format;
                        let batch_body: AnyElement = match &self.batch_state {
                            BatchState::Loading => div()
                                .p_3()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(cx.theme().border)
                                .text_sm()
                                .text_color(muted)
                                .child(t!("share.preparing").into_owned())
                                .into_any_element(),
                            BatchState::Failed(err) => div()
                                .p_3()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(danger)
                                .text_sm()
                                .text_color(danger)
                                .whitespace_normal()
                                .child(
                                    t!("share.failed", detail = brief_error(err)).into_owned(),
                                )
                                .into_any_element(),
                            BatchState::Ready(batch) => {
                                let ok_count =
                                    batch.items.iter().filter(|i| i.url.is_some()).count();
                                let fail_count =
                                    batch.items.iter().filter(|i| i.url.is_none()).count();
                                let has_any = ok_count > 0;

                                v_flex()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(if fail_count > 0 {
                                                        warning
                                                    } else {
                                                        muted
                                                    })
                                                    .child(
                                                        t!(
                                                            "share.batch_summary",
                                                            ok = ok_count,
                                                            failed = fail_count
                                                        )
                                                        .into_owned(),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .child(
                                                        Button::new("fmt-urls")
                                                            .outline()
                                                            .xsmall()
                                                            .selected(
                                                                format == ShareTextFormat::UrlsOnly,
                                                            )
                                                            .label(
                                                                t!("share.format_urls")
                                                                    .into_owned(),
                                                            )
                                                            .on_click(cx.listener(
                                                                |view, _, _, cx| {
                                                                    view.text_format =
                                                                        ShareTextFormat::UrlsOnly;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("fmt-key-url")
                                                            .outline()
                                                            .xsmall()
                                                            .selected(
                                                                format
                                                                    == ShareTextFormat::KeyAndUrl,
                                                            )
                                                            .label(
                                                                t!("share.format_key_url")
                                                                    .into_owned(),
                                                            )
                                                            .on_click(cx.listener(
                                                                |view, _, _, cx| {
                                                                    view.text_format =
                                                                        ShareTextFormat::KeyAndUrl;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("share-batch-list")
                                            .max_h(rems(14.))
                                            .overflow_y_scroll()
                                            .p_2()
                                            .rounded(cx.theme().radius)
                                            .border_1()
                                            .border_color(cx.theme().border)
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .children(
                                                        batch.items.iter().take(200).map(|item| {
                                                            match (&item.url, &item.error) {
                                                                (Some(url), _) => {
                                                                    let line = match format {
                                                                        ShareTextFormat::UrlsOnly => {
                                                                            url.clone()
                                                                        }
                                                                        ShareTextFormat::KeyAndUrl => {
                                                                            format!(
                                                                                "{}\t{url}",
                                                                                item.key
                                                                            )
                                                                        }
                                                                    };
                                                                    div()
                                                                        .text_xs()
                                                                        .font_family(
                                                                            cx.theme()
                                                                                .mono_font_family
                                                                                .clone(),
                                                                        )
                                                                        .truncate()
                                                                        .child(line)
                                                                }
                                                                (None, err) => div()
                                                                    .text_xs()
                                                                    .text_color(danger)
                                                                    .whitespace_normal()
                                                                    .child(format!(
                                                                        "{}: {}",
                                                                        item.key,
                                                                        err.as_deref()
                                                                            .unwrap_or("failed")
                                                                    )),
                                                            }
                                                        }),
                                                    )
                                                    .when(batch.items.len() > 200, |this| {
                                                        this.child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(muted)
                                                                .child(
                                                                    t!(
                                                                        "share.more_items",
                                                                        count =
                                                                            batch.items.len() - 200
                                                                    )
                                                                    .into_owned(),
                                                                ),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .flex_wrap()
                                            .child(
                                                Button::new("copy-all-signed")
                                                    .primary()
                                                    .small()
                                                    .label(t!("share.copy_all").into_owned())
                                                    .disabled(!has_any)
                                                    .on_click(cx.listener(|view, _, window, cx| {
                                                        if let BatchState::Ready(batch) =
                                                            &view.batch_state
                                                        {
                                                            let payload = format_presigned_txt(
                                                                &batch.items,
                                                                view.text_format,
                                                            );
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(payload),
                                                            );
                                                            window.push_notification(
                                                                (
                                                                    NotificationType::Success,
                                                                    SharedString::from(
                                                                        t!("share.copied")
                                                                            .into_owned(),
                                                                    ),
                                                                ),
                                                                cx,
                                                            );
                                                        }
                                                    })),
                                            )
                                            .child(
                                                Button::new("export-txt")
                                                    .outline()
                                                    .small()
                                                    .label(t!("share.export_txt").into_owned())
                                                    .disabled(!has_any)
                                                    .on_click(cx.listener(
                                                        |view, _, window, cx| {
                                                            if let BatchState::Ready(batch) =
                                                                &view.batch_state
                                                            {
                                                                let payload = format_presigned_txt(
                                                                    &batch.items,
                                                                    view.text_format,
                                                                );
                                                                view.export_file(
                                                                    "presigned-links.txt",
                                                                    payload,
                                                                    window,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("export-csv")
                                                    .outline()
                                                    .small()
                                                    .label(t!("share.export_csv").into_owned())
                                                    .disabled(batch.items.is_empty())
                                                    .on_click(cx.listener(
                                                        |view, _, window, cx| {
                                                            if let BatchState::Ready(batch) =
                                                                &view.batch_state
                                                            {
                                                                let payload =
                                                                    format_presigned_csv(
                                                                        &batch.items,
                                                                    );
                                                                view.export_file(
                                                                    "presigned-links.csv",
                                                                    payload,
                                                                    window,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .whitespace_normal()
                                            .child(t!("share.csv_safety_note").into_owned()),
                                    )
                                    .into_any_element()
                            }
                        };
                        this.child(batch_body)
                    })
                    .when_some(early_warning, |this, text| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(warning)
                                .whitespace_normal()
                                .child(text),
                        )
                    }),
            )
            .when_some(self.plain.as_ref(), |this, plain| {
                this.child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(t!("share.plain_title").into_owned()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("share.plain_note").into_owned()),
                        )
                        .child(self.render_link("copy-plain", plain, cx)),
                )
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("close-share")
                        .outline()
                        .label(t!("action.close").into_owned())
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}
