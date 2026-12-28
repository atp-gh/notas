//! Remote manifest format and object key helpers.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::SyncError;
use super::crypto::{DeviceIdentity, EntryEncryption};

/// Plaintext manifest schema version retained for legacy vaults.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
/// Encrypted manifest schema version.
pub const ENCRYPTED_MANIFEST_SCHEMA_VERSION: u32 = 2;
/// Tombstones older than this are dropped from the manifest.
pub const TOMBSTONE_TTL_SECS: i64 = 30 * 24 * 60 * 60;
pub const MANIFEST_FILE: &str = "manifest.json";
pub const OBJECTS_DIR: &str = "objects";

/// One path's remote state. A tombstone has `deleted_at` set and keeps no content hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub size: u64,
    /// Unix seconds of the last update.
    pub updated_at: i64,
    /// Identifier of the device that wrote this entry.
    pub device_id: String,
    /// Set for deletion tombstones (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<i64>,
    /// Ciphertext object identity and wrapped DEK for encrypted vaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<EntryEncryption>,
}

impl ManifestEntry {
    pub fn active(hash: impl Into<String>, size: u64, updated_at: i64, device_id: &str) -> Self {
        Self {
            hash: hash.into(),
            size,
            updated_at,
            device_id: device_id.to_string(),
            deleted_at: None,
            encryption: None,
        }
    }

    pub fn tombstone(deleted_at: i64, device_id: &str) -> Self {
        Self {
            hash: String::new(),
            size: 0,
            updated_at: deleted_at,
            device_id: device_id.to_string(),
            deleted_at: Some(deleted_at),
            encryption: None,
        }
    }

    pub fn is_tombstone(&self) -> bool {
        self.deleted_at.is_some()
    }
}

/// Complete remote index of a vault: every synced path plus recent tombstones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub vault_id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub entries: BTreeMap<String, ManifestEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub devices: BTreeMap<String, DeviceIdentity>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub revoked_devices: BTreeMap<String, DeviceIdentity>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub used_pairing_ids: BTreeSet<String>,
}

const MANIFEST_FINGERPRINT_DOMAIN: &[u8] = b"notas/s3-e2ee/logical-manifest-fingerprint/v1\0";

fn tombstone_expired(entry: &ManifestEntry, now: i64) -> bool {
    entry.deleted_at.is_some_and(|deleted_at| {
        !(deleted_at > now || now.saturating_sub(deleted_at) <= TOMBSTONE_TTL_SECS)
    })
}

pub(crate) fn manifest_fingerprint_from_bytes(logical: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(MANIFEST_FINGERPRINT_DOMAIN);
    hasher.update(logical);
    hasher.finalize().to_hex().to_string()
}

pub(crate) fn manifest_fingerprint(manifest: &Manifest) -> Result<String, SyncError> {
    let logical = serde_json::to_vec(manifest).map_err(|error| {
        SyncError::Other(format!(
            "failed to serialize logical manifest fingerprint: {error}"
        ))
    })?;
    Ok(manifest_fingerprint_from_bytes(&logical))
}

impl Manifest {
    pub fn new(vault_id: impl Into<String>) -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            vault_id: vault_id.into(),
            revision: 0,
            entries: BTreeMap::new(),
            devices: BTreeMap::new(),
            revoked_devices: BTreeMap::new(),
            used_pairing_ids: BTreeSet::new(),
        }
    }

    pub fn new_encrypted(vault_id: impl Into<String>, identity: DeviceIdentity) -> Self {
        let mut manifest = Self::new(vault_id);
        manifest.schema_version = ENCRYPTED_MANIFEST_SCHEMA_VERSION;
        manifest.devices.insert(identity.alias.clone(), identity);
        manifest
    }

    pub(crate) fn bump_revision(&mut self) -> Result<(), SyncError> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| SyncError::InvalidManifest("manifest revision is exhausted".into()))?;
        Ok(())
    }

    /// Remove tombstones older than [`TOMBSTONE_TTL_SECS`]. Future timestamps are kept.
    pub fn prune_tombstones(&mut self, now: i64) {
        self.entries
            .retain(|_, entry| !tombstone_expired(entry, now));
    }

    pub(crate) fn has_expired_tombstones(&self, now: i64) -> bool {
        self.entries
            .values()
            .any(|entry| tombstone_expired(entry, now))
    }

    /// Whether the active entries are exactly `base` without allocating a new map.
    pub(crate) fn matches_active(&self, base: &BTreeMap<String, String>) -> bool {
        // Both maps are sorted by path, so a merge walk compares them in O(n) without
        // per-entry tree lookups.
        let mut base_entries = base.iter();
        for (path, entry) in &self.entries {
            if entry.is_tombstone() {
                continue;
            }
            let Some((base_path, base_hash)) = base_entries.next() else {
                return false;
            };
            if base_path != path || base_hash != &entry.hash {
                return false;
            }
        }
        base_entries.next().is_none()
    }

    /// Active path -> hash map.
    pub fn active_entries(&self) -> BTreeMap<String, String> {
        self.entries
            .iter()
            .filter(|(_, entry)| !entry.is_tombstone())
            .map(|(path, entry)| (path.clone(), entry.hash.clone()))
            .collect()
    }

    pub fn active_count(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| !entry.is_tombstone())
            .count()
    }
}

