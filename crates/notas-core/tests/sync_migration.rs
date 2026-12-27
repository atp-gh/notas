//! End-to-end tests for explicit plaintext-v1 to encrypted-v2 prefix migration.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::{TryStreamExt, stream::BoxStream};
use notas_core::sync::{
    CryptoContext, ENCRYPTED_MANIFEST_SCHEMA_VERSION, Manifest, MigrationOptions,
    PreparedMigration, RecoveryEnvelope, SyncError, SyncOptions, SyncOutcome, SyncReport,
    VaultSecrets, load_sync_state, manifest_path, open_manifest, parse_recovery_phrase,
    prepare_migration, restore_vault, run_sync, seal_manifest, unwrap_vault_key_from_recovery,
};
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt as _, PutOptions, PutPayload, PutResult,
};
use tempfile::TempDir;

const SOURCE: &str = "plain";
const TARGET: &str = "encrypted";
const DEVICE_ID: &str = "0198a000-0000-7000-8000-0000000000aa";
const OTHER_DEVICE_ID: &str = "0198a000-0000-7000-8000-0000000000bb";
const OTHER_VAULT_ID: &str = "0198a000-0000-7000-8000-0000000000cc";
const NOW: i64 = 1_800_000_000;
const PRIVATE_CONTENT: &str = "migration highly sensitive private contents";
const SECOND_CONTENT: &str = "a second original plaintext file";
const DELETED_CONTENT: &str = "plaintext retained only in the source backup";

#[derive(Debug, Clone, Copy)]
enum ManifestFault {
    Reject,
    StateFailure,
    LostResponse,
    LostResponseAndVerification,
}

#[derive(Debug)]
struct FaultInjectingStore {
    inner: Arc<InMemory>,
    state_path: PathBuf,
    fault: ManifestFault,
    armed: AtomicBool,
    fail_next_target_read: AtomicBool,
    write_count: AtomicUsize,
}

impl FaultInjectingStore {
    fn new(inner: Arc<InMemory>, state_path: PathBuf, fault: ManifestFault) -> Self {
        Self {
            inner,
            state_path,
            fault,
            armed: AtomicBool::new(true),
            fail_next_target_read: AtomicBool::new(false),
            write_count: AtomicUsize::new(0),
        }
    }

    fn write_count(&self) -> usize {
        self.write_count.load(Ordering::SeqCst)
    }
}

impl std::fmt::Display for FaultInjectingStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("state-failing-memory-store")
    }
}

#[async_trait]
impl ObjectStore for FaultInjectingStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        options: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.write_count.fetch_add(1, Ordering::SeqCst);
        let inject = location == &manifest_path(TARGET) && self.armed.swap(false, Ordering::SeqCst);
        if inject && matches!(self.fault, ManifestFault::Reject) {
            return Err(object_store::Error::Generic {
                store: "migration fault injection",
                source: Box::new(std::io::Error::other("injected manifest rejection")),
            });
        }
        let result = self.inner.put_opts(location, payload, options).await?;
        if inject && matches!(self.fault, ManifestFault::StateFailure) {
            fs::remove_file(&self.state_path).unwrap();
            fs::create_dir(&self.state_path).unwrap();
        }
        if inject
            && matches!(
                self.fault,
                ManifestFault::LostResponse | ManifestFault::LostResponseAndVerification
            )
        {
            if matches!(self.fault, ManifestFault::LostResponseAndVerification) {
                self.fail_next_target_read.store(true, Ordering::SeqCst);
            }
            return Err(object_store::Error::Generic {
                store: "migration fault injection",
                source: Box::new(std::io::Error::other("injected lost manifest response")),
            });
        }
        Ok(result)
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjectPath,
        options: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, options).await
    }

    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        if location == &manifest_path(TARGET)
            && self.fail_next_target_read.swap(false, Ordering::SeqCst)
        {
            return Err(object_store::Error::Generic {
                store: "migration fault injection",
                source: Box::new(std::io::Error::other(
                    "injected target verification failure",
                )),
            });
        }
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjectPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

struct Device {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Device {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        fs::create_dir_all(&root).unwrap();
        let state = dir.path().join("data/sync_state.json");
        Self {
            _dir: dir,
            root,
            state,
        }
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let target = self.root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(target, contents).unwrap();
    }

