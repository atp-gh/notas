//! Filesystem watcher for an open vault.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::vault::relative_path;

/// Owns a recursive watch on a vault and forwards visible, vault-relative paths.
pub struct VaultWatcher {
    _watcher: RecommendedWatcher,
}

impl VaultWatcher {
    /// Start watching `root`. Changed relative paths are sent on `events` (bounded or unbounded).
    /// Events naming hidden paths (including our own temporary save files) are dropped.
    pub fn start(root: &Path, events: async_channel::Sender<Vec<String>>) -> Result<Self> {
        let root_buf: PathBuf = root.to_path_buf();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let Ok(event) = result else {
                return;
            };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            let mut changed = Vec::new();
            for path in event.paths {
                let Some(rel) = relative_path(&root_buf, &path) else {
                    continue;
                };
                if rel.split('/').any(crate::vault::is_hidden_name) {
                    continue;
                }
                if !changed.contains(&rel) {
                    changed.push(rel);
                }
            }
            if !changed.is_empty() {
                let _ = events.try_send(changed);
            }
        })
        .context("failed to create filesystem watcher")?;
        watcher
            .watch(root, RecursiveMode::Recursive)
            .with_context(|| format!("failed to watch {}", root.display()))?;
        Ok(Self { _watcher: watcher })
    }
}
