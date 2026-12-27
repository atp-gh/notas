//! Application state, lifecycle, editor/search/sync orchestration, and command handlers.

use std::cell::Cell;
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result as AnyResult, anyhow};
use async_channel::Sender;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::command::CommandState;
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::input::RopeExt as _;
use gpui_kit::component::input::{
    DisplayPoint, EditorState, Input, InputEvent, InputState, TabSize,
};
use gpui_kit::component::notification::{Notification, NotificationType};
use gpui_kit::component::text::{CaretAffinity, TextViewState};
use gpui_kit::component::tree::{TreeEvent, TreeItem, TreeState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, ResizableState, Theme, ThemeMode, WindowExt as _, v_flex,
};
use gpui_kit::{
    AppContext as _, Context, Entity, FocusHandle, ListOffset, ParentElement as _, Pixels,
    Styled as _, Subscription, Task, Window, div, prelude::FluentBuilder as _, px, rems,
};
use notas_core::config::{self, AppPaths, Config, Language, ThemePreference};
use notas_core::index::SearchHit;
use notas_core::sync::{
    DeletionResolution, SyncPlan, SyncReport, conflict_copy_rel_path, load_sync_state,
};
use notas_core::vault::{self, NoteEntry, VaultError};
use notas_core::watcher::VaultWatcher;

use crate::encryption::{EncryptionPanel, EncryptionPanelEvent};
use crate::image::{ImageDialogState, ImageDraft};
use crate::index_worker::{self, IndexCommand, IndexEvent};
use crate::markdown::{MarkdownEdit, MarkdownFormat, markdown_edit};
use crate::mermaid::MermaidState;
use crate::model::{
    DEFAULT_ZOOM_PERCENT, SaveState, SyncReportSection, SyncStatus, UiState, ViewMode,
    clamp_zoom_percent, load_ui_state, save_ui_state,
};
use crate::search::{self, SearchRow, SearchScope, TitleHit};
use crate::settings::{SettingsForm, SettingsPage, SettingsValues};
use crate::sync_worker::{
    self, SecurityEvent, SecurityFailureKind, SecurityOperation, SecurityProtocol, SyncCommand,
    SyncContext, SyncEvent, VaultLockState,
};

const INDEX_BATCH_LIMIT: usize = 50;
const PREVIEW_DEBOUNCE_MS: u64 = 60;
/// Minimum interval between full preview zoom reflows while shortcuts repeat.
const ZOOM_COALESCE_MS: u64 = 60;
const AUTOSAVE_DEBOUNCE_MS: u64 = 500;
const WATCH_DEBOUNCE_MS: u64 = 300;
const SEARCH_DEBOUNCE_MS: u64 = 120;
const SCROLL_TICK_MS: u64 = 16;
pub(crate) const SCROLL_SUPPRESS_MS: u64 = 130;
/// Dialog margins, title, and footer around the settings pages.
const SETTINGS_DIALOG_CHROME: Pixels = px(168.);
const SIDEBAR_MIN_WIDTH: f32 = 180.0;
const SIDEBAR_MAX_WIDTH: f32 = 520.0;
/// Above this size, skip editor syntax highlighting so opening a very large note stays bounded.
const EDITOR_HIGHLIGHT_MAX_BYTES: usize = 512 * 1024;

pub(crate) struct OpenVault {
    pub(crate) root: PathBuf,
    pub(crate) ui_state_path: PathBuf,
    pub(crate) sync_state_path: PathBuf,
}

pub(crate) struct OpenNote {
    pub(crate) rel_path: String,
    pub(crate) editor: Entity<EditorState>,
    pub(crate) preview: Entity<TextViewState>,
    pub(crate) mermaid: Entity<MermaidState>,
    pub(crate) dirty: bool,
    pub(crate) deleted_on_disk: bool,
    pub(crate) last_saved_hash: String,
    pub(crate) preview_revision: u64,
    /// Revision last handed to the preview; `None` while the hidden preview is deferred.
    pub(crate) preview_applied_revision: Option<u64>,
    pub(crate) save_revision: u64,
    pub(crate) _editor_subscription: Subscription,
}

#[derive(Default)]
pub(crate) struct ScrollSyncState {
    pub(crate) last_editor_anchor: Option<usize>,
    pub(crate) last_preview_anchor: Option<usize>,
    pub(crate) last_editor_scroll_y: Option<f64>,
    pub(crate) last_preview_scroll_top: Option<ListOffset>,
    pub(crate) last_caret: Option<usize>,
    pub(crate) last_position: (usize, usize),
    pub(crate) suppress_until: Option<Instant>,
    pub(crate) preview_scroll_from_sync: bool,
    pub(crate) preview_scroll_sync_target: Option<ListOffset>,
    pub(crate) editor_scroll_sync_target: Option<f64>,
}

pub(crate) struct RenameState {
    pub(crate) target: String,
    pub(crate) input: Entity<InputState>,
    pub(crate) _subscription: Subscription,
}

pub(crate) struct SearchOverlay {
    pub(crate) scope: SearchScope,
    pub(crate) query: String,
    /// A content search for the current query is in flight.
    pub(crate) loading: bool,
    /// Content search error for the current query.
    pub(crate) error: Option<String>,
}

pub(crate) struct NotasApp {
    pub(crate) paths: AppPaths,
    pub(crate) config: Config,
    pub(crate) device_id: String,
    pub(crate) focus_handle: FocusHandle,

    pub(crate) vault: Option<OpenVault>,
    pub(crate) vault_generation: u64,
    pub(crate) watcher: Option<VaultWatcher>,
    pub(crate) onboarding_vault_input: Entity<InputState>,
    pub(crate) onboarding_error: Option<String>,

    pub(crate) index_commands: Sender<IndexCommand>,
    pub(crate) sync_commands: Sender<SyncCommand>,
    pub(crate) workers_enabled: bool,

    pub(crate) mode: ViewMode,
    pub(crate) zoom_percent: u16,
    pub(crate) preview_zoom_percent: u16,
    zoom_timer_running: bool,
    zoom_timer_generation: u64,
    pub(crate) sidebar_visible: bool,
    pub(crate) sidebar_width: f32,
    pub(crate) sidebar_state: Entity<ResizableState>,
    pub(crate) tree_state: Entity<TreeState>,
    pub(crate) tree_items: Vec<TreeItem>,
    pub(crate) notes: Vec<NoteEntry>,
    pub(crate) dirs: Vec<String>,
    pub(crate) collapsed_dirs: BTreeSet<String>,
    pub(crate) selected_folder: Option<String>,
    pub(crate) non_utf8_notes: BTreeSet<String>,
    pub(crate) current: Option<OpenNote>,
    pub(crate) rename: Option<RenameState>,
    pub(crate) save_state: SaveState,
    pub(crate) external_conflict_open: bool,
    pub(crate) image_dialog: Option<ImageDialogState>,
    pub(crate) image_dialog_id: Option<DialogId>,
    pub(crate) pending_image_drafts: VecDeque<ImageDraft>,

    pub(crate) search_state: Entity<CommandState>,
    pub(crate) search: Option<SearchOverlay>,
    pub(crate) title_hits: Vec<TitleHit>,
    pub(crate) content_hits: Vec<SearchHit>,
    /// Query that owns the current content search state (hits, loading, or error).
    pub(crate) content_query: Option<String>,
    pub(crate) search_rows: Vec<SearchRow>,
    pub(crate) search_generation: u64,

    pub(crate) sync_status: SyncStatus,
    pub(crate) last_sync_report: Option<SyncReport>,
    pub(crate) pending_plan: Option<SyncPlan>,
    pub(crate) expanded_report_sections: BTreeSet<SyncReportSection>,
    pub(crate) deletion_submitting: bool,
    pub(crate) deletion_dialog_id: Option<DialogId>,
    pub(crate) report_dialog_id: Option<DialogId>,
    pub(crate) restore_in_flight: bool,
    pub(crate) indexing: bool,
    pub(crate) index_error: Option<String>,

    pub(crate) settings_form: Option<Entity<SettingsForm>>,
    pub(crate) settings_dialog_id: Option<DialogId>,
    pub(crate) encryption_panel: Entity<EncryptionPanel>,
    pub(crate) plaintext_backup_acknowledged: bool,
    pub(crate) migration_config_pending: Option<SyncContext>,

    #[cfg(test)]
    pub(crate) sync_command_rx: Option<async_channel::Receiver<SyncCommand>>,

    pub(crate) scroll_sync: ScrollSyncState,
    pub(crate) _tasks: Vec<Task<()>>,
    pub(crate) _subscriptions: Vec<Subscription>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn content_hash(content: &str) -> String {
    blake3::hash(content.as_bytes()).to_hex().to_string()
}

/// Apply the configured theme preference, resolving `System` from the window appearance.
pub(crate) fn apply_theme(
    preference: ThemePreference,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let mode = match preference {
        ThemePreference::System => ThemeMode::from(window.appearance()),
        ThemePreference::Light => ThemeMode::Light,
        ThemePreference::Dark => ThemeMode::Dark,
    };
    Theme::change(mode, Some(window), cx);
}

pub(crate) fn push_notice(
    window: &mut Window,
    cx: &mut gpui_kit::App,
    kind: NotificationType,
    message: impl Into<gpui_kit::SharedString>,
) {
    window.push_notification(Notification::new().message(message).with_type(kind), cx);
}

fn find_tree_item(items: &[TreeItem], id: &str) -> Option<TreeItem> {
    for item in items {
        if item.id.as_ref() == id {
            return Some(item.clone());
        }
        if let Some(found) = find_tree_item(&item.children, id) {
            return Some(found);
        }
    }
    None
}

#[derive(Default)]
struct FolderNode {
    subfolders: std::collections::BTreeMap<String, FolderNode>,
    notes: Vec<(String, String, bool)>,
}

fn cmp_case_insensitive(left: &str, right: &str) -> std::cmp::Ordering {
    let mut left = left.chars().flat_map(char::to_lowercase);
    let mut right = right.chars().flat_map(char::to_lowercase);
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) => match left.cmp(&right) {
                std::cmp::Ordering::Equal => {}
                order => return order,
            },
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (None, None) => return std::cmp::Ordering::Equal,
        }
    }
}

fn tree_items_from_nodes(
    node: FolderNode,
    prefix: &str,
    collapsed: &BTreeSet<String>,
) -> Vec<TreeItem> {
    let FolderNode {
        subfolders,
        mut notes,
    } = node;
    let mut items = Vec::with_capacity(subfolders.len() + notes.len());
    for (name, child) in subfolders {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let children = tree_items_from_nodes(child, &rel, collapsed);
        let mut item = TreeItem::new(rel.clone(), name)
            .folder(true)
            .expanded(!collapsed.contains(&rel));
        if !children.is_empty() {
            item = item.children(children);
        }
        items.push(item);
    }
    notes.sort_by(|left, right| {
        cmp_case_insensitive(&left.1, &right.1).then_with(|| left.0.cmp(&right.0))
    });
    for (rel, label, disabled) in notes {
        let item = TreeItem::new(rel, label);
        items.push(if disabled { item.disabled(true) } else { item });
    }
    items
}

