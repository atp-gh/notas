//! Rendering for NotasApp: onboarding, sidebar, toolbar, editor/preview panes, search overlay,
//! settings trigger, and status bar.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::command::{Command, CommandItem};
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::input::{Editor, Input, Paste};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::text::{FrontmatterPlugin, MarkdownExtensions, TextView, TextViewStyle};
use gpui_kit::component::tree::tree;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Entity, FontWeight, HighlightStyle, ImageSource, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Render, SharedString, SharedUri,
    StatefulInteractiveElement as _, StyleRefinement, Styled as _, StyledText, Window, div, px,
    rems,
};

use crate::actions;
use crate::app::{NotasApp, OpenNote, SCROLL_SUPPRESS_MS, ScrollSyncState, push_notice};
use crate::i18n::{search_error, search_line, t};
use crate::markdown::MarkdownFormat;
use crate::mermaid::MermaidPlugin;
use crate::mermaid_engine::Appearance;
use crate::model::{
    DEFAULT_ZOOM_PERCENT, SaveState, SyncReportSection, SyncStatus, ViewMode, ZOOM_STEP_PERCENT,
};
use crate::search::{MarkedText, SearchRow, SearchScope};
use crate::settings::SettingsPage;
use notas_core::sync::{DeletionDirection, DeletionResolution, SyncReport};

struct MarkdownTool {
    id: &'static str,
    icon: IconName,
    tooltip_key: &'static str,
    format: MarkdownFormat,
}

const MARKDOWN_TOOLS: &[MarkdownTool] = &[
    MarkdownTool {
        id: "markdown-bold",
        icon: IconName::Bold,
        tooltip_key: "markdown.bold",
        format: MarkdownFormat::Bold,
    },
    MarkdownTool {
        id: "markdown-italic",
        icon: IconName::Italic,
        tooltip_key: "markdown.italic",
        format: MarkdownFormat::Italic,
    },
    MarkdownTool {
        id: "markdown-strikethrough",
        icon: IconName::Strikethrough,
        tooltip_key: "markdown.strikethrough",
        format: MarkdownFormat::Strikethrough,
    },
    MarkdownTool {
        id: "markdown-inline-code",
        icon: IconName::Code,
        tooltip_key: "markdown.inline_code",
        format: MarkdownFormat::InlineCode,
    },
    MarkdownTool {
        id: "markdown-code-block",
        icon: IconName::SquareCode,
        tooltip_key: "markdown.code_block",
        format: MarkdownFormat::CodeBlock,
    },
    MarkdownTool {
        id: "markdown-link",
        icon: IconName::Link,
        tooltip_key: "markdown.link",
        format: MarkdownFormat::Link,
    },
    MarkdownTool {
        id: "markdown-heading-1",
        icon: IconName::Heading1,
        tooltip_key: "markdown.heading_1",
        format: MarkdownFormat::Heading1,
    },
    MarkdownTool {
        id: "markdown-heading-2",
        icon: IconName::Heading2,
        tooltip_key: "markdown.heading_2",
        format: MarkdownFormat::Heading2,
    },
    MarkdownTool {
        id: "markdown-heading-3",
        icon: IconName::Heading3,
        tooltip_key: "markdown.heading_3",
        format: MarkdownFormat::Heading3,
    },
    MarkdownTool {
        id: "markdown-quote",
        icon: IconName::TextQuote,
        tooltip_key: "markdown.quote",
        format: MarkdownFormat::Quote,
    },
    MarkdownTool {
        id: "markdown-bullet-list",
        icon: IconName::List,
        tooltip_key: "markdown.bullet_list",
        format: MarkdownFormat::BulletList,
    },
    MarkdownTool {
        id: "markdown-ordered-list",
        icon: IconName::ListOrdered,
        tooltip_key: "markdown.ordered_list",
        format: MarkdownFormat::OrderedList,
    },
    MarkdownTool {
        id: "markdown-task-list",
        icon: IconName::ListTodo,
        tooltip_key: "markdown.task_list",
        format: MarkdownFormat::TaskList,
    },
];

/// Resolve a Markdown image URI to a loadable image source. Relative paths are resolved against
/// the current note's directory and must stay inside the vault.
fn resolve_image_source(uri: &SharedUri, vault_root: &Path, note_dir: &Path) -> ImageSource {
    let text: &str = uri.as_ref();
    if text.starts_with("http://") || text.starts_with("https://") || text.starts_with("data:") {
        return ImageSource::from(uri.clone());
    }
    let path_text = text.trim_start_matches("file://").replace("%20", " ");
    if path_text.is_empty() {
        return ImageSource::from(uri.clone());
    }
    let candidate = Path::new(&path_text);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        note_dir.join(candidate)
    };
    if let (Ok(canonical), Ok(canonical_root)) = (
        std::fs::canonicalize(&resolved),
        std::fs::canonicalize(vault_root),
    ) && canonical.starts_with(&canonical_root)
    {
        return ImageSource::from(canonical);
    }
    ImageSource::from(uri.clone())
}

#[cfg(not(windows))]
fn reveal_in_file_manager(path: &Path) {
    let target = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf())
    };
    let _ = std::process::Command::new("xdg-open").arg(target).spawn();
}

/// Open File Explorer with `path` selected. Explorer rejects the verbatim `\\?\` prefix that
/// canonicalization produces, so the path is simplified first.
#[cfg(windows)]
fn reveal_in_file_manager(path: &Path) {
    let target = dunce::simplified(path);
    let _ = std::process::Command::new("explorer.exe")
        .arg("/select,")
        .arg(target)
        .spawn();
}

fn marked_text(text: &MarkedText, cx: &gpui_kit::App) -> StyledText {
    let color = cx.theme().list_highlight_foreground;
    StyledText::new(text.text.clone()).with_highlights(text.ranges.iter().cloned().map(|range| {
        (
            range,
            HighlightStyle {
                color: Some(color),
                ..Default::default()
            },
        )
    }))
}

