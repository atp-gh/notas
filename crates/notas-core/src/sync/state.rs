//! Local sync baseline and file-hash cache.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::SyncError;
use crate::fsutil::write_atomic_file;

/// Local file fingerprint plus the content hash computed for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedFile {
    pub size: u64,
    pub mtime_ns: u64,
    pub hash: String,
}

/// Persistent per-vault sync state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSyncState {
    pub schema_version: u32,
    /// Vault identity agreed with the remote manifest.
    pub vault_id: Option<String>,
    /// Unix seconds of the last successful sync.
    pub last_synced_at: Option<i64>,
    /// Last synced content hash per path (what local and remote agreed on).
    pub base: BTreeMap<String, String>,
    /// Local fingerprint cache used to avoid re-hashing unchanged files.
    pub files: BTreeMap<String, CachedFile>,
    /// Remote manifest protocol negotiated for this vault.
    pub protocol_version: u32,
    /// Highest encrypted key generation observed locally.
    pub key_generation: u64,
    /// Highest authenticated encrypted-manifest revision observed locally.
    #[serde(default)]
    pub manifest_revision: u64,
    /// Logical fingerprint of the authenticated manifest at `manifest_revision`.
    #[serde(default)]
    pub manifest_fingerprint: Option<String>,
    /// Current immutable keyset for encrypted vaults.
    pub keyset_id: Option<String>,
    /// This device's random remote alias.
    pub device_alias: Option<String>,
    /// Previous plaintext prefix retained after explicit migration.
    pub plaintext_backup_prefix: Option<String>,
}

impl Default for LocalSyncState {
    fn default() -> Self {
        Self {
            schema_version: super::STATE_SCHEMA_VERSION,
            vault_id: None,
            last_synced_at: None,
            base: BTreeMap::new(),
            files: BTreeMap::new(),
            protocol_version: super::MANIFEST_SCHEMA_VERSION,
            key_generation: 0,
            manifest_revision: 0,
            manifest_fingerprint: None,
            keyset_id: None,
            device_alias: None,
            plaintext_backup_prefix: None,
        }
    }
}

/// Load sync state from disk; a missing file yields a fresh state.
pub fn load_sync_state(path: &Path) -> Result<LocalSyncState, SyncError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut state: LocalSyncState = serde_json::from_slice(&bytes).map_err(|error| {
                SyncError::State(format!("invalid sync state {}: {error}", path.display()))
            })?;
            if state.schema_version <= 2 {
                state.schema_version = super::STATE_SCHEMA_VERSION;
            }
            if state.schema_version != super::STATE_SCHEMA_VERSION {
                return Err(SyncError::State(format!(
                    "unsupported sync state schema version {}",
                    state.schema_version
                )));
            }
            match state.protocol_version {
                super::MANIFEST_SCHEMA_VERSION
                    if state.key_generation == 0
                        && state.keyset_id.is_none()
                        && state.device_alias.is_none() => {}
                super::ENCRYPTED_MANIFEST_SCHEMA_VERSION
                    if state.key_generation > 0
                        && state.keyset_id.is_some()
                        && state.device_alias.is_some() => {}
                _ => {
                    return Err(SyncError::State(
                        "inconsistent protocol security state".into(),
                    ));
                }
            }
            Ok(state)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LocalSyncState::default()),
        Err(error) => Err(SyncError::Io {
            path: path.to_path_buf(),
            source: error,
        }),
    }
}

/// Persist sync state atomically with `0600` permissions.
pub fn save_sync_state(path: &Path, state: &LocalSyncState) -> Result<(), SyncError> {
    let bytes = serde_json::to_vec(state)
        .map_err(|error| SyncError::State(format!("failed to serialize sync state: {error}")))?;
    write_atomic_file(path, &bytes, Some(0o600)).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_roundtrip_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let fresh = load_sync_state(&path).unwrap();
        assert_eq!(fresh.schema_version, crate::sync::STATE_SCHEMA_VERSION);
        assert!(fresh.base.is_empty());

        let mut state = fresh.clone();
        state.vault_id = Some("vault".into());
        state.base.insert("a.md".into(), "hash".into());
        state.files.insert(
            "a.md".into(),
            CachedFile {
                size: 3,
                mtime_ns: 42,
                hash: "hash".into(),
            },
        );
        save_sync_state(&path, &state).unwrap();
        assert_eq!(load_sync_state(&path).unwrap(), state);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn schema_one_and_two_states_upgrade_with_revision_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        std::fs::write(&path, br#"{"schema_version":1}"#).unwrap();
        let v1 = load_sync_state(&path).unwrap();
        assert_eq!(v1.schema_version, super::super::STATE_SCHEMA_VERSION);
        assert_eq!(v1.manifest_revision, 0);
        assert_eq!(v1.manifest_fingerprint, None);

        std::fs::write(&path, br#"{"schema_version":2,"manifest_revision":7}"#).unwrap();
        let v2 = load_sync_state(&path).unwrap();
        assert_eq!(v2.schema_version, super::super::STATE_SCHEMA_VERSION);
        assert_eq!(v2.manifest_revision, 7);
        assert_eq!(v2.manifest_fingerprint, None);
    }

    #[test]
    fn corrupt_or_future_state_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, b"not json").unwrap();
        assert!(load_sync_state(&path).is_err());
        std::fs::write(&path, br#"{"schema_version": 99}"#).unwrap();
        assert!(load_sync_state(&path).is_err());
    }
}