    fn options<'a>(&'a self, prefix: &'a str, now: i64) -> SyncOptions<'a> {
        SyncOptions::new(&self.root, &self.state, prefix, DEVICE_ID, now)
    }

    fn encrypted_options<'a>(
        &'a self,
        prefix: &'a str,
        now: i64,
        secrets: &'a VaultSecrets,
    ) -> SyncOptions<'a> {
        self.options(prefix, now).with_security(secrets)
    }

    fn migration_options<'a>(
        &'a self,
        source: &'a str,
        target: &'a str,
        now: i64,
    ) -> MigrationOptions<'a> {
        MigrationOptions::new(&self.root, &self.state, source, target, DEVICE_ID, now)
    }

    async fn sync_plaintext(&self, store: &InMemory, now: i64) {
        match run_sync(store, &self.options(SOURCE, now)).await.unwrap() {
            SyncOutcome::Completed(_) => {}
            SyncOutcome::ConfirmationRequired(plan) => {
                panic!("unexpected deletion confirmation: {plan:?}")
            }
        }
    }
}

async fn synced_source(store: &InMemory) -> Device {
    let device = Device::new();
    device.write("private/title.md", PRIVATE_CONTENT);
    device.write("second.md", SECOND_CONTENT);
    device.write("deleted.md", DELETED_CONTENT);
    device.sync_plaintext(store, NOW).await;
    fs::remove_file(device.root.join("deleted.md")).unwrap();
    device.sync_plaintext(store, NOW + 1).await;
    device
}

async fn snapshot_prefix(store: &InMemory, prefix: &str) -> BTreeMap<String, Vec<u8>> {
    let prefix = ObjectPath::from(prefix.trim_matches('/'));
    let objects = store
        .list(Some(&prefix))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let mut snapshot = BTreeMap::new();
    for meta in objects {
        let bytes = store
            .get(&meta.location)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec();
        snapshot.insert(meta.location.to_string(), bytes);
    }
    snapshot
}

async fn raw_manifest(store: &InMemory, prefix: &str) -> Vec<u8> {
    store
        .get(&manifest_path(prefix))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec()
}

fn plaintext_manifest(bytes: &[u8]) -> Manifest {
    serde_json::from_slice(bytes).unwrap()
}

