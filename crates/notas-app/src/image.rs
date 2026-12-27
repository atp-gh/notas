//! Image paste, import, and Markdown insertion workflows.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result as AnyResult, anyhow};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AppContext as _, ClipboardEntry, ClipboardItem, Context, Entity, Image, ImageFormat,
    IntoElement as _, ParentElement as _, Styled as _, Window, div, prelude::FluentBuilder as _,
    px,
};
use notas_core::vault;
use url::Url;

use crate::app::NotasApp;
use crate::i18n::t;

#[derive(Clone, Debug)]
pub(crate) enum ImageDraft {
    Source(String),
    Clipboard(Arc<Image>),
}

pub(crate) struct ImageDialogState {
    pub(crate) source: ImageDraft,
    pub(crate) source_input: Option<Entity<InputState>>,
    pub(crate) alt_input: Entity<InputState>,
    pub(crate) error: Option<String>,
    pub(crate) submitting: bool,
}

struct ImageImportOperation {
    id: DialogId,
    generation: u64,
    note_rel: String,
    alt: String,
}

fn has_supported_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            [
                "png", "jpg", "jpeg", "webp", "gif", "svg", "bmp", "tif", "tiff", "ico", "pnm",
                "pbm", "pgm", "ppm",
            ]
            .contains(&extension.to_ascii_lowercase().as_str())
        })
}

fn remote_image_url(text: &str) -> Option<String> {
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }
    let url = Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    Some(url.into())
}

fn local_image_path(text: &str) -> Option<PathBuf> {
    let path = if text.starts_with("file://") {
        Url::parse(text).ok()?.to_file_path().ok()?
    } else {
        PathBuf::from(text)
    };
    has_supported_image_extension(&path).then_some(path)
}

fn path_draft(path: PathBuf) -> Option<ImageDraft> {
    if !has_supported_image_extension(&path) {
        return None;
    }
    Some(ImageDraft::Source(path.to_str()?.to_string()))
}

fn drafts_from_uri_list(text: &str) -> Vec<ImageDraft> {
    let mut drafts = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        if !line.starts_with("file://") {
            return Vec::new();
        }
        let Some(draft) = local_image_path(line).and_then(path_draft) else {
            return Vec::new();
        };
        drafts.push(draft);
    }
    drafts
}

fn drafts_from_clipboard(item: &ClipboardItem) -> Vec<ImageDraft> {
    let images = item
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ClipboardEntry::Image(image) => Some(ImageDraft::Clipboard(Arc::new(image.clone()))),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !images.is_empty() {
        return images;
    }

    let paths = item
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            ClipboardEntry::ExternalPaths(paths) => Some(paths.paths()),
            _ => None,
        })
        .flatten()
        .filter_map(|path| path_draft(path.clone()))
        .collect::<Vec<_>>();
    if !paths.is_empty() {
        return paths;
    }

    item.entries()
        .iter()
        .filter_map(|entry| match entry {
            ClipboardEntry::String(text) if text.metadata.as_deref() == Some("text/uri-list") => {
                Some(drafts_from_uri_list(&text.text))
            }
            _ => None,
        })
        .next()
        .unwrap_or_default()
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn native_file_drafts() -> Vec<ImageDraft> {
    use clipboard_rs::{Clipboard as _, ClipboardContext, ContentFormat};

    let Ok(context) = ClipboardContext::new() else {
        return Vec::new();
    };
    if !context.has(ContentFormat::Files) {
        return Vec::new();
    }
    context
        .get_files()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|path| local_image_path(&path).and_then(path_draft))
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn native_file_drafts() -> Vec<ImageDraft> {
    Vec::new()
}

fn source_alt(source: &str) -> Option<String> {
    let file_name = if let Ok(url) = Url::parse(source)
        && matches!(url.scheme(), "http" | "https")
    {
        url.path_segments()?.next_back()?.to_string()
    } else {
        Path::new(source).file_name()?.to_str()?.to_string()
    };
    Path::new(&file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
}

fn draft_alt(draft: &ImageDraft) -> String {
    match draft {
        ImageDraft::Source(source) => source_alt(source),
        ImageDraft::Clipboard(_) => None,
    }
    .unwrap_or_else(|| t("image.default_alt").to_string())
}

fn sanitized_asset_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("image");
    let mut sanitized = String::new();
    for character in stem.chars().take(80) {
        if character.is_alphanumeric() || matches!(character, '-' | '_') {
            sanitized.push(character);
        } else if !sanitized.ends_with('-') {
            sanitized.push('-');
        }
    }
    let sanitized = sanitized.trim_matches(['-', '_']);
    let sanitized = if sanitized.is_empty() {
        "image"
    } else {
        sanitized
    };
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    format!("{sanitized}.{extension}")
}

