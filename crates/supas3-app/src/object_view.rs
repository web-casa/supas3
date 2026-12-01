// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shows one file: text that can be edited when it is an object in a bucket,
//! or an image. Text opens in a tab of a pane; images in a dialog.

use crate::app_state::AppBackend;
use crate::listing::format_size;
use crate::object_actions::{
    brief_error, image_container_is_supported, image_fits, opening, FileRef, ImageKind, MediaKind,
    Opening, Zoom, EXTERNAL_OPEN_LIMIT, GIF_MAX_CUMULATIVE_PIXELS, GIF_MAX_FRAMES,
    SVG_PREVIEW_LIMIT, TEXT_LIMIT,
};
use crate::preview_meta::{self, format_duration, MediaMetadata};
use crate::syntax;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rust_i18n::t;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

/// Long lines are wrapped only in text up to this size. Wrapping is worked
/// out for the whole text at once, and above about a megabyte that holds the
/// window for many seconds; without it, 8 MiB stays quick to edit.
const WRAP_LIMIT: u64 = 256 * 1024;

pub enum ObjectViewEvent {
    /// The object was saved; lists showing it are out of date.
    Saved,
    /// A save did not go through; the edits are still here.
    SaveFailed,
    /// The view in a tab asks to be closed; nothing is lost by it.
    CloseRequested,
}