fn decrypt_manifest(bytes: &[u8], secrets: &VaultSecrets) -> Manifest {
    let plaintext = open_manifest(bytes, secrets.vault_key(), secrets.context()).unwrap();
    serde_json::from_slice(&plaintext).unwrap()
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn assert_success_report(report: &SyncReport) {
    assert_eq!(report.uploaded, 2);
    assert_eq!(report.active_entries, 2);
    assert!(report.manifest_written);
    assert_eq!(
        report.uploaded_paths,
        vec!["private/title.md".to_string(), "second.md".to_string()]
    );
}

#[tokio::test]
async fn migration_encrypts_target_preserves_source_and_restores_original_files() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let source_before = snapshot_prefix(&store, SOURCE).await;
    let source = plaintext_manifest(&source_before["plain/manifest.json"]);
    let state_before = fs::read(&device.state).unwrap();
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
    assert!(snapshot_prefix(&store, TARGET).await.is_empty());

    let report = prepared.commit(&store).await.unwrap();
    assert_success_report(&report);
    assert_eq!(snapshot_prefix(&store, SOURCE).await, source_before);

    let target_raw = raw_manifest(&store, TARGET).await;
    let target = decrypt_manifest(&target_raw, prepared.secrets());
    assert_eq!(target.schema_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    assert_eq!(target.revision, 1);
    assert_eq!(target.vault_id, source.vault_id);
    assert_eq!(target.active_entries(), source.active_entries());
    assert_eq!(target.entries.len(), source.entries.len());
    assert_eq!(target.devices.len(), 1);
    assert!(
        target
            .devices
            .contains_key(&prepared.secrets().device_identity().alias)
    );
    assert!(target.revoked_devices.is_empty());
    assert!(target.used_pairing_ids.is_empty());
    for (path, source_entry) in &source.entries {
        let target_entry = &target.entries[path];
        if source_entry.is_tombstone() {
            assert_eq!(target_entry, source_entry);
        } else {
            assert_eq!(target_entry.hash, source_entry.hash);
            assert_eq!(target_entry.size, source_entry.size);
            let encryption = target_entry.encryption.as_ref().unwrap();
            assert_ne!(encryption.object_hash, source_entry.hash);
        }
    }

    let target_snapshot = snapshot_prefix(&store, TARGET).await;
    for secret in [
        "private/title.md",
        "second.md",
        "deleted.md",
        PRIVATE_CONTENT,
        SECOND_CONTENT,
        DELETED_CONTENT,
        DEVICE_ID,
    ] {
        assert!(
            target_snapshot
                .values()
                .all(|bytes| !contains_bytes(bytes, secret.as_bytes())),
            "target exposed {secret:?}"
        );
    }
    assert!(
        String::from_utf8_lossy(&source_before["plain/manifest.json"]).contains("private/title.md")
    );
    assert!(
        source_before
            .values()
            .any(|bytes| contains_bytes(bytes, PRIVATE_CONTENT.as_bytes()))
    );

    let state = load_sync_state(&device.state).unwrap();
    assert_eq!(state.protocol_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    assert_eq!(state.manifest_revision, 1);
    assert!(state.manifest_fingerprint.is_some());
    assert_eq!(state.key_generation, 1);
    assert_eq!(
        state.keyset_id.as_deref(),
        Some(prepared.secrets().context().keyset_id.as_str())
    );
    assert_eq!(
        state.device_alias.as_deref(),
        Some(prepared.secrets().device_identity().alias.as_str())
    );
    assert_eq!(state.plaintext_backup_prefix.as_deref(), Some(SOURCE));
    assert_eq!(state.vault_id.as_deref(), Some(source.vault_id.as_str()));
    assert_eq!(state.last_synced_at, Some(NOW + 10));
    assert_eq!(state.base, source.active_entries());
    assert_eq!(state.files.len(), 2);

    let outcome = run_sync(
        &store,
        &device.encrypted_options(TARGET, NOW + 11, prepared.secrets()),
    )
    .await
    .unwrap();
    match outcome {
        SyncOutcome::Completed(report) => {
            assert!(!report.manifest_written);
            assert_eq!(report.uploaded, 0);
            assert_eq!(report.downloaded, 0);
        }
        SyncOutcome::ConfirmationRequired(plan) => panic!("unexpected plan: {plan:?}"),
    }

    let restored = Device::new();
    restore_vault(
        &store,
        &restored.encrypted_options(TARGET, NOW + 11, prepared.secrets()),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(restored.root.join("private/title.md")).unwrap(),
        PRIVATE_CONTENT
    );
    assert_eq!(
        fs::read_to_string(restored.root.join("second.md")).unwrap(),
        SECOND_CONTENT
    );
    assert!(!restored.root.join("deleted.md").exists());
}

#[tokio::test]
async fn migration_encrypts_binary_assets_and_restores_exact_bytes() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let asset_path = "_assets/pasted-image.png";
    let asset: &[u8] = b"\x89PNG\r\n\x1a\n\xff\x00migration binary asset contents";
    device.write(asset_path, asset);
    device.sync_plaintext(&store, NOW + 2).await;

    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    let report = prepared.commit(&store).await.unwrap();
    assert_eq!(report.active_entries, 3);

    let target = decrypt_manifest(&raw_manifest(&store, TARGET).await, prepared.secrets());
    let entry = &target.entries[asset_path];
    assert_eq!(entry.hash, blake3::hash(asset).to_hex().to_string());
    assert_eq!(entry.size, u64::try_from(asset.len()).unwrap());
    assert!(entry.encryption.is_some());
    let target_snapshot = snapshot_prefix(&store, TARGET).await;
    assert!(
        target_snapshot
            .values()
            .all(|bytes| !contains_bytes(bytes, asset_path.as_bytes()))
    );
    assert!(
        target_snapshot
            .values()
            .all(|bytes| !contains_bytes(bytes, asset))
    );

    let restored = Device::new();
    restore_vault(
        &store,
        &restored.encrypted_options(TARGET, NOW + 11, prepared.secrets()),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(restored.root.join(asset_path)).unwrap(),
        asset.to_vec()
    );
}

#[tokio::test]
async fn recovery_phrase_unwraps_the_initial_target_recovery_envelope() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    assert_eq!(
        prepared
            .recovery_phrase()
            .as_str()
            .split_whitespace()
            .count(),
        24
    );
    prepared.commit(&store).await.unwrap();

    let context = prepared.secrets().context();
    let recovery_path =
        ObjectPath::from(format!("{TARGET}/keysets/{}/recovery", context.keyset_id));
    let envelope_bytes = store
        .get(&recovery_path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let envelope = RecoveryEnvelope::from_bytes(&envelope_bytes).unwrap();
    let phrase_key = parse_recovery_phrase(prepared.recovery_phrase().as_str()).unwrap();
    let recovered_key = unwrap_vault_key_from_recovery(&envelope, &phrase_key, context).unwrap();
    let direct_key =
        unwrap_vault_key_from_recovery(&envelope, prepared.recovery_key(), context).unwrap();
    let target_bytes = raw_manifest(&store, TARGET).await;
    let recovered_plaintext = open_manifest(&target_bytes, &recovered_key, context).unwrap();
    let direct_plaintext = open_manifest(&target_bytes, &direct_key, context).unwrap();
    assert_eq!(recovered_plaintext, direct_plaintext);
    let recovered: Manifest = serde_json::from_slice(&recovered_plaintext).unwrap();
    assert_eq!(recovered.active_entries().len(), 2);
}

#[tokio::test]
async fn migration_rejects_local_files_that_are_not_finally_synced() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let source_before = snapshot_prefix(&store, SOURCE).await;
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    device.write("second.md", "local edit after the final plaintext sync");
    let state_before = fs::read(&device.state).unwrap();

    let error = prepared.commit(&store).await.unwrap_err();
    assert!(matches!(error, SyncError::Migration(_)));
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
    assert!(snapshot_prefix(&store, TARGET).await.is_empty());
    assert_eq!(snapshot_prefix(&store, SOURCE).await, source_before);
}