fn relative_markdown_path(note_rel: &str, asset_rel: &str) -> String {
    let note_dir = note_rel
        .rsplit_once('/')
        .map(|(directory, _)| directory)
        .unwrap_or("");
    let note_parts = note_dir
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let asset_parts = asset_rel.split('/').collect::<Vec<_>>();
    let common = note_parts
        .iter()
        .zip(&asset_parts)
        .take_while(|(note, asset)| note == asset)
        .count();
    let mut parts = vec![".."; note_parts.len() - common];
    parts.extend_from_slice(&asset_parts[common..]);
    parts.join("/")
}

fn markdown_image(alt: &str, destination: &str) -> String {
    let alt = alt
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace(['\r', '\n'], " ");
    let destination = destination.replace('<', "%3C").replace('>', "%3E");
    format!("![{alt}](<{destination}>)")
}

fn clipboard_png_bytes(image: &Image) -> AnyResult<Cow<'_, [u8]>> {
    if image.format == ImageFormat::Png {
        return Ok(Cow::Borrowed(image.bytes()));
    }
    let format = match image.format {
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Webp => image::ImageFormat::WebP,
        ImageFormat::Gif => image::ImageFormat::Gif,
        ImageFormat::Bmp => image::ImageFormat::Bmp,
        ImageFormat::Tiff => image::ImageFormat::Tiff,
        ImageFormat::Ico => image::ImageFormat::Ico,
        ImageFormat::Pnm => image::ImageFormat::Pnm,
        ImageFormat::Svg => return Err(anyhow!("SVG clipboard conversion is unsupported")),
        ImageFormat::Png => unreachable!("PNG returned above"),
    };
    let decoded = image::ImageReader::with_format(Cursor::new(image.bytes()), format)
        .decode()
        .context("failed to decode clipboard image")?;
    let mut bytes = Vec::new();
    decoded
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .context("failed to encode clipboard image as PNG")?;
    Ok(Cow::Owned(bytes))
}

impl NotasApp {
    pub(crate) fn handle_editor_paste(
        &mut self,
        item: Option<&ClipboardItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let drafts = item
            .map(drafts_from_clipboard)
            .unwrap_or_else(native_file_drafts);
        if drafts.is_empty() {
            return false;
        }
        self.pending_image_drafts = VecDeque::from(drafts);
        self.open_next_image_dialog(window, cx);
        true
    }

