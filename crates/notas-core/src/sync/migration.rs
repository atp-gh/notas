//! Explicit, two-phase migration from a plaintext v1 prefix to an encrypted v2 prefix.

use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use object_store::{ObjectStore, UpdateVersion};

use super::client::{self, ManifestWrite};
use super::crypto::{
    CryptoContext, EntryEncryption, RecoveryKey, RecoveryPhrase, SealedObject,
    generate_recovery_phrase, parse_recovery_phrase,
};
use super::engine::{
    decode_remote_manifest, encode_manifest_for_storage, read_local_verified, scan_local,
    validate_manifest,
};
use super::keystore::VaultSecrets;
use super::manifest::{
    MANIFEST_SCHEMA_VERSION, Manifest, ManifestEntry, manifest_fingerprint, manifest_path,
};
use super::pairing::random_identifier;
use super::recovery::publish_initial_keyset;
use super::state::{LocalSyncState, load_sync_state, save_sync_state};
use super::{ENCRYPTED_MANIFEST_SCHEMA_VERSION, STATE_SCHEMA_VERSION, SyncError, SyncReport};

/// Borrowed or owned inputs for an explicit plaintext-to-encrypted migration.
#[derive(Debug, Clone)]
pub struct MigrationOptions<'a> {
    /// Local vault containing the final plaintext-synced files.
    pub vault_root: Cow<'a, Path>,
    /// Local sync-state file to advance only after the encrypted commit succeeds.
    pub state_path: Cow<'a, Path>,
    /// Existing plaintext v1 prefix, which is never modified.
    pub source_prefix: Cow<'a, str>,
    /// New encrypted v2 prefix, which must identify a different object-store location.
    pub target_prefix: Cow<'a, str>,
    /// Persistent identifier of the device coordinating the migration.
    pub device_id: Cow<'a, str>,
    /// Unix seconds recorded as the migration's last successful sync time.
    pub now: i64,
}

impl<'a> MigrationOptions<'a> {
    /// Creates migration options for one local vault and two distinct prefixes.
    #[must_use]
    pub fn new(
        vault_root: &'a Path,
        state_path: &'a Path,
        source_prefix: &'a str,
        target_prefix: &'a str,
        device_id: &'a str,
        now: i64,
    ) -> Self {
        Self {
            vault_root: Cow::Borrowed(vault_root),
            state_path: Cow::Borrowed(state_path),
            source_prefix: Cow::Borrowed(source_prefix),
            target_prefix: Cow::Borrowed(target_prefix),
            device_id: Cow::Borrowed(device_id),
            now,
        }
    }
}

impl MigrationOptions<'static> {
    /// Creates self-contained options suitable for retention across confirmation commands.
    #[must_use]
    pub fn owned(
        vault_root: PathBuf,
        state_path: PathBuf,
        source_prefix: String,
        target_prefix: String,
        device_id: String,
        now: i64,
    ) -> Self {
        Self {
            vault_root: Cow::Owned(vault_root),
            state_path: Cow::Owned(state_path),
            source_prefix: Cow::Owned(source_prefix),
            target_prefix: Cow::Owned(target_prefix),
            device_id: Cow::Owned(device_id),
            now,
        }
    }
}

struct CommittedMigration {
    state: LocalSyncState,
    report: SyncReport,
}

/// A validated source snapshot and freshly generated migration secrets.
///
/// Preparation has no target or local side effects. Attempts stream one object at a time and retain
/// only logical manifest metadata. Once committed, retries verify the target and persist local state.
pub struct PreparedMigration<'a> {
    options: MigrationOptions<'a>,
    source_bytes: Vec<u8>,
    source_version: UpdateVersion,
    source_manifest: Manifest,
    secrets: VaultSecrets,
    recovery_phrase: RecoveryPhrase,
    recovery_key: RecoveryKey,
    target_manifest: Mutex<Manifest>,
    precommit_state: Mutex<Option<LocalSyncState>>,
    keyset_published: OnceLock<()>,
    committed: OnceLock<CommittedMigration>,
}

impl fmt::Debug for PreparedMigration<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedMigration")
            .field("options", &self.options)
            .field("context", self.secrets.context())
            .finish_non_exhaustive()
    }
}

impl<'a> PreparedMigration<'a> {
    /// Returns the newly generated encrypted-vault secrets.
    #[must_use]
    pub fn secrets(&self) -> &VaultSecrets {
        &self.secrets
    }

