//! Merge engine: reconcile local vault files, local baseline, and the remote manifest,
//! upload/download content-addressed blobs, and commit the manifest with optimistic concurrency.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use object_store::{ObjectStore, UpdateVersion};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::macros::format_description;
use uuid::Uuid;

use super::STATE_SCHEMA_VERSION;
use super::SyncError;
use super::client::{self, ManifestWrite};
use super::crypto::{self, CryptoContext, MANIFEST_FORMAT};
use super::keystore::VaultSecrets;
use super::manifest::{
    ENCRYPTED_MANIFEST_SCHEMA_VERSION, MANIFEST_SCHEMA_VERSION, Manifest, ManifestEntry,
    ObjectPathBase, manifest_fingerprint, manifest_fingerprint_from_bytes,
};
use super::state::{CachedFile, LocalSyncState, load_sync_state, save_sync_state};
use crate::config::device_short_id;
use crate::vault;

/// Parameters for one sync run.
#[derive(Debug, Clone)]
pub struct SyncOptions<'a> {
    pub vault_root: &'a Path,
    pub state_path: &'a Path,
    pub prefix: &'a str,
    pub device_id: &'a str,
    /// Current time as Unix seconds (injected so tests can control tombstones).
    pub now: i64,
    pub max_manifest_attempts: usize,
    /// Unlocked encrypted-vault keys. `None` selects the legacy plaintext protocol.
    pub security: Option<&'a VaultSecrets>,
    allow_encrypted_bootstrap: bool,
}

impl<'a> SyncOptions<'a> {
    pub fn new(
        vault_root: &'a Path,
        state_path: &'a Path,
        prefix: &'a str,
        device_id: &'a str,
        now: i64,
    ) -> Self {
        Self {
            vault_root,
            state_path,
            prefix,
            device_id,
            now,
            max_manifest_attempts: 8,
            security: None,
            allow_encrypted_bootstrap: false,
        }
    }

    pub fn with_security(mut self, security: &'a VaultSecrets) -> Self {
        self.security = Some(security);
        self
    }

    /// Explicitly permits initializing a fresh encrypted vault when no manifest exists.
    #[must_use]
    pub fn with_encrypted_bootstrap(mut self) -> Self {
        self.allow_encrypted_bootstrap = true;
        self
    }
}

/// The side on which a planned deletion takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionDirection {
    /// A remote tombstone will remove the local file.
    Local,
    /// A local absence will create a remote tombstone.
    Remote,
}

/// One deletion in a sync plan that may require confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDeletion {
    pub path: String,
    pub direction: DeletionDirection,
}

/// Classified summary of a completed sync or restore.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Ordinary original-path uploads; conflict copies are counted separately.
    pub uploaded: usize,
    /// Files written locally from remote content.
    pub downloaded: usize,
    /// Local files removed because the remote deleted them.
    pub deleted_local: usize,
    /// Conflict copies created for concurrent edits.
    pub conflicts: usize,
    /// New deletion tombstones written.
    pub tombstoned: usize,
    /// Deletions reversed automatically for edits or explicitly by the user.
    pub deletions_kept: usize,
    /// Whether the remote manifest object was written this run.
    pub manifest_written: bool,
    /// Whether this run initialized a fresh, empty remote vault.
    pub initialized_empty: bool,
    /// Number of active (non-tombstone) entries in the resulting manifest.
    pub active_entries: usize,
    /// Original paths uploaded from local content.
    pub uploaded_paths: Vec<String>,
    /// Paths written locally from remote content.
    pub downloaded_paths: Vec<String>,
    /// Local paths removed by remote tombstones.
    pub deleted_local_paths: Vec<String>,
    /// Conflict-copy paths created for concurrent edits.
    pub conflict_paths: Vec<String>,
    /// Paths for which this run created remote tombstones.
    pub tombstoned_paths: Vec<String>,
    /// Paths whose deletions were reversed automatically or by confirmation.
    pub deletions_kept_paths: Vec<String>,
}

/// A deletion plan whose exact inputs and operations are bound by `fingerprint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPlan {
    /// BLAKE3 digest of semantic local, baseline, remote, operation, and timestamp inputs.
    pub fingerprint: String,
    /// Unix timestamp used for every operation in this plan.
    pub planned_at: i64,
    /// Deletions requiring a common apply or preserve decision.
    pub deletions: Vec<PlannedDeletion>,
    /// Predicted report when applying the deletions.
    pub report: SyncReport,
}

/// User decision for every deletion in a confirmed plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionResolution {
    Apply,
    Preserve,
}

/// Result of planning and possibly executing a sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    Completed(SyncReport),
    ConfirmationRequired(SyncPlan),
}

struct UploadSource {
    path: String,
    plaintext_hash: String,
    bytes: Option<Vec<u8>>,
}

impl UploadSource {
    fn local(path: &str, plaintext_hash: &str) -> Self {
        Self {
            path: path.to_string(),
            plaintext_hash: plaintext_hash.to_string(),
            bytes: None,
        }
    }

    fn bytes(path: &str, plaintext_hash: &str, bytes: Vec<u8>) -> Self {
        Self {
            path: path.to_string(),
            plaintext_hash: plaintext_hash.to_string(),
            bytes: Some(bytes),
        }
    }
}

struct SyncPass {
    planned_at: i64,
    prior_vault_id: Option<String>,
    prior_last_synced_at: Option<i64>,
    local_hashes: BTreeMap<String, String>,
    /// Whether the file fingerprint cache changed during the local scan.
    files_changed: bool,
    manifest_base: Manifest,
    version: Option<UpdateVersion>,
    new_manifest: Manifest,
    /// Fingerprint already verified for the unchanged encrypted manifest.
    known_fingerprint: Option<String>,
    downloads: BTreeMap<String, String>,
    deletes: Vec<String>,
    conflict_writes: Vec<(String, String, Vec<u8>)>,
    uploads: BTreeMap<String, UploadSource>,
    deletions: Vec<PlannedDeletion>,
    report: SyncReport,
}

impl SyncPass {
    fn plan_download(&mut self, path: String, hash: String) {
        self.downloads.insert(path.clone(), hash);
        self.report.downloaded += 1;
        self.report.downloaded_paths.push(path);
    }