    pub(crate) fn open_image_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_image_drafts.clear();
        self.open_image_dialog_for_draft(ImageDraft::Source(String::new()), true, window, cx);
    }

    fn open_next_image_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.pending_image_drafts.pop_front() else {
            return;
        };
        self.open_image_dialog_for_draft(draft, false, window, cx);
    }

    fn open_image_dialog_for_draft(
        &mut self,
        draft: ImageDraft,
        source_editable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.current.is_none() || self.vault.is_none() || self.image_dialog_id.is_some() {
            return;
        }
        let default_alt = if source_editable {
            String::new()
        } else {
            draft_alt(&draft)
        };
        let source_input = match &draft {
            ImageDraft::Source(source) => Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t("image.source_placeholder"))
                    .default_value(source.clone())
            })),
            ImageDraft::Clipboard(_) => None,
        };
        let alt_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t("image.alt_placeholder"))
                .default_value(default_alt)
        });
        self.image_dialog = Some(ImageDialogState {
            source: draft,
            source_input: source_input.clone(),
            alt_input: alt_input.clone(),
            error: None,
            submitting: false,
        });

        let app = cx.entity().downgrade();
        let app_state = cx.entity().clone();
        let dialog_slot = Rc::new(Cell::new(None::<DialogId>));
        let close_slot = dialog_slot.clone();
        let initial_focus = Cell::new(true);
        let id = window.open_dialog(cx, move |dialog, window, cx| {
            let Some(form) = app_state.read(cx).image_dialog.as_ref() else {
                return dialog;
            };
            let submitting = form.submitting;
            let error = form.error.clone();
            let clipboard_source = matches!(form.source, ImageDraft::Clipboard(_));
            let focus_input = if source_editable {
                source_input.clone().unwrap_or_else(|| alt_input.clone())
            } else {
                alt_input.clone()
            };
            if initial_focus.replace(false) {
                focus_input.update(cx, |state, cx| state.focus(window, cx));
            }

            let ok_app = app.clone();
            let confirm_app = app.clone();
            let browse_app = app.clone();
            let cancel_app = app.clone();
            let on_close_app = app.clone();
            let on_close_slot = close_slot.clone();
            let source_field = if let Some(input) = source_input.as_ref() {
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(input)
                                .id("image-source-input")
                                .readonly(!source_editable)
                                .disabled(submitting),
                        ),
                    )
                    .when(source_editable, |this| {
                        this.child(
                            Button::new("image-source-browse")
                                .label(t("image.browse"))
                                .outline()
                                .disabled(submitting)
                                .on_click(move |_, window, cx| {
                                    let _ = browse_app.update(cx, |app, cx| {
                                        app.browse_image_source(window, cx);
                                    });
                                }),
                        )
                    })
                    .into_any_element()
            } else {
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t("image.clipboard_source"))
                    .into_any_element()
            };

            dialog
                .title(t("image.insert_title"))
                .w(px(480.))
                .keyboard(!submitting)
                .overlay_closable(!submitting)
                .close_button(!submitting)
                .on_ok(move |_, window, cx| {
                    let _ = ok_app.update(cx, |app, cx| {
                        app.confirm_image_insert(window, cx);
                    });
                    false
                })
                .child(
                    v_flex()
                        .gap_3()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_sm().child(t("image.source_label")))
                                .child(source_field),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_sm().child(t("image.alt_label")))
                                .child(
                                    Input::new(&alt_input)
                                        .id("image-alt-input")
                                        .disabled(submitting),
                                ),
                        )
                        .when_some(error, |this, error| {
                            this.child(div().text_sm().text_color(cx.theme().danger).child(error))
                        })
                        .when(clipboard_source, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t("image.clipboard_note")),
                            )
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            Button::new("image-insert-cancel")
                                .label(t("common.cancel"))
                                .outline()
                                .disabled(submitting)
                                .on_click(move |_, window, cx| {
                                    let _ = cancel_app.update(cx, |app, cx| {
                                        app.close_image_dialog(window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("image-insert-confirm")
                                .label(t(if submitting {
                                    "image.importing"
                                } else {
                                    "image.insert"
                                }))
                                .primary()
                                .loading(submitting)
                                .disabled(submitting)
                                .on_click(move |_, window, cx| {
                                    let _ = confirm_app.update(cx, |app, cx| {
                                        app.confirm_image_insert(window, cx);
                                    });
                                }),
                        ),
                )
                .on_close(move |_, _, cx| {
                    if let Some(id) = on_close_slot.get() {
                        let _ = on_close_app.update(cx, |app, _| {
                            if app.image_dialog_id == Some(id) {
                                app.image_dialog_id = None;
                                app.image_dialog = None;
                                app.pending_image_drafts.clear();
                            }
                        });
                    }
                })
        });
        dialog_slot.set(Some(id));
        self.image_dialog_id = Some(id);
        cx.notify();
    }

    fn browse_image_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.image_dialog_id else {
            return;
        };
        let Some(form) = self.image_dialog.as_ref() else {
            return;
        };
        let Some(source_input) = form.source_input.clone() else {
            return;
        };
        let alt_input = form.alt_input.clone();
        let receiver = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("image.browse_prompt")),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.first()
            {
                let _ = this.update_in(cx, |app, window, cx| {
                    if app.image_dialog_id != Some(id) {
                        return;
                    }
                    let source = path.display().to_string();
                    source_input.update(cx, |state, cx| {
                        state.set_value(source.clone(), window, cx);
                    });
                    if alt_input.read(cx).value().trim().is_empty() {
                        let alt = source_alt(&source)
                            .unwrap_or_else(|| t("image.default_alt").to_string());
                        alt_input.update(cx, |state, cx| state.set_value(alt, window, cx));
                    }
                });
            }
        })
        .detach();
    }

    fn close_image_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.image_dialog = None;
        self.pending_image_drafts.clear();
        if let Some(id) = self.image_dialog_id.take() {
            window.close_dialog_by_id(id, cx);
        }
        cx.notify();
    }

    fn set_image_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        if let Some(form) = self.image_dialog.as_mut() {
            form.error = Some(message.into());
            form.submitting = false;
        }
        cx.notify();
    }

    fn confirm_image_insert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.image_dialog_id else {
            return;
        };
        let Some(form) = self.image_dialog.as_ref() else {
            return;
        };
        if form.submitting {
            return;
        }
        let source = form.source.clone();
        let source_text = form
            .source_input
            .as_ref()
            .map(|input| input.read(cx).value().trim().to_string());
        let mut alt = form.alt_input.read(cx).value().trim().to_string();
        if alt.is_empty() {
            alt = source_text
                .as_deref()
                .and_then(source_alt)
                .unwrap_or_else(|| t("image.default_alt").to_string());
        }

        if let ImageDraft::Clipboard(image) = source {
            if image.format == ImageFormat::Svg {
                self.set_image_error(t("image.error_clipboard_svg").to_string(), cx);
                return;
            }
            let Some((root, note_rel, generation)) = self.image_import_context() else {
                return;
            };
            let operation = ImageImportOperation {
                id,
                generation,
                note_rel,
                alt,
            };
            if let Some(form) = self.image_dialog.as_mut() {
                form.submitting = true;
                form.error = None;
            }
            cx.notify();
            cx.spawn_in(window, async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let bytes = clipboard_png_bytes(&image)?;
                        vault::import_asset_bytes(&root, "pasted-image.png", &bytes)
                            .map_err(anyhow::Error::from)
                    })
                    .await;
                let _ = this.update_in(cx, |app, window, cx| {
                    app.complete_image_import(operation, result, window, cx);
                });
            })
            .detach();
            return;
        }

        let Some(source_text) = source_text.filter(|source| !source.is_empty()) else {
            self.set_image_error(t("image.error_source_required").to_string(), cx);
            return;
        };
        if let Some(url) = remote_image_url(&source_text) {
            let markdown = markdown_image(&alt, &url);
            self.finish_image_insert(id, markdown, window, cx);
            return;
        }
        let Some(source_path) = local_image_path(&source_text) else {
            self.set_image_error(t("image.error_unsupported").to_string(), cx);
            return;
        };
        let Some((root, note_rel, generation)) = self.image_import_context() else {
            return;
        };
        let source_path = if source_path.is_absolute() {
            source_path
        } else {
            let note_dir = Path::new(&note_rel)
                .parent()
                .unwrap_or_else(|| Path::new(""));
            root.join(note_dir).join(source_path)
        };
        let preferred_name = sanitized_asset_name(&source_path);
        let operation = ImageImportOperation {
            id,
            generation,
            note_rel,
            alt,
        };
        if let Some(form) = self.image_dialog.as_mut() {
            form.submitting = true;
            form.error = None;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    vault::import_asset_file(&root, &source_path, Some(&preferred_name))
                        .map_err(anyhow::Error::from)
                })
                .await;
            let _ = this.update_in(cx, |app, window, cx| {
                app.complete_image_import(operation, result, window, cx);
            });
        })
        .detach();
    }

    fn image_import_context(&self) -> Option<(PathBuf, String, u64)> {
        Some((
            self.vault.as_ref()?.root.clone(),
            self.current.as_ref()?.rel_path.clone(),
            self.vault_generation,
        ))
    }

    fn complete_image_import(
        &mut self,
        operation: ImageImportOperation,
        result: AnyResult<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ImageImportOperation {
            id,
            generation,
            note_rel,
            alt,
        } = operation;
        if self.image_dialog_id != Some(id) {
            return;
        }
        if self.vault_generation != generation
            || self
                .current
                .as_ref()
                .is_none_or(|note| note.rel_path != note_rel)
        {
            self.set_image_error(t("image.error_stale").to_string(), cx);
            return;
        }
        match result {
            Ok(asset_rel) => {
                let destination = relative_markdown_path(&note_rel, &asset_rel);
                self.finish_image_insert(id, markdown_image(&alt, &destination), window, cx);
            }
            Err(error) => {
                self.set_image_error(format!("{} {error:#}", t("error.import_image")), cx);
            }
        }
    }

    fn finish_image_insert(
        &mut self,
        id: DialogId,
        markdown: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.image_dialog_id != Some(id) {
            return;
        }
        let Some(editor) = self.current.as_ref().map(|note| note.editor.clone()) else {
            return;
        };
        editor.update(cx, |state, cx| state.replace(markdown, window, cx));
        self.image_dialog = None;
        self.image_dialog_id = None;
        window.close_dialog_by_id(id, cx);
        if self.pending_image_drafts.is_empty() {
            editor.update(cx, |state, cx| state.focus(window, cx));
        } else {
            self.open_next_image_dialog(window, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::ClipboardString;
    use image::{ImageBuffer, Rgb};

    /// `path` given as an absolute Unix path, moved onto a drive for Windows.
    fn platform_path(path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{path}"))
        } else {
            PathBuf::from(path)
        }
    }

    fn file_url(path: &str) -> String {
        Url::from_file_path(platform_path(path))
            .unwrap()
            .to_string()
    }

    #[test]
    fn manual_source_parsing_accepts_urls_and_image_paths() {
        assert_eq!(
            remote_image_url("https://example.com/image.PNG?size=large").as_deref(),
            Some("https://example.com/image.PNG?size=large")
        );
        assert_eq!(
            remote_image_url("https://example.com/image/123").as_deref(),
            Some("https://example.com/image/123")
        );
        assert_eq!(
            local_image_path(&file_url("/tmp/my image.jpg")),
            Some(platform_path("/tmp/my image.jpg"))
        );
        assert_eq!(
            local_image_path("../_assets/diagram.svg"),
            Some(PathBuf::from("../_assets/diagram.svg"))
        );
    }

    #[test]
    fn only_image_data_and_structured_file_clipboards_create_drafts() {
        let image = Image::from_bytes(ImageFormat::Png, b"png".to_vec());
        let item = ClipboardItem::new_image(&image);
        assert!(matches!(
            drafts_from_clipboard(&item).as_slice(),
            [ImageDraft::Clipboard(_)]
        ));

        let item = ClipboardItem::new_string_with_metadata(
            format!("{}\n{}\n", file_url("/tmp/a.png"), file_url("/tmp/b.jpg")),
            "text/uri-list".into(),
        );
        assert_eq!(drafts_from_clipboard(&item).len(), 2);
        for text in [
            "hello",
            "https://example.com/image.png",
            "/tmp/image.png",
            "file:///tmp/image.png",
        ] {
            let plain = ClipboardItem {
                entries: vec![ClipboardEntry::String(ClipboardString::new(text.into()))],
            };
            assert!(drafts_from_clipboard(&plain).is_empty());
        }
    }

    #[test]
    fn markdown_paths_and_escaping_are_stable() {
        assert_eq!(
            relative_markdown_path("notes/topic/note.md", "_assets/diagram.png"),
            "../../_assets/diagram.png"
        );
        assert_eq!(
            relative_markdown_path("notes/note.md", "notes/diagram.png"),
            "diagram.png"
        );
        assert_eq!(
            sanitized_asset_name(Path::new("my diagram (final).PNG")),
            "my-diagram-final.png"
        );
        assert_eq!(
            markdown_image("a [diagram] \\ test", "../_assets/a b.png"),
            "![a \\[diagram\\] \\\\ test](<../_assets/a b.png>)"
        );
    }

    #[test]
    fn clipboard_jpeg_is_converted_to_png() {
        let mut jpeg = Vec::new();
        ImageBuffer::from_pixel(1, 1, Rgb([10u8, 20, 30]))
            .write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        let image = Image::from_bytes(ImageFormat::Jpeg, jpeg);
        let png = clipboard_png_bytes(&image).unwrap();
        assert_eq!(png.as_ref().get(..8), Some(b"\x89PNG\r\n\x1a\n".as_slice()));
        assert_eq!(image::guess_format(&png).unwrap(), image::ImageFormat::Png);
    }
}