    /// Returns the 24-word phrase for the one-time recovery display flow.
    #[must_use]
    pub fn recovery_phrase(&self) -> &RecoveryPhrase {
        &self.recovery_phrase
    }

    /// Returns the recovery key parsed from [`Self::recovery_phrase`].
    #[must_use]
    pub fn recovery_key(&self) -> &RecoveryKey {
        &self.recovery_key
    }

    /// Returns whether the target manifest committed, even if local state persistence later failed.
    #[must_use]
    pub fn is_committed(&self) -> bool {
        self.committed.get().is_some()
    }

    /// Encrypts local files and commits the prepared v2 manifest to the new prefix.
    ///
    /// Uncommitted attempts first adopt an identical target commit, then check the source bytes and
    /// storage version before target writes and again immediately before the target manifest create.
    /// Committed attempts verify the identical target and finish only local state persistence, even
    /// if the source or local files subsequently change. A create conflict or ambiguous write error
    /// succeeds only for the same decrypted context and logical target manifest.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Migration`] when the source changes, local files are not finally synced,
    /// the target contains an unrelated manifest, or another migration lifecycle invariant fails.
    /// Other variants report storage, filesystem, state, and cryptographic failures.
    pub async fn commit(&self, store: &dyn ObjectStore) -> Result<SyncReport, SyncError> {
        let manifest = self.target_manifest_snapshot()?;
        if self.committed.get().is_some() {
            self.require_identical_target(store, &manifest).await?;
            return self.complete_commit(&manifest);
        }

        if self.has_identical_target(store, &manifest).await? {
            return self.complete_commit(&manifest);
        }

        self.require_source_unchanged(store).await?;
        let state = self.require_final_local_sync()?;
        self.retain_precommit_state(state)?;
        self.migrate_objects(store).await?;

        if self.keyset_published.get().is_none() {
            publish_initial_keyset(
                store,
                self.options.target_prefix.as_ref(),
                &self.secrets,
                &self.recovery_key,
            )
            .await?;
            let _ = self.keyset_published.set(());
        }

        let manifest = self.target_manifest_snapshot()?;
        let (encoded_manifest, _) = encode_manifest_for_storage(&manifest, Some(&self.secrets))?;
        self.require_source_unchanged(store).await?;
        let write = match client::put_manifest(
            store,
            self.options.target_prefix.as_ref(),
            encoded_manifest,
            None,
        )
        .await
        {
            Ok(write) => write,
            Err(error) => {
                // Preserve the write error unless the target proves the create committed.
                match self.has_identical_target(store, &manifest).await {
                    Ok(true) => return self.complete_commit(&manifest),
                    Ok(false) | Err(_) => return Err(error),
                }
            }
        };
        if write == ManifestWrite::Conflict {
            self.require_identical_target(store, &manifest).await?;
        }

        self.complete_commit(&manifest)
    }

    async fn require_source_unchanged(&self, store: &dyn ObjectStore) -> Result<(), SyncError> {
        let current = client::fetch_manifest(store, self.options.source_prefix.as_ref())
            .await?
            .ok_or_else(|| {
                migration_error("plaintext source manifest disappeared during migration")
            })?;
        if current.0 != self.source_bytes
            || current.1.e_tag != self.source_version.e_tag
            || current.1.version != self.source_version.version
        {
            return Err(migration_error(
                "plaintext source manifest or storage version changed during migration",
            ));
        }
        Ok(())
    }

    fn require_final_local_sync(&self) -> Result<LocalSyncState, SyncError> {
        let mut state = load_sync_state(self.options.state_path.as_ref())?;
        let (local_hashes, _) = scan_local(self.options.vault_root.as_ref(), &mut state.files)?;
        if local_hashes != self.source_manifest.active_entries() {
            return Err(migration_error(
                "local files do not match the final plaintext source manifest; run a final v1 sync",
            ));
        }
        Ok(state)
    }

    fn retain_precommit_state(&self, state: LocalSyncState) -> Result<(), SyncError> {
        let mut retained = self
            .precommit_state
            .lock()
            .map_err(|_| migration_error("migration pre-commit state lock is poisoned"))?;
        if retained.is_none() {
            *retained = Some(state);
        }
        Ok(())
    }