    fn plan_upload(&mut self, path: &str, hash: &str, size: u64, device_id: &str) {
        let upload_key = if self.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
            path.to_string()
        } else {
            hash.to_string()
        };
        self.uploads
            .entry(upload_key)
            .or_insert_with(|| UploadSource::local(path, hash));
        self.new_manifest.entries.insert(
            path.to_string(),
            ManifestEntry::active(hash, size, self.planned_at, device_id),
        );
        self.report.uploaded += 1;
        self.report.uploaded_paths.push(path.to_string());
    }

    fn plan_kept(&mut self, path: &str) {
        self.report.deletions_kept += 1;
        self.report.deletions_kept_paths.push(path.to_string());
    }

    fn refresh_manifest_report(&mut self) -> Result<(), SyncError> {
        if self.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
            self.new_manifest.revision = self.manifest_base.revision;
        }
        self.report.manifest_written =
            self.version.is_none() || self.new_manifest != self.manifest_base;
        if self.report.manifest_written
            && self.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION
        {
            self.new_manifest.bump_revision()?;
        }
        self.report.active_entries = self.new_manifest.active_count();
        Ok(())
    }

    fn fingerprint(&self, state: &LocalSyncState) -> Result<String, SyncError> {
        #[derive(Serialize)]
        struct UploadFingerprint<'a> {
            hash: &'a str,
            source_path: &'a str,
        }

        #[derive(Serialize)]
        struct DeletionFingerprint<'a> {
            path: &'a str,
            direction: &'a str,
        }

        #[derive(Serialize)]
        struct ConflictFingerprint<'a> {
            path: &'a str,
            hash: &'a str,
        }

        #[derive(Serialize)]
        struct Fingerprint<'a> {
            format: u8,
            planned_at: i64,
            local_paths: &'a BTreeMap<String, String>,
            baseline: &'a BTreeMap<String, String>,
            baseline_vault_id: &'a Option<String>,
            baseline_last_synced_at: Option<i64>,
            protocol_version: u32,
            key_generation: u64,
            manifest_revision: u64,
            manifest_fingerprint: &'a Option<String>,
            keyset_id: &'a Option<String>,
            device_alias: &'a Option<String>,
            remote_manifest: &'a Manifest,
            remote_e_tag: &'a Option<String>,
            remote_storage_version: &'a Option<String>,
            planned_manifest: &'a Manifest,
            downloads: &'a BTreeMap<String, String>,
            local_deletes: &'a [String],
            uploads: Vec<UploadFingerprint<'a>>,
            conflicts: Vec<ConflictFingerprint<'a>>,
            deletions: Vec<DeletionFingerprint<'a>>,
        }

        let (remote_e_tag, remote_storage_version) = match &self.version {
            Some(version) => (&version.e_tag, &version.version),
            None => {
                static EMPTY: Option<String> = None;
                (&EMPTY, &EMPTY)
            }
        };
        let fingerprint = Fingerprint {
            format: 1,
            planned_at: self.planned_at,
            local_paths: &self.local_hashes,
            baseline: &state.base,
            baseline_vault_id: &self.prior_vault_id,
            baseline_last_synced_at: self.prior_last_synced_at,
            protocol_version: state.protocol_version,
            key_generation: state.key_generation,
            manifest_revision: state.manifest_revision,
            manifest_fingerprint: &state.manifest_fingerprint,
            keyset_id: &state.keyset_id,
            device_alias: &state.device_alias,
            remote_manifest: &self.manifest_base,
            remote_e_tag,
            remote_storage_version,
            planned_manifest: &self.new_manifest,
            downloads: &self.downloads,
            local_deletes: &self.deletes,
            uploads: self
                .uploads
                .values()
                .map(|source| UploadFingerprint {
                    hash: &source.plaintext_hash,
                    source_path: &source.path,
                })
                .collect(),
            conflicts: self
                .conflict_writes
                .iter()
                .map(|(path, hash, _)| ConflictFingerprint { path, hash })
                .collect(),
            deletions: self
                .deletions
                .iter()
                .map(|deletion| DeletionFingerprint {
                    path: &deletion.path,
                    direction: match deletion.direction {
                        DeletionDirection::Local => "local",
                        DeletionDirection::Remote => "remote",
                    },
                })
                .collect(),
        };
        let encoded = serde_json::to_vec(&fingerprint).map_err(|error| {
            SyncError::Other(format!("failed to encode sync plan fingerprint: {error}"))
        })?;
        Ok(blake3_hex(&encoded))
    }

    fn public_plan(&self, state: &LocalSyncState) -> Result<SyncPlan, SyncError> {
        Ok(SyncPlan {
            fingerprint: self.fingerprint(state)?,
            planned_at: self.planned_at,
            deletions: self.deletions.clone(),
            report: self.report.clone(),
        })
    }

    fn preserve_deletions(
        &mut self,
        options: &SyncOptions<'_>,
        files: &BTreeMap<String, CachedFile>,
    ) -> Result<(), SyncError> {
        let planned = self.deletions.clone();
        for deletion in planned {
            match deletion.direction {
                DeletionDirection::Remote => {
                    let entry = self
                        .manifest_base
                        .entries
                        .get(&deletion.path)
                        .filter(|entry| !entry.is_tombstone())
                        .ok_or(SyncError::PlanChanged)?;
                    let hash = entry.hash.clone();
                    self.new_manifest
                        .entries
                        .insert(deletion.path.clone(), entry.clone());
                    self.report
                        .tombstoned_paths
                        .retain(|path| path != &deletion.path);
                    self.plan_download(deletion.path.clone(), hash);
                }
                DeletionDirection::Local => {
                    let hash = self
                        .local_hashes
                        .get(&deletion.path)
                        .cloned()
                        .ok_or(SyncError::PlanChanged)?;
                    let size = files.get(&deletion.path).map_or(0, |file| file.size);
                    self.deletes.retain(|path| path != &deletion.path);
                    self.report
                        .deleted_local_paths
                        .retain(|path| path != &deletion.path);
                    self.plan_upload(&deletion.path, &hash, size, options.device_id);
                }
            }
            self.plan_kept(&deletion.path);
        }
        self.report.tombstoned = self.report.tombstoned_paths.len();
        self.report.deleted_local = self.report.deleted_local_paths.len();
        self.refresh_manifest_report()?;
        Ok(())
    }
}