#[tokio::test]
async fn migration_rejects_source_content_changes_without_target_commit_or_state_rewrite() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    let state_before = fs::read(&device.state).unwrap();
    let mut changed = raw_manifest(&store, SOURCE).await;
    changed.extend_from_slice(b"\n");
    store
        .put(&manifest_path(SOURCE), PutPayload::from(changed.clone()))
        .await
        .unwrap();

    let error = prepared.commit(&store).await.unwrap_err();
    assert!(matches!(error, SyncError::Migration(_)));
    assert_eq!(raw_manifest(&store, SOURCE).await, changed);
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
    assert!(snapshot_prefix(&store, TARGET).await.is_empty());
}

#[tokio::test]
async fn migration_rejects_source_etag_changes_even_when_bytes_are_unchanged() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    let state_before = fs::read(&device.state).unwrap();
    let bytes = raw_manifest(&store, SOURCE).await;
    let before = store.head(&manifest_path(SOURCE)).await.unwrap();
    store
        .put(&manifest_path(SOURCE), PutPayload::from(bytes.clone()))
        .await
        .unwrap();
    let after = store.head(&manifest_path(SOURCE)).await.unwrap();
    assert_ne!((before.e_tag, before.version), (after.e_tag, after.version));

    let error = prepared.commit(&store).await.unwrap_err();
    assert!(matches!(error, SyncError::Migration(_)));
    assert_eq!(raw_manifest(&store, SOURCE).await, bytes);
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
    assert!(snapshot_prefix(&store, TARGET).await.is_empty());
}

#[tokio::test]
async fn migration_rejects_identical_and_normalized_equivalent_prefixes() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let source_before = snapshot_prefix(&store, SOURCE).await;
    let state_before = fs::read(&device.state).unwrap();

    let same = device.migration_options(SOURCE, SOURCE, NOW + 10);
    let error = prepare_migration(&store, &same).await.unwrap_err();
    assert!(matches!(error, SyncError::Migration(_)));
    let normalized = device.migration_options(SOURCE, "/plain/", NOW + 10);
    let error = prepare_migration(&store, &normalized).await.unwrap_err();
    assert!(matches!(error, SyncError::Migration(_)));
    assert_eq!(snapshot_prefix(&store, SOURCE).await, source_before);
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
}