    fn read_source_file(&self, path: &str, entry: &ManifestEntry) -> Result<Vec<u8>, SyncError> {
        let plaintext = read_local_verified(self.options.vault_root.as_ref(), path, &entry.hash)?;
        let actual_size = u64::try_from(plaintext.len())
            .map_err(|_| migration_error("local source file size does not fit in u64"))?;
        if actual_size != entry.size {
            return Err(migration_error(
                "plaintext source entry size does not match the local file",
            ));
        }
        Ok(plaintext)
    }

    async fn migrate_objects(&self, store: &dyn ObjectStore) -> Result<(), SyncError> {
        for (path, entry) in self
            .source_manifest
            .entries
            .iter()
            .filter(|(_, entry)| !entry.is_tombstone())
        {
            self.migrate_object(store, path, entry).await?;
        }
        Ok(())
    }

    async fn migrate_object(
        &self,
        store: &dyn ObjectStore,
        path: &str,
        source_entry: &ManifestEntry,
    ) -> Result<(), SyncError> {
        let target_entry = self.target_entry(path)?;
        if let Some(encryption) = target_entry.encryption {
            match self
                .verify_target_object(store, source_entry, &encryption)
                .await
            {
                Ok(()) => return Ok(()),
                Err(SyncError::MissingObject { .. }) => {}
                Err(error) => return Err(error),
            }
        }

        let plaintext = self.read_source_file(path, source_entry)?;
        let sealed = super::crypto::seal_object(
            &plaintext,
            &source_entry.hash,
            self.secrets.vault_key(),
            self.secrets.context(),
        )?;
        drop(plaintext);
        let SealedObject {
            bytes,
            object_hash,
            encryption,
        } = sealed;
        self.set_target_encryption(path, encryption.clone())?;
        client::put_blob_if_missing(
            store,
            self.options.target_prefix.as_ref(),
            &object_hash,
            bytes,
        )
        .await?;
        self.verify_target_object(store, source_entry, &encryption)
            .await
    }

    async fn verify_target_object(
        &self,
        store: &dyn ObjectStore,
        source_entry: &ManifestEntry,
        encryption: &EntryEncryption,
    ) -> Result<(), SyncError> {
        let ciphertext = client::get_blob(
            store,
            self.options.target_prefix.as_ref(),
            &encryption.object_hash,
        )
        .await?;
        drop(super::crypto::open_object(
            &ciphertext,
            &source_entry.hash,
            source_entry.size,
            encryption,
            self.secrets.vault_key(),
            self.secrets.context(),
        )?);
        Ok(())
    }

    fn lock_target_manifest(&self) -> Result<MutexGuard<'_, Manifest>, SyncError> {
        self.target_manifest
            .lock()
            .map_err(|_| migration_error("encrypted migration manifest lock is poisoned"))
    }

    fn target_manifest_snapshot(&self) -> Result<Manifest, SyncError> {
        Ok(self.lock_target_manifest()?.clone())
    }

    fn target_entry(&self, path: &str) -> Result<ManifestEntry, SyncError> {
        self.lock_target_manifest()?
            .entries
            .get(path)
            .cloned()
            .ok_or_else(|| migration_error("encrypted migration entry is missing"))
    }

    fn set_target_encryption(
        &self,
        path: &str,
        encryption: EntryEncryption,
    ) -> Result<(), SyncError> {
        let mut manifest = self.lock_target_manifest()?;
        let entry = manifest
            .entries
            .get_mut(path)
            .ok_or_else(|| migration_error("encrypted migration entry is missing"))?;
        entry.encryption = Some(encryption);
        Ok(())
    }

    fn complete_commit(&self, manifest: &Manifest) -> Result<SyncReport, SyncError> {
        if self.committed.get().is_none() {
            let retained = self
                .precommit_state
                .lock()
                .map_err(|_| migration_error("migration pre-commit state lock is poisoned"))?
                .take();
            let state = match retained {
                Some(state) => state,
                None => load_sync_state(self.options.state_path.as_ref())?,
            };
            let completed = CommittedMigration {
                state: self.completed_state(state, manifest)?,
                report: Self::migration_report(manifest),
            };
            let _ = self.committed.set(completed);
        }
        let committed = self
            .committed
            .get()
            .ok_or_else(|| migration_error("failed to record committed migration state"))?;
        save_sync_state(self.options.state_path.as_ref(), &committed.state)?;
        Ok(committed.report.clone())
    }

    fn completed_state(
        &self,
        mut state: LocalSyncState,
        manifest: &Manifest,
    ) -> Result<LocalSyncState, SyncError> {
        state.schema_version = STATE_SCHEMA_VERSION;
        state.vault_id = Some(self.source_manifest.vault_id.clone());
        state.last_synced_at = Some(self.options.now);
        state.base = self.source_manifest.active_entries();
        state.protocol_version = ENCRYPTED_MANIFEST_SCHEMA_VERSION;
        state.manifest_revision = manifest.revision;
        state.manifest_fingerprint = Some(manifest_fingerprint(manifest)?);
        state.key_generation = self.secrets.context().key_generation;
        state.keyset_id = Some(self.secrets.context().keyset_id.clone());
        state.device_alias = Some(self.secrets.device_identity().alias.clone());
        state.plaintext_backup_prefix = Some(self.options.source_prefix.to_string());
        Ok(state)
    }

    fn migration_report(manifest: &Manifest) -> SyncReport {
        let uploaded_paths = manifest
            .entries
            .iter()
            .filter(|(_, entry)| !entry.is_tombstone())
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        let active_entries = manifest.active_count();
        SyncReport {
            uploaded: active_entries,
            manifest_written: true,
            active_entries,
            uploaded_paths,
            ..SyncReport::default()
        }
    }

    async fn has_identical_target(
        &self,
        store: &dyn ObjectStore,
        manifest: &Manifest,
    ) -> Result<bool, SyncError> {
        let Some((bytes, _)) =
            client::fetch_manifest(store, self.options.target_prefix.as_ref()).await?
        else {
            return Ok(false);
        };
        let (existing, context) = decode_remote_manifest(&bytes, Some(&self.secrets))
            .map_err(|_| migration_error("target manifest belongs to an unrelated migration"))?;
        Ok(context.as_ref() == Some(self.secrets.context()) && existing == *manifest)
    }

    async fn require_identical_target(
        &self,
        store: &dyn ObjectStore,
        manifest: &Manifest,
    ) -> Result<(), SyncError> {
        if self.has_identical_target(store, manifest).await? {
            return Ok(());
        }
        Err(migration_error(
            "target manifest disappeared or differs from the prepared encrypted migration",
        ))
    }
}