/// Run a sync, returning a confirmation plan before any write when deletion safety requires it.
///
/// Ordinary runs retry a local mid-scan change up to three times and retain conditional-manifest
/// retries. A confirmation plan contains no uploaded blobs, local writes, manifest writes, or
/// baseline writes.
///
/// # Errors
///
/// Returns [`SyncError`] for invalid state or manifests, storage and filesystem failures, unsafe
/// empty initialization, or exhausted concurrency retries.
pub async fn run_sync(
    store: &dyn ObjectStore,
    options: &SyncOptions<'_>,
) -> Result<SyncOutcome, SyncError> {
    let mut last_error = None;
    for _ in 0..3 {
        match run_sync_once(store, options).await {
            Ok(outcome) => return Ok(outcome),
            Err(error @ SyncError::LocalChanged { .. }) => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or(SyncError::LocalChanged {
        path: String::new(),
    }))
}

/// Resolve a previously returned deletion plan without changing its semantic inputs.
///
/// [`DeletionResolution::Preserve`] reverses every planned deletion, including mixed local and
/// remote directions. Approved plans are not retried into a different merge after a manifest CAS
/// conflict.
///
/// # Errors
///
/// Returns [`SyncError::PlanChanged`] if local content, baseline state, the remote manifest or its
/// version, or any planned operation differs from the approved plan. Other [`SyncError`] variants
/// report storage and filesystem failures while applying the validated plan.
pub async fn resolve_sync(
    store: &dyn ObjectStore,
    options: &SyncOptions<'_>,
    plan: &SyncPlan,
    resolution: DeletionResolution,
) -> Result<SyncReport, SyncError> {
    let mut state = load_sync_state(options.state_path)?;
    let mut planned_options = options.clone();
    planned_options.now = plan.planned_at;
    let mut pass = match prepare_pass(store, &planned_options, &mut state).await {
        Ok(pass) => pass,
        Err(SyncError::LocalChanged { .. } | SyncError::UnsafeEmptyBootstrap) => {
            return Err(SyncError::PlanChanged);
        }
        Err(error) => return Err(error),
    };
    if !needs_confirmation(&pass)
        || pass.deletions != plan.deletions
        || pass.report != plan.report
        || pass.fingerprint(&state)? != plan.fingerprint
    {
        return Err(SyncError::PlanChanged);
    }

    if resolution == DeletionResolution::Preserve {
        pass.preserve_deletions(&planned_options, &state.files)?;
    }
    match execute_pass(store, &planned_options, &mut state, pass).await {
        Ok(Execution::Completed(report)) => Ok(report),
        Ok(Execution::Conflict(_)) | Err(SyncError::LocalChanged { .. }) => {
            Err(SyncError::PlanChanged)
        }
        Err(error) => Err(error),
    }
}

/// Restore active remote files into a missing or truly empty local vault.
///
/// Every blob is hash-verified and staged beside, but outside, the vault before the target is
/// replaced. Restore ignores any previous baseline, never writes the remote manifest, and saves a
/// new baseline only after all files have been restored.
///
/// # Errors
///
/// Returns [`SyncError::RestoreUnavailable`] when the manifest is missing or has no active files,
/// and [`SyncError::RestoreTargetNotEmpty`] when the local target cannot be replaced safely. Other
/// [`SyncError`] variants report invalid remote data, download/hash failures, and filesystem errors.
pub async fn restore_vault(
    store: &dyn ObjectStore,
    options: &SyncOptions<'_>,
) -> Result<SyncReport, SyncError> {
    restore_target_status(options.vault_root)?;
    let Some((bytes, _)) = client::fetch_manifest(store, options.prefix).await? else {
        return Err(SyncError::RestoreUnavailable(
            "remote manifest does not exist".into(),
        ));
    };
    let (manifest, remote_context) = decode_remote_manifest(&bytes, options.security)?;
    validate_manifest(&manifest)?;
    let logical_fingerprint = remote_context
        .as_ref()
        .map(|_| manifest_fingerprint(&manifest))
        .transpose()?;
    if let Some(context) = remote_context.as_ref() {
        authorize_device(&manifest, context, options.security)?;
        let persisted = match load_sync_state(options.state_path) {
            Ok(state) => Some(state),
            // Restore has always tolerated an invalid old baseline, but valid revisions are binding.
            Err(SyncError::State(_)) => None,
            Err(error) => return Err(error),
        };
        let persisted_revision = persisted
            .as_ref()
            .map_or(0, |state| state.manifest_revision);
        if manifest.revision < persisted_revision {
            return Err(SyncError::ManifestRollback {
                remote: manifest.revision,
                local: persisted_revision,
            });
        }
        if manifest.revision == persisted_revision
            && let Some(expected) = persisted
                .as_ref()
                .and_then(|state| state.manifest_fingerprint.as_deref())
            && logical_fingerprint.as_deref() != Some(expected)
        {
            return Err(SyncError::ManifestRollback {
                remote: manifest.revision,
                local: persisted_revision,
            });
        }
    }
    if manifest.active_count() == 0 {
        return Err(SyncError::RestoreUnavailable(
            "remote manifest has no active files".into(),
        ));
    }

    let mut staging = RestoreStaging::new(options.vault_root)?;
    let mut paths_by_object: BTreeMap<(&str, &str), Vec<(&String, &ManifestEntry)>> =
        BTreeMap::new();
    for (path, entry) in &manifest.entries {
        if !entry.is_tombstone() {
            paths_by_object
                .entry(download_cache_key(entry))
                .or_default()
                .push((path, entry));
        }
    }
    let mut files = BTreeMap::new();
    let mut downloaded_paths = Vec::with_capacity(manifest.active_count());
    let mut wrap_key = None;
    let object_paths = ObjectPathBase::for_prefix(options.prefix);
    for entries in paths_by_object.into_values() {
        let Some((_, first_entry)) = entries.first().copied() else {
            continue;
        };
        let bytes = download_entry(
            store,
            options,
            &manifest,
            first_entry,
            &mut wrap_key,
            &object_paths,
        )
        .await?;
        for (path, entry) in entries {
            if entry.hash != first_entry.hash || entry.size != first_entry.size {
                return Err(SyncError::InvalidManifest(
                    "shared encrypted object has inconsistent plaintext metadata".into(),
                ));
            }
            vault::atomic_write_bytes(staging.path(), path, &bytes)?;
            files.insert(
                path.clone(),
                cached_file_for_bytes(staging.path(), path, &entry.hash)?,
            );
            downloaded_paths.push(path.clone());
        }
    }
    downloaded_paths.sort();

    // Recheck after downloads so files created concurrently are never overwritten.
    restore_target_status(options.vault_root)?;
    std::fs::rename(staging.path(), options.vault_root).map_err(|source| SyncError::Io {
        path: options.vault_root.to_path_buf(),
        source,
    })?;
    staging.keep();

    let state = LocalSyncState {
        schema_version: STATE_SCHEMA_VERSION,
        vault_id: Some(manifest.vault_id.clone()),
        last_synced_at: Some(options.now),
        base: manifest.active_entries(),
        files,
        protocol_version: remote_context
            .as_ref()
            .map_or(MANIFEST_SCHEMA_VERSION, |_| {
                ENCRYPTED_MANIFEST_SCHEMA_VERSION
            }),
        key_generation: remote_context
            .as_ref()
            .map_or(0, |context| context.key_generation),
        manifest_revision: manifest.revision,
        manifest_fingerprint: logical_fingerprint,
        keyset_id: remote_context
            .as_ref()
            .map(|context| context.keyset_id.clone()),
        device_alias: options
            .security
            .map(|security| security.device_identity().alias.clone()),
        plaintext_backup_prefix: None,
    };
    save_sync_state(options.state_path, &state)?;

    let downloaded = downloaded_paths.len();
    Ok(SyncReport {
        downloaded,
        active_entries: downloaded,
        downloaded_paths,
        ..SyncReport::default()
    })
}

async fn run_sync_once(
    store: &dyn ObjectStore,
    options: &SyncOptions<'_>,
) -> Result<SyncOutcome, SyncError> {
    let mut state = load_sync_state(options.state_path)?;
    let mut carried = SyncReport::default();

    for attempt in 0..options.max_manifest_attempts.max(1) {
        let pass = prepare_pass(store, options, &mut state).await?;
        if needs_confirmation(&pass) {
            return Ok(SyncOutcome::ConfirmationRequired(pass.public_plan(&state)?));
        }

        match execute_pass(store, options, &mut state, pass).await? {
            Execution::Completed(report) => {
                return Ok(SyncOutcome::Completed(merge_carried_report(
                    carried, report,
                )));
            }
            Execution::Conflict(report) => {
                if attempt + 1 >= options.max_manifest_attempts.max(1) {
                    return Err(SyncError::ManifestConflict {
                        attempts: attempt + 1,
                    });
                }
                carry_local_effects(&mut carried, &report);
            }
        }
    }

    Err(SyncError::ManifestConflict {
        attempts: options.max_manifest_attempts.max(1),
    })
}

async fn prepare_pass(
    store: &dyn ObjectStore,
    options: &SyncOptions<'_>,
    state: &mut LocalSyncState,
) -> Result<SyncPass, SyncError> {
    let prior_vault_id = state.vault_id.clone();
    let prior_last_synced_at = state.last_synced_at;
    let fresh = state.vault_id.is_none() && state.base.is_empty() && state.last_synced_at.is_none();
    let (local_hashes, files_changed) = scan_local(options.vault_root, &mut state.files)?;
    let remote = client::fetch_manifest(store, options.prefix).await?;
    let (manifest_base, version, known_fingerprint) = match remote {
        Some((bytes, version)) => {
            let (manifest, remote_context) = decode_remote_manifest(&bytes, options.security)?;
            validate_manifest(&manifest)?;
            let known_fingerprint =
                negotiate_state(state, &manifest, remote_context, options.security, fresh)?;
            match &state.vault_id {
                Some(local_id) if local_id != &manifest.vault_id => {
                    return Err(SyncError::VaultIdMismatch {
                        local: local_id.clone(),
                        remote: manifest.vault_id.clone(),
                    });
                }
                Some(_) => {}
                None => state.vault_id = Some(manifest.vault_id.clone()),
            }
            (manifest, Some(version), known_fingerprint)
        }
        None => {
            if let Some(security) = options.security {
                if !fresh {
                    if state.protocol_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
                        return Err(SyncError::MissingEncryptedManifest);
                    }
                    return Err(SyncError::ProtocolMismatch {
                        expected: MANIFEST_SCHEMA_VERSION,
                        found: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
                    });
                }
                if !options.allow_encrypted_bootstrap {
                    return Err(SyncError::MissingEncryptedManifest);
                }
                if local_hashes.is_empty() && state.last_synced_at.is_some() {
                    return Err(SyncError::UnsafeEmptyBootstrap);
                }
                let context = security.context();
                state.vault_id = Some(context.vault_id.clone());
                state.protocol_version = ENCRYPTED_MANIFEST_SCHEMA_VERSION;
                state.key_generation = context.key_generation;
                state.keyset_id = Some(context.keyset_id.clone());
                state.device_alias = Some(security.device_identity().alias.clone());
                (
                    Manifest::new_encrypted(
                        context.vault_id.clone(),
                        security.device_identity().clone(),
                    ),
                    None,
                    None,
                )
            } else {
                if state.protocol_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
                    return Err(SyncError::EncryptionRequired);
                }
                if local_hashes.is_empty() && !fresh {
                    return Err(SyncError::UnsafeEmptyBootstrap);
                }
                let vault_id = state
                    .vault_id
                    .clone()
                    .unwrap_or_else(|| Uuid::now_v7().to_string());
                state.vault_id = Some(vault_id.clone());
                (Manifest::new(vault_id), None, None)
            }
        }
    };

    let manifest_missing = version.is_none();
    if !manifest_missing
        && local_hashes == state.base
        && !manifest_base.has_expired_tombstones(options.now)
        && manifest_base.matches_active(&state.base)
    {
        let active_entries = manifest_base.active_count();
        return Ok(SyncPass {
            planned_at: options.now,
            prior_vault_id,
            prior_last_synced_at,
            local_hashes,
            files_changed,
            manifest_base: Manifest::new(""),
            version,
            new_manifest: manifest_base,
            known_fingerprint,
            downloads: BTreeMap::new(),
            deletes: Vec::new(),
            conflict_writes: Vec::new(),
            uploads: BTreeMap::new(),
            deletions: Vec::new(),
            report: SyncReport {
                active_entries,
                ..SyncReport::default()
            },
        });
    }

    let mut new_manifest = manifest_base.clone();
    new_manifest.prune_tombstones(options.now);
    let mut pass = SyncPass {
        planned_at: options.now,
        prior_vault_id,
        prior_last_synced_at,
        local_hashes,
        files_changed,
        manifest_base,
        version,
        new_manifest,
        known_fingerprint,
        downloads: BTreeMap::new(),
        deletes: Vec::new(),
        conflict_writes: Vec::new(),
        uploads: BTreeMap::new(),
        deletions: Vec::new(),
        report: SyncReport::default(),
    };

    if manifest_missing {
        // A missing manifest is never evidence that local files were deleted remotely.
        let local_hashes = std::mem::take(&mut pass.local_hashes);
        let encrypted = pass.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION;
        let mut entries = Vec::with_capacity(local_hashes.len());
        let mut uploads = Vec::with_capacity(local_hashes.len());
        pass.report.uploaded_paths.reserve(local_hashes.len());
        for (path, hash) in &local_hashes {
            let size = state.files.get(path).map_or(0, |file| file.size);
            let upload_key = if encrypted {
                path.clone()
            } else {
                hash.clone()
            };
            uploads.push((upload_key, UploadSource::local(path, hash)));
            entries.push((
                path.clone(),
                ManifestEntry::active(hash, size, options.now, options.device_id),
            ));
            pass.report.uploaded += 1;
            pass.report.uploaded_paths.push(path.clone());
        }
        // The manifest entries are already sorted by path, so their BTreeMap is built in one pass.
        pass.uploads = uploads.into_iter().collect();
        pass.new_manifest.entries = entries.into_iter().collect();
        pass.report.initialized_empty = local_hashes.is_empty();
        pass.local_hashes = local_hashes;
    } else {
        enum Change {
            DeleteLocal {
                path: String,
                keep_manifest_entry: bool,
            },
            Upload {
                path: String,
                hash: String,
                size: u64,
                kept: bool,
            },
            Conflict {
                path: String,
                hash: String,
                bytes: Vec<u8>,
                remote_hash: String,
            },
            Tombstone(String),
            DownloadKeep {
                path: String,
                hash: String,
            },
            Download {
                path: String,
                hash: String,
            },
            RemoveStale {
                path: String,
            },
        }

        let mut taken: BTreeSet<String> = BTreeSet::new();
        taken.extend(pass.local_hashes.keys().cloned());
        taken.extend(state.base.keys().cloned());
        taken.extend(pass.new_manifest.entries.keys().cloned());

        let mut paths: BTreeSet<String> = BTreeSet::new();
        paths.extend(pass.local_hashes.keys().cloned());
        paths.extend(state.base.keys().cloned());
        paths.extend(pass.new_manifest.entries.keys().cloned());

        let mut changes = Vec::new();
        for path in &paths {
            let local = pass.local_hashes.get(path);
            let base = state.base.get(path);
            let remote_entry = pass.new_manifest.entries.get(path);
            let remote_active = remote_entry
                .filter(|entry| !entry.is_tombstone())
                .map(|entry| entry.hash.as_str());
            let local_size = state.files.get(path).map_or(0, |file| file.size);

            match (local, base) {
                // Local unchanged since the last successful sync.
                (Some(local_hash), Some(base_hash)) if local_hash == base_hash => {
                    match remote_active {
                        Some(remote_hash) if remote_hash == local_hash => {}
                        Some(remote_hash) => changes.push(Change::Download {
                            path: path.clone(),
                            hash: remote_hash.to_string(),
                        }),
                        None => {
                            let keep_manifest_entry =
                                remote_entry.is_some_and(ManifestEntry::is_tombstone);
                            changes.push(Change::DeleteLocal {
                                path: path.clone(),
                                keep_manifest_entry,
                            });
                        }
                    }
                }
                // Local changed (or is a new local file).
                (Some(local_hash), base) => {
                    let base_is_some = base.is_some();
                    match remote_active {
                        Some(remote_hash) if remote_hash == local_hash => {}
                        Some(remote_hash) if base.is_some_and(|hash| hash == remote_hash) => {
                            changes.push(Change::Upload {
                                path: path.clone(),
                                hash: local_hash.clone(),
                                size: local_size,
                                kept: false,
                            });
                        }
                        Some(remote_hash) => {
                            // Keep the remote version at the original path and preserve local
                            // content in an ordinary, persistent conflict copy.
                            let bytes = read_local_verified(options.vault_root, path, local_hash)?;
                            changes.push(Change::Conflict {
                                path: path.clone(),
                                hash: local_hash.clone(),
                                bytes,
                                remote_hash: remote_hash.to_string(),
                            });
                        }
                        None => changes.push(Change::Upload {
                            path: path.clone(),
                            hash: local_hash.clone(),
                            size: local_size,
                            // An edit raced a remote deletion and wins without confirmation.
                            kept: base_is_some,
                        }),
                    }
                }
                // Locally deleted since the last successful sync.
                (None, Some(base_hash)) => match remote_active {
                    Some(remote_hash) if remote_hash == base_hash => {
                        changes.push(Change::Tombstone(path.clone()));
                    }
                    Some(remote_hash) => changes.push(Change::DownloadKeep {
                        path: path.clone(),
                        hash: remote_hash.to_string(),
                    }),
                    None => {
                        if remote_entry.is_none() {
                            changes.push(Change::RemoveStale { path: path.clone() });
                        }
                    }
                },
                // Never seen locally.
                (None, None) => {
                    if let Some(remote_hash) = remote_active {
                        changes.push(Change::Download {
                            path: path.clone(),
                            hash: remote_hash.to_string(),
                        });
                    }
                }
            }
        }

        for change in changes {
            match change {
                Change::DeleteLocal {
                    path,
                    keep_manifest_entry,
                } => {
                    pass.deletes.push(path.clone());
                    pass.report.deleted_local += 1;
                    pass.report.deleted_local_paths.push(path.clone());
                    pass.deletions.push(PlannedDeletion {
                        path: path.clone(),
                        direction: DeletionDirection::Local,
                    });
                    if !keep_manifest_entry {
                        pass.new_manifest.entries.remove(&path);
                    }
                }
                Change::Upload {
                    path,
                    hash,
                    size,
                    kept,
                } => {
                    pass.plan_upload(&path, &hash, size, options.device_id);
                    if kept {
                        pass.plan_kept(&path);
                    }
                }
                Change::Conflict {
                    path,
                    hash,
                    bytes,
                    remote_hash,
                } => {
                    let conflict_path =
                        conflict_copy_rel_path(&path, options.device_id, options.now, &taken);
                    taken.insert(conflict_path.clone());
                    let conflict_size = bytes.len() as u64;
                    let upload_key =
                        if pass.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
                            conflict_path.clone()
                        } else {
                            hash.clone()
                        };
                    pass.uploads.entry(upload_key).or_insert_with(|| {
                        UploadSource::bytes(&conflict_path, &hash, bytes.clone())
                    });
                    pass.new_manifest.entries.insert(
                        conflict_path.clone(),
                        ManifestEntry::active(
                            hash.clone(),
                            conflict_size,
                            options.now,
                            options.device_id,
                        ),
                    );
                    pass.conflict_writes
                        .push((conflict_path.clone(), hash, bytes));
                    pass.report.conflicts += 1;
                    pass.report.conflict_paths.push(conflict_path);
                    pass.plan_download(path, remote_hash);
                }
                Change::Tombstone(path) => {
                    pass.new_manifest.entries.insert(
                        path.clone(),
                        ManifestEntry::tombstone(options.now, options.device_id),
                    );
                    pass.report.tombstoned += 1;
                    pass.report.tombstoned_paths.push(path.clone());
                    pass.deletions.push(PlannedDeletion {
                        path,
                        direction: DeletionDirection::Remote,
                    });
                }
                Change::DownloadKeep { path, hash } => {
                    // A remote edit beats a local deletion and is restored automatically.
                    pass.plan_download(path.clone(), hash);
                    pass.plan_kept(&path);
                }
                Change::Download { path, hash } => pass.plan_download(path, hash),
                Change::RemoveStale { path } => {
                    pass.new_manifest.entries.remove(&path);
                }
            }
        }
    }

    pass.new_manifest.prune_tombstones(options.now);
    pass.refresh_manifest_report()?;
    Ok(pass)
}