/// Compares the editor's rope against the last saved text without allocating
/// a full copy of the buffer on every check.
fn rope_equals(rope: &gpui_kit::base::input::Rope, saved: &str) -> bool {
    if rope.len() != saved.len() {
        return false;
    }
    let mut rest = saved.as_bytes();
    for chunk in rope.chunks() {
        let bytes = chunk.as_bytes();
        if !rest.starts_with(bytes) {
            return false;
        }
        rest = &rest[bytes.len()..];
    }
    rest.is_empty()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SvgMode {
    Preview,
    Source,
}

struct SvgPreviewState {
    mode: SvgMode,
    /// Rendered vector preview texture, explicitly dropped when replaced or on release.
    image: Option<Arc<RenderImage>>,
    size: Option<(u32, u32)>,
    note: Option<String>,
    rendering: bool,
    /// Snapshot of the source text that produced `image`, so edits trigger a fresh render
    /// when returning to Preview mode.
    rendered_source: Option<String>,
    generation: u64,
}

enum Body {
    Loading,
    Text {
        input: Entity<EditorState>,
        /// The content as last read or saved; edits are compared with it.
        saved: SharedString,
        /// Cached comparison against `saved`, updated on edits and saves.
        dirty: bool,
        /// True when syntax highlighting was turned off by dual-dimension guardrails.
        highlight_degraded: bool,
        /// What the object must still have for a save to go through.
        etag: Option<String>,
        /// Dual-mode preview/source state for `.svg` files; `None` for plain text.
        svg: Option<SvgPreviewState>,
        _changes: Subscription,
    },
    Image {
        /// Decoded bitmap with EXIF orientation applied; explicitly dropped
        /// when this view closes so its GPU texture does not leak.
        image: Arc<RenderImage>,
        /// Width and height in pixels after orientation.
        size: (u32, u32),
        /// Optional informational note (e.g., GIF fell back to static first frame).
        note: Option<String>,
    },
    /// Lightweight metadata card inspected from bounded 64 KiB head/tail reads.
    Media(MediaMetadata),
    /// Nothing is shown, for a reason that is not an error.
    Note(String),
    Failed(String),
}

pub struct ObjectView {
    file: FileRef,
    name: String,
    known_size: Option<u64>,
    body: Body,
    /// Whether the service itself refuses a save over a changed object.
    guarded: bool,
    saving: bool,
    save_error: Option<String>,
    /// True while downloading a remote file into the preview cache to launch
    /// the OS default application.
    opening_external: bool,
    external_error: Option<String>,
    /// The user asked to close with unsaved edits and has not yet answered.
    confirming_discard: bool,
    /// Shown in a tab rather than a dialog.
    in_tab: bool,
    /// The view itself, for the keyboard when it shows no text.
    focus: FocusHandle,
    zoom: Zoom,
    /// The size of the area an image is shown in, as last laid out.
    viewport: Rc<Cell<(f32, f32)>>,
}

impl EventEmitter<ObjectViewEvent> for ObjectView {}

impl ObjectView {
    pub fn new(
        file: FileRef,
        name: &str,
        size: Option<u64>,
        guarded: bool,
        in_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let body = match opening(name, size) {
            Opening::Unsupported => Body::Note(t!("view.unsupported").into_owned()),
            Opening::TooLarge(limit) => {
                Body::Note(t!("view.too_large", limit = format_size(limit)).into_owned())
            }
            Opening::Text => {
                Self::load_text(file.clone(), false, window, cx);
                Body::Loading
            }
            Opening::Svg => {
                Self::load_text(file.clone(), true, window, cx);
                Body::Loading
            }
            Opening::Image(kind) => {
                Self::load_image(file.clone(), kind, window, cx);
                Body::Loading
            }
            Opening::Media(kind) => {
                Self::load_media(file.clone(), name.to_string(), kind, window, cx);
                Body::Loading
            }
        };
        cx.on_release(|view: &mut Self, cx| match &view.body {
            Body::Image { image, .. } => cx.drop_image(image.clone(), None),
            Body::Text {
                svg:
                    Some(SvgPreviewState {
                        image: Some(image), ..
                    }),
                ..
            } => cx.drop_image(image.clone(), None),
            _ => {}
        })
        .detach();
        Self {
            file,
            name: name.to_string(),
            known_size: size,
            body,
            guarded,
            saving: false,
            save_error: None,
            opening_external: false,
            external_error: None,
            confirming_discard: false,
            in_tab,
            focus: cx.focus_handle(),
            zoom: Zoom::Fit,
            viewport: Rc::new(Cell::new((0.0, 0.0))),
        }
    }

    pub fn file(&self) -> &FileRef {
        &self.file
    }

    /// Puts the keyboard in the text, or on the view itself while there is
    /// none, so moving through the window with Tab never stops here.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        match &self.body {
            Body::Text {
                input,
                svg:
                    None
                    | Some(SvgPreviewState {
                        mode: SvgMode::Source,
                        ..
                    }),
                ..
            } => {
                let handle = input.focus_handle(cx);
                window.focus(&handle, cx);
            }
            _ => window.focus(&self.focus, cx),
        }
    }

    /// Whether the keyboard is anywhere in the view.
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    pub fn is_saving(&self) -> bool {
        self.saving
    }

    fn load_text(file: FileRef, is_svg: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.read_text(file).await;
            let _ = view.update_in(cx, |view, window, cx| {
                let mut should_render_svg = None;
                view.body = match result {
                    Ok(text) => {
                        let saved: SharedString = text.content.into();
                        let desired_lang = syntax::infer_language(&view.name);
                        let (lang, highlight_degraded) =
                            syntax::effective_highlight_language(desired_lang, saved.as_ref());
                        let input = cx.new(|cx| {
                            EditorState::new(window, cx)
                                .language(lang)
                                .folding(!highlight_degraded && lang != "text")
                                .line_number(true)
                                .indent_guides(true)
                                .searchable(true)
                                .soft_wrap(saved.len() as u64 <= WRAP_LIMIT)
                                .default_value(saved.clone())
                        });
                        let svg = if is_svg {
                            if saved.len() as u64 > SVG_PREVIEW_LIMIT {
                                Some(SvgPreviewState {
                                    mode: SvgMode::Source,
                                    image: None,
                                    size: None,
                                    note: Some(
                                        t!(
                                            "view.svg_preview_too_large",
                                            limit = format_size(SVG_PREVIEW_LIMIT)
                                        )
                                        .into_owned(),
                                    ),
                                    rendering: false,
                                    rendered_source: None,
                                    generation: 0,
                                })
                            } else {
                                should_render_svg = Some(saved.to_string());
                                Some(SvgPreviewState {
                                    mode: SvgMode::Preview,
                                    image: None,
                                    size: None,
                                    note: None,
                                    rendering: true,
                                    rendered_source: None,
                                    generation: 1,
                                })
                            }
                        } else {
                            None
                        };
                        // In a tab the text takes the keyboard when it arrives
                        // (unless an SVG opens in Preview mode first).
                        let starts_in_source =
                            !matches!(svg.as_ref().map(|s| s.mode), Some(SvgMode::Preview));
                        if view.in_tab && starts_in_source {
                            let handle = input.focus_handle(cx);
                            window.focus(&handle, cx);
                        } else if view.in_tab {
                            window.focus(&view.focus, cx);
                        }
                        let changes = cx.subscribe_in(
                            &input,
                            window,
                            move |view, input, event: &InputEvent, window, cx| {
                                if matches!(event, InputEvent::Change) {
                                    view.save_error = None;
                                    // Typing on means the question is moot.
                                    view.confirming_discard = false;
                                    if let Body::Text {
                                        saved,
                                        dirty,
                                        highlight_degraded: prev_degraded,
                                        ..
                                    } = &mut view.body
                                    {
                                        let rope_len = {
                                            let state = input.read(cx);
                                            let rope = state.text();
                                            *dirty = !syntax::rope_equals(rope, saved);
                                            let (next_lang, next_degraded) =
                                                syntax::effective_highlight_language_for_rope(
                                                    desired_lang,
                                                    rope,
                                                );
                                            let len = rope.len() as u64;
                                            (len, next_lang, next_degraded)
                                        };
                                        let (len, next_lang, next_degraded) = rope_len;
                                        let prev = *prev_degraded;
                                        *prev_degraded = next_degraded;
                                        input.update(cx, |ed, cx| {
                                            if prev != next_degraded {
                                                ed.set_highlighter(next_lang, cx);
                                                ed.set_folding(
                                                    !next_degraded && next_lang != "text",
                                                    window,
                                                    cx,
                                                );
                                            }
                                            ed.set_soft_wrap(len <= WRAP_LIMIT, window, cx);
                                        });
                                    }
                                    cx.notify();
                                }
                            },
                        );
                        Body::Text {
                            input,
                            saved,
                            dirty: false,
                            highlight_degraded,
                            etag: text.etag,
                            svg,
                            _changes: changes,
                        }
                    }
                    Err(error) => Body::Failed(error),
                };
                if let Some(source) = should_render_svg {
                    view.render_svg_preview(source, 1, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_svg_preview(
        &mut self,
        source: String,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source.len() as u64 > SVG_PREVIEW_LIMIT {
            if let Body::Text { svg: Some(svg), .. } = &mut self.body {
                if let Some(old) = svg.image.take() {
                    cx.drop_image(old, Some(window));
                }
                svg.size = None;
                svg.rendering = false;
                svg.mode = SvgMode::Source;
                svg.note = Some(
                    t!(
                        "view.svg_preview_too_large",
                        limit = format_size(SVG_PREVIEW_LIMIT)
                    )
                    .into_owned(),
                );
            }
            cx.notify();
            return;
        }
        let svg_renderer = cx.svg_renderer();
        let source_for_task = source.clone();
        cx.spawn_in(window, async move |view, cx| {
            let rendered = cx
                .background_executor()
                .spawn(async move {
                    // Pre-validate SVG size, element count, and declared canvas
                    // dimensions BEFORE allocating any raster pixmap.
                    let scale = svg_preview_preflight(&source_for_task)?;
                    let render_image = svg_renderer
                        .render_single_frame(source_for_task.as_bytes(), scale)
                        .ok()?;
                    let frame_size = render_image.size(0);
                    let width = u32::try_from(frame_size.width.0).unwrap_or(0);
                    let height = u32::try_from(frame_size.height.0).unwrap_or(0);
                    if width == 0 || height == 0 || !image_fits(width, height) {
                        return None;
                    }
                    Some((render_image, (width, height)))
                })
                .await;
            let _ = view.update_in(cx, |view, window, cx| {
                let Body::Text { svg: Some(svg), .. } = &mut view.body else {
                    if let Some((img, _)) = rendered {
                        cx.drop_image(img, Some(window));
                    }
                    return;
                };
                if svg.generation != generation {
                    if let Some((img, _)) = rendered {
                        cx.drop_image(img, Some(window));
                    }
                    return;
                }
                svg.rendering = false;
                match rendered {
                    Some((image, size)) => {
                        if let Some(old) = svg.image.replace(image) {
                            cx.drop_image(old, Some(window));
                        }
                        svg.size = Some(size);
                        svg.rendered_source = Some(source);
                        svg.note = None;
                    }
                    None => {
                        if let Some(old) = svg.image.take() {
                            cx.drop_image(old, Some(window));
                        }
                        svg.size = None;
                        svg.rendered_source = None;
                        svg.mode = SvgMode::Source;
                        svg.note = Some(t!("view.svg_preview_failed").into_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_svg_mode(&mut self, mode: SvgMode, window: &mut Window, cx: &mut Context<Self>) {
        let mut trigger_render: Option<(String, u64)> = None;
        let mut focus_input: Option<Entity<EditorState>> = None;
        if let Body::Text {
            input,
            svg: Some(svg),
            ..
        } = &mut self.body
        {
            if svg.mode == mode
                && !(mode == SvgMode::Preview && svg.image.is_none() && !svg.rendering)
            {
                return;
            }
            svg.mode = mode;
            if mode == SvgMode::Preview {
                let current_text = input.read(cx).value().to_string();
                let stale = svg.rendered_source.as_deref() != Some(current_text.as_str())
                    || svg.image.is_none();
                if stale {
                    svg.generation += 1;
                    svg.rendering = true;
                    svg.note = None;
                    trigger_render = Some((current_text, svg.generation));
                }
            } else {
                focus_input = Some(input.clone());
            }
        }
        if let Some((source, gen)) = trigger_render {
            self.render_svg_preview(source, gen, window, cx);
        }
        if let Some(input) = focus_input {
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx);
        } else if mode == SvgMode::Preview {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    fn load_media(
        file: FileRef,
        name: String,
        kind: MediaKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.read_head_tail(file).await;
            let body = match result {
                Ok(slice) => {
                    let meta = cx
                        .background_executor()
                        .spawn(async move { preview_meta::inspect(&name, kind, &slice) })
                        .await;
                    Body::Media(meta)
                }
                Err(error) => Body::Failed(error),
            };
            let _ = view.update_in(cx, |view, window, cx| {
                view.body = body;
                if !view.in_tab {
                    window.focus(&view.focus, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_external(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.opening_external {
            return;
        }
        if matches!(self.file, FileRef::Remote(_))
            && self
                .known_size
                .is_some_and(|size| size > EXTERNAL_OPEN_LIMIT)
        {
            self.external_error = Some(
                t!(
                    "view.external_too_large",
                    limit = format_size(EXTERNAL_OPEN_LIMIT)
                )
                .into_owned(),
            );
            cx.notify();
            return;
        }
        let Some(requests) = AppBackend::requests(cx) else {
            self.external_error = Some(t!("error.backend_stopped").into_owned());
            cx.notify();
            return;
        };
        self.opening_external = true;
        self.external_error = None;
        let file = self.file.clone();
        let name = self.name.clone();
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.prepare_external_open(file, name).await;
            let _ = view.update_in(cx, |view, _, cx| {
                view.opening_external = false;
                match result {
                    Ok(path) => {
                        view.external_error = None;
                        cx.open_with_system(&path);
                    }
                    Err(error) => {
                        view.external_error = Some(
                            t!("view.external_failed", detail = brief_error(&error)).into_owned(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_image(file: FileRef, kind: ImageKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(requests) = AppBackend::requests(cx) else {
            return;
        };
        let svg_renderer = cx.svg_renderer();
        cx.spawn_in(window, async move |view, cx| {
            let result = requests.read_image(file).await;
            let body = match result {
                Ok(bytes) => {
                    // Validate container and header dimensions before full
                    // decoding, then decode off the UI thread so EXIF
                    // orientation is applied and GPU upload sees real pixels.
                    enum Decoded {
                        UnsupportedForm,
                        TooManyPixels,
                        Unreadable,
                        Ready(Arc<RenderImage>, (u32, u32), Option<String>),
                    }
                    let decoded = cx
                        .background_executor()
                        .spawn(async move {
                            if !image_container_is_supported(kind, &bytes) {
                                return Decoded::UnsupportedForm;
                            }
                            if kind == ImageKind::Gif {
                                return match decode_gif_bounded(&bytes) {
                                    Ok(gif) => {
                                        let note = gif.static_fallback.then(|| {
                                            t!(
                                                "view.gif_static_fallback",
                                                frames = GIF_MAX_FRAMES,
                                                pixels = GIF_MAX_CUMULATIVE_PIXELS
                                            )
                                            .into_owned()
                                        });
                                        Decoded::Ready(gif.image, gif.size, note)
                                    }
                                    Err(GifError::TooManyPixels) => Decoded::TooManyPixels,
                                    Err(GifError::Unreadable) => Decoded::Unreadable,
                                };
                            }
                            let dimensions = image::ImageReader::new(std::io::Cursor::new(&bytes))
                                .with_guessed_format()
                                .ok()
                                .and_then(|reader| reader.into_dimensions().ok());
                            let Some((header_width, header_height)) = dimensions else {
                                return Decoded::Unreadable;
                            };
                            if !image_fits(header_width, header_height) {
                                return Decoded::TooManyPixels;
                            }
                            let format = match kind {
                                ImageKind::Png => ImageFormat::Png,
                                ImageKind::Jpeg => ImageFormat::Jpeg,
                                ImageKind::Webp => ImageFormat::Webp,
                                ImageKind::Bmp => ImageFormat::Bmp,
                                ImageKind::Ico => ImageFormat::Ico,
                                ImageKind::Gif => unreachable!("handled above"),
                            };
                            let raw = Image::from_bytes(format, bytes);
                            match raw.to_image_data(svg_renderer) {
                                Ok(render_image) => {
                                    let frame_size = render_image.size(0);
                                    let width = u32::try_from(frame_size.width.0).unwrap_or(0);
                                    let height = u32::try_from(frame_size.height.0).unwrap_or(0);
                                    let size = if width > 0 && height > 0 {
                                        (width, height)
                                    } else {
                                        (header_width, header_height)
                                    };
                                    Decoded::Ready(render_image, size, None)
                                }
                                Err(_) => Decoded::Unreadable,
                            }
                        })
                        .await;
                    match decoded {
                        Decoded::UnsupportedForm => {
                            Body::Note(t!("view.image_form_unsupported").into_owned())
                        }
                        Decoded::TooManyPixels => {
                            Body::Note(t!("view.image_too_many_pixels").into_owned())
                        }
                        Decoded::Unreadable => Body::Note(t!("view.image_unreadable").into_owned()),
                        Decoded::Ready(image, size, note) => Body::Image { image, size, note },
                    }
                }
                Err(error) => Body::Failed(error),
            };
            let _ = view.update_in(cx, |view, window, cx| {
                // Drop any previously held GPU image before replacing `body`.
                if let Body::Image { image, .. } = &view.body {
                    cx.drop_image(image.clone(), Some(window));
                }
                // The zoom keys work once the picture is there.
                if matches!(body, Body::Image { .. }) && !view.in_tab {
                    window.focus(&view.focus, cx);
                }
                view.body = body;
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether the text has edits that were not saved.
    pub fn is_dirty(&self, _cx: &App) -> bool {
        match &self.body {
            Body::Text { dirty, .. } => *dirty,
            _ => false,
        }
    }

    /// Whether the shown text can be saved back: an object whose ETag is
    /// known. Local files are shown read-only.
    pub fn is_editable(&self) -> bool {
        matches!(
            (&self.file, &self.body),
            (FileRef::Remote(_), Body::Text { etag: Some(_), .. })
        )
    }

    /// Saves the edits. Text over the size limit is not saved: it could not
    /// be opened again here.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving || !self.is_dirty(cx) {
            return;
        }
        if let Body::Text { input, .. } = &self.body {
            if input.read(cx).text().len() as u64 > TEXT_LIMIT {
                self.save_error = Some(
                    t!("view.too_large_to_save", limit = format_size(TEXT_LIMIT)).into_owned(),
                );
                cx.emit(ObjectViewEvent::SaveFailed);
                cx.notify();
                return;
            }
        }
        let (FileRef::Remote(object), Body::Text { input, etag, .. }) = (&self.file, &self.body)
        else {
            return;
        };
        let Some(etag) = etag.clone() else {
            return;
        };
        let Some(requests) = AppBackend::requests(cx) else {
            self.save_error = Some(t!("error.backend_stopped").into_owned());
            cx.emit(ObjectViewEvent::SaveFailed);
            cx.notify();
            return;
        };
        let content = input.read(cx).value();
        let object = object.clone();
        self.saving = true;
        self.save_error = None;
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = requests.save_text(object, content.to_string(), etag).await;
            let _ = view.update(cx, |view, cx| {
                view.saving = false;
                match result {
                    Ok(new_etag) => {
                        if let Body::Text {
                            input,
                            saved,
                            dirty,
                            etag,
                            ..
                        } = &mut view.body
                        {
                            // Edits typed while saving stay unsaved.
                            *saved = content;
                            *dirty = !rope_equals(input.read(cx).text(), saved);
                            *etag = new_etag;
                        }
                        cx.emit(ObjectViewEvent::Saved);
                    }
                    Err(error) => {
                        view.save_error = Some(error);
                        cx.emit(ObjectViewEvent::SaveFailed);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether closing now would lose something: unsaved edits, or the answer
    /// of a save that is on its way and cannot be taken back.
    pub fn holds_work(&self, cx: &App) -> bool {
        self.saving || self.is_dirty(cx)
    }

    /// Closes the view, asking first when edits would be lost. A save in
    /// flight finishes first: its outcome has to be shown.
    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if !self.is_dirty(cx) {
            self.dismiss(window, cx);
        } else if !self.confirming_discard {
            // The edits go only by answering the question; asking again,
            // for instance by a second click, changes nothing.
            self.confirming_discard = true;
            cx.notify();
        }
    }

    /// Goes away without asking: the user decided.
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.in_tab {
            cx.emit(ObjectViewEvent::CloseRequested);
        } else {
            window.close_dialog(cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            if let Body::Text { input, .. } = &self.body {
                if input.read(cx).search_session().open {
                    input.update(cx, |ed, cx| ed.close_search(cx));
                    cx.stop_propagation();
                    return;
                }
            }
        }
        if keystroke.key == "s" && keystroke.modifiers.secondary(cx) && self.is_editable() {
            self.save(cx);
            cx.stop_propagation();
            return;
        }
        let active_image_size = match &self.body {
            Body::Image { size, .. } => Some(*size),
            Body::Text {
                svg:
                    Some(SvgPreviewState {
                        mode: SvgMode::Preview,
                        size: Some(size),
                        ..
                    }),
                ..
            } => Some(*size),
            _ => None,
        };
        if let Some(size) = active_image_size {
            if !keystroke.modifiers.secondary(cx) {
                return;
            }
            let fit = self.fit_scale(size);
            let zoom = match keystroke.key.as_str() {
                "=" | "+" if self.zoom.can_zoom_in(fit) => self.zoom.zoomed_in(fit),
                "-" if self.zoom.can_zoom_out(fit) => self.zoom.zoomed_out(fit),
                "=" | "+" | "-" => self.zoom,
                "0" => Zoom::Fit,
                _ => return,
            };
            self.set_zoom(zoom, cx);
            cx.stop_propagation();
        }
    }

    /// The scale that fits an image into the area last laid out for it.
    fn fit_scale(&self, size: (u32, u32)) -> f32 {
        match self.viewport.get() {
            (width, height) if width > 0.0 && height > 0.0 => {
                Zoom::fit_scale(size, (width, height))
            }
            _ => 1.0,
        }
    }

    fn set_zoom(&mut self, zoom: Zoom, cx: &mut Context<Self>) {
        self.zoom = zoom;
        cx.notify();
    }

    fn render_image(
        &self,
        image: &Arc<RenderImage>,
        size: (u32, u32),
        height: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fit = self.fit_scale(size);
        let zoom = self.zoom;
        // Centred in a frame at least as large as the area: when the
        // picture is larger, the frame is its size, and the area scrolls
        // over all of it.
        let picture = match zoom {
            Zoom::Fit => h_flex().size_full().justify_center().child(
                img(ImageSource::Render(image.clone()))
                    .max_w_full()
                    .max_h_full()
                    .object_fit(ObjectFit::ScaleDown),
            ),
            Zoom::Scale(scale) => {
                let (width, height) = (size.0 as f32 * scale, size.1 as f32 * scale);
                let (area_width, area_height) = self.viewport.get();
                h_flex()
                    .flex_shrink_0()
                    .w(px(width.max(area_width)))
                    .h(px(height.max(area_height)))
                    .justify_center()
                    .child(
                        img(ImageSource::Render(image.clone()))
                            .flex_shrink_0()
                            .w(px(width))
                            .h(px(height)),
                    )
            }
        };
        let viewport = self.viewport.clone();
        let view = cx.entity_id();
        let tools = h_flex()
            .gap_1()
            .items_center()
            .child(
                Button::new("zoom-out")
                    .ghost()
                    .small()
                    .icon(IconName::Minus)
                    .tooltip(t!("view.zoom_out").into_owned())
                    .disabled(!zoom.can_zoom_out(fit))
                    .on_click(
                        cx.listener(move |view, _, _, cx| view.set_zoom(zoom.zoomed_out(fit), cx)),
                    ),
            )
            .child(
                div()
                    .w(rems(3.5))
                    .text_center()
                    .text_sm()
                    .child(format!("{}%", zoom.percent(fit))),
            )
            .child(
                Button::new("zoom-in")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .tooltip(t!("view.zoom_in").into_owned())
                    .disabled(!zoom.can_zoom_in(fit))
                    .on_click(
                        cx.listener(move |view, _, _, cx| view.set_zoom(zoom.zoomed_in(fit), cx)),
                    ),
            )
            .child(
                Button::new("zoom-fit")
                    .ghost()
                    .small()
                    .label(t!("view.zoom_fit").into_owned())
                    .selected(zoom == Zoom::Fit)
                    .on_click(cx.listener(|view, _, _, cx| view.set_zoom(Zoom::Fit, cx))),
            )
            .child(
                Button::new("zoom-actual")
                    .ghost()
                    .small()
                    .label(t!("view.zoom_actual").into_owned())
                    .selected(zoom == Zoom::Scale(1.0))
                    .on_click(cx.listener(|view, _, _, cx| view.set_zoom(Zoom::Scale(1.0), cx))),
            )
            .child(
                div()
                    .flex_1()
                    .text_right()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{} × {}", size.0, size.1)),
            );
        v_flex()
            .w_full()
            .gap_2()
            .child(tools)
            .child(
                div()
                    .id("image-area")
                    .relative()
                    // A white picture shows its edges on a tinted ground.
                    .bg(cx.theme().muted)
                    .rounded(cx.theme().radius)
                    .h(height)
                    .w_full()
                    .overflow_scroll()
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                let size =
                                    (f32::from(bounds.size.width), f32::from(bounds.size.height));
                                // The fitted scale shown depends on it: draw
                                // again with the size now known.
                                if viewport.replace(size) != size {
                                    cx.notify(view);
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(picture),
            )
            .into_any_element()
    }

    fn render_media(&self, meta: &MediaMetadata, window: &Window, cx: &App) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let unknown = || t!("view.meta_unknown").into_owned();
        let label_width = rems(8.).to_pixels(window.rem_size());
        let mono_val = |value: String| {
            div()
                .font_family(mono.clone())
                .child(value)
                .into_any_element()
        };

        let mut list = DescriptionList::new()
            .columns(1)
            .label_width(label_width)
            .item(
                t!("view.meta_format").into_owned(),
                meta.format.clone().unwrap_or_else(unknown),
                1,
            )
            .item(
                t!("view.meta_size").into_owned(),
                mono_val(format_size(meta.size)),
                1,
            );
        if let Some(ct) = &meta.content_type {
            list = list.item(
                t!("view.meta_content_type").into_owned(),
                mono_val(ct.clone()),
                1,
            );
        }
        match meta.kind {
            Some(MediaKind::Pdf) => {
                list = list.item(
                    t!("view.meta_pages").into_owned(),
                    mono_val(meta.pages.map(|p| p.to_string()).unwrap_or_else(unknown)),
                    1,
                );
                if let Some(title) = &meta.title {
                    list = list.item(t!("view.meta_title").into_owned(), title.clone(), 1);
                }
                if let Some(author) = &meta.author {
                    list = list.item(t!("view.meta_author").into_owned(), author.clone(), 1);
                }
            }
            Some(MediaKind::Video) => {
                list = list
                    .item(
                        t!("view.meta_duration").into_owned(),
                        mono_val(
                            meta.duration_secs
                                .map(format_duration)
                                .unwrap_or_else(unknown),
                        ),
                        1,
                    )
                    .item(
                        t!("view.meta_dimensions").into_owned(),
                        mono_val(
                            meta.dimensions
                                .map(|(w, h)| format!("{w} × {h}"))
                                .unwrap_or_else(unknown),
                        ),
                        1,
                    );
            }
            Some(MediaKind::Audio) => {
                list = list.item(
                    t!("view.meta_duration").into_owned(),
                    mono_val(
                        meta.duration_secs
                            .map(format_duration)
                            .unwrap_or_else(unknown),
                    ),
                    1,
                );
                let audio_spec = match (meta.sample_rate_hz, meta.channels) {
                    (Some(sr), Some(ch)) => format!("{sr} Hz · {ch} ch"),
                    (Some(sr), None) => format!("{sr} Hz"),
                    (None, Some(ch)) => format!("{ch} ch"),
                    (None, None) => unknown(),
                };
                list = list.item(t!("view.meta_audio").into_owned(), mono_val(audio_spec), 1);
                if let Some(kbps) = meta.bitrate_kbps {
                    list = list.item(
                        t!("view.meta_bitrate").into_owned(),
                        mono_val(format!("{kbps} kbps")),
                        1,
                    );
                }
            }
            None => {}
        }
        let note = if meta.partial_unavailable {
            t!("view.meta_partial_unavailable").into_owned()
        } else {
            t!("view.meta_note").into_owned()
        };
        v_flex()
            .w_full()
            .gap_3()
            .child(list)
            .child(div().text_xs().text_color(muted).child(note))
            .into_any_element()
    }

    fn render_note(&self, text: String, danger: bool, cx: &App) -> AnyElement {
        div()
            .py_6()
            .text_sm()
            .text_color(if danger {
                cx.theme().danger
            } else {
                cx.theme().muted_foreground
            })
            .child(text)
            .into_any_element()
    }
}

impl Render for ObjectView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dirty = self.is_dirty(cx);
        let editable = self.is_editable();
        let height = rems(26.).to_pixels(window.rem_size());
        let muted = cx.theme().muted_foreground;
        let body = match &self.body {
            Body::Loading => self.render_note(t!("view.loading").into_owned(), false, cx),
            Body::Note(text) => self.render_note(text.clone(), false, cx),
            Body::Failed(error) => self.render_note(
                t!("view.failed", detail = brief_error(error)).into_owned(),
                true,
                cx,
            ),
            Body::Image { image, size, note } => v_flex()
                .w_full()
                .gap_2()
                .child(self.render_image(image, *size, height, cx))
                .when_some(note.clone(), |this, note| {
                    this.child(div().text_xs().text_color(muted).child(note))
                })
                .into_any_element(),
            Body::Media(meta) => self.render_media(meta, window, cx),
            Body::Text {
                input,
                highlight_degraded,
                svg: None,
                ..
            } => v_flex()
                .w_full()
                .when(self.in_tab, |this| this.flex_1().min_h_0())
                .gap_1()
                .when(*highlight_degraded, |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("editor.highlight_degraded").into_owned()),
                    )
                })
                .child(
                    Editor::new(input)
                        .font_family(cx.theme().mono_font_family.clone())
                        .when(self.in_tab, |this| this.flex_1().min_h_0())
                        .when(!self.in_tab, |this| this.h(height))
                        .readonly(!editable || self.saving),
                )
                .into_any_element(),
            Body::Text {
                input,
                highlight_degraded,
                svg: Some(svg),
                ..
            } => {
                let mode = svg.mode;
                let note = svg.note.clone();
                let content = match mode {
                    SvgMode::Preview => {
                        if svg.rendering {
                            self.render_note(t!("view.loading").into_owned(), false, cx)
                        } else if let (Some(image), Some(size)) = (&svg.image, svg.size) {
                            self.render_image(image, size, height, cx)
                        } else {
                            self.render_note(t!("view.svg_preview_failed").into_owned(), false, cx)
                        }
                    }
                    SvgMode::Source => Editor::new(input)
                        .font_family(cx.theme().mono_font_family.clone())
                        .when(self.in_tab, |this| this.flex_1().min_h_0())
                        .when(!self.in_tab, |this| this.h(height))
                        .readonly(!editable || self.saving)
                        .into_any_element(),
                };
                v_flex()
                    .w_full()
                    .when(self.in_tab, |this| this.flex_1().min_h_0())
                    .gap_2()
                    .child(
                        h_flex().items_center().justify_between().gap_2().child(
                            TabBar::new("svg-mode")
                                .segmented()
                                .small()
                                .selected_index(if mode == SvgMode::Preview { 0 } else { 1 })
                                .on_click(cx.listener(|view, index: &usize, window, cx| {
                                    let target = if *index == 0 {
                                        SvgMode::Preview
                                    } else {
                                        SvgMode::Source
                                    };
                                    view.set_svg_mode(target, window, cx);
                                }))
                                .child(Tab::new().label(t!("view.svg_preview").into_owned()))
                                .child(Tab::new().label(t!("view.svg_source").into_owned())),
                        ),
                    )
                    .when(mode == SvgMode::Source && *highlight_degraded, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(t!("editor.highlight_degraded").into_owned()),
                        )
                    })
                    .when_some(note, |this, note| {
                        this.child(div().text_xs().text_color(muted).child(note))
                    })
                    .child(content)
                    .into_any_element()
            }
        };
        // What the user should know about saving, in one line under the text.
        let hint = match (&self.file, &self.body) {
            (FileRef::Local(_), Body::Text { .. }) => Some(t!("view.local_read_only")),
            (FileRef::Remote(_), Body::Text { etag: None, .. }) => Some(t!("view.no_etag")),
            (FileRef::Remote(_), Body::Text { .. }) if !self.guarded => {
                Some(t!("view.save_not_guarded"))
            }
            _ => None,
        };
        v_flex()
            .w_full()
            .gap_3()
            .when(self.in_tab, |this| this.size_full().p_3())
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|view, _: &gpui_kit::component::input::Escape, _, cx| {
                    if let Body::Text { input, .. } = &view.body {
                        if input.read(cx).search_session().open {
                            input.update(cx, |ed, cx| ed.close_search(cx));
                            return;
                        }
                    }
                    cx.propagate();
                }),
            )
            .on_action(
                cx.listener(|view, _: &gpui_kit::base::actions::Cancel, _, cx| {
                    if let Body::Text { input, .. } = &view.body {
                        if input.read(cx).search_session().open {
                            input.update(cx, |ed, cx| ed.close_search(cx));
                            return;
                        }
                    }
                    cx.propagate();
                }),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(muted)
                    .truncate()
                    .child(syntax::sanitize_display_label(&self.file.display())),
            )
            .child(body)
            .when_some(hint, |this, hint| {
                this.child(div().text_xs().text_color(muted).child(hint.into_owned()))
            })
            .when_some(self.save_error.clone(), |this, error| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(t!("view.save_failed", detail = brief_error(&error)).into_owned()),
                )
            })
            .when_some(self.external_error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .child(if self.confirming_discard {
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .child(t!("view.discard_question").into_owned()),
                    )
                    .child(
                        Button::new("keep-editing")
                            .outline()
                            .label(t!("view.keep_editing").into_owned())
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.confirming_discard = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("discard-edits")
                            .danger()
                            .label(t!("view.discard").into_owned())
                            .disabled(self.saving)
                            .on_click(cx.listener(|view, _, window, cx| {
                                if !view.saving {
                                    view.dismiss(window, cx);
                                }
                            })),
                    )
            } else {
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_end()
                    .child(
                        Button::new("open-external")
                            .outline()
                            .icon(IconName::ExternalLink)
                            .label(t!("action.open_external").into_owned())
                            .loading(self.opening_external)
                            .disabled(self.opening_external || self.saving)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.open_external(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(muted)
                            .when(dirty, |this| this.child(t!("view.unsaved").into_owned())),
                    )
                    .child(
                        Button::new("close-view")
                            .outline()
                            .label(t!("action.close").into_owned())
                            .disabled(self.saving)
                            .on_click(cx.listener(|view, _, window, cx| view.close(window, cx))),
                    )
                    .when(editable, |this| {
                        this.child(
                            Button::new("save-text")
                                .primary()
                                .label(t!("action.save").into_owned())
                                .loading(self.saving)
                                .disabled(!dirty || self.saving)
                                .on_click(cx.listener(|view, _, _, cx| view.save(cx))),
                        )
                    })
            })
    }
}

/// Maximum XML/SVG tags allowed before skipping raster SVG preview to prevent
/// pathological vector complexity stalls.
const SVG_MAX_TAGS: usize = 20_000;
/// Maximum canvas width or height (logical px) allowed for SVG preview.
const SVG_MAX_AXIS: f64 = 4096.0;
/// Maximum rasterized SVG preview pixels (~64 MiB BGRA cap).
const SVG_MAX_PREVIEW_PIXELS: f64 = 16_000_000.0;

/// Pre-validates SVG source before rasterization and returns the safe scale
/// factor (`2.0` for crisp HiDPI small icons/diagrams, `1.0` for larger
/// canvases), or `None` if the SVG exceeds complexity/dimension budgets.
fn svg_preview_preflight(source: &str) -> Option<f32> {
    if source.len() as u64 > SVG_PREVIEW_LIMIT {
        return None;
    }
    let tag_count = source.bytes().filter(|&b| b == b'<').count();
    if tag_count == 0 || tag_count > SVG_MAX_TAGS {
        return None;
    }
    // Locate the root `<svg ...>` opening tag within the first 16 KiB.
    let prefix = &source[..source.floor_char_boundary(source.len().min(16 * 1024))];
    let lower = prefix.to_ascii_lowercase();
    let svg_start = lower.find("<svg")?;
    let after_svg = &prefix[svg_start..];
    let tag_end = after_svg.find('>')?;
    let open_tag = &after_svg[..tag_end];

    let attr_w = extract_svg_attr(open_tag, "width").and_then(parse_svg_length_px);
    let attr_h = extract_svg_attr(open_tag, "height").and_then(parse_svg_length_px);
    let vb = extract_svg_attr(open_tag, "viewBox").and_then(parse_svg_viewbox);

    let (w, h) = match (attr_w, attr_h, vb) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some((vw, vh))) if vw > 0.0 => (w, w * (vh / vw)),
        (None, Some(h), Some((vw, vh))) if vh > 0.0 => (h * (vw / vh), h),
        (_, _, Some((vw, vh))) => (vw, vh),
        // Default SVG intrinsic viewport when neither width/height nor viewBox is declared.
        _ => (300.0, 150.0),
    };
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    if w > SVG_MAX_AXIS || h > SVG_MAX_AXIS || (w * h) > SVG_MAX_PREVIEW_PIXELS {
        return None;
    }
    if w * 2.0 <= SVG_MAX_AXIS && h * 2.0 <= SVG_MAX_AXIS && (w * h * 4.0) <= SVG_MAX_PREVIEW_PIXELS
    {
        Some(2.0)
    } else {
        Some(1.0)
    }
}

fn extract_svg_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let needle = name.as_bytes();
    let mut i = 0;
    while i + needle.len() < bytes.len() {
        let prev_boundary = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if prev_boundary && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let mut j = i + needle.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                    let quote = bytes[j];
                    let start = j + 1;
                    if let Some(rel_end) = bytes[start..].iter().position(|&b| b == quote) {
                        return Some(&tag[start..start + rel_end]);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_svg_length_px(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.ends_with('%') {
        return None;
    }
    let (num_str, factor) = if let Some(n) = trimmed.strip_suffix("px") {
        (n, 1.0)
    } else if let Some(n) = trimmed.strip_suffix("pt") {
        (n, 96.0 / 72.0)
    } else if let Some(n) = trimmed.strip_suffix("pc") {
        (n, 16.0)
    } else if let Some(n) = trimmed.strip_suffix("in") {
        (n, 96.0)
    } else if let Some(n) = trimmed.strip_suffix("cm") {
        (n, 96.0 / 2.54)
    } else if let Some(n) = trimmed.strip_suffix("mm") {
        (n, 96.0 / 25.4)
    } else {
        (trimmed, 1.0)
    };
    let val: f64 = num_str.trim().parse().ok()?;
    let px = val * factor;
    (px.is_finite() && px > 0.0).then_some(px)
}

fn parse_svg_viewbox(raw: &str) -> Option<(f64, f64)> {
    let parts: Vec<f64> = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .take(5)
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if parts.len() == 4
        && parts[2].is_finite()
        && parts[3].is_finite()
        && parts[2] > 0.0
        && parts[3] > 0.0
    {
        Some((parts[2], parts[3]))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GifError {
    TooManyPixels,
    Unreadable,
}

struct DecodedGif {
    image: Arc<RenderImage>,
    size: (u32, u32),
    static_fallback: bool,
}

/// Decodes a GIF with strict frame-count and cumulative-pixel limits. If an
/// animation exceeds either cap, decoding stops immediately and falls back to a
/// static first-frame [`RenderImage`] with `static_fallback = true`.
fn decode_gif_bounded(bytes: &[u8]) -> Result<DecodedGif, GifError> {
    use image::codecs::gif::GifDecoder;
    use image::{AnimationDecoder as _, ImageDecoder as _};

    let decoder = GifDecoder::new(std::io::Cursor::new(bytes)).map_err(|_| GifError::Unreadable)?;
    let (screen_w, screen_h) = decoder.dimensions();
    if !image_fits(screen_w, screen_h) {
        return Err(GifError::TooManyPixels);
    }
    let mut frames: Vec<image::Frame> = Vec::new();
    let mut cumulative_pixels: u64 = 0;
    let mut static_fallback = false;
    for next in decoder.into_frames() {
        let mut frame = match next {
            Ok(frame) => frame,
            Err(_) if !frames.is_empty() => break,
            Err(_) => return Err(GifError::Unreadable),
        };
        let (fw, fh) = frame.buffer().dimensions();
        if !image_fits(fw, fh) {
            return Err(GifError::TooManyPixels);
        }
        let frame_pixels = u64::from(fw) * u64::from(fh);
        let next_pixels = cumulative_pixels.saturating_add(frame_pixels);
        if !frames.is_empty()
            && (frames.len() >= GIF_MAX_FRAMES || next_pixels > GIF_MAX_CUMULATIVE_PIXELS)
        {
            frames.truncate(1);
            static_fallback = true;
            break;
        }
        cumulative_pixels = next_pixels;
        // GPUI RenderImage expects BGRA pixel order.
        for pixel in frame.buffer_mut().as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        frames.push(frame);
    }
    if frames.is_empty() {
        return Err(GifError::Unreadable);
    }
    let (w, h) = frames[0].buffer().dimensions();
    let size = if w > 0 && h > 0 {
        (w, h)
    } else {
        (screen_w, screen_h)
    };
    Ok(DecodedGif {
        image: Arc::new(RenderImage::new(frames)),
        size,
        static_fallback,
    })
}

#[cfg(test)]
mod tests {
    use super::{decode_gif_bounded, rope_equals};
    use crate::object_actions::GIF_MAX_FRAMES;
    use gpui_kit::base::input::Rope;

    fn encode_test_gif(frame_count: usize, width: u32, height: u32) -> Vec<u8> {
        use image::codecs::gif::GifEncoder;
        use image::{Delay, Frame, Rgba, RgbaImage};
        let mut out = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut out);
            for i in 0..frame_count {
                let mut img = RgbaImage::new(width, height);
                let v = (i % 255) as u8;
                for p in img.pixels_mut() {
                    *p = Rgba([v, 100, 200, 255]);
                }
                encoder
                    .encode_frame(Frame::from_parts(
                        img,
                        0,
                        0,
                        Delay::from_numer_denom_ms(50, 1),
                    ))
                    .unwrap();
            }
        }
        out
    }

    #[test]
    fn gif_decoder_animates_within_cap_and_falls_back_to_first_frame_above_cap() {
        // Normal 3-frame GIF stays animated.
        let small = encode_test_gif(3, 8, 8);
        let decoded = decode_gif_bounded(&small).unwrap();
        assert_eq!(decoded.size, (8, 8));
        assert!(!decoded.static_fallback);
        assert_eq!(decoded.image.frame_count(), 3);

        // Over-limit GIF stops decoding and falls back cleanly to 1 static frame.
        let huge = encode_test_gif(GIF_MAX_FRAMES + 5, 4, 4);
        let decoded2 = decode_gif_bounded(&huge).unwrap();
        assert_eq!(decoded2.size, (4, 4));
        assert!(decoded2.static_fallback);
        assert_eq!(decoded2.image.frame_count(), 1);
    }

    #[test]
    fn rope_equals_checks_content_across_chunks_and_multibyte_text() {
        let large = "第一行数据\n".repeat(4000);
        let rope = Rope::from(large.as_str());
        assert!(rope_equals(&rope, &large));
        let mut altered = large.clone();
        altered.pop();
        altered.push('!');
        assert!(!rope_equals(&rope, &altered));
        assert!(!rope_equals(&rope, &large[..large.len() - 1]));
    }

    #[test]
    fn svg_preflight_rejects_oversized_dimensions_and_tag_bombs_before_raster() {
        use super::svg_preview_preflight;
        use crate::object_actions::{opening, Opening, SVG_PREVIEW_LIMIT, TEXT_LIMIT};

        assert_eq!(opening("icon.svg", Some(1024)), Opening::Svg);
        assert_eq!(
            opening("big.svg", Some(SVG_PREVIEW_LIMIT + 1)),
            Opening::Svg
        );
        assert_eq!(
            opening("huge.svg", Some(TEXT_LIMIT + 1)),
            Opening::TooLarge(TEXT_LIMIT)
        );
        assert_eq!(
            svg_preview_preflight(r#"<svg width="200" height="100"></svg>"#),
            Some(2.0)
        );
        assert_eq!(
            svg_preview_preflight(r#"<svg width="3000" height="3000"></svg>"#),
            Some(1.0)
        );
        assert_eq!(
            svg_preview_preflight(r#"<svg width="8192" height="8192"></svg>"#),
            None
        );
        assert_eq!(
            svg_preview_preflight(r#"<svg viewBox="0 0 10000 10000"></svg>"#),
            None
        );
        let mut bomb = String::from(r#"<svg width="100" height="100">"#);
        for _ in 0..20_005 {
            bomb.push_str("<g/>");
        }
        bomb.push_str("</svg>");
        assert_eq!(svg_preview_preflight(&bomb), None);
    }
}