#[tokio::test]
async fn committed_migration_retries_after_only_local_target_state_is_deleted() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let source_before = snapshot_prefix(&store, SOURCE).await;
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    prepared.commit(&store).await.unwrap();
    let target_before = snapshot_prefix(&store, TARGET).await;
    fs::remove_file(&device.state).unwrap();

    let report = prepared.commit(&store).await.unwrap();
    assert_success_report(&report);
    assert_eq!(snapshot_prefix(&store, TARGET).await, target_before);
    assert_eq!(snapshot_prefix(&store, SOURCE).await, source_before);
    let state = load_sync_state(&device.state).unwrap();
    assert_eq!(state.protocol_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    assert_eq!(state.plaintext_backup_prefix.as_deref(), Some(SOURCE));
    assert_eq!(state.base.len(), 2);
}

#[tokio::test]
async fn migration_rejects_an_unrelated_target_manifest_without_replacing_it() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let source_before = snapshot_prefix(&store, SOURCE).await;
    let state_before = fs::read(&device.state).unwrap();
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();

    let unrelated = VaultSecrets::generate(
        CryptoContext::new(OTHER_VAULT_ID, "keyset-unrelated", 1),
        OTHER_DEVICE_ID,
    )
    .unwrap();
    let unrelated_manifest =
        Manifest::new_encrypted(OTHER_VAULT_ID, unrelated.device_identity().clone());
    let unrelated_bytes = seal_manifest(
        &serde_json::to_vec(&unrelated_manifest).unwrap(),
        unrelated.vault_key(),
        unrelated.context(),
    )
    .unwrap();
    store
        .put(
            &manifest_path(TARGET),
            PutPayload::from(unrelated_bytes.clone()),
        )
        .await
        .unwrap();

    let error = prepared.commit(&store).await.unwrap_err();
    assert!(matches!(error, SyncError::Migration(_)));
    assert_eq!(raw_manifest(&store, TARGET).await, unrelated_bytes);
    assert_eq!(snapshot_prefix(&store, SOURCE).await, source_before);
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
}

#[tokio::test]
async fn owned_options_prepare_a_static_migration_that_outlives_the_options() {
    let store = InMemory::new();
    let device = synced_source(&store).await;
    let prepared: PreparedMigration<'static> = {
        let options = MigrationOptions::owned(
            device.root.clone(),
            device.state.clone(),
            SOURCE.to_string(),
            TARGET.to_string(),
            DEVICE_ID.to_string(),
            NOW + 10,
        );
        prepare_migration(&store, &options).await.unwrap()
    };

    let report = prepared.commit(&store).await.unwrap();
    assert_success_report(&report);
    let state = load_sync_state(&device.state).unwrap();
    assert_eq!(state.protocol_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    assert_eq!(state.plaintext_backup_prefix.as_deref(), Some(SOURCE));
}

#[tokio::test]
async fn precommit_retry_reuses_verified_objects_and_regenerates_only_missing_objects() {
    let inner = Arc::new(InMemory::new());
    let device = synced_source(inner.as_ref()).await;
    let store =
        FaultInjectingStore::new(inner.clone(), device.state.clone(), ManifestFault::Reject);
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();

    let error = prepared.commit(&store).await.unwrap_err();
    assert!(matches!(error, SyncError::ObjectStore(_)));
    assert!(matches!(
        inner.get(&manifest_path(TARGET)).await,
        Err(object_store::Error::NotFound { .. })
    ));
    let before = snapshot_prefix(inner.as_ref(), TARGET).await;
    let mut objects = before
        .keys()
        .filter(|path| path.starts_with("encrypted/objects/"))
        .cloned()
        .collect::<Vec<_>>();
    objects.sort();
    assert_eq!(objects.len(), 2);
    inner
        .delete(&ObjectPath::from(objects[0].as_str()))
        .await
        .unwrap();

    let report = prepared.commit(&store).await.unwrap();
    assert_success_report(&report);
    let after = snapshot_prefix(inner.as_ref(), TARGET).await;
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(after.get(&objects[1]), before.get(&objects[1]));
    assert!(!after.contains_key(&objects[0]));
    assert!(after.contains_key("encrypted/manifest.json"));
    for (path, bytes) in &before {
        if !path.starts_with("encrypted/objects/") {
            assert_eq!(after.get(path), Some(bytes));
        }
    }
}