fn needs_confirmation(pass: &SyncPass) -> bool {
    pass.deletions.len() >= 2 || (!pass.deletions.is_empty() && pass.report.active_entries == 0)
}

enum Execution {
    Completed(SyncReport),
    Conflict(SyncReport),
}

async fn execute_pass(
    store: &dyn ObjectStore,
    options: &SyncOptions<'_>,
    state: &mut LocalSyncState,
    mut pass: SyncPass,
) -> Result<Execution, SyncError> {
    // Fetch and authenticate every needed remote blob before touching local files.
    let mut download_bytes: Vec<(String, String, Vec<u8>)> = Vec::new();
    let mut fetched_blobs: BTreeMap<(&str, &str), Vec<u8>> = BTreeMap::new();
    let mut download_wrap_key = None;
    let object_paths = ObjectPathBase::for_prefix(options.prefix);
    for (path, hash) in &pass.downloads {
        let entry = pass.manifest_base.entries.get(path).ok_or_else(|| {
            SyncError::InvalidManifest(format!("missing download entry {path:?}"))
        })?;
        let cache_key = download_cache_key(entry);
        let bytes = if let Some(existing) = fetched_blobs.get(&cache_key) {
            existing.clone()
        } else {
            let bytes = download_entry(
                store,
                options,
                &pass.manifest_base,
                entry,
                &mut download_wrap_key,
                &object_paths,
            )
            .await?;
            fetched_blobs.insert(cache_key, bytes.clone());
            bytes
        };
        download_bytes.push((path.clone(), hash.clone(), bytes));
    }

    // Derive the per-context wrap key once instead of running HKDF-SHA256 for every upload.
    let upload_crypto = if pass.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION
        && !pass.uploads.is_empty()
    {
        let security = options.security.ok_or(SyncError::EncryptionRequired)?;
        Some((
            security,
            crypto::ObjectWrapKey::derive(security.vault_key(), security.context())?,
        ))
    } else {
        None
    };

    // Read and upload every new blob (verified against its hash) before local mutations.
    for source in pass.uploads.values() {
        let bytes = match &source.bytes {
            Some(bytes) => {
                if blake3_hex(bytes) != source.plaintext_hash {
                    return Err(SyncError::LocalChanged {
                        path: source.path.clone(),
                    });
                }
                bytes.clone()
            }
            None => read_local_verified(options.vault_root, &source.path, &source.plaintext_hash)?,
        };
        if pass.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
            let (security, wrap_key) = upload_crypto
                .as_ref()
                .ok_or(SyncError::EncryptionRequired)?;
            let sealed = crypto::seal_object_with_wrap_key(
                &bytes,
                &source.plaintext_hash,
                security.context(),
                wrap_key,
            )?;
            client::put_blob_if_missing_in(store, &object_paths, &sealed.object_hash, sealed.bytes)
                .await?;
            let entry = pass
                .new_manifest
                .entries
                .get_mut(&source.path)
                .ok_or_else(|| {
                    SyncError::InvalidManifest(format!("missing upload entry {:?}", source.path))
                })?;
            entry.encryption = Some(sealed.encryption);
        } else {
            client::put_blob_if_missing_in(store, &object_paths, &source.plaintext_hash, bytes)
                .await?;
        }
    }

    revalidate_local_mutation_targets(options.vault_root, &pass)?;

    // Conflict copies come first so concurrent local content survives any later failure.
    for (conflict_path, hash, bytes) in &pass.conflict_writes {
        vault::atomic_write_bytes(options.vault_root, conflict_path, bytes)?;
        state.files.insert(
            conflict_path.clone(),
            cached_file_for_bytes(options.vault_root, conflict_path, hash)?,
        );
    }
    for (path, hash, bytes) in &download_bytes {
        vault::atomic_write_bytes(options.vault_root, path, bytes)?;
        state.files.insert(
            path.clone(),
            cached_file_for_bytes(options.vault_root, path, hash)?,
        );
    }
    for path in &pass.deletes {
        vault::remove_note(options.vault_root, path)?;
        state.files.remove(path);
    }

    let mut encoded_fingerprint = None;
    if pass.report.manifest_written {
        let (manifest_bytes, fingerprint) =
            encode_manifest_for_storage(&pass.new_manifest, options.security)?;
        encoded_fingerprint = fingerprint;
        match client::put_manifest(store, options.prefix, manifest_bytes, pass.version.clone())
            .await?
        {
            ManifestWrite::Written => {}
            ManifestWrite::Conflict => return Ok(Execution::Conflict(pass.report)),
        }
    }

    let mut state_changed = pass.files_changed
        || !pass.uploads.is_empty()
        || !pass.downloads.is_empty()
        || !pass.deletes.is_empty()
        || !pass.conflict_writes.is_empty()
        || pass.report.manifest_written;
    if state.vault_id.as_deref() != Some(pass.new_manifest.vault_id.as_str()) {
        state.vault_id = Some(pass.new_manifest.vault_id.clone());
        state_changed = true;
    }
    if let Some(security) = options.security {
        let context = security.context();
        let alias = security.device_identity().alias.as_str();
        if state.protocol_version != ENCRYPTED_MANIFEST_SCHEMA_VERSION {
            state.protocol_version = ENCRYPTED_MANIFEST_SCHEMA_VERSION;
            state_changed = true;
        }
        if state.key_generation != context.key_generation {
            state.key_generation = context.key_generation;
            state_changed = true;
        }
        if state.keyset_id.as_deref() != Some(context.keyset_id.as_str()) {
            state.keyset_id = Some(context.keyset_id.clone());
            state_changed = true;
        }
        if state.device_alias.as_deref() != Some(alias) {
            state.device_alias = Some(alias.to_string());
            state_changed = true;
        }
    }
    if state.manifest_revision != pass.new_manifest.revision {
        state.manifest_revision = pass.new_manifest.revision;
        state_changed = true;
    }
    let new_manifest_fingerprint =
        if pass.new_manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
            if !pass.report.manifest_written {
                if let Some(fingerprint) = pass.known_fingerprint.take() {
                    Some(fingerprint)
                } else {
                    Some(manifest_fingerprint(&pass.new_manifest)?)
                }
            } else {
                match encoded_fingerprint {
                    Some(fingerprint) => Some(fingerprint),
                    None => Some(manifest_fingerprint(&pass.new_manifest)?),
                }
            }
        } else {
            None
        };
    if state.manifest_fingerprint != new_manifest_fingerprint {
        state.manifest_fingerprint = new_manifest_fingerprint;
        state_changed = true;
    }
    if !pass.new_manifest.matches_active(&state.base) {
        state.base = pass.new_manifest.active_entries();
        state_changed = true;
    }
    if state.last_synced_at != Some(options.now) {
        state.last_synced_at = Some(options.now);
        state_changed = true;
    }
    // A convergence pass whose persisted state is unchanged needs no state write.
    if state_changed {
        save_sync_state(options.state_path, state)?;
    }
    Ok(Execution::Completed(pass.report))
}