fn search_row_label(row: &SearchRow) -> SharedString {
    let mut label = row.title.text.clone();
    label.push_str(" — ");
    if row.folder.is_empty() {
        label.push_str(&t("search.root_folder"));
    } else {
        label.push_str(&row.folder.text);
    }
    if let Some(line) = row.line {
        label.push_str(" — ");
        label.push_str(&search_line(line));
    }
    if !row.snippet.is_empty() {
        label.push_str(" — ");
        label.push_str(&row.snippet.text);
    }
    SharedString::from(label)
}

fn render_search_row(row: &SearchRow, cx: &mut gpui_kit::App) -> AnyElement {
    let icon = if row.content {
        IconName::Search
    } else {
        IconName::FileText
    };
    let mut details = v_flex().flex_1().min_w_0().gap_1().child(
        div()
            .min_w_0()
            .truncate()
            .child(marked_text(&row.title, cx)),
    );
    let mut meta = h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap_1()
        .text_xs()
        .text_color(cx.theme().muted_foreground);
    if row.folder.is_empty() {
        meta = meta.child(div().flex_none().child(t("search.root_folder")));
    } else {
        meta = meta.child(
            div()
                .min_w_0()
                .truncate()
                .child(marked_text(&row.folder, cx)),
        );
    }
    if let Some(line) = row.line {
        meta = meta
            .child(div().flex_none().child("·"))
            .child(div().flex_none().child(search_line(line)));
    }
    details = details.child(meta);
    if !row.snippet.is_empty() {
        details = details.child(
            div()
                .min_w_0()
                .line_clamp(2)
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(marked_text(&row.snippet, cx)),
        );
    }
    h_flex()
        .w_full()
        .flex_1()
        .min_w_0()
        .items_start()
        .gap_2()
        .child(
            Icon::new(icon)
                .size_4()
                .flex_none()
                .mt(px(1.))
                .text_color(cx.theme().muted_foreground),
        )
        .child(details)
        .into_any_element()
}

impl NotasApp {
    pub(crate) fn set_mode(&mut self, mode: ViewMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.sync_preview_zoom();
        if mode != ViewMode::Source {
            let revision = self.current.as_ref().and_then(|note| {
                (note.preview_applied_revision != Some(note.preview_revision))
                    .then_some(note.preview_revision)
            });
            if let Some(revision) = revision {
                self.apply_preview_update(revision, cx);
            }
        }
        self.scroll_sync = ScrollSyncState {
            suppress_until: Some(
                std::time::Instant::now() + std::time::Duration::from_millis(SCROLL_SUPPRESS_MS),
            ),
            ..Default::default()
        };
        match mode {
            ViewMode::Preview => {
                // The editor pane is unmounted in preview mode; keep global shortcuts on the root.
                self.focus_handle.focus(window, cx);
            }
            _ => {
                if let Some(note) = self.current.as_ref() {
                    let editor = note.editor.clone();
                    editor.update(cx, |state, cx| state.focus(window, cx));
                }
            }
        }
        self.persist_ui_state();
        cx.notify();
    }