#[tokio::test]
async fn committed_retry_ignores_source_changes_and_only_restores_local_state() {
    let inner = Arc::new(InMemory::new());
    let device = synced_source(inner.as_ref()).await;
    let store = FaultInjectingStore::new(
        inner.clone(),
        device.state.clone(),
        ManifestFault::StateFailure,
    );
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();

    let error = prepared.commit(&store).await.unwrap_err();
    assert!(matches!(error, SyncError::Io { .. }));
    assert!(device.state.is_dir());
    let target_before = snapshot_prefix(inner.as_ref(), TARGET).await;
    assert!(target_before.contains_key("encrypted/manifest.json"));

    fs::remove_dir(&device.state).unwrap();
    let mut changed_source = raw_manifest(inner.as_ref(), SOURCE).await;
    changed_source.extend_from_slice(b"\n");
    inner
        .put(
            &manifest_path(SOURCE),
            PutPayload::from(changed_source.clone()),
        )
        .await
        .unwrap();

    let report = prepared.commit(&store).await.unwrap();
    assert_success_report(&report);
    assert_eq!(raw_manifest(inner.as_ref(), SOURCE).await, changed_source);
    assert_eq!(snapshot_prefix(inner.as_ref(), TARGET).await, target_before);
    let state = load_sync_state(&device.state).unwrap();
    assert_eq!(state.protocol_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    assert_eq!(state.plaintext_backup_prefix.as_deref(), Some(SOURCE));
    assert_eq!(state.base.len(), 2);
}

#[tokio::test]
async fn applied_create_with_lost_response_completes_immediately() {
    let inner = Arc::new(InMemory::new());
    let device = synced_source(inner.as_ref()).await;
    let store = FaultInjectingStore::new(
        inner.clone(),
        device.state.clone(),
        ManifestFault::LostResponse,
    );
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();

    let report = prepared.commit(&store).await.unwrap();

    assert_success_report(&report);
    assert!(prepared.is_committed());
    let target = decrypt_manifest(
        &raw_manifest(inner.as_ref(), TARGET).await,
        prepared.secrets(),
    );
    assert_eq!(target.revision, 1);
    let state = load_sync_state(&device.state).unwrap();
    assert_eq!(state.manifest_revision, 1);
}

#[tokio::test]
async fn uncommitted_retry_adopts_applied_create_after_source_and_local_changes() {
    let inner = Arc::new(InMemory::new());
    let device = synced_source(inner.as_ref()).await;
    let store = FaultInjectingStore::new(
        inner.clone(),
        device.state.clone(),
        ManifestFault::LostResponseAndVerification,
    );
    let options = device.migration_options(SOURCE, TARGET, NOW + 10);
    let prepared = prepare_migration(&store, &options).await.unwrap();
    let state_before = fs::read(&device.state).unwrap();

    let error = prepared.commit(&store).await.unwrap_err();
    assert!(matches!(error, SyncError::ObjectStore(_)));
    assert!(!prepared.is_committed());
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
    let target_before = snapshot_prefix(inner.as_ref(), TARGET).await;
    assert!(target_before.contains_key("encrypted/manifest.json"));
    let writes_before_retry = store.write_count();

    let mut changed_source = raw_manifest(inner.as_ref(), SOURCE).await;
    changed_source.extend_from_slice(b"\n");
    inner
        .put(
            &manifest_path(SOURCE),
            PutPayload::from(changed_source.clone()),
        )
        .await
        .unwrap();
    device.write(
        "second.md",
        "local edit after the encrypted target committed",
    );

    let report = prepared.commit(&store).await.unwrap();

    assert_success_report(&report);
    assert!(prepared.is_committed());
    assert_eq!(store.write_count(), writes_before_retry);
    assert_eq!(snapshot_prefix(inner.as_ref(), TARGET).await, target_before);
    assert_eq!(raw_manifest(inner.as_ref(), SOURCE).await, changed_source);
    assert_eq!(
        fs::read_to_string(device.root.join("second.md")).unwrap(),
        "local edit after the encrypted target committed"
    );
    let state = load_sync_state(&device.state).unwrap();
    assert_eq!(state.manifest_revision, 1);
    assert_eq!(state.protocol_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    assert_eq!(state.plaintext_backup_prefix.as_deref(), Some(SOURCE));
    assert_eq!(state.base.len(), 2);
}