fn carry_local_effects(carried: &mut SyncReport, report: &SyncReport) {
    carried
        .downloaded_paths
        .extend(report.downloaded_paths.iter().cloned());
    carried
        .deleted_local_paths
        .extend(report.deleted_local_paths.iter().cloned());
    carried
        .conflict_paths
        .extend(report.conflict_paths.iter().cloned());
    carried
        .deletions_kept_paths
        .extend(report.deletions_kept_paths.iter().cloned());
}

fn merge_carried_report(carried: SyncReport, mut report: SyncReport) -> SyncReport {
    report.downloaded_paths.extend(carried.downloaded_paths);
    report
        .deleted_local_paths
        .extend(carried.deleted_local_paths);
    report.conflict_paths.extend(carried.conflict_paths);
    report
        .deletions_kept_paths
        .extend(carried.deletions_kept_paths);
    report.downloaded_paths.sort();
    report.downloaded_paths.dedup();
    report.deleted_local_paths.sort();
    report.deleted_local_paths.dedup();
    report.conflict_paths.sort();
    report.conflict_paths.dedup();
    report.deletions_kept_paths.sort();
    report.deletions_kept_paths.dedup();
    report.downloaded = report.downloaded_paths.len();
    report.deleted_local = report.deleted_local_paths.len();
    report.conflicts = report.conflict_paths.len();
    report.deletions_kept = report.deletions_kept_paths.len();
    report
}

fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Scan visible local files and reuse cached hashes when size and mtime match.
pub(crate) fn scan_local(
    root: &Path,
    cache: &mut BTreeMap<String, CachedFile>,
) -> Result<(BTreeMap<String, String>, bool), SyncError> {
    let entries = vault::scan_files(root)?;
    // Both the scanned entries and the cache are sorted by path, so a merge walk avoids a
    // tree lookup per file and rebuilds the cache without stale entries.
    let mut old_cache = std::mem::take(cache).into_iter().peekable();
    let mut hashes = Vec::with_capacity(entries.len());
    let mut files = Vec::with_capacity(entries.len());
    let mut cache_changed = false;
    for entry in entries {
        while old_cache
            .peek()
            .is_some_and(|(path, _)| path.as_str() < entry.rel_path.as_str())
        {
            old_cache.next();
            cache_changed = true;
        }
        let cached = match old_cache.peek() {
            Some((path, _)) if path == &entry.rel_path => old_cache.next().map(|(_, file)| file),
            _ => {
                cache_changed = true;
                None
            }
        };
        match cached {
            Some(existing)
                if existing.size == entry.size && existing.mtime_ns == entry.mtime_ns =>
            {
                hashes.push((entry.rel_path.clone(), existing.hash.clone()));
                files.push((entry.rel_path, existing));
            }
            _ => {
                cache_changed = true;
                let bytes = match std::fs::read(&entry.abs_path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Err(SyncError::LocalChanged {
                            path: entry.rel_path.clone(),
                        });
                    }
                    Err(source) => {
                        return Err(SyncError::Io {
                            path: entry.abs_path.clone(),
                            source,
                        });
                    }
                };
                let hash = blake3_hex(&bytes);
                hashes.push((entry.rel_path.clone(), hash.clone()));
                files.push((
                    entry.rel_path,
                    CachedFile {
                        size: entry.size,
                        mtime_ns: entry.mtime_ns,
                        hash,
                    },
                ));
            }
        }
    }
    if old_cache.peek().is_some() {
        cache_changed = true;
    }
    *cache = files.into_iter().collect();
    Ok((hashes.into_iter().collect(), cache_changed))
}

fn ensure_local_absent(root: &Path, rel: &str) -> Result<(), SyncError> {
    let abs = vault::resolve_rel(root, rel)?;
    match std::fs::symlink_metadata(&abs) {
        Ok(_) => Err(SyncError::LocalChanged {
            path: rel.to_string(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SyncError::Io { path: abs, source }),
    }
}

fn revalidate_local_mutation_targets(root: &Path, pass: &SyncPass) -> Result<(), SyncError> {
    for path in pass.downloads.keys().chain(pass.deletes.iter()) {
        match pass.local_hashes.get(path) {
            Some(expected_hash) => {
                read_local_verified(root, path, expected_hash)?;
            }
            None => ensure_local_absent(root, path)?,
        }
    }
    for (path, _, _) in &pass.conflict_writes {
        ensure_local_absent(root, path)?;
    }
    Ok(())
}

pub(crate) fn read_local_verified(
    root: &Path,
    rel: &str,
    expected_hash: &str,
) -> Result<Vec<u8>, SyncError> {
    let abs = vault::resolve_rel(root, rel)?;
    let bytes = match std::fs::read(&abs) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SyncError::LocalChanged {
                path: rel.to_string(),
            });
        }
        Err(source) => return Err(SyncError::Io { path: abs, source }),
    };
    if blake3_hex(&bytes) != expected_hash {
        return Err(SyncError::LocalChanged {
            path: rel.to_string(),
        });
    }
    Ok(bytes)
}

fn cached_file_for_bytes(root: &Path, rel: &str, hash: &str) -> Result<CachedFile, SyncError> {
    let abs = vault::resolve_rel(root, rel)?;
    let metadata = std::fs::metadata(&abs).map_err(|source| SyncError::Io {
        path: abs.clone(),
        source,
    })?;
    Ok(CachedFile {
        size: metadata.len(),
        mtime_ns: vault::modified_time_ns(&metadata),
        hash: hash.to_string(),
    })
}

fn download_cache_key(entry: &ManifestEntry) -> (&str, &str) {
    match &entry.encryption {
        Some(encryption) => (&encryption.wrapped_dek, &encryption.object_hash),
        None => ("", &entry.hash),
    }
}