fn remote_path<'a>(
    prefix: &'a str,
    parts: impl IntoIterator<Item = &'a str>,
) -> object_store::path::Path {
    let prefix_parts = prefix
        .trim()
        .trim_matches('/')
        .split('/')
        .filter(|part| !part.is_empty());
    object_store::path::Path::from_iter(prefix_parts.chain(parts))
}

/// Object key for the remote manifest under `prefix`.
pub fn manifest_path(prefix: &str) -> object_store::path::Path {
    remote_path(prefix, [MANIFEST_FILE])
}

/// Object key for a content-addressed blob under `prefix`.
pub fn object_path(prefix: &str, hash: &str) -> object_store::path::Path {
    remote_path(prefix, [OBJECTS_DIR, hash])
}

/// Precomputed object namespace for repeated content-addressed blob lookups under one prefix.
pub(crate) struct ObjectPathBase(object_store::path::Path);

impl ObjectPathBase {
    pub(crate) fn for_prefix(prefix: &str) -> Self {
        Self(remote_path(prefix, [OBJECTS_DIR]))
    }

    pub(crate) fn object_path(&self, hash: &str) -> Result<object_store::path::Path, SyncError> {
        let base = self.0.as_ref();
        let mut raw = String::with_capacity(base.len() + 1 + hash.len());
        raw.push_str(base);
        raw.push('/');
        raw.push_str(hash);
        object_store::path::Path::parse(raw).map_err(|error| {
            SyncError::Other(format!("invalid object path for hash {hash:?}: {error}"))
        })
    }
}

pub(crate) fn keyset_device_path(
    prefix: &str,
    keyset: &str,
    alias: &str,
) -> object_store::path::Path {
    remote_path(prefix, ["keysets", keyset, "devices", alias])
}

pub(crate) fn keyset_recovery_path(prefix: &str, keyset: &str) -> object_store::path::Path {
    remote_path(prefix, ["keysets", keyset, "recovery"])
}

pub(crate) fn pairing_request_path(prefix: &str, pairing_id: &str) -> object_store::path::Path {
    remote_path(prefix, ["pairing", "requests", pairing_id])
}

pub(crate) fn pairing_response_path(prefix: &str, pairing_id: &str) -> object_store::path::Path {
    remote_path(prefix, ["pairing", "responses", pairing_id])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_roundtrip_and_pruning() {
        let mut manifest = Manifest::new("vault-1");
        manifest
            .entries
            .insert("a.md".into(), ManifestEntry::active("abc", 12, 100, "dev"));
        manifest
            .entries
            .insert("old.md".into(), ManifestEntry::tombstone(100, "dev"));
        manifest
            .entries
            .insert("future.md".into(), ManifestEntry::tombstone(10_000, "dev"));
        let json = serde_json::to_string(&manifest).unwrap();
        let parsed: Manifest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, manifest);
        assert_eq!(parsed.active_entries().len(), 1);
        assert_eq!(parsed.active_count(), 1);

        manifest.prune_tombstones(100 + TOMBSTONE_TTL_SECS + 1);
        assert!(manifest.entries.contains_key("a.md"));
        assert!(manifest.entries.contains_key("future.md"));
        assert!(!manifest.entries.contains_key("old.md"));
    }

    #[test]
    fn logical_fingerprint_is_deterministic_and_covers_revision_and_entries() {
        let mut manifest = Manifest::new("vault");
        let initial = manifest_fingerprint(&manifest).unwrap();
        assert_eq!(manifest_fingerprint(&manifest).unwrap(), initial);

        manifest.revision = 1;
        assert_ne!(manifest_fingerprint(&manifest).unwrap(), initial);
        manifest.entries.insert(
            "note.md".into(),
            ManifestEntry::active("a".repeat(64), 1, 0, "device"),
        );
        let with_entry = manifest_fingerprint(&manifest).unwrap();
        assert_ne!(with_entry, initial);
        manifest.entries.get_mut("note.md").unwrap().device_id = "other-device".into();
        assert_ne!(manifest_fingerprint(&manifest).unwrap(), with_entry);
    }

    #[test]
    fn missing_revision_defaults_to_zero() {
        let manifest: Manifest =
            serde_json::from_str(r#"{"schema_version":2,"vault_id":"vault"}"#).unwrap();
        assert_eq!(manifest.revision, 0);
    }

    #[test]
    fn revision_overflow_is_rejected_without_wrapping() {
        let mut manifest = Manifest::new("vault");
        manifest.revision = u64::MAX;
        assert!(manifest.bump_revision().is_err());
        assert_eq!(manifest.revision, u64::MAX);
    }

    #[test]
    fn object_keys_respect_prefix() {
        let path = manifest_path("/notas/");
        assert_eq!(path.as_ref(), "notas/manifest.json");
        let blob = object_path("notas", "deadbeef");
        assert_eq!(blob.as_ref(), "notas/objects/deadbeef");
        let root_manifest = manifest_path("");
        assert_eq!(root_manifest.as_ref(), "manifest.json");
        let root_blob = object_path("", "deadbeef");
        assert_eq!(root_blob.as_ref(), "objects/deadbeef");
    }
}
