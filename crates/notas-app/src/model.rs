//! Application state types, persisted per-vault UI state, and display helpers.

use std::fs;
use std::path::Path;

use notas_core::fsutil::write_atomic_file_unsynced;
use notas_core::sync::SyncReport;
use serde::{Deserialize, Serialize};

/// Editor workspace mode toggled with Ctrl+1/2/3.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewMode {
    #[default]
    Source,
    Split,
    Preview,
}

/// Minimum note pane zoom percentage.
pub const MIN_ZOOM_PERCENT: u16 = 50;
/// Default note pane zoom percentage.
pub const DEFAULT_ZOOM_PERCENT: u16 = 100;
/// Maximum note pane zoom percentage.
pub const MAX_ZOOM_PERCENT: u16 = 250;
/// Percentage changed by one zoom shortcut press.
pub const ZOOM_STEP_PERCENT: u16 = 10;

/// Clamp a note pane zoom percentage to the supported range.
pub fn clamp_zoom_percent(percent: u16) -> u16 {
    percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT)
}

/// Per-vault persisted UI preferences.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub last_note: Option<String>,
    pub mode: ViewMode,
    /// Note editor and preview zoom as a percentage.
    pub zoom_percent: u16,
    pub sidebar_visible: bool,
    pub sidebar_width: f32,
    pub collapsed_dirs: Vec<String>,
    pub plaintext_backup_acknowledged: bool,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            last_note: None,
            mode: ViewMode::Source,
            zoom_percent: DEFAULT_ZOOM_PERCENT,
            sidebar_visible: true,
            sidebar_width: 264.0,
            collapsed_dirs: Vec::new(),
            plaintext_backup_acknowledged: false,
        }
    }
}

/// Load per-vault UI state; a missing or corrupt file yields defaults.
pub fn load_ui_state(path: &Path) -> UiState {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => UiState::default(),
    }
}

/// Persist per-vault UI state atomically without forcing stable storage.
///
/// Zoom shortcuts and other UI changes can rewrite this file rapidly; a power loss may
/// discard the latest preference, while synchronous barriers here would stall UI frames.
/// Errors are reported to stderr but do not interrupt UI.
pub fn save_ui_state(path: &Path, state: &UiState) {
    match serde_json::to_vec(state) {
        Ok(bytes) => {
            if let Err(error) = write_atomic_file_unsynced(path, &bytes, Some(0o600)) {
                eprintln!("failed to save UI state {}: {error}", path.display());
            }
        }
        Err(error) => eprintln!("failed to serialize UI state: {error}"),
    }
}

/// Save status of the currently open note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveState {
    Saved,
    Dirty,
    DeletedOnDisk,
    Error(String),
}

/// Sync status shown in the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    Disabled,
    Locked,
    Idle { last_synced_at: Option<i64> },
    Syncing,
    Pairing,
    Migrating,
    ConfirmationRequired,
    Error { message: String },
}

/// Classified sections in the detailed sync report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SyncReportSection {
    Uploaded,
    Downloaded,
    DeletedLocal,
    Conflicts,
    Tombstoned,
    DeletionsKept,
}

impl SyncReportSection {
    pub(crate) const ALL: [Self; 6] = [
        Self::Uploaded,
        Self::Downloaded,
        Self::DeletedLocal,
        Self::Conflicts,
        Self::Tombstoned,
        Self::DeletionsKept,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Uploaded => "uploaded",
            Self::Downloaded => "downloaded",
            Self::DeletedLocal => "deleted-local",
            Self::Conflicts => "conflicts",
            Self::Tombstoned => "tombstoned",
            Self::DeletionsKept => "deletions-kept",
        }
    }

    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::Uploaded => "sync.report.uploaded",
            Self::Downloaded => "sync.report.downloaded",
            Self::DeletedLocal => "sync.report.deleted_local",
            Self::Conflicts => "sync.report.conflicts",
            Self::Tombstoned => "sync.report.tombstoned",
            Self::DeletionsKept => "sync.report.deletions_kept",
        }
    }

    pub(crate) fn count(self, report: &SyncReport) -> usize {
        match self {
            Self::Uploaded => report.uploaded,
            Self::Downloaded => report.downloaded,
            Self::DeletedLocal => report.deleted_local,
            Self::Conflicts => report.conflicts,
            Self::Tombstoned => report.tombstoned,
            Self::DeletionsKept => report.deletions_kept,
        }
    }

    pub(crate) fn paths(self, report: &SyncReport) -> &[String] {
        match self {
            Self::Uploaded => &report.uploaded_paths,
            Self::Downloaded => &report.downloaded_paths,
            Self::DeletedLocal => &report.deleted_local_paths,
            Self::Conflicts => &report.conflict_paths,
            Self::Tombstoned => &report.tombstoned_paths,
            Self::DeletionsKept => &report.deletions_kept_paths,
        }
    }

    pub(crate) fn has_openable_notes(self) -> bool {
        matches!(self, Self::Conflicts | Self::DeletionsKept)
    }
}

/// Format a Unix timestamp (seconds) as `HH:MM UTC`.
pub fn format_sync_time(unix_seconds: i64) -> String {
    use time::OffsetDateTime;
    use time::macros::format_description;
    let Ok(datetime) = OffsetDateTime::from_unix_timestamp(unix_seconds) else {
        return String::new();
    };
    datetime
        .format(&format_description!("[hour]:[minute] UTC"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_state_roundtrip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui_state.json");
        assert!(load_ui_state(&path).sidebar_visible);
        assert_eq!(load_ui_state(&path).zoom_percent, DEFAULT_ZOOM_PERCENT);
        let state = UiState {
            last_note: Some("notes/a.md".into()),
            mode: ViewMode::Split,
            zoom_percent: 150,
            sidebar_visible: false,
            sidebar_width: 300.0,
            collapsed_dirs: vec!["archive".into()],
            plaintext_backup_acknowledged: true,
        };
        save_ui_state(&path, &state);
        let loaded = load_ui_state(&path);
        assert_eq!(loaded.last_note.as_deref(), Some("notes/a.md"));
        assert_eq!(loaded.mode, ViewMode::Split);
        assert_eq!(loaded.zoom_percent, 150);
        assert!(!loaded.sidebar_visible);
        assert_eq!(loaded.sidebar_width, 300.0);
        assert_eq!(loaded.collapsed_dirs, vec!["archive".to_string()]);
        assert!(loaded.plaintext_backup_acknowledged);
        std::fs::write(&path, br#"{"mode":"split"}"#).unwrap();
        let partial = load_ui_state(&path);
        assert_eq!(partial.mode, ViewMode::Split);
        assert_eq!(partial.zoom_percent, DEFAULT_ZOOM_PERCENT);
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load_ui_state(&path).mode, ViewMode::Source);
        assert_eq!(clamp_zoom_percent(0), MIN_ZOOM_PERCENT);
        assert_eq!(
            clamp_zoom_percent(DEFAULT_ZOOM_PERCENT),
            DEFAULT_ZOOM_PERCENT
        );
        assert_eq!(clamp_zoom_percent(u16::MAX), MAX_ZOOM_PERCENT);
    }
}