impl NotasApp {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let paths = AppPaths::discover().unwrap_or_else(|error| {
            eprintln!("failed to resolve application directories: {error}");
            AppPaths::new(".notas-config", ".notas-data")
        });
        Self::build(paths, true, window, cx)
    }

    /// Construct the app against explicit paths without OS background worker threads.
    /// UI integration tests use this to keep the GPUI test scheduler deterministic.
    #[cfg(test)]
    pub(crate) fn with_paths(paths: AppPaths, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(paths, false, window, cx)
    }

    fn build(
        paths: AppPaths,
        workers_enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Notas");
        let config = config::effective_config(&paths).unwrap_or_else(|error| {
            eprintln!("failed to load configuration: {error}");
            Config::default()
        });
        let device_id = config::load_or_create_device_id(&paths).unwrap_or_else(|error| {
            eprintln!("failed to load device id: {error}");
            "unknown-device".to_string()
        });

        crate::i18n::set_language(config.language);
        apply_theme(config.theme, window, cx);

        let (index_cmd_tx, index_cmd_rx) = async_channel::unbounded();
        let (index_evt_tx, index_evt_rx) = async_channel::unbounded();
        let (sync_cmd_tx, sync_cmd_rx) = async_channel::unbounded();
        let (sync_evt_tx, sync_evt_rx) = async_channel::unbounded();
        #[cfg(test)]
        let sync_command_rx = (!workers_enabled).then_some(sync_cmd_rx.clone());
        if workers_enabled {
            let _ = index_worker::spawn(index_cmd_rx, index_evt_tx);
            sync_worker::spawn(sync_cmd_rx, sync_evt_tx);
        } else {
            drop((index_cmd_rx, index_evt_tx, sync_cmd_rx, sync_evt_tx));
        }

        let onboarding_vault_input = {
            let value = config
                .vault
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::i18n::t("onboarding.vault_placeholder"))
                    .default_value(value)
            })
        };

        let focus_handle = cx.focus_handle().tab_stop(true);
        let tree_state = cx.new(|cx| TreeState::new(cx));
        let sidebar_state = cx.new(|_| ResizableState::default());
        let search_state = cx.new(|cx| CommandState::new(window, cx));
        let encryption_panel = cx.new(|cx| EncryptionPanel::new(sync_cmd_tx.clone(), window, cx));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &encryption_panel,
            window,
            |this, _panel, event, window, cx| match event {
                EncryptionPanelEvent::RetryMigrationConfiguration(context) => {
                    this.complete_migration_configuration(context.as_ref().clone(), window, cx);
                }
                EncryptionPanelEvent::RetryContextAdoption(context) => {
                    this.adopt_security_context(context.as_ref().clone(), window, cx);
                }
            },
        ));
        subscriptions.push(
            cx.subscribe(&tree_state, |this, _tree, event: &TreeEvent, cx| {
                match event {
                    TreeEvent::Expanded(id) => {
                        this.collapsed_dirs.remove(id.as_ref());
                    }
                    TreeEvent::Collapsed(id) => {
                        this.collapsed_dirs.insert(id.to_string());
                    }
                }
                this.persist_ui_state();
                cx.notify();
            }),
        );

        subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
            if this.config.theme == ThemePreference::System {
                apply_theme(ThemePreference::System, window, cx);
            }
        }));

        let mut tasks: Vec<Task<()>> = Vec::new();

        // Index worker events -> UI.
        if workers_enabled {
            tasks.push(cx.spawn_in(window, async move |this, cx| {
                while let Ok(event) = index_evt_rx.recv().await {
                    if this
                        .update_in(cx, |app, window, cx| {
                            app.handle_index_event(event, window, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));

            // Sync worker events -> UI.
            tasks.push(cx.spawn_in(window, async move |this, cx| {
                while let Ok(event) = sync_evt_rx.recv().await {
                    if this
                        .update_in(cx, |app, window, cx| {
                            app.handle_sync_event(event, window, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }

        // Scroll/caret synchronization ticker (60 Hz). It only reads when not in split mode.
        tasks.push(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(SCROLL_TICK_MS))
                    .await;
                if this.update(cx, |app, cx| app.sync_scroll_step(cx)).is_err() {
                    break;
                }
            }
        }));

        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_window, cx| {
            let _ = weak.update(cx, |app, cx| app.flush_on_close(cx));
            true
        });

        let mut app = Self {
            paths,
            config: config.clone(),
            device_id,
            focus_handle: focus_handle.clone(),
            vault: None,
            vault_generation: 0,
            watcher: None,
            onboarding_vault_input,
            onboarding_error: None,
            index_commands: index_cmd_tx,
            sync_commands: sync_cmd_tx,
            workers_enabled,
            mode: ViewMode::Source,
            zoom_percent: DEFAULT_ZOOM_PERCENT,
            preview_zoom_percent: DEFAULT_ZOOM_PERCENT,
            zoom_timer_running: false,
            zoom_timer_generation: 0,
            sidebar_visible: true,
            sidebar_width: 264.0,
            sidebar_state,
            tree_state,
            tree_items: Vec::new(),
            notes: Vec::new(),
            dirs: Vec::new(),
            collapsed_dirs: BTreeSet::new(),
            selected_folder: None,
            non_utf8_notes: BTreeSet::new(),
            current: None,
            rename: None,
            save_state: SaveState::Saved,
            external_conflict_open: false,
            image_dialog: None,
            image_dialog_id: None,
            pending_image_drafts: VecDeque::new(),
            search_state,
            search: None,
            title_hits: Vec::new(),
            content_hits: Vec::new(),
            content_query: None,
            search_rows: Vec::new(),
            search_generation: 0,
            sync_status: SyncStatus::Disabled,
            last_sync_report: None,
            pending_plan: None,
            expanded_report_sections: BTreeSet::new(),
            deletion_submitting: false,
            deletion_dialog_id: None,
            report_dialog_id: None,
            restore_in_flight: false,
            indexing: false,
            index_error: None,
            settings_form: None,
            settings_dialog_id: None,
            encryption_panel,
            plaintext_backup_acknowledged: false,
            migration_config_pending: None,
            #[cfg(test)]
            sync_command_rx,
            scroll_sync: ScrollSyncState::default(),
            _tasks: tasks,
            _subscriptions: subscriptions,
        };

        focus_handle.focus(window, cx);
        if let Some(vault) = config.vault.clone()
            && let Err(error) = app.open_vault(vault, window, cx)
        {
            app.onboarding_error =
                Some(format!("{} {}", crate::i18n::t("error.vault_open"), error));
            app.vault = None;
            app.current = None;
        }
        app
    }

    pub(crate) fn flush_on_close(&mut self, cx: &mut Context<Self>) {
        if self.current.as_ref().is_some_and(|note| note.dirty) {
            let _ = self.save_current(cx);
        }
        self.persist_ui_state();
    }

    fn apply_language(&mut self, language: Language, window: &mut Window, cx: &mut Context<Self>) {
        crate::i18n::set_language(language);
        self.onboarding_vault_input.update(cx, |state, cx| {
            state.set_placeholder(crate::i18n::t("onboarding.vault_placeholder"), window, cx);
        });
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.refresh_placeholders(window, cx));
    }

    pub(crate) fn zoom_scale(&self) -> f32 {
        f32::from(self.zoom_percent) / 100.0
    }

    pub(crate) fn preview_zoom_scale(&self) -> f32 {
        f32::from(self.preview_zoom_percent) / 100.0
    }

    /// Apply the current zoom immediately to the preview and discard any pending coalesced step.
    pub(crate) fn sync_preview_zoom(&mut self) {
        self.preview_zoom_percent = self.zoom_percent;
        self.zoom_timer_generation = self.zoom_timer_generation.wrapping_add(1);
        self.zoom_timer_running = false;
    }

    pub(crate) fn set_zoom_percent(&mut self, percent: u16, cx: &mut Context<Self>) {
        let percent = clamp_zoom_percent(percent);
        if self.zoom_percent == percent {
            return;
        }
        self.zoom_percent = percent;
        self.persist_ui_state();

        let preview_visible = self.current.is_some() && self.mode != ViewMode::Source;
        let preview_changed = if !preview_visible || !self.zoom_timer_running {
            self.preview_zoom_percent = percent;
            if preview_visible {
                self.zoom_timer_running = true;
                self.schedule_zoom_coalesce_tick(cx);
            }
            true
        } else {
            false
        };
        // Deferred preview-only steps have nothing new to draw yet.
        if preview_changed || self.mode != ViewMode::Preview {
            cx.notify();
        }
    }

    fn schedule_zoom_coalesce_tick(&mut self, cx: &mut Context<Self>) {
        self.zoom_timer_generation = self.zoom_timer_generation.wrapping_add(1);
        let generation = self.zoom_timer_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(ZOOM_COALESCE_MS))
                .await;
            let _ = this.update(cx, |app, cx| app.on_zoom_coalesce_tick(generation, cx));
        })
        .detach();
    }

    fn on_zoom_coalesce_tick(&mut self, generation: u64, cx: &mut Context<Self>) {
        if self.zoom_timer_generation != generation {
            return;
        }
        if self.preview_zoom_percent == self.zoom_percent {
            self.zoom_timer_running = false;
            return;
        }
        self.preview_zoom_percent = self.zoom_percent;
        self.schedule_zoom_coalesce_tick(cx);
        cx.notify();
    }

    pub(crate) fn persist_ui_state(&self) {
        let Some(vault) = self.vault.as_ref() else {
            return;
        };
        let state = UiState {
            last_note: self.current.as_ref().map(|note| note.rel_path.clone()),
            mode: self.mode,
            zoom_percent: self.zoom_percent,
            sidebar_visible: self.sidebar_visible,
            sidebar_width: self.sidebar_width,
            collapsed_dirs: self.collapsed_dirs.iter().cloned().collect(),
            plaintext_backup_acknowledged: self.plaintext_backup_acknowledged,
        };
        save_ui_state(&vault.ui_state_path, &state);
    }

    fn sync_context(&self) -> SyncContext {
        SyncContext {
            s3: self.config.sync_active().then(|| self.config.s3.clone()),
            vault_root: self.vault.as_ref().map(|vault| vault.root.clone()),
            state_path: self
                .vault
                .as_ref()
                .map(|vault| vault.sync_state_path.clone()),
            device_id: self.device_id.clone(),
            keystore_path: self
                .vault
                .as_ref()
                .map(|vault| self.paths.vault_keystore_path(&vault.root)),
            plaintext_backup_acknowledged: self.plaintext_backup_acknowledged,
        }
    }

    fn close_deletion_dialog(&mut self, window: &mut Window, cx: &mut gpui_kit::App) {
        self.deletion_submitting = false;
        if let Some(id) = self.deletion_dialog_id.take() {
            window.close_dialog_by_id(id, cx);
        }
    }

    fn clear_sync_transients(&mut self, window: &mut Window, cx: &mut gpui_kit::App) {
        self.pending_plan = None;
        self.last_sync_report = None;
        self.expanded_report_sections.clear();
        self.close_deletion_dialog(window, cx);
        if let Some(id) = self.report_dialog_id.take() {
            window.close_dialog_by_id(id, cx);
        }
    }

    fn require_encrypted_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.config.s3.encryption_required {
            return;
        }
        self.config.s3.encryption_required = true;
        if let Err(error) = config::save_config(&self.paths, &self.config) {
            push_notice(
                window,
                cx,
                NotificationType::Warning,
                format!("{} {}", crate::i18n::t("settings.save_failed"), error),
            );
        }
    }

    fn reconfigure_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .encryption_panel
            .read(cx)
            .has_unfinished_committed_operation()
        {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_error(
                    crate::i18n::t("encryption.persistence_retry_change").to_string(),
                    cx,
                );
            });
            return;
        }
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.advance_generation(window, cx));
        self.clear_sync_transients(window, cx);
        let sync_state = self
            .vault
            .as_ref()
            .and_then(|vault| load_sync_state(&vault.sync_state_path).ok());
        let encrypted_local_state = sync_state.as_ref().is_some_and(|state| {
            state.protocol_version == notas_core::sync::ENCRYPTED_MANIFEST_SCHEMA_VERSION
        });
        if encrypted_local_state {
            self.require_encrypted_sync(window, cx);
        }
        let context = self.sync_context();
        self.sync_status = if self.vault.is_none() || !self.config.sync_active() {
            SyncStatus::Disabled
        } else if encrypted_local_state || self.config.s3.encryption_required {
            SyncStatus::Locked
        } else {
            SyncStatus::Idle {
                last_synced_at: sync_state.and_then(|state| state.last_synced_at),
            }
        };
        let _ = self.sync_commands.try_send(SyncCommand::Configure(context));
        cx.notify();
    }

    /// Turn configured sync on or off without discarding S3 settings.
    pub(crate) fn set_sync_enabled(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.config.sync_enabled == enabled
            || !self.config.s3.is_configured()
            || self.restore_in_flight
        {
            cx.notify();
            return;
        }
        if self
            .encryption_panel
            .read(cx)
            .has_unfinished_committed_operation()
        {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_error(
                    crate::i18n::t("encryption.persistence_retry_change").to_string(),
                    cx,
                );
            });
            cx.notify();
            return;
        }
        let previous = self.config.sync_enabled;
        self.config.sync_enabled = enabled;
        if let Err(error) = config::save_config(&self.paths, &self.config) {
            self.config.sync_enabled = previous;
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("settings.save_failed"), error),
            );
            cx.notify();
            return;
        }
        self.reconfigure_sync(window, cx);
    }

    /// Open a vault directory. On error the previous vault (if any) stays untouched.
    pub(crate) fn open_vault(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyResult<()> {
        if self
            .encryption_panel
            .read(cx)
            .has_unfinished_committed_operation()
        {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_error(
                    crate::i18n::t("encryption.persistence_retry_open").to_string(),
                    cx,
                );
            });
            return Err(anyhow!(
                "committed security persistence must finish before opening another vault"
            ));
        }
        // The root is shown in Settings and stored in the configuration, so it is canonicalized
        // without the verbatim `\\?\` prefix that Windows would otherwise add.
        let root = dunce::canonicalize(&path)
            .with_context(|| format!("vault directory does not exist: {}", path.display()))?;
        if !root.is_dir() {
            return Err(anyhow!("vault path is not a directory: {}", root.display()));
        }
        let snapshot = vault::scan_vault(&root).context("failed to scan vault")?;

        if self.current.as_ref().is_some_and(|note| note.dirty)
            && let Err(error) = self.save_current(cx)
        {
            return Err(anyhow!(
                "could not save the current note before switching vaults: {error}"
            ));
        }

        self.current = None;
        self.rename = None;
        self.external_conflict_open = false;
        self.watcher = None;
        self.clear_search();
        self.scroll_sync = ScrollSyncState::default();
        self.non_utf8_notes.clear();
        self.notes = snapshot.notes;
        self.dirs = snapshot.dirs;
        self.vault_generation = self.vault_generation.wrapping_add(1);
        let generation = self.vault_generation;
        self.index_error = None;
        self.indexing = self.workers_enabled;

        let data_dir = self.paths.vault_data_dir(&root);
        let ui_state_path = self.paths.vault_ui_state_path(&root);
        let sync_state_path = self.paths.vault_sync_state_path(&root);
        let index_path = self.paths.vault_index_path(&root);
        let _ = fs::create_dir_all(&data_dir);

        let ui_state = load_ui_state(&ui_state_path);
        self.plaintext_backup_acknowledged = ui_state.plaintext_backup_acknowledged;
        self.mode = ui_state.mode;
        self.zoom_percent = clamp_zoom_percent(ui_state.zoom_percent);
        self.sync_preview_zoom();
        self.sidebar_visible = ui_state.sidebar_visible;
        self.sidebar_width = ui_state
            .sidebar_width
            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        self.collapsed_dirs = ui_state.collapsed_dirs.into_iter().collect();
        self.selected_folder = None;

        self.vault = Some(OpenVault {
            root: root.clone(),
            ui_state_path,
            sync_state_path: sync_state_path.clone(),
        });

        self.rebuild_tree(cx);

        // File watcher + debounced refresh task for this vault generation.
        if self.workers_enabled {
            let (watch_tx, watch_rx) = async_channel::unbounded::<Vec<String>>();
            match VaultWatcher::start(&root, watch_tx) {
                Ok(watcher) => self.watcher = Some(watcher),
                Err(error) => push_notice(
                    window,
                    cx,
                    NotificationType::Warning,
                    format!("{} {error}", crate::i18n::t("error.watcher")),
                ),
            }
            let task = cx.spawn_in(window, async move |this, cx| {
                loop {
                    let Ok(first) = watch_rx.recv().await else {
                        break;
                    };
                    let mut changed = first;
                    cx.background_executor()
                        .timer(Duration::from_millis(WATCH_DEBOUNCE_MS))
                        .await;
                    while let Ok(more) = watch_rx.try_recv() {
                        changed.extend(more);
                    }
                    if this
                        .update_in(cx, |app, window, cx| {
                            app.on_external_changes(generation, changed, window, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            self._tasks.push(task);
        }

        let _ = self.index_commands.try_send(IndexCommand::SetVault {
            root: root.clone(),
            index_path,
        });
        self.reconfigure_sync(window, cx);

        if self.config.vault.as_ref() != Some(&root) {
            self.config.vault = Some(root.clone());
            if let Err(error) = config::save_config(&self.paths, &self.config) {
                push_notice(
                    window,
                    cx,
                    NotificationType::Warning,
                    format!("{} {}", crate::i18n::t("settings.save_failed"), error),
                );
            }
        }

        if let Some(last_note) = ui_state.last_note
            && self.notes.iter().any(|note| note.rel_path == last_note)
        {
            let _ = self.open_note(&last_note, None, window, cx);
        }
        self.persist_ui_state();
        cx.notify();
        Ok(())
    }

    pub(crate) fn close_vault(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .encryption_panel
            .read(cx)
            .has_unfinished_committed_operation()
        {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_error(
                    crate::i18n::t("encryption.persistence_retry_close").to_string(),
                    cx,
                );
            });
            return;
        }
        if self.current.as_ref().is_some_and(|note| note.dirty) {
            let _ = self.save_current(cx);
        }
        self.current = None;
        self.sync_preview_zoom();
        self.rename = None;
        self.watcher = None;
        self.vault = None;
        self.notes.clear();
        self.dirs.clear();
        self.tree_items.clear();
        self.non_utf8_notes.clear();
        self.collapsed_dirs.clear();
        self.selected_folder = None;
        self.clear_search();
        self.vault_generation = self.vault_generation.wrapping_add(1);
        self.clear_sync_transients(window, cx);
        self.sync_status = SyncStatus::Disabled;
        self.plaintext_backup_acknowledged = false;
        self.indexing = false;
        self.tree_state
            .update(cx, |state, cx| state.set_items(Vec::new(), cx));
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.advance_generation(window, cx));
        let _ = self
            .sync_commands
            .try_send(SyncCommand::Configure(SyncContext::default()));
        cx.notify();
    }

    /// Rebuild the flattened tree from `self.dirs` and `self.notes`.
    pub(crate) fn rebuild_tree(&mut self, cx: &mut Context<Self>) {
        let previous_selection = self
            .tree_state
            .read(cx)
            .selected_item()
            .map(|item| item.id.to_string());
        let mut root = FolderNode::default();
        for dir in &self.dirs {
            let mut node = &mut root;
            for part in dir.split('/') {
                node = node.subfolders.entry(part.to_string()).or_default();
            }
        }
        for note in &self.notes {
            let dir = note.rel_path.rsplit_once('/').map(|(dir, _)| dir);
            let mut node = &mut root;
            if let Some(dir) = dir {
                for part in dir.split('/') {
                    if !node.subfolders.contains_key(part) {
                        node.subfolders
                            .insert(part.to_string(), FolderNode::default());
                    }
                    node = node.subfolders.get_mut(part).expect("folder node exists");
                }
            }
            let label = vault::note_title(&note.rel_path);
            let disabled = self.non_utf8_notes.contains(&note.rel_path);
            node.notes.push((note.rel_path.clone(), label, disabled));
        }
        let items = tree_items_from_nodes(root, "", &self.collapsed_dirs);
        self.tree_state
            .update(cx, |state, cx| state.set_items(items.clone(), cx));
        let selected_id = previous_selection
            .or_else(|| self.current.as_ref().map(|note| note.rel_path.clone()))
            .or_else(|| self.selected_folder.clone());
        if let Some(item) = selected_id.and_then(|id| find_tree_item(&items, &id)) {
            self.tree_state
                .update(cx, |state, cx| state.set_selected_item(Some(&item), cx));
        }
        self.tree_items = items;
    }

    pub(crate) fn refresh_vault_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        match vault::scan_vault(&root) {
            Ok(snapshot) => {
                self.notes = snapshot.notes;
                self.dirs = snapshot.dirs;
                if let Some(folder) = &self.selected_folder
                    && !self.dirs.contains(folder)
                {
                    self.selected_folder = None;
                }
                self.rebuild_tree(cx);
                let _ = self
                    .index_commands
                    .try_send(IndexCommand::SyncVault { force: false });
            }
            Err(error) => {
                eprintln!("failed to rescan vault: {error}");
            }
        }
    }

    // ---------------------------------------------------------------------
    // Notes and editor lifecycle
    // ---------------------------------------------------------------------

    fn create_editor(
        content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorState> {
        let highlight = content.len() <= EDITOR_HIGHLIGHT_MAX_BYTES;
        cx.new(|cx| {
            let state = EditorState::new(window, cx)
                .soft_wrap(true)
                .line_number(false)
                .folding(false)
                .tab_size(TabSize {
                    tab_size: 4,
                    hard_tabs: false,
                })
                .auto_close(false)
                .smart_indent(false);
            let state = if highlight {
                state.language("markdown")
            } else {
                state
            };
            state.default_value(content)
        })
    }

    /// Open a note. When `goto_offset` is provided the caret and preview jump to that byte offset.
    pub(crate) fn open_note(
        &mut self,
        rel: &str,
        goto_offset: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return false;
        };
        if let Some(current) = self.current.as_ref()
            && current.rel_path == rel
        {
            if let Some(offset) = goto_offset {
                self.goto_source_offset(offset, window, cx);
            } else {
                let editor = current.editor.clone();
                editor.update(cx, |state, cx| state.focus(window, cx));
            }
            return true;
        }
        if self.current.as_ref().is_some_and(|note| note.dirty)
            && let Err(error) = self.save_current(cx)
        {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("error.save_note"), error),
            );
            return false;
        }
        let content = match vault::read_note(&root, rel) {
            Ok(content) => content,
            Err(VaultError::NotUtf8(_)) => {
                self.non_utf8_notes.insert(rel.to_string());
                self.rebuild_tree(cx);
                push_notice(
                    window,
                    cx,
                    NotificationType::Warning,
                    crate::i18n::t("error.non_utf8"),
                );
                return false;
            }
            Err(error) => {
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("error.open_note"), error),
                );
                return false;
            }
        };

        let defer_preview = self.mode == ViewMode::Source && goto_offset.is_none();
        let editor = Self::create_editor(&content, window, cx);
        let preview = cx.new(|cx| {
            let initial = if defer_preview { "" } else { content.as_str() };
            TextViewState::markdown(initial, cx)
                .scrollable(true)
                .hit_testable(true)
        });
        let mermaid = cx.new(|cx| MermaidState::new(&preview, cx));
        let subscription = cx.subscribe_in(
            &editor,
            window,
            |this, editor, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.on_editor_changed(editor, window, cx),
                InputEvent::Blur if this.current.as_ref().is_some_and(|note| note.dirty) => {
                    let _ = this.save_current(cx);
                }
                _ => {}
            },
        );

        let hash = content_hash(&content);
        self.current = Some(OpenNote {
            rel_path: rel.to_string(),
            editor: editor.clone(),
            preview,
            mermaid,
            dirty: false,
            deleted_on_disk: false,
            last_saved_hash: hash,
            preview_revision: 0,
            preview_applied_revision: (!defer_preview).then_some(0),
            save_revision: 0,
            _editor_subscription: subscription,
        });
        self.save_state = SaveState::Saved;
        self.selected_folder = rel.rsplit_once('/').map(|(dir, _)| dir.to_string());
        self.scroll_sync = ScrollSyncState::default();
        self.sync_preview_zoom();
        if let Some(item) = find_tree_item(&self.tree_items, rel) {
            self.tree_state
                .update(cx, |state, cx| state.set_selected_item(Some(&item), cx));
        }
        editor.update(cx, |state, cx| state.focus(window, cx));
        if let Some(offset) = goto_offset {
            self.goto_source_offset(offset, window, cx);
        }
        self.persist_ui_state();
        cx.notify();
        true
    }

    pub(crate) fn goto_source_offset(
        &mut self,
        offset: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self.current.as_ref() else {
            return;
        };
        let editor = note.editor.clone();
        let preview = note.preview.clone();
        let mut clamped = offset;
        editor.update(cx, |state, cx| {
            let safe = clamp_editor_offset(state, offset);
            clamped = safe;
            state.set_selected_range(safe..safe, cx);
            scroll_editor_to_source_offset(state, safe, cx);
            state.focus(window, cx);
        });
        preview.update(cx, |state, cx| {
            reveal_preview_source_offset(state, clamped, cx)
        });
        let position = {
            let state = editor.read(cx);
            editor_offset_position(state, clamped)
        };
        self.scroll_sync = ScrollSyncState {
            last_caret: Some(clamped),
            last_position: position,
            suppress_until: Some(Instant::now() + Duration::from_millis(SCROLL_SUPPRESS_MS)),
            ..Default::default()
        };
        cx.notify();
    }

    pub(crate) fn on_editor_changed(
        &mut self,
        editor: &Entity<EditorState>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refresh_preview = self.mode != ViewMode::Source;
        let Some(note) = self.current.as_mut() else {
            return;
        };
        if note.editor != *editor {
            return;
        }
        note.dirty = true;
        note.preview_revision = note.preview_revision.wrapping_add(1);
        note.save_revision = note.save_revision.wrapping_add(1);
        let preview_revision = note.preview_revision;
        let save_revision = note.save_revision;
        let deleted = note.deleted_on_disk;
        self.save_state = if deleted {
            SaveState::DeletedOnDisk
        } else {
            SaveState::Dirty
        };
        {
            let state = editor.read(cx);
            let caret = state.selected_range().start;
            self.scroll_sync.last_position = editor_offset_position(state, caret);
        }

        // Debounced preview refresh; the hidden preview is refreshed when shown.
        if refresh_preview {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(PREVIEW_DEBOUNCE_MS))
                    .await;
                let _ = this.update(cx, |app, cx| app.apply_preview_update(preview_revision, cx));
            })
            .detach();
        }

        // Debounced autosave.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(AUTOSAVE_DEBOUNCE_MS))
                .await;
            let _ = this.update(cx, |app, cx| app.maybe_autosave(save_revision, cx));
        })
        .detach();

        cx.notify();
    }

    pub(crate) fn apply_markdown_format(
        &mut self,
        format: MarkdownFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.current.as_ref().map(|note| note.editor.clone()) else {
            return;
        };
        if self.mode == ViewMode::Preview {
            self.set_mode(ViewMode::Source, window, cx);
        }
        let MarkdownEdit {
            range,
            text,
            selection,
        } = {
            let state = editor.read(cx);
            let source = state.text().to_string();
            markdown_edit(&source, state.selected_range(), format)
        };
        editor.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
            state.replace(text, window, cx);
            state.set_selected_range(selection, cx);
            state.focus(window, cx);
        });
        self.on_editor_changed(&editor, window, cx);
    }

    pub(crate) fn apply_preview_update(&mut self, revision: u64, cx: &mut Context<Self>) {
        let Some(note) = self.current.as_ref() else {
            return;
        };
        if note.preview_revision != revision {
            return;
        }
        let editor = note.editor.clone();
        let preview = note.preview.clone();
        let source = editor.read(cx).text().to_string();
        preview.update(cx, |state, cx| {
            state.set_text(&source, cx);
        });
        if let Some(note) = self.current.as_mut()
            && note.preview_revision == revision
        {
            note.preview_applied_revision = Some(revision);
        }
    }

    fn maybe_autosave(&mut self, revision: u64, cx: &mut Context<Self>) {
        let Some(note) = self.current.as_ref() else {
            return;
        };
        if note.save_revision != revision || !note.dirty {
            return;
        }
        if let Err(error) = self.save_current(cx) {
            self.save_state = SaveState::Error(error.clone());
            cx.notify();
        }
    }

    /// Save the current note to disk atomically. Returns an error message on failure.
    pub(crate) fn save_current(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let (root, rel, content) = {
            let Some(vault) = self.vault.as_ref() else {
                return Ok(());
            };
            let Some(note) = self.current.as_ref() else {
                return Ok(());
            };
            (
                vault.root.clone(),
                note.rel_path.clone(),
                note.editor.read(cx).text().to_string(),
            )
        };
        vault::atomic_write_note(&root, &rel, &content).map_err(|error| error.to_string())?;
        let hash = content_hash(&content);
        if let Some(note) = self.current.as_mut() {
            note.dirty = false;
            note.deleted_on_disk = false;
            note.last_saved_hash = hash;
        }
        self.save_state = SaveState::Saved;
        let _ = self
            .index_commands
            .try_send(IndexCommand::SyncVault { force: false });
        let _ = self.sync_commands.try_send(SyncCommand::Trigger);
        cx.notify();
        Ok(())
    }

    pub(crate) fn new_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        let dir = self.selected_folder.clone();
        let dir = dir.filter(|dir| root.join(dir).is_dir());
        match vault::create_note(&root, dir.as_deref()) {
            Ok(rel) => {
                self.refresh_vault_snapshot(cx);
                if self.open_note(&rel, None, window, cx) {
                    let _ = self
                        .index_commands
                        .try_send(IndexCommand::SyncVault { force: false });
                    let _ = self.sync_commands.try_send(SyncCommand::Trigger);
                    self.persist_ui_state();
                }
            }
            Err(error) => push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("error.create_note"), error),
            ),
        }
    }

    pub(crate) fn new_note_in_folder(
        &mut self,
        folder: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if folder.is_some() {
            self.selected_folder = folder;
        }
        self.new_note(window, cx);
    }

    pub(crate) fn open_new_folder_dialog(
        &mut self,
        parent: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        let parent = parent.filter(|dir| root.join(dir).is_dir());
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("folder.name_placeholder"))
        });
        let initial_focus = Cell::new(true);
        let app = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                input.update(cx, |state, cx| state.focus(window, cx));
            }
            let ok_app = app.clone();
            let ok_input = input.clone();
            let ok_parent = parent.clone();
            let create_app = app.clone();
            let create_input = input.clone();
            let create_parent = parent.clone();
            dialog
                .title(crate::i18n::t("folder.new_title"))
                .on_ok(move |_, window, cx| {
                    let name = ok_input.read(cx).value().to_string();
                    ok_app
                        .update(cx, |app, cx| {
                            app.create_folder(ok_parent.as_deref(), &name, window, cx)
                        })
                        .unwrap_or(false)
                })
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(crate::i18n::new_folder_location(parent.as_deref())),
                        )
                        .child(div().text_sm().child(crate::i18n::t("folder.name_label")))
                        .child(Input::new(&input).id("new-folder-input")),
                )
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            Button::new("new-folder-cancel")
                                .label(crate::i18n::t("common.cancel"))
                                .outline()
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("new-folder-create")
                                .label(crate::i18n::t("common.create"))
                                .primary()
                                .on_click(move |_, window, cx| {
                                    let name = create_input.read(cx).value().to_string();
                                    let created = create_app
                                        .update(cx, |app, cx| {
                                            app.create_folder(
                                                create_parent.as_deref(),
                                                &name,
                                                window,
                                                cx,
                                            )
                                        })
                                        .unwrap_or(false);
                                    if created {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
        });
    }

    fn create_folder(
        &mut self,
        parent: Option<&str>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return false;
        };
        match vault::create_folder(&root, parent, name) {
            Ok(rel) => {
                for (index, _) in rel.match_indices('/') {
                    self.collapsed_dirs.remove(&rel[..index]);
                }
                self.selected_folder = Some(rel.clone());
                self.refresh_vault_snapshot(cx);
                if let Some(item) = find_tree_item(&self.tree_items, &rel) {
                    self.tree_state
                        .update(cx, |state, cx| state.set_selected_item(Some(&item), cx));
                }
                self.persist_ui_state();
                cx.notify();
                true
            }
            Err(error) => {
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("error.create_folder"), error),
                );
                false
            }
        }
    }

    // ---------------------------------------------------------------------
    // Rename
    // ---------------------------------------------------------------------

    pub(crate) fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(note) = self.current.as_ref() else {
            return;
        };
        let target = note.rel_path.clone();
        let filename = target.rsplit('/').next().unwrap_or(&target).to_string();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("rename.placeholder"))
                .default_value(filename)
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, _state, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.commit_rename(window, cx),
                InputEvent::Blur => this.cancel_rename(cx),
                _ => {}
            },
        );
        input.update(cx, |state, cx| {
            state.focus(window, cx);
            state.select_all(window, cx);
        });
        self.rename = Some(RenameState {
            target,
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(crate) fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.rename.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = self.rename.as_ref() else {
            return;
        };
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        let target = rename.target.clone();
        let value = rename.input.read(cx).value().to_string();
        match vault::rename_note(&root, &target, &value) {
            Ok(new_rel) => {
                self.rename = None;
                if let Some(note) = self.current.as_mut()
                    && note.rel_path == target
                {
                    note.rel_path = new_rel.clone();
                }
                self.selected_folder = new_rel.rsplit_once('/').map(|(dir, _)| dir.to_string());
                self.refresh_vault_snapshot(cx);
                if let Some(note) = self.current.as_ref() {
                    let editor = note.editor.clone();
                    editor.update(cx, |state, cx| state.focus(window, cx));
                }
                if let Some(item) = find_tree_item(&self.tree_items, &new_rel) {
                    self.tree_state
                        .update(cx, |state, cx| state.set_selected_item(Some(&item), cx));
                }
                let _ = self
                    .index_commands
                    .try_send(IndexCommand::SyncVault { force: false });
                let _ = self.sync_commands.try_send(SyncCommand::Trigger);
                self.persist_ui_state();
                cx.notify();
            }
            Err(error) => {
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("error.rename_note"), error),
                );
                cx.notify();
            }
        }
    }

    // ---------------------------------------------------------------------
    // Delete
    // ---------------------------------------------------------------------

    pub(crate) fn confirm_delete_note(
        &mut self,
        rel: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
        let title = crate::i18n::delete_title(&name);
        let app = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let app = app.clone();
            let rel = rel.clone();
            alert
                .title(title.clone())
                .description(crate::i18n::t("delete.description"))
                .confirm()
                .show_cancel(true)
                .ok_text(crate::i18n::t("common.delete"))
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(crate::i18n::t("common.cancel"))
                .on_ok(move |_, window, cx| {
                    let _ = app.update(cx, |app, cx| {
                        app.perform_delete(&rel, window, cx);
                    });
                    true
                })
        });
    }

    fn perform_delete(&mut self, rel: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        match vault::trash_note(&root, rel) {
            Ok(()) => {
                if self
                    .current
                    .as_ref()
                    .is_some_and(|note| note.rel_path == rel)
                {
                    self.current = None;
                    self.save_state = SaveState::Saved;
                    self.rename = None;
                    self.focus_handle.focus(window, cx);
                }
                self.refresh_vault_snapshot(cx);
                let _ = self.sync_commands.try_send(SyncCommand::Trigger);
                self.persist_ui_state();
                cx.notify();
            }
            Err(error) => {
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("delete.failed"), error),
                );
            }
        }
    }

    // ---------------------------------------------------------------------
    // External changes and conflict resolution
    // ---------------------------------------------------------------------

    pub(crate) fn on_external_changes(
        &mut self,
        generation: u64,
        _changed: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.vault_generation || self.vault.is_none() {
            return;
        }
        self.check_current_against_disk(window, cx);
        self.refresh_vault_snapshot(cx);
        let _ = self.sync_commands.try_send(SyncCommand::Trigger);
        cx.notify();
    }

    fn check_current_against_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        let Some(note) = self.current.as_ref() else {
            return;
        };
        let rel = note.rel_path.clone();
        let Ok(rel_path) = vault::validate_rel_path(&rel) else {
            return;
        };
        let abs = root.join(rel_path);
        match fs::read(&abs) {
            Ok(bytes) => {
                let Ok(disk_content) = String::from_utf8(bytes) else {
                    return;
                };
                let disk_hash = content_hash(&disk_content);
                let (dirty, deleted_on_disk, last_hash) = {
                    let note = self.current.as_ref().unwrap();
                    (
                        note.dirty,
                        note.deleted_on_disk,
                        note.last_saved_hash.clone(),
                    )
                };
                if disk_hash != last_hash {
                    if dirty || deleted_on_disk {
                        if !self.external_conflict_open {
                            self.external_conflict_open = true;
                            self.open_external_conflict_dialog(rel, disk_content, window, cx);
                        }
                    } else {
                        let note = self.current.as_mut().unwrap();
                        note.editor.update(cx, |state, cx| {
                            state.set_value(disk_content.clone(), window, cx)
                        });
                        note.preview
                            .update(cx, |state, cx| state.set_text(&disk_content, cx));
                        note.preview_applied_revision = Some(note.preview_revision);
                        note.last_saved_hash = disk_hash;
                        note.deleted_on_disk = false;
                        note.dirty = false;
                        self.save_state = SaveState::Saved;
                        self.scroll_sync = ScrollSyncState {
                            suppress_until: Some(
                                Instant::now() + Duration::from_millis(SCROLL_SUPPRESS_MS),
                            ),
                            ..Default::default()
                        };
                    }
                } else if deleted_on_disk {
                    let note = self.current.as_mut().unwrap();
                    note.deleted_on_disk = false;
                    self.save_state = if note.dirty {
                        SaveState::Dirty
                    } else {
                        SaveState::Saved
                    };
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let note = self.current.as_mut().unwrap();
                note.deleted_on_disk = true;
                self.save_state = SaveState::DeletedOnDisk;
            }
            Err(_) => {}
        }
    }

    fn open_external_conflict_dialog(
        &mut self,
        rel: String,
        disk_content: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let reload_app = app.clone();
            let reload_rel = rel.clone();
            let reload_disk = disk_content.clone();
            let keep_app = app.clone();
            let both_app = app.clone();
            let both_rel = rel.clone();
            let both_disk = disk_content.clone();
            dialog
                .title(crate::i18n::t("conflict.title"))
                .close_button(false)
                .overlay_closable(false)
                .keyboard(false)
                .w(px(560.))
                .child(crate::i18n::t("conflict.description"))
                .footer(
                    DialogFooter::new()
                        .gap_2()
                        .child(
                            Button::new("conflict-reload")
                                .label(crate::i18n::t("conflict.reload"))
                                .outline()
                                .on_click(move |_, window, cx| {
                                    let rel = reload_rel.clone();
                                    let disk = reload_disk.clone();
                                    let _ = reload_app.update(cx, |app, cx| {
                                        app.resolve_conflict_reload(&rel, &disk, window, cx);
                                    });
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("conflict-keep")
                                .label(crate::i18n::t("conflict.keep"))
                                .outline()
                                .on_click(move |_, window, cx| {
                                    let _ = keep_app.update(cx, |app, cx| {
                                        app.resolve_conflict_keep(window, cx);
                                    });
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("conflict-both")
                                .label(crate::i18n::t("conflict.save_both"))
                                .primary()
                                .on_click(move |_, window, cx| {
                                    let rel = both_rel.clone();
                                    let disk = both_disk.clone();
                                    let _ = both_app.update(cx, |app, cx| {
                                        app.resolve_conflict_save_both(&rel, &disk, window, cx);
                                    });
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    fn resolve_conflict_reload(
        &mut self,
        rel: &str,
        disk_content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(note) = self.current.as_mut() {
            if note.rel_path != rel {
                return;
            }
            note.editor.update(cx, |state, cx| {
                state.set_value(disk_content.to_string(), window, cx)
            });
            note.preview
                .update(cx, |state, cx| state.set_text(disk_content, cx));
            note.preview_applied_revision = Some(note.preview_revision);
            note.last_saved_hash = content_hash(disk_content);
            note.dirty = false;
            note.deleted_on_disk = false;
            note.editor.update(cx, |state, cx| state.focus(window, cx));
        }
        self.external_conflict_open = false;
        self.save_state = SaveState::Saved;
        self.scroll_sync = ScrollSyncState {
            suppress_until: Some(Instant::now() + Duration::from_millis(SCROLL_SUPPRESS_MS)),
            ..Default::default()
        };
        cx.notify();
    }

    fn resolve_conflict_keep(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.external_conflict_open = false;
        if let Err(error) = self.save_current(cx) {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("error.save_note"), error),
            );
        }
        cx.notify();
    }

    fn resolve_conflict_save_both(
        &mut self,
        rel: &str,
        disk_content: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        let local_content = match self.current.as_ref() {
            Some(note) if note.rel_path == rel => note.editor.read(cx).text().to_string(),
            _ => return,
        };
        let taken: BTreeSet<String> = self
            .notes
            .iter()
            .map(|note| note.rel_path.clone())
            .chain(self.current.iter().map(|note| note.rel_path.clone()))
            .collect();
        let conflict_rel = conflict_copy_rel_path(rel, &self.device_id, now_secs(), &taken);
        if let Err(error) = vault::atomic_write_note(&root, &conflict_rel, &local_content) {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("error.save_note"), error),
            );
        } else {
            if let Some(note) = self.current.as_mut() {
                note.editor.update(cx, |state, cx| {
                    state.set_value(disk_content.to_string(), window, cx)
                });
                note.preview
                    .update(cx, |state, cx| state.set_text(disk_content, cx));
                note.preview_applied_revision = Some(note.preview_revision);
                note.last_saved_hash = content_hash(disk_content);
                note.dirty = false;
                note.deleted_on_disk = false;
                note.editor.update(cx, |state, cx| state.focus(window, cx));
            }
            self.save_state = SaveState::Saved;
            self.refresh_vault_snapshot(cx);
            let _ = self
                .index_commands
                .try_send(IndexCommand::SyncVault { force: false });
            let _ = self.sync_commands.try_send(SyncCommand::Trigger);
            push_notice(
                window,
                cx,
                NotificationType::Info,
                crate::i18n::t("conflict.both_saved"),
            );
        }
        self.external_conflict_open = false;
        self.scroll_sync = ScrollSyncState {
            suppress_until: Some(Instant::now() + Duration::from_millis(SCROLL_SUPPRESS_MS)),
            ..Default::default()
        };
        cx.notify();
    }

    // ---------------------------------------------------------------------
    // Preview interactions
    // ---------------------------------------------------------------------

    pub(crate) fn toggle_task(
        &mut self,
        event: &gpui_kit::component::text::TaskToggleEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self.current.as_ref() else {
            return;
        };
        let editor = note.editor.clone();
        let marker = if event.checked() { "[x]" } else { "[ ]" };
        let range = event.marker_range();
        editor.update(cx, |state, cx| {
            let len = state.text().len();
            if range.start > range.end || range.end > len {
                return;
            }
            state.set_selected_range(range.clone(), cx);
            state.replace(marker, window, cx);
        });
        self.on_editor_changed(&editor, window, cx);
    }

    /// A click in the preview maps back to a source byte offset. Move the editor caret there
    /// and scroll the matching source line into view without stealing focus from the preview.
    pub(crate) fn on_preview_click(
        &mut self,
        offset: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self.current.as_ref() else {
            return;
        };
        let editor = note.editor.clone();
        let mut caret = offset;
        editor.update(cx, |state, cx| {
            let safe = clamp_editor_offset(state, offset);
            caret = safe;
            state.set_selected_range(safe..safe, cx);
            scroll_editor_to_source_offset(state, safe, cx);
        });
        let position = {
            let state = editor.read(cx);
            editor_offset_position(state, caret)
        };
        self.scroll_sync.last_position = position;
        self.scroll_sync.last_caret = Some(caret);
        self.scroll_sync.last_editor_anchor = None;
        self.scroll_sync.last_preview_anchor = None;
        self.scroll_sync.suppress_until =
            Some(Instant::now() + Duration::from_millis(SCROLL_SUPPRESS_MS));
        cx.notify();
    }

    pub(crate) fn handle_link_click(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = url.trim();
        if url.is_empty() || url.starts_with('#') {
            return;
        }
        if url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:") {
            cx.open_url(url);
            return;
        }
        // Resolve a relative Markdown link inside the vault.
        let Some(root) = self.vault.as_ref().map(|vault| vault.root.clone()) else {
            return;
        };
        let Some(current_rel) = self.current.as_ref().map(|note| note.rel_path.clone()) else {
            return;
        };
        let without_fragment = url.split(['#', '?']).next().unwrap_or(url);
        if without_fragment.is_empty() {
            return;
        }
        let decoded = without_fragment.replace("%20", " ");
        let mut parts: Vec<String> = Vec::new();
        if decoded.starts_with('/') {
            // Vault-root-relative link.
        } else if let Some((dir, _)) = current_rel.rsplit_once('/') {
            parts.extend(dir.split('/').map(|part| part.to_string()));
        }
        for part in decoded.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() {
                        return;
                    }
                }
                other => parts.push(other.to_string()),
            }
        }
        if parts.is_empty() {
            return;
        }
        let rel = parts.join("/");
        if !vault::is_markdown_filename(&rel) {
            return;
        }
        let abs = root.join(&rel);
        if !abs.is_file() {
            push_notice(
                window,
                cx,
                NotificationType::Warning,
                crate::i18n::t("error.link_missing"),
            );
            return;
        }
        self.open_note(&rel, None, window, cx);
    }

    // ---------------------------------------------------------------------
    // Search overlay
    // ---------------------------------------------------------------------

    pub(crate) fn open_search(
        &mut self,
        scope: SearchScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.vault.is_none() {
            return;
        }
        self.clear_search();
        self.search = Some(SearchOverlay {
            scope,
            query: String::new(),
            loading: false,
            error: None,
        });
        self.refresh_title_hits();
        self.sync_search_rows();
        self.search_state.update(cx, |state, cx| {
            state.set_query("", window, cx);
            state.set_loading(false, window, cx);
        });
        self.search_state
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn close_search(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.clear_search();
            if let Some(window) = window {
                if let Some(note) = self.current.as_ref() {
                    let editor = note.editor.clone();
                    editor.update(cx, |state, cx| state.focus(window, cx));
                } else {
                    self.focus_handle.focus(window, cx);
                }
            }
            cx.notify();
        }
    }

    /// Drop the overlay and cached results, invalidating any in-flight search.
    fn clear_search(&mut self) {
        self.search = None;
        self.search_generation = self.search_generation.wrapping_add(1);
        self.title_hits.clear();
        self.content_hits.clear();
        self.content_query = None;
        self.search_rows.clear();
    }

    pub(crate) fn set_search_scope(
        &mut self,
        scope: SearchScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(overlay) = self.search.as_ref() else {
            return;
        };
        if overlay.scope != scope {
            let query = overlay.query.trim().to_string();
            if let Some(overlay) = self.search.as_mut() {
                overlay.scope = scope;
            }
            let needs_content = scope.needs_content()
                && !query.is_empty()
                && (self.content_query.as_deref() != Some(query.as_str())
                    || self
                        .search
                        .as_ref()
                        .is_some_and(|overlay| overlay.error.is_some()));
            if needs_content {
                self.start_content_search(self.search_generation, query, false, window, cx);
            }
            self.refresh_title_hits();
            self.sync_search_rows();
            self.sync_search_loading(window, cx);
        }
        self.search_state
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn on_search_query(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(overlay) = self.search.as_mut() else {
            return;
        };
        if overlay.query == query {
            return;
        }
        overlay.query = query.to_string();
        overlay.loading = false;
        overlay.error = None;
        let needs_content = overlay.scope.needs_content();
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        self.content_query = None;
        self.content_hits.clear();
        let trimmed = query.trim().to_string();
        if needs_content && !trimmed.is_empty() {
            self.start_content_search(generation, trimmed, true, window, cx);
        } else {
            self.search_state
                .update(cx, |state, cx| state.set_loading(false, window, cx));
        }
        self.refresh_title_hits();
        self.sync_search_rows();
        cx.notify();
    }

    /// Start (or restart) the background content search for `query`. With `debounce`,
    /// the command is sent after SEARCH_DEBOUNCE_MS so rapid typing stays cheap.
    fn start_content_search(
        &mut self,
        generation: u64,
        query: String,
        debounce: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if query.is_empty() {
            return;
        }
        if let Some(overlay) = self.search.as_mut() {
            overlay.error = None;
            overlay.loading = true;
        }
        self.content_query = Some(query.clone());
        self.content_hits.clear();
        self.search_state
            .update(cx, |state, cx| state.set_loading(true, window, cx));
        if debounce {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                    .await;
                let _ = this.update(cx, |app, cx| {
                    app.dispatch_content_search(generation, &query, cx);
                });
            })
            .detach();
        } else {
            self.dispatch_content_search(generation, &query, cx);
        }
    }

    fn dispatch_content_search(&mut self, generation: u64, query: &str, cx: &mut Context<Self>) {
        let active = self.search.as_ref().is_some_and(|overlay| {
            overlay.query.trim() == query && self.content_query.as_deref() == Some(query)
        });
        if !active || self.search_generation != generation {
            return;
        }
        if self
            .index_commands
            .try_send(IndexCommand::Search {
                generation,
                query: query.to_string(),
                limit: INDEX_BATCH_LIMIT,
            })
            .is_err()
        {
            if let Some(overlay) = self.search.as_mut() {
                overlay.loading = false;
                overlay.error = Some(crate::i18n::t("error.worker_stopped").to_string());
            }
            self.sync_search_rows();
        }
        cx.notify();
    }

    fn refresh_title_hits(&mut self) {
        let Some(overlay) = self.search.as_ref() else {
            self.title_hits.clear();
            return;
        };
        if overlay.scope.needs_titles() {
            self.title_hits = search::fuzzy_title_hits(
                &self.notes,
                &self.non_utf8_notes,
                &overlay.query,
                INDEX_BATCH_LIMIT,
            );
        } else {
            self.title_hits.clear();
        }
    }

    fn sync_search_rows(&mut self) {
        let Some(overlay) = self.search.as_ref() else {
            self.search_rows.clear();
            return;
        };
        self.search_rows = search::visible_rows(
            overlay.scope,
            &self.title_hits,
            &self.content_hits,
            &overlay.query,
        );
    }

    fn sync_search_loading(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let show_loading = self
            .search
            .as_ref()
            .is_some_and(|overlay| overlay.scope.needs_content() && overlay.loading);
        self.search_state
            .update(cx, |state, cx| state.set_loading(show_loading, window, cx));
    }

    pub(crate) fn on_search_confirm(
        &mut self,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.search_rows.get(row).cloned() else {
            return;
        };
        self.close_search(None, cx);
        self.open_note(&row.path, row.offset, window, cx);
    }

    // ---------------------------------------------------------------------
    // Worker events
    // ---------------------------------------------------------------------

    pub(crate) fn handle_index_event(
        &mut self,
        event: IndexEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            IndexEvent::Opened => {
                self.indexing = true;
            }
            IndexEvent::Synced { report } => {
                self.indexing = false;
                self.index_error = None;
                let new_non_utf8: BTreeSet<String> =
                    report.non_utf8_paths.iter().cloned().collect();
                if new_non_utf8 != self.non_utf8_notes {
                    self.non_utf8_notes = new_non_utf8;
                    self.rebuild_tree(cx);
                }
                if self.search.is_some() {
                    if report.added + report.updated + report.removed > 0 {
                        self.content_query = None;
                        self.content_hits.clear();
                        let query = self
                            .search
                            .as_ref()
                            .map(|overlay| overlay.query.trim().to_string())
                            .unwrap_or_default();
                        let generation = self.search_generation;
                        let needs_content = self
                            .search
                            .as_ref()
                            .is_some_and(|overlay| overlay.scope.needs_content())
                            && !query.is_empty();
                        if needs_content {
                            self.start_content_search(generation, query, false, window, cx);
                        } else if let Some(overlay) = self.search.as_mut() {
                            overlay.loading = false;
                            overlay.error = None;
                        }
                    }
                    self.refresh_title_hits();
                    self.sync_search_rows();
                    self.sync_search_loading(window, cx);
                }
                cx.notify();
            }
            IndexEvent::SearchResults {
                generation,
                query,
                hits,
            } => {
                let active = self.search.as_ref().is_some_and(|overlay| {
                    overlay.query.trim() == query
                        && self.content_query.as_deref() == Some(query.as_str())
                });
                if active && generation == self.search_generation {
                    if let Some(overlay) = self.search.as_mut() {
                        overlay.loading = false;
                        overlay.error = None;
                    }
                    self.content_query = Some(query);
                    self.content_hits = hits;
                    self.sync_search_rows();
                    self.search_state
                        .update(cx, |state, cx| state.set_loading(false, window, cx));
                    cx.notify();
                }
            }
            IndexEvent::SearchFailed {
                generation,
                query,
                message,
            } => {
                let active = self.search.as_ref().is_some_and(|overlay| {
                    overlay.query.trim() == query
                        && self.content_query.as_deref() == Some(query.as_str())
                });
                if active && generation == self.search_generation {
                    self.content_hits.clear();
                    self.content_query = Some(query);
                    if let Some(overlay) = self.search.as_mut() {
                        overlay.loading = false;
                        overlay.error = Some(message);
                    }
                    self.sync_search_rows();
                    self.search_state
                        .update(cx, |state, cx| state.set_loading(false, window, cx));
                    cx.notify();
                }
            }
            IndexEvent::Error { message } => {
                self.indexing = false;
                self.index_error = Some(message.clone());
                push_notice(
                    window,
                    cx,
                    NotificationType::Warning,
                    format!("{} {}", crate::i18n::t("error.index"), message),
                );
                cx.notify();
            }
        }
    }

    fn push_sync_report_notification(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        report: &SyncReport,
    ) {
        struct SyncReportNotification;

        let app = cx.entity().downgrade();
        let needs_review = report.conflicts > 0 || report.deletions_kept > 0;
        let notification = Notification::new()
            .id::<SyncReportNotification>()
            .title(crate::i18n::t(if needs_review {
                "sync.report.review"
            } else {
                "sync.report.complete"
            }))
            .message(crate::i18n::sync_report_summary(report))
            .with_type(if needs_review {
                NotificationType::Warning
            } else {
                NotificationType::Success
            })
            .action(move |_, _, cx| {
                let app = app.clone();
                Button::new("sync-report-view")
                    .label(crate::i18n::t("sync.report.view"))
                    .outline()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.dismiss(window, cx);
                        let _ = app.update(cx, |app, cx| app.open_sync_report(window, cx));
                    }))
            });
        window.push_notification(notification, cx);
    }

    fn push_deletion_notification(&self, window: &mut Window, cx: &mut Context<Self>) {
        let app = cx.entity().downgrade();
        let notification = Notification::warning(crate::i18n::t("sync.deletions.notification"))
            .action(move |_, _, cx| {
                let app = app.clone();
                Button::new("sync-deletions-review")
                    .label(crate::i18n::t("sync.deletions.review"))
                    .outline()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.dismiss(window, cx);
                        let _ = app.update(cx, |app, cx| app.open_deletion_dialog(window, cx));
                    }))
            });
        window.push_notification(notification, cx);
    }

    pub(crate) fn open_sync_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_plan.is_some() {
            self.open_deletion_dialog(window, cx);
        } else if matches!(
            self.sync_status,
            SyncStatus::Locked | SyncStatus::Pairing | SyncStatus::Migrating
        ) {
            self.open_encryption(window, cx);
        } else if self.last_sync_report.is_some() {
            self.open_sync_report(window, cx);
        } else {
            self.open_settings(SettingsPage::Sync, window, cx);
        }
    }

    pub(crate) fn resolve_deletions(
        &mut self,
        plan: SyncPlan,
        resolution: DeletionResolution,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.deletion_submitting {
            return;
        }
        if self.pending_plan.as_ref() != Some(&plan) {
            self.pending_plan = None;
            self.close_deletion_dialog(window, cx);
            self.sync_status = SyncStatus::Syncing;
            push_notice(
                window,
                cx,
                NotificationType::Warning,
                crate::i18n::t("sync.deletions.stale"),
            );
            let _ = self.sync_commands.try_send(SyncCommand::SyncNow);
            cx.notify();
            return;
        }
        if self
            .sync_commands
            .try_send(SyncCommand::ResolveDeletion { plan, resolution })
            .is_err()
        {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!(
                    "{} {}",
                    crate::i18n::t("error.sync"),
                    crate::i18n::t("error.worker_stopped")
                ),
            );
            return;
        }
        self.deletion_submitting = true;
        self.sync_status = SyncStatus::ConfirmationRequired;
        cx.notify();
    }

    pub(crate) fn handle_sync_event(
        &mut self,
        event: SyncEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SyncEvent::Disabled => {
                self.pending_plan = None;
                self.close_deletion_dialog(window, cx);
                if !self.config.sync_active() {
                    self.sync_status = SyncStatus::Disabled;
                }
                cx.notify();
            }
            SyncEvent::ConfigError { message } => {
                let panel = self.encryption_panel.clone();
                panel.update(cx, |panel, cx| panel.set_error(message.clone(), cx));
                self.pending_plan = None;
                self.close_deletion_dialog(window, cx);
                self.sync_status = if self.config.sync_enabled {
                    SyncStatus::Error {
                        message: message.clone(),
                    }
                } else {
                    SyncStatus::Disabled
                };
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("error.sync"), message),
                );
                cx.notify();
            }
            SyncEvent::Started => {
                if !self.config.sync_enabled {
                    return;
                }
                self.sync_status = if self.pending_plan.is_some() {
                    SyncStatus::ConfirmationRequired
                } else {
                    SyncStatus::Syncing
                };
                cx.notify();
            }
            SyncEvent::Succeeded {
                report,
                synced_at,
                manual,
            } => {
                let needs_review = report.conflicts > 0 || report.deletions_kept > 0;
                let needs_refresh =
                    report.downloaded > 0 || report.deleted_local > 0 || report.conflicts > 0;
                self.pending_plan = None;
                self.close_deletion_dialog(window, cx);
                self.sync_status = if self.config.sync_enabled {
                    SyncStatus::Idle {
                        last_synced_at: Some(synced_at),
                    }
                } else {
                    SyncStatus::Disabled
                };
                if needs_refresh {
                    self.check_current_against_disk(window, cx);
                    self.refresh_vault_snapshot(cx);
                }
                self.last_sync_report = Some(report);
                if (manual || needs_review)
                    && let Some(report) = self.last_sync_report.as_ref()
                {
                    self.push_sync_report_notification(window, cx, report);
                }
                cx.notify();
            }
            SyncEvent::ConfirmationRequired { plan } => {
                if !self.config.sync_enabled {
                    self.pending_plan = None;
                    self.close_deletion_dialog(window, cx);
                    self.sync_status = SyncStatus::Disabled;
                    cx.notify();
                    return;
                }
                let unchanged = self.pending_plan.as_ref() == Some(&plan);
                if !unchanged {
                    self.close_deletion_dialog(window, cx);
                }
                self.pending_plan = Some(plan);
                self.sync_status = SyncStatus::ConfirmationRequired;
                self.push_deletion_notification(window, cx);
                self.open_deletion_dialog(window, cx);
                cx.notify();
            }
            SyncEvent::PlanInvalidated => {
                self.pending_plan = None;
                self.close_deletion_dialog(window, cx);
                self.sync_status = if self.config.sync_enabled {
                    push_notice(
                        window,
                        cx,
                        NotificationType::Warning,
                        crate::i18n::t("sync.deletions.invalidated"),
                    );
                    SyncStatus::Syncing
                } else {
                    SyncStatus::Disabled
                };
                cx.notify();
            }
            SyncEvent::Failed {
                message,
                retry_in_secs,
            } => {
                let message = crate::i18n::sync_retry_error(&message, retry_in_secs);
                self.sync_status = if !self.config.sync_enabled {
                    SyncStatus::Disabled
                } else if self.pending_plan.is_some() {
                    self.deletion_submitting = false;
                    SyncStatus::ConfirmationRequired
                } else {
                    SyncStatus::Error {
                        message: message.clone(),
                    }
                };
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("error.sync"), message),
                );
                cx.notify();
            }
            SyncEvent::SecurityFailed {
                generation,
                kind,
                message,
            } => {
                if generation != self.encryption_panel.read(cx).generation {
                    return;
                }
                if matches!(
                    kind,
                    SecurityFailureKind::Locked
                        | SecurityFailureKind::WrongKey
                        | SecurityFailureKind::Revoked
                ) {
                    self.pending_plan = None;
                    self.close_deletion_dialog(window, cx);
                }
                self.sync_status = match kind {
                    SecurityFailureKind::Locked
                    | SecurityFailureKind::WrongKey
                    | SecurityFailureKind::Revoked => SyncStatus::Locked,
                    _ => SyncStatus::Error {
                        message: message.clone(),
                    },
                };
                let panel = self.encryption_panel.clone();
                panel.update(cx, |panel, cx| {
                    panel.handle_security_failure(kind, message, cx);
                });
                cx.notify();
            }
            SyncEvent::Security(event) => {
                self.handle_security_event(event, window, cx);
            }
            SyncEvent::ConnectionTested { result } => {
                if let Some(form) = self.settings_form.clone() {
                    form.update(cx, |form, cx| form.set_testing(false, cx));
                }
                match result {
                    Ok(()) => push_notice(
                        window,
                        cx,
                        NotificationType::Success,
                        crate::i18n::t("settings.connection_ok"),
                    ),
                    Err(error) => push_notice(
                        window,
                        cx,
                        NotificationType::Error,
                        format!("{} {}", crate::i18n::t("settings.connection_failed"), error),
                    ),
                }
                cx.notify();
            }
            SyncEvent::RestoreSucceeded {
                context,
                report,
                synced_at,
            } => {
                self.handle_restore_succeeded(*context, report, synced_at, window, cx);
            }
            SyncEvent::RestoreFailed { message } => {
                self.set_restore_in_flight(false, cx);
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("settings.restore_failed"), message),
                );
                cx.notify();
            }
        }
    }

    fn apply_security_snapshot(
        &mut self,
        snapshot: &crate::sync_worker::SecuritySnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if snapshot.protocol == SecurityProtocol::Encrypted {
            self.require_encrypted_sync(window, cx);
        }
        let acknowledged = snapshot.plaintext_backup_acknowledged;
        let acknowledgement_changed = self.plaintext_backup_acknowledged != acknowledged;
        self.plaintext_backup_acknowledged = acknowledged;
        if acknowledgement_changed {
            self.persist_ui_state();
        }
        self.sync_status = match snapshot.protocol {
            SecurityProtocol::Disabled => SyncStatus::Disabled,
            SecurityProtocol::Legacy => SyncStatus::Idle {
                last_synced_at: self.vault.as_ref().and_then(|vault| {
                    load_sync_state(&vault.sync_state_path)
                        .ok()
                        .and_then(|state| state.last_synced_at)
                }),
            },
            SecurityProtocol::Encrypted => match snapshot.lock_state {
                VaultLockState::Unlocked => SyncStatus::Idle {
                    last_synced_at: self.vault.as_ref().and_then(|vault| {
                        load_sync_state(&vault.sync_state_path)
                            .ok()
                            .and_then(|state| state.last_synced_at)
                    }),
                },
                _ => SyncStatus::Locked,
            },
        };
    }

    fn handle_security_event(
        &mut self,
        event: SecurityEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let event_generation = event.generation();
        let current_generation = self.encryption_panel.read(cx).generation;
        if event_generation != current_generation
            && (!matches!(event, SecurityEvent::Snapshot { .. })
                || event_generation < current_generation)
        {
            return;
        }
        enum Completion {
            None,
            Migration {
                context: Box<SyncContext>,
                report: Box<SyncReport>,
                synced_at: i64,
            },
            Context(Box<SyncContext>),
        }

        let completion = match &event {
            SecurityEvent::Snapshot { snapshot, .. } => {
                self.apply_security_snapshot(snapshot, window, cx);
                Completion::None
            }
            SecurityEvent::OperationSucceeded {
                operation,
                snapshot,
                ..
            } => {
                self.apply_security_snapshot(snapshot, window, cx);
                if *operation == SecurityOperation::Lock {
                    self.pending_plan = None;
                    self.close_deletion_dialog(window, cx);
                }
                Completion::None
            }
            SecurityEvent::MigrationCommitted {
                context,
                report,
                synced_at,
                snapshot,
                ..
            } => {
                self.apply_security_snapshot(snapshot, window, cx);
                self.sync_status = SyncStatus::Migrating;
                Completion::Migration {
                    context: context.clone(),
                    report: report.clone(),
                    synced_at: *synced_at,
                }
            }
            SecurityEvent::ContextSucceeded {
                context, snapshot, ..
            } => {
                self.apply_security_snapshot(snapshot, window, cx);
                Completion::Context(context.clone())
            }
            SecurityEvent::MigrationPrepared { .. } => {
                self.sync_status = SyncStatus::Migrating;
                Completion::None
            }
            SecurityEvent::PairingStarted { .. } | SecurityEvent::PairingChallenge { .. } => {
                self.sync_status = SyncStatus::Pairing;
                Completion::None
            }
            SecurityEvent::RecoveryReplacementPrepared { .. } => {
                self.sync_status = SyncStatus::Migrating;
                Completion::None
            }
            SecurityEvent::OperationFailed { .. } | SecurityEvent::PairingPending { .. } => {
                Completion::None
            }
        };

        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.handle_event(event, window, cx));

        match completion {
            Completion::None => {}
            Completion::Migration {
                context,
                report,
                synced_at,
            } => {
                self.check_current_against_disk(window, cx);
                self.refresh_vault_snapshot(cx);
                self.last_sync_report = Some(*report);
                self.complete_migration_configuration_at(*context, synced_at, window, cx);
            }
            Completion::Context(context) => {
                self.adopt_security_context(*context, window, cx);
            }
        }
        cx.notify();
    }

    fn complete_migration_configuration_at(
        &mut self,
        mut context: SyncContext,
        synced_at: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(s3) = context.s3.as_mut() {
            s3.encryption_required = true;
        }
        self.migration_config_pending = Some(context.clone());
        let (Some(s3), Some(root)) = (context.s3.clone(), context.vault_root.clone()) else {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_migration_retry(Some(context), cx);
                panel.set_error(
                    crate::i18n::t("encryption.migration_context_incomplete").to_string(),
                    cx,
                );
            });
            return;
        };
        let mut new_config = self.config.clone();
        new_config.s3 = s3;
        new_config.vault = Some(root.clone());
        if let Err(error) = config::save_config(&self.paths, &new_config) {
            self.config.s3.encryption_required = true;
            self.migration_config_pending = Some(context.clone());
            self.sync_status = SyncStatus::Migrating;
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_migration_retry(Some(context), cx);
                panel.set_error(
                    crate::i18n::migration_config_save_error(&error.to_string()),
                    cx,
                );
            });
            return;
        }
        self.config = new_config;
        self.adopt_config_in_settings(window, cx);
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.set_migration_retry(None, cx));

        let vault_changed = self.vault.as_ref().is_none_or(|vault| vault.root != root);
        if vault_changed {
            if let Err(error) = self.open_vault(root, window, cx) {
                self.migration_config_pending = Some(context.clone());
                self.sync_status = SyncStatus::Migrating;
                let panel = self.encryption_panel.clone();
                panel.update(cx, |panel, cx| {
                    panel.set_migration_retry(Some(context), cx);
                    panel.set_error(
                        crate::i18n::security_context_open_error(&error.to_string()),
                        cx,
                    );
                });
                return;
            }
        } else {
            self.reconfigure_sync(window, cx);
        }
        self.migration_config_pending = None;
        self.sync_status = SyncStatus::Idle {
            last_synced_at: Some(synced_at),
        };
        cx.notify();
    }

    fn complete_migration_configuration(
        &mut self,
        context: SyncContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let synced_at = self.vault.as_ref().and_then(|vault| {
            load_sync_state(&vault.sync_state_path)
                .ok()
                .and_then(|state| state.last_synced_at)
        });
        self.complete_migration_configuration_at(
            context,
            synced_at.unwrap_or_else(now_secs),
            window,
            cx,
        );
    }

    fn adopt_security_context(
        &mut self,
        mut context: SyncContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(s3) = context.s3.as_mut() {
            s3.encryption_required = true;
        }
        let (Some(s3), Some(root)) = (context.s3.clone(), context.vault_root.clone()) else {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_context_retry(Some(context), cx);
                panel.set_error(
                    crate::i18n::t("encryption.context_retry_body").to_string(),
                    cx,
                );
            });
            return;
        };
        if let Err(error) = fs::create_dir_all(&root) {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_context_retry(Some(context.clone()), cx);
                panel.set_error(
                    format!("{} {}", crate::i18n::t("error.vault_open"), error),
                    cx,
                );
            });
            return;
        }
        let mut new_config = self.config.clone();
        new_config.s3 = s3;
        new_config.vault = Some(root.clone());
        if let Err(error) = config::save_config(&self.paths, &new_config) {
            self.config.s3.encryption_required = true;
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_context_retry(Some(context.clone()), cx);
                panel.set_error(
                    format!("{} {}", crate::i18n::t("settings.save_failed"), error),
                    cx,
                );
            });
            return;
        }
        self.config = new_config;
        self.adopt_config_in_settings(window, cx);
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.set_context_retry(None, cx));
        if let Err(error) = self.open_vault(root, window, cx) {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_context_retry(Some(context.clone()), cx);
                panel.set_error(
                    crate::i18n::security_context_open_error(&error.to_string()),
                    cx,
                );
            });
            return;
        }
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.set_context_retry(None, cx));
    }

    fn security_context_from_form(&self, form: &SettingsForm, cx: &gpui_kit::App) -> SyncContext {
        let mut values = form.values(cx);
        values.s3.encryption_required |= self.config.s3.encryption_required;
        let vault_root = if values.vault.trim().is_empty() {
            None
        } else {
            std::path::absolute(values.vault.trim()).ok()
        };
        let acknowledged = self.vault.as_ref().is_some_and(|vault| {
            vault_root.as_ref() == Some(&vault.root) && self.plaintext_backup_acknowledged
        });
        SyncContext {
            s3: (values.sync_enabled && values.s3.is_configured()).then_some(values.s3),
            vault_root: vault_root.clone(),
            state_path: vault_root
                .as_ref()
                .map(|root| self.paths.vault_sync_state_path(root)),
            keystore_path: vault_root
                .as_ref()
                .map(|root| self.paths.vault_keystore_path(root)),
            device_id: self.device_id.clone(),
            plaintext_backup_acknowledged: acknowledged,
        }
    }

    /// Show the Encryption settings page, opening the settings dialog when needed.
    pub(crate) fn open_encryption(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_dialog_id.is_some()
            && let Some(form) = self.settings_form.clone()
        {
            self.show_settings_page(&form, SettingsPage::Encryption, window, cx);
        } else {
            self.open_settings(SettingsPage::Encryption, window, cx);
        }
    }

    pub(crate) fn show_settings_page(
        &mut self,
        form: &Entity<SettingsForm>,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if page == SettingsPage::Encryption {
            self.refresh_encryption_context(form, window, cx);
        } else {
            self.clear_encryption_inputs(window, cx);
        }
        form.update(cx, |form, cx| form.show_page(page, cx));
    }

    /// Security operations started from the settings use the form's values, saved or not.
    fn refresh_encryption_context(
        &mut self,
        form: &Entity<SettingsForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = self.security_context_from_form(form.read(cx), cx);
        let required = self.config.s3.encryption_required;
        let active = self.vault.is_some() && self.config.sync_active();
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| {
            panel.set_context(context, required, active, window, cx);
        });
    }

    fn clear_encryption_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.close(window, cx));
    }

    /// Bring an open settings form in line with the configuration a security operation saved.
    fn adopt_config_in_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_dialog_id.is_none() {
            return;
        }
        if let Some(form) = self.settings_form.clone() {
            form.update(cx, |form, cx| form.adopt_config(&self.config, window, cx));
            self.refresh_encryption_context(&form, window, cx);
        }
    }

    fn set_restore_in_flight(&mut self, restoring: bool, cx: &mut Context<Self>) {
        self.restore_in_flight = restoring;
        let panel = self.encryption_panel.clone();
        panel.update(cx, |panel, cx| panel.set_suspended(restoring, cx));
    }

    // ---------------------------------------------------------------------
    // Settings
    // ---------------------------------------------------------------------

    pub(crate) fn restore_vault(
        &mut self,
        form: Entity<SettingsForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.restore_in_flight {
            return;
        }
        let mut values = form.read(cx).values(cx);
        values.s3.encryption_required |= self.config.s3.encryption_required;
        if values.vault.trim().is_empty() {
            form.update(cx, |form, cx| form.show_page(SettingsPage::General, cx));
            push_notice(
                window,
                cx,
                NotificationType::Warning,
                crate::i18n::t("settings.restore_vault_required"),
            );
            return;
        }
        if !values.s3.is_configured() {
            form.update(cx, |form, cx| form.show_page(SettingsPage::Sync, cx));
            push_notice(
                window,
                cx,
                NotificationType::Warning,
                crate::i18n::t("settings.connection_incomplete"),
            );
            return;
        }
        let vault_root = match std::path::absolute(values.vault.trim()) {
            Ok(path) => path,
            Err(error) => {
                push_notice(
                    window,
                    cx,
                    NotificationType::Error,
                    format!("{} {}", crate::i18n::t("settings.restore_failed"), error),
                );
                return;
            }
        };
        let state_path = self.paths.vault_sync_state_path(&vault_root);
        let context = SyncContext {
            s3: Some(values.s3),
            vault_root: Some(vault_root.clone()),
            state_path: Some(state_path),
            keystore_path: Some(self.paths.vault_keystore_path(&vault_root)),
            device_id: self.device_id.clone(),
            plaintext_backup_acknowledged: false,
        };
        if self
            .sync_commands
            .try_send(SyncCommand::RestoreVault(context))
            .is_err()
        {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!(
                    "{} {}",
                    crate::i18n::t("settings.restore_failed"),
                    crate::i18n::t("error.worker_stopped")
                ),
            );
            return;
        }
        self.set_restore_in_flight(true, cx);
        cx.notify();
    }

    fn handle_restore_succeeded(
        &mut self,
        context: SyncContext,
        report: SyncReport,
        synced_at: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_restore_in_flight(false, cx);
        let (Some(mut s3), Some(vault_root)) = (context.s3, context.vault_root) else {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!(
                    "{} {}",
                    crate::i18n::t("settings.restore_failed"),
                    crate::i18n::t("error.restore_context")
                ),
            );
            cx.notify();
            return;
        };

        s3.encryption_required |= self.config.s3.encryption_required;
        let old_config = self.config.clone();
        let mut new_config = old_config.clone();
        new_config.s3 = s3;
        new_config.vault = Some(vault_root.clone());
        if let Err(error) = config::save_config(&self.paths, &new_config) {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("settings.save_failed"), error),
            );
            self.config.s3.encryption_required |= new_config.s3.encryption_required;
            self.reconfigure_sync(window, cx);
            cx.notify();
            return;
        }
        self.config = new_config;

        if let Err(error) = self.open_vault(vault_root, window, cx) {
            self.config = old_config.clone();
            let _ = config::save_config(&self.paths, &old_config);
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("error.vault_open"), error),
            );
            self.reconfigure_sync(window, cx);
            cx.notify();
            return;
        }

        if let Some(id) = self.settings_dialog_id.take() {
            window.close_dialog_by_id(id, cx);
            self.clear_encryption_inputs(window, cx);
        }
        self.settings_form = None;
        self.last_sync_report = Some(report);
        self.sync_status = if self.config.sync_active() {
            SyncStatus::Idle {
                last_synced_at: Some(synced_at),
            }
        } else {
            SyncStatus::Disabled
        };
        self.open_sync_report(window, cx);
        cx.notify();
    }

    pub(crate) fn open_settings(
        &mut self,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_dialog_id.is_some() {
            return;
        }
        let app = cx.entity().downgrade();
        let running_form = self
            .settings_form
            .clone()
            .filter(|_| self.restore_in_flight);
        let form = running_form.unwrap_or_else(|| {
            cx.new(|cx| SettingsForm::new(app.clone(), page, &self.config, window, cx))
        });
        self.settings_form = Some(form.clone());
        self.show_settings_page(&form, page, window, cx);
        let app_state = cx.entity().clone();
        let panel = self.encryption_panel.clone();
        let dialog_slot = Rc::new(Cell::new(None::<DialogId>));
        let close_slot = dialog_slot.clone();
        let close_app = app.clone();
        let id = window.open_dialog(cx, move |dialog, window, cx| {
            let restoring = app_state.read(cx).restore_in_flight;
            let securing = panel.read(cx).blocks_reconfiguration();
            let cancel_app = app.clone();
            let save_form = form.clone();
            let save_app = app.clone();
            let on_close_slot = close_slot.clone();
            let on_close_app = close_app.clone();
            // One height for every page, so that switching pages does not move the footer. Small
            // windows keep room for the dialog's own title, footer, and margins.
            let height = rems(34.)
                .to_pixels(window.rem_size())
                .min(window.viewport_size().height - SETTINGS_DIALOG_CHROME);
            dialog
                .title(crate::i18n::t("settings.title"))
                .w(px(760.))
                .child(
                    div()
                        .h(height)
                        .flex_shrink_0()
                        // Cancel the dialog's fixed inset so that the page divides edge to edge.
                        .mx(px(-16.))
                        .border_y_1()
                        .border_color(cx.theme().border)
                        .child(form.clone()),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("settings-cancel")
                                .label(crate::i18n::t("common.cancel"))
                                .outline()
                                .on_click(move |_, window, cx| {
                                    let _ = cancel_app.update(cx, |app, cx| {
                                        app.settings_dialog_id = None;
                                        app.clear_encryption_inputs(window, cx);
                                    });
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("settings-save")
                                .label(crate::i18n::t("common.save"))
                                .primary()
                                .disabled(restoring || securing)
                                .when(securing, |button| {
                                    button.tooltip(crate::i18n::t("settings.save_blocked"))
                                })
                                .on_click(move |_, window, cx| {
                                    let form = save_form.clone();
                                    let saved = save_app
                                        .update(cx, |app, cx| {
                                            let saved = app.save_settings(form, window, cx);
                                            if saved {
                                                app.settings_dialog_id = None;
                                                app.clear_encryption_inputs(window, cx);
                                            }
                                            saved
                                        })
                                        .unwrap_or(false);
                                    if saved {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
                .on_close(move |_, window, cx| {
                    if let Some(id) = on_close_slot.get() {
                        let _ = on_close_app.update(cx, |app, cx| {
                            if app.settings_dialog_id == Some(id) {
                                app.settings_dialog_id = None;
                                app.clear_encryption_inputs(window, cx);
                            }
                        });
                    }
                })
        });
        dialog_slot.set(Some(id));
        self.settings_dialog_id = Some(id);
    }

    pub(crate) fn test_connection(
        &mut self,
        form: Entity<SettingsForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let values = form.read(cx).values(cx);
        if !values.s3.is_configured() {
            push_notice(
                window,
                cx,
                NotificationType::Warning,
                crate::i18n::t("settings.connection_incomplete"),
            );
            return;
        }
        form.update(cx, |form, cx| form.set_testing(true, cx));
        if self
            .sync_commands
            .try_send(SyncCommand::TestConnection(values.s3))
            .is_err()
        {
            form.update(cx, |form, cx| form.set_testing(false, cx));
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!(
                    "{} {}",
                    crate::i18n::t("settings.connection_failed"),
                    crate::i18n::t("error.worker_stopped")
                ),
            );
        }
        cx.notify();
    }

    pub(crate) fn sync_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.restore_in_flight {
            return;
        }
        if matches!(
            self.sync_status,
            SyncStatus::Locked | SyncStatus::Pairing | SyncStatus::Migrating
        ) {
            self.open_encryption(window, cx);
            return;
        }
        if self.pending_plan.is_some() {
            self.open_deletion_dialog(window, cx);
            return;
        }
        if self.vault.is_none() || !self.config.sync_active() {
            let key = if self.config.s3.is_configured() && !self.config.sync_enabled {
                "notify.sync_paused"
            } else {
                "notify.sync_now_disabled"
            };
            push_notice(window, cx, NotificationType::Warning, crate::i18n::t(key));
            return;
        }
        let _ = self.sync_commands.try_send(SyncCommand::SyncNow);
        self.sync_status = SyncStatus::Syncing;
        cx.notify();
    }

    pub(crate) fn save_settings(
        &mut self,
        form: Entity<SettingsForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .encryption_panel
            .read(cx)
            .has_unfinished_committed_operation()
        {
            let panel = self.encryption_panel.clone();
            panel.update(cx, |panel, cx| {
                panel.set_error(
                    crate::i18n::t("encryption.persistence_retry_save").to_string(),
                    cx,
                );
            });
            self.show_settings_page(&form, SettingsPage::Encryption, window, cx);
            return false;
        }
        if self.restore_in_flight || self.encryption_panel.read(cx).blocks_reconfiguration() {
            return false;
        }
        let SettingsValues {
            vault,
            theme,
            language,
            s3,
            sync_enabled,
        } = form.read(cx).values(cx);
        let mut s3 = s3;
        s3.encryption_required |= self.config.s3.encryption_required;

        let new_vault = if vault.trim().is_empty() {
            None
        } else {
            let path = PathBuf::from(vault.trim());
            match dunce::canonicalize(&path) {
                Ok(canonical) if canonical.is_dir() => Some(canonical),
                _ => {
                    form.update(cx, |form, cx| form.show_page(SettingsPage::General, cx));
                    push_notice(
                        window,
                        cx,
                        NotificationType::Error,
                        crate::i18n::t("onboarding.vault_invalid"),
                    );
                    return false;
                }
            }
        };

        let old_vault = self.config.vault.clone();
        if old_vault != new_vault
            && old_vault.is_some()
            && self.current.as_ref().is_some_and(|note| note.dirty)
            && let Err(error) = self.save_current(cx)
        {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("error.save_note"), error),
            );
            return false;
        }

        let old_config = self.config.clone();
        let mut new_config = old_config.clone();
        new_config.vault = new_vault.clone();
        new_config.theme = theme;
        new_config.language = language;
        new_config.s3 = s3;
        new_config.sync_enabled = sync_enabled;
        if let Err(error) = config::save_config(&self.paths, &new_config) {
            push_notice(
                window,
                cx,
                NotificationType::Error,
                format!("{} {}", crate::i18n::t("settings.save_failed"), error),
            );
            return false;
        }
        self.config = new_config;
        if old_config.theme != theme {
            apply_theme(theme, window, cx);
        }
        if old_config.language != language {
            self.apply_language(language, window, cx);
        }

        if old_vault != new_vault {
            match new_vault {
                Some(path) => match self.open_vault(path, window, cx) {
                    Ok(()) => {
                        push_notice(
                            window,
                            cx,
                            NotificationType::Info,
                            crate::i18n::t("notify.vault_switched"),
                        );
                    }
                    Err(error) => {
                        // Keep the previous vault and config consistent when the new vault fails.
                        let _ = config::save_config(&self.paths, &old_config);
                        self.config = old_config.clone();
                        if old_config.theme != theme {
                            apply_theme(old_config.theme, window, cx);
                        }
                        if old_config.language != language {
                            self.apply_language(old_config.language, window, cx);
                        }
                        push_notice(
                            window,
                            cx,
                            NotificationType::Error,
                            format!("{} {}", crate::i18n::t("error.vault_open"), error),
                        );
                        cx.notify();
                        return false;
                    }
                },
                None => {
                    self.close_vault(window, cx);
                    self.focus_handle.focus(window, cx);
                }
            }
        } else {
            // Reconfiguring locks an encrypted vault again, so leave a working session alone.
            let sync_changed = old_config.s3 != self.config.s3
                || old_config.sync_enabled != self.config.sync_enabled;
            let working = matches!(
                self.sync_status,
                SyncStatus::Idle { .. } | SyncStatus::Syncing | SyncStatus::ConfirmationRequired
            );
            if sync_changed || (self.vault.is_some() && !working) {
                self.reconfigure_sync(window, cx);
            }
            if !self.config.sync_active() {
                self.sync_status = SyncStatus::Disabled;
            }
        }
        cx.notify();
        true
    }

    // ---------------------------------------------------------------------
    // Scroll and caret synchronization (split mode)
    // ---------------------------------------------------------------------

    pub(crate) fn sync_scroll_step(&mut self, cx: &mut Context<Self>) {
        let Some(note) = self.current.as_ref() else {
            return;
        };
        let editor = note.editor.clone();
        let preview = note.preview.clone();
        let mermaid = note.mermaid.clone();
        let mode = self.mode;

        let (caret, position) = {
            let state = editor.read(cx);
            let caret = state.selected_range().start;
            (caret, editor_offset_position(state, caret))
        };
        let mut needs_notify = false;
        if position != self.scroll_sync.last_position {
            self.scroll_sync.last_position = position;
            needs_notify = true;
        }
        if mode != ViewMode::Split {
            if needs_notify {
                cx.notify();
            }
            return;
        }

        let (editor_position, editor_scroll_y) = {
            let state = editor.read(cx);
            (editor_scroll_position(state), state.scroll_y_f64())
        };
        let (preview_position, pv_scroll_top) = {
            let state = preview.read(cx);
            (
                preview_scroll_position(state),
                state.list_state().logical_scroll_top(),
            )
        };
        let (Some(editor_position), Some(preview_position)) = (editor_position, preview_position)
        else {
            if needs_notify {
                cx.notify();
            }
            return;
        };
        let ed_anchor = editor_position.offset;
        let pv_anchor = preview_position.offset;
        let now = Instant::now();
        if let Some(until) = self.scroll_sync.suppress_until {
            if now < until {
                self.scroll_sync.last_editor_anchor = Some(ed_anchor);
                self.scroll_sync.last_preview_anchor = Some(pv_anchor);
                self.scroll_sync.last_editor_scroll_y = Some(editor_scroll_y);
                self.scroll_sync.last_preview_scroll_top = Some(pv_scroll_top);
                self.scroll_sync.last_caret = Some(caret);
                self.scroll_sync.preview_scroll_from_sync = false;
                self.scroll_sync.preview_scroll_sync_target = None;
                self.scroll_sync.editor_scroll_sync_target = None;
                if needs_notify {
                    cx.notify();
                }
                return;
            }
            self.scroll_sync.suppress_until = None;
        }

        // Caret moved: reveal the caret line in the preview.
        if self.scroll_sync.last_caret != Some(caret) {
            let first = self.scroll_sync.last_caret.is_none();
            self.scroll_sync.last_caret = Some(caret);
            if !first {
                preview.update(cx, |state, cx| {
                    reveal_preview_source_offset(state, caret, cx)
                });
                self.scroll_sync.suppress_until =
                    Some(now + Duration::from_millis(SCROLL_SUPPRESS_MS));
                self.scroll_sync.last_editor_anchor = Some(ed_anchor);
                self.scroll_sync.last_preview_anchor = Some(pv_anchor);
                self.scroll_sync.last_editor_scroll_y = Some(editor_scroll_y);
                self.scroll_sync.last_preview_scroll_top = Some(pv_scroll_top);
                self.scroll_sync.preview_scroll_from_sync = false;
                self.scroll_sync.preview_scroll_sync_target = None;
                self.scroll_sync.editor_scroll_sync_target = None;
                if needs_notify {
                    cx.notify();
                }
                return;
            }
        }

        let last_editor = self.scroll_sync.last_editor_anchor;
        let last_preview = self.scroll_sync.last_preview_anchor;
        if last_editor.is_none() || last_preview.is_none() {
            self.scroll_sync.last_editor_anchor = Some(ed_anchor);
            self.scroll_sync.last_preview_anchor = Some(pv_anchor);
            self.scroll_sync.last_editor_scroll_y = Some(editor_scroll_y);
            self.scroll_sync.last_preview_scroll_top = Some(pv_scroll_top);
            return;
        }
        let editor_changed = last_editor != Some(ed_anchor)
            || self.scroll_sync.last_editor_scroll_y.map(f64::to_bits)
                != Some(editor_scroll_y.to_bits());
        let preview_changed = last_preview != Some(pv_anchor)
            || self.scroll_sync.last_preview_scroll_top != Some(pv_scroll_top);
        let preview_echo = preview_changed
            && (self.scroll_sync.preview_scroll_from_sync
                || self.scroll_sync.preview_scroll_sync_target == Some(pv_scroll_top));
        let editor_echo = editor_changed
            && self.scroll_sync.editor_scroll_sync_target.map(f64::to_bits)
                == Some(editor_scroll_y.to_bits());
        if !preview_echo {
            self.scroll_sync.preview_scroll_from_sync = false;
            self.scroll_sync.preview_scroll_sync_target = None;
        }
        if editor_changed {
            self.scroll_sync.editor_scroll_sync_target = None;
        }

        if editor_changed && !editor_echo && (!preview_changed || preview_echo) {
            // Follow every source offset, including trackpad movement within one display row.
            let block = mermaid.read(cx).block_at_or_below(editor_position.offset);
            let target = block
                .and_then(|block| editor_position_in_block(editor.read(cx), &block))
                .unwrap_or(editor_position);
            let update = preview.update(cx, |state, cx| {
                scroll_preview_to_editor_position(state, target, cx)
            });
            match update {
                PreviewScrollUpdate::Unchanged => {
                    self.scroll_sync.preview_scroll_from_sync = false;
                    self.scroll_sync.preview_scroll_sync_target = None;
                }
                PreviewScrollUpdate::Scrolled(target) => {
                    self.scroll_sync.preview_scroll_from_sync = false;
                    self.scroll_sync.preview_scroll_sync_target = Some(target);
                    needs_notify = true;
                }
                PreviewScrollUpdate::Revealing => {
                    self.scroll_sync.preview_scroll_from_sync = true;
                    self.scroll_sync.preview_scroll_sync_target = None;
                    needs_notify = true;
                }
            }
        } else if preview_changed && (!editor_changed || editor_echo) {
            if preview_echo {
                // Ignore only the offset produced by the source-driven update above.
                self.scroll_sync.preview_scroll_from_sync = false;
                self.scroll_sync.preview_scroll_sync_target = None;
            } else {
                // Follow the preview's source position and sub-row offset without snapping to a line.
                let block = mermaid.read(cx).block_at(preview_position.offset);
                let sync_target = editor.update(cx, |state, cx| {
                    scroll_editor_to_preview_position(state, preview_position, block, cx)
                });
                self.scroll_sync.editor_scroll_sync_target = sync_target;
                needs_notify |= sync_target.is_some();
            }
        }

        self.scroll_sync.last_editor_anchor = Some(ed_anchor);
        self.scroll_sync.last_preview_anchor = Some(pv_anchor);
        self.scroll_sync.last_editor_scroll_y = Some(editor_scroll_y);
        self.scroll_sync.last_preview_scroll_top = Some(pv_scroll_top);
        if needs_notify {
            cx.notify();
        }
    }

    pub(crate) fn current_position(&self, cx: &gpui_kit::App) -> (usize, usize) {
        let Some(note) = self.current.as_ref() else {
            return (1, 1);
        };
        let state = note.editor.read(cx);
        let caret = state.selected_range().start;
        editor_offset_position(state, caret)
    }

    pub(crate) fn last_synced_time(&self) -> Option<String> {
        match &self.sync_status {
            SyncStatus::Idle {
                last_synced_at: Some(ts),
            } => Some(crate::model::format_sync_time(*ts)),
            _ => self
                .vault
                .as_ref()
                .and_then(|vault| load_sync_state(&vault.sync_state_path).ok())
                .and_then(|state| state.last_synced_at)
                .map(crate::model::format_sync_time),
        }
    }
}

fn clamp_editor_offset(state: &EditorState, offset: usize) -> usize {
    let text = state.text();
    let len = text.len();
    let mut safe = offset.min(len);
    while safe > 0 && safe < len && text.char_at(safe).is_none() {
        safe -= 1;
    }
    safe
}

/// One-based line and column for a byte offset in the editor text, without copying the note.
fn editor_offset_position(state: &EditorState, offset: usize) -> (usize, usize) {
    let text = state.text();
    let point = text.offset_to_position(offset.min(text.len()));
    (point.line as usize + 1, point.character as usize + 1)
}

#[derive(Clone, Copy)]
struct SourceScrollPosition {
    offset: usize,
    past_row_top: f64,
    line_height: f64,
    line_end_affinity: bool,
}

/// Source position at the top of the editor viewport, including sub-row trackpad movement.
fn editor_scroll_position(state: &EditorState) -> Option<SourceScrollPosition> {
    let visible = state.visible_row_range()?;
    if visible.is_empty() {
        return None;
    }
    let line_height = f64::from(f32::from(state.line_height()?));
    if line_height <= 0.0 {
        return None;
    }
    let point = state
        .display_map()
        .display_pos_to_buffer_pos(DisplayPoint::new(visible.start, 0));
    let text = state.text();
    let line = point.line.min(text.lines_len().saturating_sub(1));
    let scroll_top = (-state.scroll_y_f64()).max(0.0);
    Some(SourceScrollPosition {
        offset: text.line_start_offset(line) + point.col,
        past_row_top: (scroll_top - visible.start as f64 * line_height).max(0.0),
        line_height,
        line_end_affinity: false,
    })
}

/// Display rows of the editor covered by a diagram's fenced block.
fn block_display_rows(state: &EditorState, block: &Range<usize>) -> Range<usize> {
    let len = state.text().len();
    let map = state.display_map();
    let start = map.offset_to_display_row(block.start.min(len), false);
    let end = map.offset_to_display_row(block.end.min(len), true);
    start..end.max(start) + 1
}

/// Expresses the editor's scroll position as a fraction of the whole diagram block, which the
/// preview draws as one unit starting at the block's first byte.
fn editor_position_in_block(
    state: &EditorState,
    block: &Range<usize>,
) -> Option<SourceScrollPosition> {
    let line_height = f64::from(f32::from(state.line_height()?));
    if line_height <= 0.0 {
        return None;
    }
    let rows = block_display_rows(state, block);
    let top = (-state.scroll_y_f64()).max(0.0) / line_height;
    Some(SourceScrollPosition {
        offset: block.start,
        past_row_top: (top - rows.start as f64).max(0.0),
        line_height: rows.len() as f64,
        line_end_affinity: false,
    })
}

/// Source position at the top of the preview viewport, including sub-row trackpad movement.
fn preview_scroll_position(state: &TextViewState) -> Option<SourceScrollPosition> {
    let list = state.list_state();
    let viewport = list.viewport_bounds();
    if viewport.size.width <= px(0.) || viewport.size.height <= px(0.) {
        return None;
    }
    let top = list.logical_scroll_top();
    let item_bounds = list.bounds_for_item(top.item_ix)?;
    let y = (item_bounds.top().max(viewport.top()) + px(2.)).min(viewport.bottom() - px(1.));
    let x = item_bounds.left().max(viewport.left()) + px(4.);
    let top_hit = state.source_offset_for_point(gpui_kit::point(x, y));
    let fallback = top_hit.is_none();
    let hit = top_hit.or_else(|| state.source_offset_for_point(viewport.center()))?;
    let bounds = state.bounds_for_source_offset(hit.offset(), hit.affinity())?;
    let line_height = f64::from(f32::from(bounds.size.height));
    if line_height <= 0.0 {
        return None;
    }
    let past_row_top = if fallback {
        0.0
    } else {
        f64::from(f32::from(viewport.top() - bounds.top())).clamp(0.0, line_height)
    };
    Some(SourceScrollPosition {
        offset: hit.offset(),
        past_row_top,
        line_height,
        line_end_affinity: hit.affinity() == CaretAffinity::Upstream,
    })
}

/// Match the editor's display row to the preview's exact vertical position.
fn scroll_editor_to_preview_position(
    state: &mut EditorState,
    position: SourceScrollPosition,
    diagram: Option<Range<usize>>,
    cx: &mut Context<EditorState>,
) -> Option<f64> {
    let line_height = f64::from(f32::from(state.line_height()?));
    if line_height <= 0.0 {
        return None;
    }
    let rows = match diagram {
        Some(block) => block_display_rows(state, &block),
        None => {
            let offset = position.offset.min(state.text().len());
            let row = state
                .display_map()
                .offset_to_display_row(offset, position.line_end_affinity);
            row..row + 1
        }
    };
    let row_fraction = (position.past_row_top / position.line_height).clamp(0.0, 1.0);
    let target = -((rows.start as f64 + row_fraction * rows.len() as f64) * line_height);
    if target.to_bits() == state.scroll_y_f64().to_bits() {
        return None;
    }
    state.set_scroll_y_f64(target, cx);
    Some(target)
}

enum PreviewScrollUpdate {
    Unchanged,
    Scrolled(ListOffset),
    Revealing,
}

/// Match the preview's painted source position to the editor's exact vertical position.
fn scroll_preview_to_editor_position(
    state: &mut TextViewState,
    position: SourceScrollPosition,
    cx: &mut Context<TextViewState>,
) -> PreviewScrollUpdate {
    let viewport = state.list_state().viewport_bounds();
    if viewport.size.width <= px(0.) || viewport.size.height <= px(0.) {
        return PreviewScrollUpdate::Unchanged;
    }
    let affinity = if position.line_end_affinity {
        CaretAffinity::Upstream
    } else {
        CaretAffinity::Downstream
    };
    if let Some(bounds) = state.bounds_for_source_offset(position.offset, affinity) {
        let row_fraction = (position.past_row_top / position.line_height).clamp(0.0, 1.0) as f32;
        let desired_top = viewport.top() - bounds.size.height * row_fraction;
        let delta = bounds.top() - desired_top;
        if delta != px(0.) {
            state.list_state().scroll_by(delta);
            cx.notify();
            PreviewScrollUpdate::Scrolled(state.list_state().logical_scroll_top())
        } else {
            PreviewScrollUpdate::Unchanged
        }
    } else {
        // A distant jump first reveals the block; the next frame applies the exact offset.
        reveal_preview_source_offset(state, position.offset, cx);
        PreviewScrollUpdate::Revealing
    }
}

/// Scroll the preview so the rendered line containing `offset` in the Markdown source is shown.
fn reveal_preview_source_offset(
    state: &mut TextViewState,
    offset: usize,
    cx: &mut Context<TextViewState>,
) {
    let rendered = state.rendered_text();
    let source = rendered.source();
    if source.is_empty() {
        return;
    }
    let mut position = offset.min(source.len());
    while position > 0 && !source.is_char_boundary(position) {
        position -= 1;
    }
    let mut line_start = source[..position].rfind('\n').map_or(0, |index| index + 1);
    let mut line_end = source[position..]
        .find('\n')
        .map_or(source.len(), |index| position + index);
    loop {
        if line_start < line_end
            && let Some(range) = rendered.range_for_source(line_start..line_end)
        {
            let _ = state.reveal_range(range.start..range.start, cx);
            return;
        }
        if line_end >= source.len() {
            break;
        }
        line_start = line_end + 1;
        line_end = source[line_start..]
            .find('\n')
            .map_or(source.len(), |index| line_start + index);
    }
    // A trailing blank or marker-only line has nothing rendered: reveal the end of the view.
    let rendered_len = rendered.len();
    if rendered_len > 0 {
        let _ = state.reveal_range(rendered_len..rendered_len, cx);
    }
}

/// Scroll the editor so the source line containing `offset` is at the top of the viewport.
fn scroll_editor_to_source_offset(
    state: &mut EditorState,
    offset: usize,
    cx: &mut Context<EditorState>,
) {
    let Some(line_height) = state.line_height() else {
        return;
    };
    let row = {
        let text = state.text();
        let safe = offset.min(text.len());
        text.offset_to_point(safe).row
    };
    let display_row = state.display_map().buffer_line_to_display_row(row);
    let target = -(display_row as f64 * f64::from(f32::from(line_height)));
    state.set_scroll_y_f64(target, cx);
}