    pub(crate) fn onboarding_browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t("onboarding.vault_chooser")),
        });
        let input = self.onboarding_vault_input.clone();
        cx.spawn_in(window, async move |_this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.first()
            {
                let value = path.display().to_string();
                let _ = input.update_in(cx, |state, window, cx| {
                    state.set_value(value, window, cx);
                });
            }
        })
        .detach();
    }

    pub(crate) fn open_vault_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self
            .onboarding_vault_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if value.is_empty() {
            self.onboarding_error = Some(t("onboarding.vault_required").to_string());
            cx.notify();
            return;
        }
        let path = PathBuf::from(value);
        match self.open_vault(path, window, cx) {
            Ok(()) => {
                self.onboarding_error = None;
            }
            Err(error) => {
                self.onboarding_error = Some(format!("{} {}", t("error.vault_open"), error));
            }
        }
        cx.notify();
    }

    fn on_set_source_mode(
        &mut self,
        _: &actions::SetSourceMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_mode(ViewMode::Source, window, cx);
    }

    fn on_set_split_mode(
        &mut self,
        _: &actions::SetSplitMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_mode(ViewMode::Split, window, cx);
    }

    fn on_set_preview_mode(
        &mut self,
        _: &actions::SetPreviewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_mode(ViewMode::Preview, window, cx);
    }

    fn on_save_note(&mut self, _: &actions::SaveNote, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.save_current(cx) {
            push_notice(
                window,
                cx,
                gpui_kit::component::notification::NotificationType::Error,
                format!("{} {}", t("error.save_note"), error),
            );
        }
    }

    fn on_new_note(&mut self, _: &actions::NewNote, window: &mut Window, cx: &mut Context<Self>) {
        self.new_note(window, cx);
    }

    fn on_new_folder(
        &mut self,
        _: &actions::NewFolder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let parent = self.selected_folder.clone();
        self.open_new_folder_dialog(parent, window, cx);
    }

    fn on_quick_open(
        &mut self,
        _: &actions::QuickOpen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_search(SearchScope::All, window, cx);
    }

    fn on_full_text_search(
        &mut self,
        _: &actions::FullTextSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_search(SearchScope::Content, window, cx);
    }

    fn on_toggle_sidebar(
        &mut self,
        _: &actions::ToggleSidebar,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_visible = !self.sidebar_visible;
        self.persist_ui_state();
        cx.notify();
    }

    fn on_open_settings(
        &mut self,
        _: &actions::OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings(SettingsPage::General, window, cx);
    }

    fn on_rename_note(
        &mut self,
        _: &actions::RenameNote,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_rename(window, cx);
    }

    fn on_sync_now(&mut self, _: &actions::SyncNow, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_now(window, cx);
    }

    fn on_zoom_in(&mut self, _: &actions::ZoomIn, _window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom_percent(self.zoom_percent.saturating_add(ZOOM_STEP_PERCENT), cx);
    }

    fn on_zoom_out(&mut self, _: &actions::ZoomOut, _window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom_percent(self.zoom_percent.saturating_sub(ZOOM_STEP_PERCENT), cx);
    }

    fn on_zoom_reset(
        &mut self,
        _: &actions::ZoomReset,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_zoom_percent(DEFAULT_ZOOM_PERCENT, cx);
    }

    fn render_onboarding(&self, cx: &mut Context<Self>) -> AnyElement {
        let browse_app = cx.entity().downgrade();
        let open_app = cx.entity().downgrade();
        let settings_app = cx.entity().downgrade();
        let vault_input = self.onboarding_vault_input.clone();

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .w(rems(28.))
                    .max_w_full()
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Icon::new(IconName::FileText)
                                    .size_8()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .text_2xl()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t("app.title")),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t("onboarding.subtitle")),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t("onboarding.vault_label")),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(&vault_input)
                                                .id("onboarding-vault-input")
                                                .aria_label(t("onboarding.vault_label")),
                                        ),
                                    )
                                    .child(
                                        Button::new("onboarding-browse")
                                            .label(t("onboarding.browse"))
                                            .outline()
                                            .on_click(move |_, window, cx| {
                                                let _ = browse_app.update(cx, |app, cx| {
                                                    app.onboarding_browse(window, cx);
                                                });
                                            }),
                                    ),
                            ),
                    )
                    .when_some(self.onboarding_error.as_ref(), |el, error| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().danger)
                                .child(error.clone()),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(
                                Button::new("onboarding-s3")
                                    .label(t("onboarding.s3_settings"))
                                    .outline()
                                    .on_click(move |_, window, cx| {
                                        let _ = settings_app.update(cx, |app, cx| {
                                            app.open_settings(SettingsPage::Sync, window, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new("onboarding-open")
                                    .label(t("onboarding.open_vault"))
                                    .primary()
                                    .on_click(move |_, window, cx| {
                                        let _ = open_app.update(cx, |app, cx| {
                                            app.open_vault_from_input(window, cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let app = cx.entity().downgrade();
        let new_app = cx.entity().downgrade();
        let new_folder_app = cx.entity().downgrade();
        let vault_name = self
            .vault
            .as_ref()
            .and_then(|vault| vault.root.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| t("app.title").to_string());

        let header = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(vault_name),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("sidebar-new-folder")
                            .ghost()
                            .xsmall()
                            .icon(IconName::FolderClosed)
                            .tooltip(t("sidebar.new_folder_tooltip"))
                            .on_click(move |_, window, cx| {
                                let _ = new_folder_app.update(cx, |app, cx| {
                                    let parent = app.selected_folder.clone();
                                    app.open_new_folder_dialog(parent, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("sidebar-new-note")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip(t("sidebar.new_note_tooltip"))
                            .on_click(move |_, window, cx| {
                                let _ = new_app.update(cx, |app, cx| {
                                    app.new_note(window, cx);
                                });
                            }),
                    ),
            );

        let body: AnyElement = if self.tree_items.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_1()
                .p_4()
                .text_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(t("sidebar.empty_title")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t("sidebar.empty_body")),
                )
                .into_any_element()
        } else {
            let current_rel = self.current.as_ref().map(|note| note.rel_path.clone());
            let non_utf8 = self.non_utf8_notes.clone();
            let render_app = app.clone();
            let context_app = app.clone();
            let menu_app = app.clone();
            let vault_root_for_menu = self.vault.as_ref().map(|vault| vault.root.clone());
            let render_item = move |ix: usize,
                                    entry: &gpui_kit::component::tree::TreeEntry,
                                    selected: bool,
                                    _window: &mut Window,
                                    cx: &mut gpui_kit::App| {
                let is_folder = entry.is_folder();
                let id = entry.item().id.clone();
                let label = entry.item().label.clone();
                let is_disabled = entry.is_disabled() || non_utf8.contains(id.as_ref());
                let is_current = current_rel.as_deref() == Some(id.as_ref());
                let icon = if is_folder {
                    if entry.is_expanded() {
                        IconName::FolderOpen
                    } else {
                        IconName::FolderClosed
                    }
                } else {
                    IconName::FileText
                };
                let click_app = render_app.clone();
                let click_id = id.to_string();
                let mut row = h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(icon).small().text_color(if is_folder {
                        cx.theme().muted_foreground
                    } else {
                        cx.theme().foreground
                    }))
                    .child(div().flex_1().min_w_0().truncate().child(label));
                if is_disabled {
                    row = row.child(
                        Icon::new(IconName::Ban)
                            .xsmall()
                            .text_color(cx.theme().muted_foreground),
                    );
                }
                let item = ListItem::new(ix)
                    .selected(selected || is_current)
                    .disabled(is_disabled)
                    .pl(rems(0.75 + 0.85 * entry.depth() as f32))
                    .pr(rems(0.5))
                    .child(row);
                item.on_click(move |_, window, cx| {
                    let id = click_id.clone();
                    let _ = click_app.update(cx, |app, cx| {
                        if is_folder {
                            app.selected_folder = Some(id);
                        } else if !is_disabled {
                            app.open_note(&id, None, window, cx);
                        }
                    });
                })
            };

            let context_menu =
                move |_ix: usize,
                      entry: &gpui_kit::component::tree::TreeEntry,
                      mut menu: gpui_kit::component::menu::PopupMenu,
                      _window: &mut Window,
                      _cx: &mut Context<gpui_kit::component::menu::PopupMenu>| {
                    let entry_id = entry.item().id.to_string();
                    if entry.is_folder() {
                        let folder = entry_id.clone();
                        let weak = context_app.clone();
                        menu = menu.item(
                            PopupMenuItem::new(t("common.new_note"))
                                .icon(IconName::Plus)
                                .on_click(move |_, window, cx| {
                                    let folder = folder.clone();
                                    let _ = weak.update(cx, |app, cx| {
                                        app.new_note_in_folder(Some(folder), window, cx);
                                    });
                                }),
                        );
                        let folder = entry_id.clone();
                        let weak = context_app.clone();
                        menu = menu.item(
                            PopupMenuItem::new(t("common.new_folder"))
                                .icon(IconName::FolderClosed)
                                .on_click(move |_, window, cx| {
                                    let folder = folder.clone();
                                    let _ = weak.update(cx, |app, cx| {
                                        app.open_new_folder_dialog(Some(folder), window, cx);
                                    });
                                }),
                        );
                        if let Some(root) = vault_root_for_menu.clone() {
                            let path = root.join(&entry_id);
                            menu = menu.item(PopupMenuItem::new(t("common.reveal")).on_click(
                                move |_, _, _| {
                                    reveal_in_file_manager(&path);
                                },
                            ));
                        }
                    } else {
                        let weak_rename = context_app.clone();
                        let rel_rename = entry_id.clone();
                        menu = menu.item(
                            PopupMenuItem::new(t("common.rename"))
                                .icon(IconName::FileText)
                                .on_click(move |_, window, cx| {
                                    let rel = rel_rename.clone();
                                    let _ = weak_rename.update(cx, |app, cx| {
                                        let same = app
                                            .current
                                            .as_ref()
                                            .is_some_and(|note| note.rel_path == rel);
                                        if same || app.open_note(&rel, None, window, cx) {
                                            app.start_rename(window, cx);
                                        }
                                    });
                                }),
                        );
                        let weak_delete = menu_app.clone();
                        let rel_delete = entry_id.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!("{}…", t("common.delete")))
                                .icon(IconName::Delete)
                                .danger()
                                .on_click(move |_, window, cx| {
                                    let rel = rel_delete.clone();
                                    let _ = weak_delete.update(cx, |app, cx| {
                                        app.confirm_delete_note(rel, window, cx);
                                    });
                                }),
                        );
                        if let Some(root) = vault_root_for_menu.clone() {
                            let path = root.join(&entry_id);
                            menu = menu.item(PopupMenuItem::new(t("common.reveal")).on_click(
                                move |_, _, _| {
                                    reveal_in_file_manager(&path);
                                },
                            ));
                        }
                    }
                    menu
                };

            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(
                    tree(&self.tree_state, render_item)
                        .context_menu(context_menu)
                        .size_full(),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .h_full()
            .min_h_0()
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_preview(&self, note: &OpenNote, cx: &mut Context<Self>) -> AnyElement {
        let Some(vault) = self.vault.as_ref() else {
            return div().into_any_element();
        };
        let vault_root = vault.root.clone();
        let note_dir = match note.rel_path.rsplit_once('/') {
            Some((dir, _)) => vault_root.join(dir),
            None => vault_root.clone(),
        };
        let app_task = cx.entity().downgrade();
        let app_link = cx.entity().downgrade();
        let app_click = cx.entity().downgrade();
        let preview_state = note.preview.clone();
        let image_root = vault_root.clone();
        let image_dir = note_dir.clone();
        let extensions = MarkdownExtensions::default().frontmatter();
        let rendered = note.preview.read(cx).rendered_text();
        let appearance = if cx.theme().is_dark() {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        note.mermaid.update(cx, |state, cx| {
            state.begin_frame(rendered, appearance, cx);
        });
        let mermaid = note.mermaid.clone();
        let zoom = self.preview_zoom_scale();
        let zoomed = self.preview_zoom_percent != DEFAULT_ZOOM_PERCENT;

        let mut view = TextView::new(&note.preview)
            .markdown_extensions(extensions)
            .plugin(FrontmatterPlugin::new())
            .plugin(MermaidPlugin::new(note.mermaid.clone()))
            .image_source(move |uri| resolve_image_source(uri, &image_root, &image_dir))
            .on_task_toggle(move |event, window, cx| {
                let _ = app_task.update(cx, |app, cx| {
                    app.toggle_task(event, window, cx);
                });
            })
            .on_link_click(move |url, _, window, cx| {
                let url = url.to_string();
                let _ = app_link.update(cx, |app, cx| {
                    app.handle_link_click(&url, window, cx);
                });
            })
            .scrollable(true)
            .size_full();
        if zoomed {
            // Preview body text follows the wrapper's text size; fenced code blocks and block
            // spacing are pinned by the theme, so refine them to the same zoom factor.
            view = view.style(
                TextViewStyle::default()
                    .paragraph_gap(rems(0.75 * zoom))
                    .code_block(
                        StyleRefinement::default().text_size(cx.theme().mono_font_size * zoom),
                    ),
            );
        }

        div()
            .size_full()
            .when(zoomed, |this| this.text_size(rems(zoom)))
            .child(view)
            .on_mouse_up(MouseButton::Left, move |event, window, cx| {
                let Some(offset) = preview_state
                    .read(cx)
                    .source_offset_for_point(event.position)
                    .map(|hit| {
                        // A diagram is hit at whichever edge is nearer; always use its start.
                        hit.atom()
                            .and_then(|atom| mermaid.read(cx).block_at(atom.start))
                            .map_or(hit.offset(), |block| block.start)
                    })
                else {
                    return;
                };
                let _ = app_click.update(cx, |app, cx| {
                    app.on_preview_click(offset, window, cx);
                });
            })
            .into_any_element()
    }

    fn render_toolbar(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let sidebar_app = cx.entity().downgrade();
        let search_app = cx.entity().downgrade();
        let settings_app = cx.entity().downgrade();
        let title = self.current.as_ref().map(|note| {
            let name = note
                .rel_path
                .rsplit('/')
                .next()
                .unwrap_or(&note.rel_path)
                .to_string();
            if note.dirty {
                format!("{name} •")
            } else {
                name
            }
        });

        let mut left = h_flex().items_center().gap_2().min_w_0();
        left = left.child(
            Button::new("toggle-sidebar")
                .ghost()
                .xsmall()
                .icon(IconName::PanelLeft)
                .tooltip(t("sidebar.toggle_tooltip"))
                .on_click(move |_, _, cx| {
                    let _ = sidebar_app.update(cx, |app, cx| {
                        app.sidebar_visible = !app.sidebar_visible;
                        app.persist_ui_state();
                        cx.notify();
                    });
                }),
        );
        let search_tooltip = t("search.toolbar_tooltip");
        left = left.child(
            Button::new("open-search")
                .ghost()
                .xsmall()
                .icon(IconName::Search)
                .tooltip(search_tooltip.clone())
                .accessibility_label(search_tooltip)
                .on_click(move |_, window, cx| {
                    let _ = search_app.update(cx, |app, cx| {
                        app.open_search(SearchScope::All, window, cx);
                    });
                }),
        );

        if let Some(rename) = self.rename.as_ref() {
            let input = rename.input.clone();
            left = left.child(
                div()
                    .key_context("RenameNoteInput")
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                        if event.keystroke.key == "escape" {
                            this.cancel_rename(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(Input::new(&input).id("rename-note-input").w(rems(16.))),
            );
        } else if let Some(title) = title {
            left = left.child(
                Button::new("note-title")
                    .ghost()
                    .xsmall()
                    .label(title)
                    .tooltip(t("toolbar.rename_tooltip"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_rename(window, cx);
                    })),
            );
        } else {
            left = left.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t("toolbar.no_note")),
            );
        }

        let mode_button =
            |id: &'static str, label: SharedString, tooltip: SharedString, active: bool| {
                Button::new(id)
                    .ghost()
                    .xsmall()
                    .selected(active)
                    .label(label)
                    .tooltip(tooltip)
            };

        h_flex()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(left)
            .child(div().flex_1())
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        mode_button(
                            "mode-source",
                            t("mode.source"),
                            t("mode.source_tooltip"),
                            self.mode == ViewMode::Source,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_mode(ViewMode::Source, window, cx);
                        })),
                    )
                    .child(
                        mode_button(
                            "mode-split",
                            t("mode.split"),
                            t("mode.split_tooltip"),
                            self.mode == ViewMode::Split,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_mode(ViewMode::Split, window, cx);
                        })),
                    )
                    .child(
                        mode_button(
                            "mode-preview",
                            t("mode.preview"),
                            t("mode.preview_tooltip"),
                            self.mode == ViewMode::Preview,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_mode(ViewMode::Preview, window, cx);
                        })),
                    ),
            )
            .child(
                Button::new("open-settings")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Settings)
                    .tooltip(t("toolbar.settings_tooltip"))
                    .on_click(move |_, window, cx| {
                        let _ = settings_app.update(cx, |app, cx| {
                            app.open_settings(SettingsPage::General, window, cx);
                        });
                    }),
            )
            .into_any_element()
    }

    fn render_markdown_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut toolbar = h_flex()
            .id("markdown-toolbar")
            .w_full()
            .min_w_0()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .overflow_x_scroll()
            .border_b_1()
            .border_color(cx.theme().border);
        for tool in MARKDOWN_TOOLS {
            let format = tool.format;
            let tooltip = t(tool.tooltip_key);
            toolbar = toolbar.child(
                Button::new(tool.id)
                    .ghost()
                    .xsmall()
                    .icon(tool.icon)
                    .tooltip(tooltip.clone())
                    .accessibility_label(tooltip)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_markdown_format(format, window, cx);
                    })),
            );
        }
        let image_tooltip = t("toolbar.insert_image_tooltip");
        toolbar
            .child(
                Button::new("insert-image")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Image)
                    .tooltip(image_tooltip.clone())
                    .accessibility_label(image_tooltip)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_image_dialog(window, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_editor_pane(&self, note: &OpenNote, cx: &mut Context<Self>) -> AnyElement {
        let app = cx.entity().downgrade();
        div()
            .id("note-editor-pane")
            .capture_action(move |_: &Paste, window, cx| {
                let clipboard = cx.read_from_clipboard();
                let handled = app
                    .update(cx, |app, cx| {
                        app.handle_editor_paste(clipboard.as_ref(), window, cx)
                    })
                    .unwrap_or(false);
                if handled {
                    cx.stop_propagation();
                }
            })
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(
                Editor::new(&note.editor)
                    .size_full()
                    .text_size(cx.theme().mono_font_size * self.zoom_scale()),
            )
            .into_any_element()
    }

    fn render_main(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let toolbar = self.render_toolbar(window, cx);
        let content: AnyElement = match self.current.as_ref() {
            Some(note) => {
                let body: AnyElement = match self.mode {
                    ViewMode::Source => self.render_editor_pane(note, cx),
                    ViewMode::Preview => self.render_preview(note, cx),
                    ViewMode::Split => {
                        let editor = self.render_editor_pane(note, cx);
                        let preview = self.render_preview(note, cx);
                        h_flex()
                            .items_stretch()
                            .size_full()
                            .min_h_0()
                            .min_w_0()
                            .child(div().flex_1().min_w_0().min_h_0().h_full().child(editor))
                            .child(div().w(px(1.)).h_full().bg(cx.theme().border))
                            .child(div().flex_1().min_w_0().min_h_0().h_full().child(preview))
                            .into_any_element()
                    }
                };
                v_flex()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .child(self.render_markdown_toolbar(cx))
                    .child(div().flex_1().min_w_0().min_h_0().child(body))
                    .into_any_element()
            }
            None => {
                let weak = cx.entity().downgrade();
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .p_6()
                    .child(
                        Icon::new(IconName::FileText)
                            .size_8()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t("empty.title")),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(t("empty.body")),
                    )
                    .child(
                        Button::new("empty-new-note")
                            .label(t("empty.new_note"))
                            .primary()
                            .on_click(move |_, window, cx| {
                                let _ = weak.update(cx, |app, cx| {
                                    app.new_note(window, cx);
                                });
                            }),
                    )
                    .into_any_element()
            }
        };

        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(toolbar)
            .child(div().flex_1().min_w_0().min_h_0().relative().child(content))
            .into_any_element()
    }

    pub(crate) fn open_deletion_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deletion_dialog_id.is_some() {
            return;
        }
        let Some(plan) = self.pending_plan.clone() else {
            return;
        };
        let has_local = plan
            .deletions
            .iter()
            .any(|deletion| deletion.direction == DeletionDirection::Local);
        let has_remote = plan
            .deletions
            .iter()
            .any(|deletion| deletion.direction == DeletionDirection::Remote);
        let whole_vault = plan.report.active_entries == 0;
        let title = crate::i18n::deletion_plan_title(plan.deletions.len(), whole_vault);
        let description_key = if whole_vault {
            "sync.deletions.whole_vault"
        } else {
            "sync.deletions.multiple"
        };
        let direction_key = match (has_local, has_remote) {
            (true, true) => "sync.deletions.mixed",
            (true, false) => "sync.deletions.local",
            (false, true) => "sync.deletions.remote",
            (false, false) => "sync.deletions.multiple",
        };

        let app = cx.entity().downgrade();
        let app_state = cx.entity().clone();
        let apply_plan = plan.clone();
        let preserve_plan = plan.clone();
        let dialog_slot = Rc::new(Cell::new(None::<DialogId>));
        let close_slot = dialog_slot.clone();
        let close_app = app.clone();
        let id = window.open_dialog(cx, move |dialog, _, cx| {
            let submitting = app_state.read(cx).deletion_submitting;
            let apply_plan = apply_plan.clone();
            let apply_app = app.clone();
            let preserve_plan = preserve_plan.clone();
            let preserve_app = app.clone();
            let cancel_app = app.clone();
            let on_close_slot = close_slot.clone();
            let on_close_app = close_app.clone();
            let paths = v_flex()
                .gap_3()
                .children(plan.deletions.iter().map(|deletion| {
                    let direction = match deletion.direction {
                        DeletionDirection::Local => t("sync.deletions.this_device"),
                        DeletionDirection::Remote => t("sync.deletions.other_devices"),
                    };
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(direction),
                        )
                        .child(div().text_sm().child(deletion.path.clone()))
                }));
            dialog
                .title(title.clone())
                .w(px(576.))
                .overlay_closable(!submitting)
                .keyboard(!submitting)
                .close_button(!submitting)
                .child(
                    v_flex()
                        .gap_3()
                        .child(div().text_sm().child(t(description_key)))
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(direction_key)),
                        )
                        .when(submitting, |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t("sync.deletions.submitting")),
                            )
                        })
                        .child(
                            div()
                                .id("sync-deletions-scroll")
                                .max_h(rems(16.))
                                .overflow_y_scroll()
                                .child(paths),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("sync-deletions-cancel")
                                .label(t("common.cancel"))
                                .outline()
                                .disabled(submitting)
                                .on_click(move |_, window, cx| {
                                    let _ = cancel_app.update(cx, |app, _| {
                                        app.deletion_dialog_id = None;
                                    });
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("sync-deletions-preserve")
                                .label(t("sync.deletions.preserve"))
                                .outline()
                                .disabled(submitting)
                                .on_click(move |_, window, cx| {
                                    let _ = preserve_app.update(cx, |app, cx| {
                                        app.resolve_deletions(
                                            preserve_plan.clone(),
                                            DeletionResolution::Preserve,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        )
                        .child(
                            Button::new("sync-deletions-apply")
                                .label(t("sync.deletions.apply"))
                                .danger()
                                .disabled(submitting)
                                .on_click(move |_, window, cx| {
                                    let _ = apply_app.update(cx, |app, cx| {
                                        app.resolve_deletions(
                                            apply_plan.clone(),
                                            DeletionResolution::Apply,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        ),
                )
                .on_close(move |_, _, cx| {
                    if let Some(id) = on_close_slot.get() {
                        let _ = on_close_app.update(cx, |app, _| {
                            if app.deletion_dialog_id == Some(id) {
                                app.deletion_dialog_id = None;
                                app.deletion_submitting = false;
                            }
                        });
                    }
                })
        });
        dialog_slot.set(Some(id));
        self.deletion_dialog_id = Some(id);
    }

    fn render_sync_report_section(
        section: SyncReportSection,
        report: &SyncReport,
        expanded: bool,
        app: &Entity<Self>,
    ) -> Collapsible {
        let paths = section.paths(report);
        let toggle_app = app.clone();
        let toggle = Button::new(format!("sync-report-toggle-{}", section.id()))
            .label(format!(
                "{} ({})",
                t(section.label_key()),
                section.count(report)
            ))
            .ghost()
            .xsmall()
            .aria_expanded(expanded && !paths.is_empty())
            .disabled(paths.is_empty())
            .on_click(move |_, _, cx| {
                toggle_app.update(cx, |app, cx| {
                    if !app.expanded_report_sections.remove(&section) {
                        app.expanded_report_sections.insert(section);
                    }
                    cx.notify();
                });
            });
        let content = v_flex().gap_1().py_1().children(paths.iter().map(|path| {
            let markdown = section.has_openable_notes()
                && Path::new(path)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("md"));
            if markdown {
                let app = app.clone();
                let path_for_click = path.clone();
                Button::new(format!("sync-report-open-{}-{path}", section.id()))
                    .label(path.clone())
                    .ghost()
                    .xsmall()
                    .on_click(move |_, window, cx| {
                        let path = path_for_click.clone();
                        app.update(cx, |app, cx| {
                            app.report_dialog_id = None;
                            window.close_dialog(cx);
                            app.open_note(&path, None, window, cx);
                        });
                    })
                    .into_any_element()
            } else {
                div().text_sm().child(path.clone()).into_any_element()
            }
        }));
        Collapsible::new()
            .open(expanded && !paths.is_empty())
            .child(toggle)
            .content(content)
    }

    pub(crate) fn open_sync_report(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.report_dialog_id.is_some() {
            return;
        }
        let Some(initial_report) = self.last_sync_report.clone() else {
            return;
        };
        let app = cx.entity().downgrade();
        let app_state = cx.entity().clone();
        let dialog_slot = Rc::new(Cell::new(None::<DialogId>));
        let close_slot = dialog_slot.clone();
        let close_app = app.clone();
        let id = window.open_dialog(cx, move |dialog, _, cx| {
            let report = app_state
                .read(cx)
                .last_sync_report
                .clone()
                .unwrap_or_else(|| initial_report.clone());
            let expanded = app_state.read(cx).expanded_report_sections.clone();
            let cancel_app = app.clone();
            let on_close_slot = close_slot.clone();
            let on_close_app = close_app.clone();
            let sections = v_flex()
                .gap_1()
                .children(SyncReportSection::ALL.into_iter().map(|section| {
                    Self::render_sync_report_section(
                        section,
                        &report,
                        expanded.contains(&section),
                        &app_state,
                    )
                }));
            dialog
                .title(t("sync.report.title"))
                .w(px(576.))
                .child(
                    div()
                        .id("sync-report-scroll")
                        .max_h(rems(30.))
                        .overflow_y_scroll()
                        .child(
                            v_flex()
                                .gap_3()
                                .child(sections)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .text_sm()
                                        .child(t("sync.report.active_entries"))
                                        .child(report.active_entries.to_string()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t(if report.manifest_written {
                                            "sync.report.manifest_written"
                                        } else {
                                            "sync.report.manifest_unchanged"
                                        })),
                                )
                                .when(report.initialized_empty, |this| {
                                    this.child(
                                        div().text_sm().child(t("sync.report.initialized_empty")),
                                    )
                                }),
                        ),
                )
                .footer(
                    DialogFooter::new().child(
                        Button::new("sync-report-close")
                            .label(t("common.close"))
                            .outline()
                            .on_click(move |_, window, cx| {
                                let _ = cancel_app.update(cx, |app, _| {
                                    app.report_dialog_id = None;
                                });
                                window.close_dialog(cx);
                            }),
                    ),
                )
                .on_close(move |_, _, cx| {
                    if let Some(id) = on_close_slot.get() {
                        let _ = on_close_app.update(cx, |app, _| {
                            if app.report_dialog_id == Some(id) {
                                app.report_dialog_id = None;
                            }
                        });
                    }
                })
        });
        dialog_slot.set(Some(id));
        self.report_dialog_id = Some(id);
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let save_label = match &self.save_state {
            SaveState::Saved => t("status.saved").to_string(),
            SaveState::Dirty => t("status.unsaved").to_string(),
            SaveState::DeletedOnDisk => t("status.deleted_on_disk").to_string(),
            SaveState::Error(_) => t("status.save_error").to_string(),
        };
        let sync_label = match &self.sync_status {
            SyncStatus::Disabled => t("status.sync_disabled").to_string(),
            SyncStatus::Locked => t("status.sync_locked").to_string(),
            SyncStatus::Syncing => t("status.syncing").to_string(),
            SyncStatus::Pairing => t("status.sync_pairing").to_string(),
            SyncStatus::Migrating => t("status.sync_migrating").to_string(),
            SyncStatus::ConfirmationRequired => t("status.sync_confirmation").to_string(),
            SyncStatus::Idle { .. } => match self.last_synced_time() {
                Some(time) => format!("{} {}", t("status.synced"), time),
                None => t("status.synced").to_string(),
            },
            SyncStatus::Error { .. } => t("status.sync_error").to_string(),
        };
        let mut sync_button = Button::new("status-sync")
            .ghost()
            .xsmall()
            .label(sync_label)
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_sync_status(window, cx);
            }));
        if let SyncStatus::Error { message } = &self.sync_status {
            sync_button = sync_button.tooltip(message.clone());
        }
        let sync_configured = self.config.s3.is_configured();
        let sync_busy = self.restore_in_flight
            || self
                .encryption_panel
                .read(cx)
                .has_unfinished_committed_operation();
        let (sync_checked, sync_switch_disabled, sync_tooltip) = if !sync_configured {
            (false, true, t("status.sync_configure_first"))
        } else if sync_busy {
            (self.config.sync_enabled, true, t("status.sync_switch_busy"))
        } else if self.config.sync_enabled {
            (true, false, t("status.sync_turn_off"))
        } else {
            (false, false, t("status.sync_turn_on"))
        };
        let sync_switch_app = cx.entity().downgrade();
        let sync_switch = Switch::new("status-sync-enabled")
            .small()
            .checked(sync_checked)
            .label(t("status.sync_toggle"))
            .tooltip(sync_tooltip)
            .disabled(sync_switch_disabled)
            .on_change(move |checked, window, cx| {
                let enabled = *checked;
                let _ = sync_switch_app.update(cx, |app, cx| {
                    app.set_sync_enabled(enabled, window, cx);
                });
            });
        let (line, column) = self.current_position(cx);

        let mut bar = StatusBar::new()
            .left(div().text_xs().child(save_label))
            .right(sync_button)
            .right(sync_switch)
            .right(div().text_xs().child(format!(
                "{} {}, Col {}",
                t("status.position"),
                line,
                column
            )));
        if self.indexing {
            bar = bar.left(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t("status.indexing")),
            );
        }
        bar.into_any_element()
    }

    fn render_search_overlay(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(overlay) = self.search.as_ref() else {
            return div().into_any_element();
        };
        let scope = overlay.scope;
        let error = overlay.error.clone();
        let query_empty = overlay.query.trim().is_empty();
        let rows = self.search_rows.clone();
        let rows_empty = rows.is_empty();
        let items: Vec<CommandItem> = rows
            .iter()
            .map(|row| {
                let row_content = row.clone();
                CommandItem::new()
                    .label(search_row_label(row))
                    .child(move |_, cx| render_search_row(&row_content, cx))
            })
            .collect();
        let weak_query = cx.entity().downgrade();
        let weak_confirm = cx.entity().downgrade();
        let weak_cancel = cx.entity().downgrade();
        let weak_backdrop = cx.entity().downgrade();
        let weak_scope = cx.entity().downgrade();
        let scope_error = error.filter(|_| scope.needs_content());
        let empty_error = scope_error.clone();
        let header_error = if rows_empty { None } else { scope_error };

        let command = Command::new(&self.search_state)
            .items(items)
            .filterable(false)
            .searchable(true)
            .bordered(false)
            .placeholder(t(scope.placeholder_key()))
            .aria_label(t("search.aria"))
            .max_h(px(360.))
            .on_query(move |query, window, cx| {
                let query = query.to_string();
                let _ = weak_query.update(cx, |app, cx| {
                    app.on_search_query(&query, window, cx);
                });
            })
            .on_confirm(move |index, window, cx| {
                let _ = weak_confirm.update(cx, |app, cx| {
                    app.on_search_confirm(index.row, window, cx);
                });
            })
            .on_cancel(move |window, cx| {
                let _ = weak_cancel.update(cx, |app, cx| {
                    app.close_search(Some(window), cx);
                });
            })
            .empty(move |_state, _window, cx| {
                if let Some(message) = empty_error.as_deref() {
                    return v_flex()
                        .items_center()
                        .justify_center()
                        .py_8()
                        .px_4()
                        .gap_2()
                        .text_center()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(search_error(message))
                        .into_any_element();
                }
                let message = if query_empty {
                    t(scope.empty_key())
                } else {
                    t("search.no_results")
                };
                v_flex()
                    .items_center()
                    .justify_center()
                    .py_8()
                    .px_4()
                    .gap_2()
                    .text_center()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(message)
                    .into_any_element()
            })
            .header(move |state, _window, cx| {
                let mut scopes = h_flex().items_center().gap_1();
                for tab in SearchScope::ALL {
                    let app = weak_scope.clone();
                    let tooltip = t(tab.tooltip_key());
                    scopes = scopes.child(
                        Button::new(tab.id())
                            .ghost()
                            .small()
                            .selected(tab == scope)
                            .label(t(tab.label_key()))
                            .tooltip(tooltip.clone())
                            .accessibility_label(tooltip)
                            .on_click(move |_, window, cx| {
                                let _ = app.update(cx, |app, cx| {
                                    app.set_search_scope(tab, window, cx);
                                });
                            }),
                    );
                }
                let error_text = header_error.as_deref().map(search_error);
                let (status, is_error) = match error_text {
                    Some(message) => (SharedString::from(message), true),
                    None if state.is_loading() && state.matched_count() == 0 => {
                        (t("search.searching"), false)
                    }
                    None => (
                        SharedString::from(format!(
                            "{} {}",
                            state.matched_count(),
                            t("search.matches")
                        )),
                        false,
                    ),
                };
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(scopes)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(if is_error {
                                cx.theme().danger
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(status),
                    )
            })
            .footer(|_, _window, cx| {
                h_flex()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t("search.hint"))
            });

        let _ = window;
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .justify_center()
            .items_start()
            .bg(cx.theme().overlay)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                let _ = weak_backdrop.update(cx, |app, cx| {
                    app.close_search(Some(window), cx);
                });
            })
            .child(
                div()
                    .mt(rems(5.))
                    .w(rems(40.))
                    .max_w_full()
                    .bg(cx.theme().popover)
                    .text_color(cx.theme().popover_foreground)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius_lg)
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(command),
            )
            .into_any_element()
    }

    fn render_workspace(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let weak_resize = cx.entity().downgrade();
        let width = self.sidebar_width;
        let sidebar_visible = self.sidebar_visible;

        let sidebar = self.render_sidebar(cx);
        let main = self.render_main(window, cx);
        let status = self.render_status_bar(cx);

        let layout = h_resizable("notas-main-layout")
            .with_state(&self.sidebar_state)
            .on_resize(move |state, _window, cx| {
                let new_width = state
                    .read(cx)
                    .sizes()
                    .first()
                    .copied()
                    .map(f32::from)
                    .unwrap_or(width);
                let _ = weak_resize.update(cx, |app, _| {
                    app.sidebar_width = new_width.clamp(180.0, 520.0);
                    app.persist_ui_state();
                });
            })
            .child(
                resizable_panel()
                    .visible(sidebar_visible)
                    .size(px(width))
                    .size_range(px(180.)..px(520.))
                    .fixed()
                    .child(sidebar),
            )
            .child(resizable_panel().child(main));

        v_flex()
            .size_full()
            .min_h_0()
            .child(div().flex_1().min_h_0().min_w_0().child(layout))
            .child(status)
            .into_any_element()
    }
}