/// Fetches and validates a plaintext v1 source and generates migration secrets without writes.
///
/// # Errors
///
/// Returns [`SyncError::Migration`] if the prefixes identify the same location, the source manifest
/// is missing, or the source is not a plaintext v1 manifest. Other variants report malformed remote
/// data, storage failures, and cryptographic randomness failures.
pub async fn prepare_migration<'a>(
    store: &dyn ObjectStore,
    options: &MigrationOptions<'a>,
) -> Result<PreparedMigration<'a>, SyncError> {
    if manifest_path(options.source_prefix.as_ref())
        == manifest_path(options.target_prefix.as_ref())
    {
        return Err(migration_error("source and target prefixes must differ"));
    }
    let (source_bytes, source_version) =
        client::fetch_manifest(store, options.source_prefix.as_ref())
            .await?
            .ok_or_else(|| migration_error("plaintext source manifest is missing"))?;
    let (source_manifest, context) = match decode_remote_manifest(&source_bytes, None) {
        Ok(decoded) => decoded,
        Err(SyncError::EncryptionRequired) => {
            return Err(migration_error("source manifest is not plaintext v1"));
        }
        Err(error) => return Err(error),
    };
    if context.is_some() || source_manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(migration_error("source manifest is not plaintext v1"));
    }
    validate_manifest(&source_manifest)?;

    let context = CryptoContext::new(
        source_manifest.vault_id.clone(),
        random_identifier("keyset-")?,
        1,
    );
    let secrets = VaultSecrets::generate(context, options.device_id.to_string())?;
    let mut target_manifest = Manifest::new_encrypted(
        source_manifest.vault_id.clone(),
        secrets.device_identity().clone(),
    );
    target_manifest.revision = 1;
    target_manifest.entries = source_manifest.entries.clone();
    let recovery_phrase = generate_recovery_phrase()?;
    let recovery_key = parse_recovery_phrase(recovery_phrase.as_str())?;
    Ok(PreparedMigration {
        options: options.clone(),
        source_bytes,
        source_version,
        source_manifest,
        secrets,
        recovery_phrase,
        recovery_key,
        target_manifest: Mutex::new(target_manifest),
        precommit_state: Mutex::new(None),
        keyset_published: OnceLock::new(),
        committed: OnceLock::new(),
    })
}

fn migration_error(message: impl Into<String>) -> SyncError {
    SyncError::Migration(message.into())
}