async fn download_entry(
    store: &dyn ObjectStore,
    options: &SyncOptions<'_>,
    manifest: &Manifest,
    entry: &ManifestEntry,
    wrap_key: &mut Option<crypto::ObjectWrapKey>,
    object_paths: &ObjectPathBase,
) -> Result<Vec<u8>, SyncError> {
    if manifest.schema_version == MANIFEST_SCHEMA_VERSION {
        return client::get_blob_in(store, object_paths, &entry.hash).await;
    }
    let security = options.security.ok_or(SyncError::EncryptionRequired)?;
    let encryption = entry.encryption.as_ref().ok_or_else(|| {
        SyncError::InvalidManifest("encrypted entry is missing object metadata".into())
    })?;
    let bytes = client::get_blob_in(store, object_paths, &encryption.object_hash).await?;
    if wrap_key.is_none() {
        *wrap_key = Some(crypto::ObjectWrapKey::derive(
            security.vault_key(),
            security.context(),
        )?);
    }
    let Some(wrap_key) = wrap_key.as_ref() else {
        return Err(SyncError::Crypto("missing object wrap key".into()));
    };
    crypto::open_object_with_wrap_key(
        &bytes,
        &entry.hash,
        entry.size,
        encryption,
        security.context(),
        wrap_key,
    )
}

pub(crate) fn encode_manifest_for_storage(
    manifest: &Manifest,
    security: Option<&VaultSecrets>,
) -> Result<(Vec<u8>, Option<String>), SyncError> {
    validate_manifest(manifest)?;
    let logical = serde_json::to_vec(manifest)
        .map_err(|error| SyncError::Other(format!("failed to serialize manifest: {error}")))?;
    if manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
        let security = security.ok_or(SyncError::EncryptionRequired)?;
        let fingerprint = manifest_fingerprint_from_bytes(&logical);
        let bytes = crypto::seal_manifest(&logical, security.vault_key(), security.context())?;
        Ok((bytes, Some(fingerprint)))
    } else {
        if security.is_some() {
            return Err(SyncError::ProtocolMismatch {
                expected: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
                found: MANIFEST_SCHEMA_VERSION,
            });
        }
        Ok((logical, None))
    }
}

fn decode_legacy_manifest(bytes: &[u8]) -> Result<Manifest, SyncError> {
    serde_json::from_slice(bytes).map_err(|error| {
        SyncError::InvalidManifest(format!("failed to parse remote manifest: {error}"))
    })
}

pub(crate) fn decode_remote_manifest(
    bytes: &[u8],
    security: Option<&VaultSecrets>,
) -> Result<(Manifest, Option<CryptoContext>), SyncError> {
    if let Some(security) = security {
        return match crypto::parse_manifest_envelope(bytes) {
            Ok(envelope) => {
                let context = envelope.header.context();
                if &context != security.context() {
                    if context.vault_id == security.context().vault_id
                        && context.key_generation > security.context().key_generation
                    {
                        return Err(SyncError::KeysetChanged);
                    }
                    return Err(SyncError::CryptoContextMismatch);
                }
                let plaintext = envelope.open(security.vault_key(), security.context())?;
                let manifest = serde_json::from_slice(&plaintext).map_err(|error| {
                    SyncError::InvalidManifest(format!(
                        "failed to parse encrypted manifest: {error}"
                    ))
                })?;
                Ok((manifest, Some(context)))
            }
            Err(envelope_error) => {
                if probe_manifest_format(bytes) == Some(MANIFEST_FORMAT) {
                    Err(envelope_error)
                } else {
                    Err(SyncError::ProtocolMismatch {
                        expected: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
                        found: MANIFEST_SCHEMA_VERSION,
                    })
                }
            }
        };
    }
    // Plaintext sync parses the manifest directly; the format probe runs only on the error path
    // so an encrypted vault is still reported as EncryptionRequired.
    match decode_legacy_manifest(bytes) {
        Ok(manifest) => Ok((manifest, None)),
        Err(error) => {
            if probe_manifest_format(bytes) == Some(MANIFEST_FORMAT) {
                Err(SyncError::EncryptionRequired)
            } else {
                Err(error)
            }
        }
    }
}

fn probe_manifest_format(bytes: &[u8]) -> Option<&str> {
    #[derive(Deserialize)]
    struct ManifestProbe<'a> {
        format: Option<&'a str>,
    }

    serde_json::from_slice::<ManifestProbe<'_>>(bytes)
        .ok()
        .and_then(|probe| probe.format)
}

fn authorize_device(
    manifest: &Manifest,
    context: &CryptoContext,
    security: Option<&VaultSecrets>,
) -> Result<(), SyncError> {
    let Some(security) = security else {
        return Err(SyncError::EncryptionRequired);
    };
    if context.vault_id != manifest.vault_id {
        return Err(SyncError::VaultIdMismatch {
            local: context.vault_id.clone(),
            remote: manifest.vault_id.clone(),
        });
    }
    let identity = security.device_identity();
    let Some(authorized) = manifest.devices.get(&identity.alias) else {
        return Err(SyncError::DeviceRevoked);
    };
    if authorized.public_key != identity.public_key {
        return Err(SyncError::DeviceRevoked);
    }
    Ok(())
}

fn negotiate_state(
    state: &mut LocalSyncState,
    manifest: &Manifest,
    remote_context: Option<CryptoContext>,
    security: Option<&VaultSecrets>,
    fresh: bool,
) -> Result<Option<String>, SyncError> {
    let Some(context) = remote_context else {
        if state.protocol_version != MANIFEST_SCHEMA_VERSION {
            return Err(SyncError::EncryptionRequired);
        }
        return Ok(None);
    };
    if manifest.revision < state.manifest_revision {
        return Err(SyncError::ManifestRollback {
            remote: manifest.revision,
            local: state.manifest_revision,
        });
    }
    let mut verified_fingerprint = None;
    if manifest.revision == state.manifest_revision
        && let Some(expected) = state.manifest_fingerprint.as_deref()
    {
        let actual = manifest_fingerprint(manifest)?;
        if actual != expected {
            return Err(SyncError::ManifestRollback {
                remote: manifest.revision,
                local: state.manifest_revision,
            });
        }
        verified_fingerprint = Some(actual);
    }
    if state.protocol_version == MANIFEST_SCHEMA_VERSION && !fresh {
        return Err(SyncError::ProtocolMismatch {
            expected: MANIFEST_SCHEMA_VERSION,
            found: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
        });
    }
    if state.protocol_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION
        && context.key_generation < state.key_generation
    {
        return Err(SyncError::KeyGenerationRollback);
    }
    if state
        .device_alias
        .as_ref()
        .is_some_and(|alias| Some(alias) != security.map(|s| &s.device_identity().alias))
    {
        return Err(SyncError::CryptoContextMismatch);
    }
    authorize_device(manifest, &context, security)?;
    state.protocol_version = ENCRYPTED_MANIFEST_SCHEMA_VERSION;
    state.key_generation = context.key_generation;
    state.keyset_id = Some(context.keyset_id);
    state.device_alias = security.map(|security| security.device_identity().alias.clone());
    Ok(verified_fingerprint)
}