impl Render for NotasApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .id("notas-root")
            .track_focus(&self.focus_handle)
            .key_context(actions::APP_CONTEXT)
            .relative()
            .v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .font_family(cx.theme().font_family.clone())
            .on_action(cx.listener(Self::on_set_source_mode))
            .on_action(cx.listener(Self::on_set_split_mode))
            .on_action(cx.listener(Self::on_set_preview_mode))
            .on_action(cx.listener(Self::on_save_note))
            .on_action(cx.listener(Self::on_new_note))
            .on_action(cx.listener(Self::on_new_folder))
            .on_action(cx.listener(Self::on_quick_open))
            .on_action(cx.listener(Self::on_full_text_search))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_open_settings))
            .on_action(cx.listener(Self::on_rename_note))
            .on_action(cx.listener(Self::on_sync_now))
            .on_action(cx.listener(Self::on_zoom_in))
            .on_action(cx.listener(Self::on_zoom_out))
            .on_action(cx.listener(Self::on_zoom_reset));

        if self.vault.is_some() {
            let workspace = self.render_workspace(window, cx);
            root = root.child(workspace);
        } else {
            let onboarding = self.render_onboarding(cx);
            root = root.child(onboarding);
        }
        if self.search.is_some() {
            let overlay = self.render_search_overlay(window, cx);
            root = root.child(overlay);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::AssetSource as _;

    #[test]
    fn markdown_toolbar_icons_have_embedded_svg_data() {
        for tool in MARKDOWN_TOOLS {
            let path = tool.icon.path();
            let bytes = crate::app_assets::AppAssets
                .load(path.as_ref())
                .ok()
                .flatten()
                .unwrap_or_else(|| panic!("missing SVG data for {}", tool.id));
            assert!(!bytes.is_empty(), "empty SVG data for {}", tool.id);
        }

        let image_path = IconName::Image.path();
        let image_icon = crate::app_assets::AppAssets
            .load(image_path.as_ref())
            .ok()
            .flatten();
        assert!(image_icon.is_some_and(|bytes| !bytes.is_empty()));

        let default_icon = crate::app_assets::AppAssets
            .load("icons/inbox.svg")
            .ok()
            .flatten();
        assert!(default_icon.is_some_and(|bytes| !bytes.is_empty()));
    }
}