pub(crate) fn validate_manifest(manifest: &Manifest) -> Result<(), SyncError> {
    if manifest.schema_version > ENCRYPTED_MANIFEST_SCHEMA_VERSION {
        return Err(SyncError::UnsupportedSchema {
            found: manifest.schema_version,
            supported: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
        });
    }
    if !matches!(
        manifest.schema_version,
        MANIFEST_SCHEMA_VERSION | ENCRYPTED_MANIFEST_SCHEMA_VERSION
    ) {
        return Err(SyncError::InvalidManifest(format!(
            "unsupported schema version {}",
            manifest.schema_version
        )));
    }
    if manifest.vault_id.trim().is_empty() {
        return Err(SyncError::InvalidManifest("missing vault_id".into()));
    }
    if manifest.schema_version == MANIFEST_SCHEMA_VERSION
        && (!manifest.devices.is_empty()
            || !manifest.revoked_devices.is_empty()
            || !manifest.used_pairing_ids.is_empty())
    {
        return Err(SyncError::InvalidManifest(
            "legacy manifest contains encrypted device state".into(),
        ));
    }
    if manifest.schema_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION && manifest.devices.is_empty() {
        return Err(SyncError::InvalidManifest(
            "encrypted manifest has no authorized devices".into(),
        ));
    }
    for (path, entry) in &manifest.entries {
        if !vault::is_valid_rel_path(path) {
            return Err(SyncError::InvalidManifest(format!("invalid path {path:?}")));
        }
        if !entry.is_tombstone() && !is_valid_hex_hash(&entry.hash) {
            return Err(SyncError::InvalidManifest(format!(
                "invalid content hash for {path:?}"
            )));
        }
        match (
            manifest.schema_version,
            entry.is_tombstone(),
            &entry.encryption,
        ) {
            (MANIFEST_SCHEMA_VERSION, _, Some(_)) => {
                return Err(SyncError::InvalidManifest(format!(
                    "legacy entry {path:?} contains encryption metadata"
                )));
            }
            (ENCRYPTED_MANIFEST_SCHEMA_VERSION, false, None) => {
                return Err(SyncError::InvalidManifest(format!(
                    "encrypted entry {path:?} is missing object metadata"
                )));
            }
            (ENCRYPTED_MANIFEST_SCHEMA_VERSION, false, Some(encryption))
                if !is_valid_hex_hash(&encryption.object_hash) =>
            {
                return Err(SyncError::InvalidManifest(format!(
                    "encrypted entry {path:?} has an invalid object hash"
                )));
            }
            (_, true, Some(_)) => {
                return Err(SyncError::InvalidManifest(format!(
                    "tombstone {path:?} contains object metadata"
                )));
            }
            _ => {}
        }
    }
    for (alias, identity) in manifest
        .devices
        .iter()
        .chain(manifest.revoked_devices.iter())
    {
        if alias.is_empty() || alias != &identity.alias {
            return Err(SyncError::InvalidManifest(
                "encrypted device alias mismatch".into(),
            ));
        }
    }
    Ok(())
}

const HEX_DIGITS: [bool; 256] = {
    let mut table = [false; 256];
    let mut index = 0usize;
    while index < 256 {
        let byte = index as u8;
        table[index] = (byte >= b'0' && byte <= b'9')
            || (byte >= b'a' && byte <= b'f')
            || (byte >= b'A' && byte <= b'F');
        index += 1;
    }
    table
};

fn is_valid_hex_hash(hash: &str) -> bool {
    let bytes = hash.as_bytes();
    bytes.len() == 64 && bytes.iter().all(|&byte| HEX_DIGITS[byte as usize])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreTarget {
    Missing,
    Empty,
}

fn restore_target_status(root: &Path) -> Result<RestoreTarget, SyncError> {
    match std::fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(SyncError::RestoreTargetNotEmpty(root.to_path_buf()));
            }
            let mut entries = std::fs::read_dir(root).map_err(|source| SyncError::Io {
                path: root.to_path_buf(),
                source,
            })?;
            match entries.next() {
                None => Ok(RestoreTarget::Empty),
                Some(Ok(_)) => Err(SyncError::RestoreTargetNotEmpty(root.to_path_buf())),
                Some(Err(source)) => Err(SyncError::Io {
                    path: root.to_path_buf(),
                    source,
                }),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RestoreTarget::Missing),
        Err(source) => Err(SyncError::Io {
            path: root.to_path_buf(),
            source,
        }),
    }
}

struct RestoreStaging {
    path: PathBuf,
    armed: bool,
}

impl RestoreStaging {
    fn new(vault_root: &Path) -> Result<Self, SyncError> {
        let parent = vault_root
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|source| SyncError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let name = vault_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("vault");
        let path = parent.join(format!(".{name}.restore-{}", Uuid::now_v7()));
        std::fs::create_dir(&path).map_err(|source| SyncError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(Self { path, armed: true })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn keep(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreStaging {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

pub fn conflict_copy_rel_path(
    original_rel: &str,
    device_id: &str,
    now: i64,
    taken: &BTreeSet<String>,
) -> String {
    let (dir, filename) = match original_rel.rsplit_once('/') {
        Some((dir, filename)) => (Some(dir), filename),
        None => (None, original_rel),
    };
    let (stem, extension) = match filename.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem, Some(extension))
        }
        _ => (filename, None),
    };
    let timestamp = format_conflict_timestamp(now);
    let device = device_short_id(device_id);
    for index in 0..10_000 {
        let suffix = if index == 0 {
            format!(" (conflict {device} {timestamp})")
        } else {
            format!(" (conflict {device} {timestamp} {})", index + 1)
        };
        let name = match extension {
            Some(extension) => format!("{stem}{suffix}.{extension}"),
            None => format!("{stem}{suffix}"),
        };
        let candidate = match dir {
            Some(dir) => format!("{dir}/{name}"),
            None => name,
        };
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    let fallback = format!(
        "{} (conflict {device} {timestamp} {})",
        stem,
        Uuid::now_v7()
    );
    match dir {
        Some(dir) => format!("{dir}/{fallback}"),
        None => fallback,
    }
}

fn format_conflict_timestamp(now: i64) -> String {
    const FALLBACK: &str = "1970-01-01-000000";
    let Ok(datetime) = OffsetDateTime::from_unix_timestamp(now) else {
        return FALLBACK.to_string();
    };
    datetime
        .format(&format_description!(
            "[year]-[month]-[day]-[hour][minute][second]"
        ))
        .unwrap_or_else(|_| FALLBACK.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_paths_are_unique_and_keep_extensions() {
        let now = 1_797_000_000;
        let device_id = "abcdef12-0000";
        let short = device_short_id(device_id);
        let taken = BTreeSet::from([format!(
            "folder/note (conflict {short} {}).md",
            format_conflict_timestamp(now)
        )]);
        let path = conflict_copy_rel_path("folder/note.md", device_id, now, &taken);
        assert!(path.starts_with(&format!("folder/note (conflict {short} ")));
        assert!(path.ends_with(" 2).md"));
        let plain = conflict_copy_rel_path("README", device_id, 0, &BTreeSet::new());
        assert!(plain.starts_with(&format!("README (conflict {short} 1970-01-01-000000)")));
        assert!(!plain.ends_with(".md"));
        let dashed = conflict_copy_rel_path("a.b.md", device_id, 0, &BTreeSet::new());
        assert!(dashed.ends_with(".md"));
        assert!(dashed.starts_with("a.b (conflict"));
    }

    #[test]
    fn manifest_validation_rejects_bad_schema_ids_and_paths() {
        let mut manifest = Manifest::new("vault");
        manifest.entries.insert(
            "a.md".into(),
            ManifestEntry::active("a".repeat(64), 1, 0, "dev"),
        );
        assert!(validate_manifest(&manifest).is_ok());

        let mut newer = manifest.clone();
        newer.schema_version = ENCRYPTED_MANIFEST_SCHEMA_VERSION + 1;
        assert!(matches!(
            validate_manifest(&newer),
            Err(SyncError::UnsupportedSchema { .. })
        ));

        let mut bad_path = manifest.clone();
        bad_path
            .entries
            .insert("../escape.md".into(), ManifestEntry::tombstone(0, "dev"));
        assert!(matches!(
            validate_manifest(&bad_path),
            Err(SyncError::InvalidManifest(_))
        ));

        let mut bad_hash = manifest.clone();
        bad_hash
            .entries
            .insert("b.md".into(), ManifestEntry::active("xyz", 1, 0, "dev"));
        assert!(matches!(
            validate_manifest(&bad_hash),
            Err(SyncError::InvalidManifest(_))
        ));

        let mut empty_vault = manifest.clone();
        empty_vault.vault_id.clear();
        assert!(matches!(
            validate_manifest(&empty_vault),
            Err(SyncError::InvalidManifest(_))
        ));
    }

    #[test]
    fn timestamps_format_as_utc() {
        assert_eq!(format_conflict_timestamp(0), "1970-01-01-000000");
        assert_eq!(
            format_conflict_timestamp(1_700_000_000),
            "2023-11-14-221320"
        );
    }
}
