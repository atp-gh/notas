//! End-to-end tests for randomized encrypted sync against an in-memory object store.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::stream::BoxStream;
use notas_core::sync::{
    CryptoContext, DeletionDirection, DeletionResolution, DeviceIdentity, DeviceKeyPair,
    ENCRYPTED_MANIFEST_SCHEMA_VERSION, Manifest, ManifestEntry, ManifestHeader, PairingPoll,
    RecoveryKey, SecurityRefresh, SyncError, SyncOptions, SyncOutcome, SyncReport, VaultSecrets,
    approve_pairing, begin_pairing, create_pairing_response, generate_recovery_phrase,
    load_pairing_request, load_sync_state, manifest_path, object_path, open_manifest,
    parse_recovery_phrase, publish_initial_keyset, recover_vault, refresh_security, resolve_sync,
    restore_vault, rotate_keyset, run_sync, seal_manifest, seal_object,
};
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt as _, PutMode, PutOptions, PutPayload, PutResult, UpdateVersion,
};
use tempfile::TempDir;

const PREFIX: &str = "encrypted";
const DEVICE_ID: &str = "0198a000-0000-7000-8000-0000000000aa";

struct Device {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
    device_id: String,
}

impl Device {
    fn new() -> Self {
        Self::with_device_id(DEVICE_ID)
    }

    fn with_device_id(device_id: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        fs::create_dir_all(&root).unwrap();
        let state = dir.path().join("data/sync_state.json");
        Self {
            _dir: dir,
            root,
            state,
            device_id: device_id.to_string(),
        }
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let target = self.root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(target, contents).unwrap();
    }

    fn options<'a>(
        &'a self,
        now: i64,
        security: Option<&'a VaultSecrets>,
        prefix: &'a str,
    ) -> SyncOptions<'a> {
        let options = SyncOptions::new(&self.root, &self.state, prefix, &self.device_id, now);
        match security {
            Some(security) => options.with_security(security),
            None => options,
        }
    }

    async fn sync(
        &self,
        store: &dyn ObjectStore,
        security: &VaultSecrets,
    ) -> Result<SyncReport, SyncError> {
        let options = self
            .options(1_800_000_000, Some(security), PREFIX)
            .with_encrypted_bootstrap();
        match run_sync(store, &options).await? {
            SyncOutcome::Completed(report) => Ok(report),
            SyncOutcome::ConfirmationRequired(plan) => {
                panic!("unexpected deletion confirmation: {plan:?}")
            }
        }
    }
}

fn secrets() -> VaultSecrets {
    VaultSecrets::generate(CryptoContext::new("vault-e2ee", "keyset-1", 1), DEVICE_ID).unwrap()
}

async fn manifest_bytes(store: &dyn ObjectStore) -> Vec<u8> {
    store
        .get(&manifest_path(PREFIX))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec()
}

async fn put_manifest_bytes(store: &dyn ObjectStore, bytes: Vec<u8>) {
    store
        .put(&manifest_path(PREFIX), PutPayload::from(bytes))
        .await
        .unwrap();
}

fn logical_manifest(bytes: &[u8], security: &VaultSecrets) -> Manifest {
    let plaintext = open_manifest(bytes, security.vault_key(), security.context()).unwrap();
    serde_json::from_slice(&plaintext).unwrap()
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn sealed_manifest(manifest: &Manifest, security: &VaultSecrets) -> Vec<u8> {
    seal_manifest(
        &serde_json::to_vec(manifest).unwrap(),
        security.vault_key(),
        security.context(),
    )
    .unwrap()
}

#[tokio::test]
async fn encrypted_sync_hides_content_paths_and_restores_plaintext() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("private/title.md", "highly sensitive contents");
    device.sync(&store, &security).await.unwrap();

    let bytes = manifest_bytes(&store).await;
    let remote_text = String::from_utf8_lossy(&bytes);
    assert!(!remote_text.contains("private/title.md"));
    assert!(!remote_text.contains("highly sensitive contents"));
    assert!(!remote_text.contains(DEVICE_ID));
    let header = ManifestHeader::peek(&bytes).unwrap();
    assert_eq!(header.context(), *security.context());

    let logical = logical_manifest(&bytes, &security);
    assert_eq!(logical.schema_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    let entry = &logical.entries["private/title.md"];
    let encryption = entry.encryption.as_ref().unwrap();
    assert_ne!(encryption.object_hash, entry.hash);
    let object = store
        .get(&object_path(PREFIX, &encryption.object_hash))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(
        !object
            .windows(b"highly sensitive contents".len())
            .any(|window| window == b"highly sensitive contents")
    );
    let plaintext_digest = blake3::hash(b"highly sensitive contents");
    assert!(
        !object
            .windows(plaintext_digest.as_bytes().len())
            .any(|window| window == plaintext_digest.as_bytes())
    );

    let restored = Device::new();
    restore_vault(
        &store,
        &restored.options(1_800_000_001, Some(&security), PREFIX),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(restored.root.join("private/title.md")).unwrap(),
        "highly sensitive contents"
    );
    let state = load_sync_state(&restored.state).unwrap();
    assert_eq!(state.protocol_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    assert_eq!(state.key_generation, 1);
    assert_eq!(state.manifest_revision, logical.revision);
}

#[tokio::test]
async fn encrypted_binary_assets_hide_plaintext_and_round_trip() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    let asset_path = "_assets/private-image.png";
    let asset: &[u8] = b"\x89PNG\r\n\x1a\n\xff\x00private encrypted asset bytes";
    device.write("note.md", "![private](_assets/private-image.png)");
    device.write(asset_path, asset);
    device.sync(&store, &security).await.unwrap();

    let raw_manifest = manifest_bytes(&store).await;
    assert!(!contains_bytes(&raw_manifest, asset_path.as_bytes()));
    let logical = logical_manifest(&raw_manifest, &security);
    let entry = &logical.entries[asset_path];
    assert_eq!(entry.hash, blake3::hash(asset).to_hex().to_string());
    let encryption = entry.encryption.as_ref().unwrap();
    assert_ne!(encryption.object_hash, entry.hash);
    let object = store
        .get(&object_path(PREFIX, &encryption.object_hash))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(!contains_bytes(&object, asset));

    let second = Device::new();
    let report = second.sync(&store, &security).await.unwrap();
    assert_eq!(report.downloaded, 2);
    assert_eq!(
        fs::read(second.root.join(asset_path)).unwrap(),
        asset.to_vec()
    );

    let restored = Device::new();
    restore_vault(
        &store,
        &restored.options(1_800_000_001, Some(&security), PREFIX),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(restored.root.join(asset_path)).unwrap(),
        asset.to_vec()
    );
}

#[tokio::test]
async fn encrypted_asset_conflicts_and_deletions_preserve_binary_content() {
    let store = InMemory::new();
    let security = secrets();
    let a = Device::new();
    let b = Device::new();
    a.write("keep.md", "keep");
    a.write("_assets/conflict.png", b"base\x00\xff");
    a.sync(&store, &security).await.unwrap();
    b.sync(&store, &security).await.unwrap();

    a.write("_assets/conflict.png", b"remote\x00\xff");
    a.sync(&store, &security).await.unwrap();
    b.write("_assets/conflict.png", b"local\x00\xfe");
    let report = b.sync(&store, &security).await.unwrap();
    assert_eq!(report.conflicts, 1);
    let conflict_path = report.conflict_paths.first().unwrap().clone();
    assert!(conflict_path.starts_with("_assets/conflict (conflict "));
    assert!(conflict_path.ends_with(".png"));
    assert_eq!(
        fs::read(b.root.join("_assets/conflict.png")).unwrap(),
        b"remote\x00\xff".to_vec()
    );
    assert_eq!(
        fs::read(b.root.join(&conflict_path)).unwrap(),
        b"local\x00\xfe".to_vec()
    );

    a.sync(&store, &security).await.unwrap();
    fs::remove_file(a.root.join("_assets/conflict.png")).unwrap();
    let report = a.sync(&store, &security).await.unwrap();
    assert_eq!(report.tombstoned, 1);
    let report = b.sync(&store, &security).await.unwrap();
    assert_eq!(report.deleted_local, 1);
    assert!(!b.root.join("_assets/conflict.png").exists());
    assert_eq!(
        fs::read(b.root.join(&conflict_path)).unwrap(),
        b"local\x00\xfe".to_vec()
    );
}

#[tokio::test]
async fn identical_plaintext_paths_use_different_ciphertext_objects() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("a.md", "same secret");
    device.write("b.md", "same secret");
    device.sync(&store, &security).await.unwrap();

    let logical = logical_manifest(&manifest_bytes(&store).await, &security);
    let a = logical.entries["a.md"].encryption.as_ref().unwrap();
    let b = logical.entries["b.md"].encryption.as_ref().unwrap();
    assert_ne!(a.object_hash, b.object_hash);
    assert_ne!(a.nonce, b.nonce);
}

#[tokio::test]
async fn object_tampering_discards_the_entire_download_batch() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("a.md", "first");
    device.write("b.md", "second");
    device.sync(&store, &security).await.unwrap();

    let logical = logical_manifest(&manifest_bytes(&store).await, &security);
    let encryption = logical.entries["b.md"].encryption.as_ref().unwrap();
    let path = object_path(PREFIX, &encryption.object_hash);
    let mut object = store
        .get(&path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let last = object.last_mut().unwrap();
    *last ^= 1;
    store.put(&path, PutPayload::from(object)).await.unwrap();

    let fresh = Device::new();
    let error = fresh.sync(&store, &security).await.unwrap_err();
    assert!(matches!(error, SyncError::CorruptObject { .. }));
    assert!(!fresh.root.join("a.md").exists());
    assert!(!fresh.root.join("b.md").exists());
    assert!(!fresh.state.exists());
}

#[tokio::test]
async fn manifest_tampering_and_wrong_keys_fail_without_writes() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("secret.md", "secret");
    device.sync(&store, &security).await.unwrap();

    let mut envelope: serde_json::Value =
        serde_json::from_slice(&manifest_bytes(&store).await).unwrap();
    let ciphertext = envelope["ciphertext"].as_str().unwrap();
    let mut chars: Vec<char> = ciphertext.chars().collect();
    chars[0] = if chars[0] == 'A' { 'B' } else { 'A' };
    envelope["ciphertext"] = chars.into_iter().collect::<String>().into();
    put_manifest_bytes(&store, serde_json::to_vec(&envelope).unwrap()).await;

    let fresh = Device::new();
    fresh.write("local.md", "must not upload");
    let error = fresh.sync(&store, &security).await.unwrap_err();
    assert!(matches!(error, SyncError::AuthenticationFailed));
    assert!(!fresh.root.join("secret.md").exists());
    assert!(!fresh.state.exists());

    let wrong = VaultSecrets::generate(security.context().clone(), "wrong-device").unwrap();
    let error = fresh.sync(&store, &wrong).await.unwrap_err();
    assert!(matches!(error, SyncError::AuthenticationFailed));
}

#[tokio::test]
async fn fresh_encrypted_missing_manifest_fails_closed_by_default() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("local.md", "must remain local");

    let error = run_sync(
        &store,
        &device.options(1_800_000_000, Some(&security), PREFIX),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::MissingEncryptedManifest));
    assert_eq!(
        fs::read_to_string(device.root.join("local.md")).unwrap(),
        "must remain local"
    );
    assert!(!device.state.exists());
    assert!(matches!(
        store.get(&manifest_path(PREFIX)).await,
        Err(object_store::Error::NotFound { .. })
    ));
}

#[tokio::test]
async fn explicit_encrypted_bootstrap_initializes_fresh_vault() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("local.md", "encrypted initial content");
    let options = device
        .options(1_800_000_000, Some(&security), PREFIX)
        .with_encrypted_bootstrap();

    let report = match run_sync(&store, &options).await.unwrap() {
        SyncOutcome::Completed(report) => report,
        SyncOutcome::ConfirmationRequired(plan) => panic!("unexpected plan: {plan:?}"),
    };

    assert!(report.manifest_written);
    assert_eq!(report.uploaded_paths, vec!["local.md"]);
    let manifest = logical_manifest(&manifest_bytes(&store).await, &security);
    assert_eq!(manifest.revision, 1);
    assert_eq!(load_sync_state(&device.state).unwrap().manifest_revision, 1);
}

#[tokio::test]
async fn same_generation_manifest_replay_is_rejected_without_local_mutation() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("secret.md", "first");
    device.sync(&store, &security).await.unwrap();
    let replay = manifest_bytes(&store).await;
    assert_eq!(logical_manifest(&replay, &security).revision, 1);

    device.write("secret.md", "second");
    device.sync(&store, &security).await.unwrap();
    assert_eq!(
        logical_manifest(&manifest_bytes(&store).await, &security).revision,
        2
    );
    let state_before = fs::read(&device.state).unwrap();
    put_manifest_bytes(&store, replay.clone()).await;

    let error = device.sync(&store, &security).await.unwrap_err();

    assert!(matches!(
        error,
        SyncError::ManifestRollback {
            remote: 1,
            local: 2
        }
    ));
    assert_eq!(
        fs::read_to_string(device.root.join("secret.md")).unwrap(),
        "second"
    );
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
    assert_eq!(manifest_bytes(&store).await, replay);

    let restored = Device::new();
    fs::create_dir_all(restored.state.parent().unwrap()).unwrap();
    fs::write(&restored.state, &state_before).unwrap();
    let error = restore_vault(
        &store,
        &restored.options(1_800_000_001, Some(&security), PREFIX),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        SyncError::ManifestRollback {
            remote: 1,
            local: 2
        }
    ));
    assert_eq!(fs::read_dir(&restored.root).unwrap().count(), 0);
    assert_eq!(fs::read(&restored.state).unwrap(), state_before);
}

#[tokio::test]
async fn equal_revision_manifest_fork_is_rejected_and_higher_revision_is_accepted() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("secret.md", "original");
    device.sync(&store, &security).await.unwrap();
    let original_fingerprint = load_sync_state(&device.state).unwrap().manifest_fingerprint;
    assert!(original_fingerprint.is_some());
    let state_before = fs::read(&device.state).unwrap();

    let mut fork = logical_manifest(&manifest_bytes(&store).await, &security);
    assert_eq!(fork.revision, 1);
    let content = b"valid forked content".to_vec();
    let hash = blake3::hash(&content).to_hex().to_string();
    let sealed = seal_object(&content, &hash, security.vault_key(), security.context()).unwrap();
    store
        .put(
            &object_path(PREFIX, &sealed.object_hash),
            PutPayload::from(sealed.bytes),
        )
        .await
        .unwrap();
    let mut entry = ManifestEntry::active(hash, content.len() as u64, 2, DEVICE_ID);
    entry.encryption = Some(sealed.encryption);
    fork.entries.insert("secret.md".into(), entry);
    let fork_bytes = sealed_manifest(&fork, &security);
    put_manifest_bytes(&store, fork_bytes.clone()).await;

    let error = device.sync(&store, &security).await.unwrap_err();
    assert!(matches!(
        error,
        SyncError::ManifestRollback {
            remote: 1,
            local: 1
        }
    ));
    assert_eq!(
        fs::read_to_string(device.root.join("secret.md")).unwrap(),
        "original"
    );
    assert_eq!(fs::read(&device.state).unwrap(), state_before);
    assert_eq!(manifest_bytes(&store).await, fork_bytes);

    let restored = Device::new();
    fs::create_dir_all(restored.state.parent().unwrap()).unwrap();
    fs::write(&restored.state, &state_before).unwrap();
    let error = restore_vault(
        &store,
        &restored.options(1_800_000_001, Some(&security), PREFIX),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        SyncError::ManifestRollback {
            remote: 1,
            local: 1
        }
    ));
    assert_eq!(fs::read_dir(&restored.root).unwrap().count(), 0);
    assert_eq!(fs::read(&restored.state).unwrap(), state_before);

    fork.revision = 2;
    let higher_bytes = sealed_manifest(&fork, &security);
    put_manifest_bytes(&store, higher_bytes.clone()).await;
    device.sync(&store, &security).await.unwrap();
    assert_eq!(
        fs::read_to_string(device.root.join("secret.md")).unwrap(),
        "valid forked content"
    );
    let state = load_sync_state(&device.state).unwrap();
    assert_eq!(state.manifest_revision, 2);
    assert!(state.manifest_fingerprint.is_some());
    assert_ne!(state.manifest_fingerprint, original_fingerprint);
    assert_eq!(manifest_bytes(&store).await, higher_bytes);
}

#[tokio::test]
async fn missing_manifest_fingerprint_is_backfilled_after_compatible_sync() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("secret.md", "original");
    device.sync(&store, &security).await.unwrap();
    let mut state = load_sync_state(&device.state).unwrap();
    state.manifest_fingerprint = None;
    notas_core::sync::save_sync_state(&device.state, &state).unwrap();
    let remote_before = manifest_bytes(&store).await;

    device.sync(&store, &security).await.unwrap();

    assert_eq!(manifest_bytes(&store).await, remote_before);
    assert!(
        load_sync_state(&device.state)
            .unwrap()
            .manifest_fingerprint
            .is_some()
    );
}

#[tokio::test]
async fn protocol_guards_reject_locked_mixed_missing_and_rollback_states() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("secret.md", "secret");
    device.sync(&store, &security).await.unwrap();

    let fresh = Device::new();
    let error = run_sync(&store, &fresh.options(1_800_000_000, None, PREFIX))
        .await
        .unwrap_err();
    assert!(matches!(error, SyncError::EncryptionRequired));

    let legacy_store = InMemory::new();
    let legacy = Device::new();
    legacy.write("plain.md", "plain");
    match run_sync(&legacy_store, &legacy.options(1_800_000_000, None, PREFIX))
        .await
        .unwrap()
    {
        SyncOutcome::Completed(_) => {}
        SyncOutcome::ConfirmationRequired(plan) => panic!("unexpected plan: {plan:?}"),
    }
    let error = run_sync(
        &legacy_store,
        &legacy.options(1_800_000_001, Some(&security), PREFIX),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, SyncError::ProtocolMismatch { .. }));

    let mut state = load_sync_state(&device.state).unwrap();
    state.key_generation += 1;
    notas_core::sync::save_sync_state(&device.state, &state).unwrap();
    let error = device.sync(&store, &security).await.unwrap_err();
    assert!(matches!(error, SyncError::KeyGenerationRollback));

    store.delete(&manifest_path(PREFIX)).await.unwrap();
    let error = device.sync(&store, &security).await.unwrap_err();
    assert!(matches!(error, SyncError::MissingEncryptedManifest));
}

#[tokio::test]
async fn revoked_device_is_rejected_before_writing() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("secret.md", "secret");
    device.sync(&store, &security).await.unwrap();

    let mut logical = logical_manifest(&manifest_bytes(&store).await, &security);
    let other_pair = DeviceKeyPair::generate().unwrap();
    let other = DeviceIdentity::new("other-device", &other_pair).unwrap();
    logical.devices.insert(other.alias.clone(), other);
    let identity = logical
        .devices
        .remove(&security.device_identity().alias)
        .unwrap();
    logical
        .revoked_devices
        .insert(identity.alias.clone(), identity);
    logical.revision = logical.revision.checked_add(1).unwrap();
    put_manifest_bytes(&store, sealed_manifest(&logical, &security)).await;

    device.write("new.md", "must not upload");
    let error = device.sync(&store, &security).await.unwrap_err();
    assert!(matches!(error, SyncError::DeviceRevoked));
    let after = logical_manifest(&manifest_bytes(&store).await, &security);
    assert!(!after.entries.contains_key("new.md"));
}

#[derive(Debug)]
struct ConflictingStore {
    inner: Arc<InMemory>,
    security: VaultSecrets,
    armed: AtomicBool,
}

impl ConflictingStore {
    fn new(inner: Arc<InMemory>, security: VaultSecrets) -> Self {
        Self {
            inner,
            security,
            armed: AtomicBool::new(false),
        }
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
}

impl std::fmt::Display for ConflictingStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("encrypted-conflicting-store")
    }
}

#[async_trait]
impl ObjectStore for ConflictingStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        options: PutOptions,
    ) -> object_store::Result<PutResult> {
        if location == &manifest_path(PREFIX) && self.armed.swap(false, Ordering::SeqCst) {
            let current = self.inner.get(&manifest_path(PREFIX)).await?;
            let version = UpdateVersion {
                e_tag: current.meta.e_tag.clone(),
                version: current.meta.version.clone(),
            };
            let bytes = current.bytes().await?;
            let plaintext =
                open_manifest(&bytes, self.security.vault_key(), self.security.context())
                    .expect("test key must decrypt current manifest");
            let mut manifest: Manifest = serde_json::from_slice(&plaintext).unwrap();
            let content = b"concurrent remote edit".to_vec();
            let hash = blake3::hash(&content).to_hex().to_string();
            let sealed = seal_object(
                &content,
                &hash,
                self.security.vault_key(),
                self.security.context(),
            )
            .expect("seal concurrent object");
            self.inner
                .put(
                    &object_path(PREFIX, &sealed.object_hash),
                    PutPayload::from(sealed.bytes),
                )
                .await?;
            let mut entry = notas_core::sync::ManifestEntry::active(
                hash,
                content.len() as u64,
                1_800_000_000,
                "remote-device",
            );
            entry.encryption = Some(sealed.encryption);
            manifest.entries.insert("other.md".into(), entry);
            manifest.revision = manifest.revision.checked_add(1).unwrap();
            let bytes = seal_manifest(
                &serde_json::to_vec(&manifest).unwrap(),
                self.security.vault_key(),
                self.security.context(),
            )
            .unwrap();
            self.inner
                .put_opts(
                    &manifest_path(PREFIX),
                    PutPayload::from(bytes),
                    PutOptions {
                        mode: PutMode::Update(version),
                        ..Default::default()
                    },
                )
                .await?;
        }
        self.inner.put_opts(location, payload, options).await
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

#[tokio::test]
async fn encrypted_manifest_cas_conflict_remerges_and_downloads() {
    let inner = Arc::new(InMemory::new());
    let security = secrets();
    let device = Device::new();
    device.write("a.md", "original");
    device.sync(inner.as_ref(), &security).await.unwrap();

    let store = ConflictingStore::new(inner.clone(), secrets_with_same_key(&security));
    device.write("a.md", "local edit");
    store.arm();
    device.sync(&store, &security).await.unwrap();

    assert_eq!(
        fs::read_to_string(device.root.join("a.md")).unwrap(),
        "local edit"
    );
    assert_eq!(
        fs::read_to_string(device.root.join("other.md")).unwrap(),
        "concurrent remote edit"
    );
    let logical = logical_manifest(&manifest_bytes(inner.as_ref()).await, &security);
    assert!(logical.entries.contains_key("a.md"));
    assert!(logical.entries.contains_key("other.md"));
}

#[tokio::test]
async fn encrypted_deletion_plan_binds_and_preserves_protocol_state() {
    let store = InMemory::new();
    let security = secrets();
    let device = Device::new();
    device.write("a.md", "a");
    device.write("b.md", "b");
    device.sync(&store, &security).await.unwrap();
    fs::remove_file(device.root.join("a.md")).unwrap();
    fs::remove_file(device.root.join("b.md")).unwrap();

    let before = manifest_bytes(&store).await;
    let plan = match run_sync(
        &store,
        &device.options(1_800_000_100, Some(&security), PREFIX),
    )
    .await
    .unwrap()
    {
        SyncOutcome::ConfirmationRequired(plan) => plan,
        SyncOutcome::Completed(report) => panic!("unexpected completed sync: {report:?}"),
    };
    assert_eq!(manifest_bytes(&store).await, before);

    resolve_sync(
        &store,
        &device.options(1_800_000_100, Some(&security), PREFIX),
        &plan,
        DeletionResolution::Apply,
    )
    .await
    .unwrap();
    let logical = logical_manifest(&manifest_bytes(&store).await, &security);
    assert!(logical.entries["a.md"].is_tombstone());
    assert!(logical.entries["b.md"].is_tombstone());
    assert_eq!(load_sync_state(&device.state).unwrap().key_generation, 1);
}

fn recovery_key() -> RecoveryKey {
    let phrase = generate_recovery_phrase().unwrap();
    parse_recovery_phrase(phrase.as_str()).unwrap()
}

fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
    let mut bytes = Vec::with_capacity(len);
    while bytes.len() < len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

fn binary_asset(len: usize, seed: u64) -> Vec<u8> {
    assert!(len >= 10);
    let mut bytes = b"\x89PNG\r\n\x1a\n\xff\x00".to_vec();
    bytes.extend_from_slice(&deterministic_bytes(len - bytes.len(), seed));
    bytes
}

async fn pair_device(
    store: &dyn ObjectStore,
    vault_id: &str,
    approver: &mut VaultSecrets,
    device_id: &str,
    now: i64,
) -> VaultSecrets {
    let mut pending = begin_pairing(store, PREFIX, vault_id, device_id, now)
        .await
        .unwrap();
    let request = load_pairing_request(store, PREFIX, pending.request().pairing_id(), now)
        .await
        .unwrap();
    let approver_challenge = create_pairing_response(store, PREFIX, approver, &request, now)
        .await
        .unwrap();
    let PairingPoll::Challenge(new_challenge) = pending.poll(store, PREFIX, now).await.unwrap()
    else {
        panic!("pairing response was not visible");
    };
    approve_pairing(
        store,
        PREFIX,
        approver,
        &approver_challenge,
        &new_challenge.sas().to_string(),
        now,
    )
    .await
    .unwrap();
    pending
        .unlock(
            store,
            PREFIX,
            &new_challenge,
            &approver_challenge.sas().to_string(),
            now,
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn paired_encrypted_assets_cover_empty_large_nested_and_unicode_paths() {
    const VAULT_ID: &str = "0198b000-0000-7000-8000-000000000001";
    const DEVICE_B: &str = "0198b000-0000-7000-8000-0000000000bb";
    const DEVICE_C: &str = "0198b000-0000-7000-8000-0000000000cc";

    let store = InMemory::new();
    let a = Device::new();
    let mut secrets_a = VaultSecrets::generate(
        CryptoContext::new(VAULT_ID, "keyset-assets-1", 1),
        DEVICE_ID,
    )
    .unwrap();
    publish_initial_keyset(&store, PREFIX, &secrets_a, &recovery_key())
        .await
        .unwrap();

    let note = "![photo](../_assets/photo one.png)\n![large](../_assets/large.bin)\n![unicode](../_assets/中文 1.png)\n";
    let small = binary_asset(4096, 1);
    let large = binary_asset(2 * 1024 * 1024 + 17, 7);
    let unicode_asset = binary_asset(64, 2);
    let shared = binary_asset(512, 3);
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    files.insert("notes/note.md".into(), note.as_bytes().to_vec());
    files.insert("_assets/photo one.png".into(), small);
    files.insert("_assets/large.bin".into(), large);
    files.insert("_assets/中文 1.png".into(), unicode_asset);
    files.insert("_assets/empty.dat".into(), Vec::new());
    files.insert("_assets/copy-a.bin".into(), shared.clone());
    files.insert("_assets/copy-b.bin".into(), shared);
    for (path, bytes) in &files {
        a.write(path, bytes);
    }

    let report = a.sync(&store, &secrets_a).await.unwrap();
    assert_eq!(report.uploaded, files.len());
    assert_eq!(report.active_entries, files.len());

    let raw_manifest = manifest_bytes(&store).await;
    for path in files.keys() {
        assert!(!contains_bytes(&raw_manifest, path.as_bytes()));
    }
    assert!(!contains_bytes(&raw_manifest, b"photo one.png"));
    assert!(!contains_bytes(&raw_manifest, b"large.bin"));
    let logical = logical_manifest(&raw_manifest, &secrets_a);
    assert_eq!(logical.schema_version, ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    for (path, plaintext) in &files {
        let entry = &logical.entries[path];
        assert_eq!(entry.hash, blake3::hash(plaintext).to_hex().as_str());
        assert_eq!(entry.size, plaintext.len() as u64);
        let encryption = entry.encryption.as_ref().unwrap();
        assert_ne!(encryption.object_hash, entry.hash);
        let object = store
            .get(&object_path(PREFIX, &encryption.object_hash))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        if !plaintext.is_empty() {
            assert!(!contains_bytes(&object, plaintext));
        }
    }
    let copy_a = logical.entries["_assets/copy-a.bin"]
        .encryption
        .as_ref()
        .unwrap();
    let copy_b = logical.entries["_assets/copy-b.bin"]
        .encryption
        .as_ref()
        .unwrap();
    assert_ne!(copy_a.object_hash, copy_b.object_hash);
    assert_ne!(copy_a.nonce, copy_b.nonce);

    let b = Device::with_device_id(DEVICE_B);
    let secrets_b = pair_device(&store, VAULT_ID, &mut secrets_a, DEVICE_B, 1_800_000_100).await;
    let report = b.sync(&store, &secrets_b).await.unwrap();
    assert_eq!(report.downloaded, files.len());
    for (path, bytes) in &files {
        assert_eq!(&fs::read(b.root.join(path)).unwrap(), bytes, "path {path}");
    }

    let a_edit = binary_asset(2048, 11);
    a.write("_assets/photo one.png", &a_edit);
    a.sync(&store, &secrets_a).await.unwrap();
    let b_edit = binary_asset(3072, 12);
    b.write("_assets/photo one.png", &b_edit);
    let report = b.sync(&store, &secrets_b).await.unwrap();
    assert_eq!(report.conflicts, 1);
    let conflict_path = report.conflict_paths.first().unwrap().clone();
    assert!(conflict_path.starts_with("_assets/photo one (conflict "));
    assert!(conflict_path.ends_with(".png"));
    assert_eq!(
        fs::read(b.root.join("_assets/photo one.png")).unwrap(),
        a_edit
    );
    assert_eq!(fs::read(b.root.join(&conflict_path)).unwrap(), b_edit);
    a.sync(&store, &secrets_a).await.unwrap();
    assert_eq!(fs::read(a.root.join(&conflict_path)).unwrap(), b_edit);

    let c = Device::with_device_id(DEVICE_C);
    let secrets_c = pair_device(&store, VAULT_ID, &mut secrets_a, DEVICE_C, 1_800_000_200).await;
    let report = restore_vault(&store, &c.options(1_800_000_201, Some(&secrets_c), PREFIX))
        .await
        .unwrap();
    let logical = logical_manifest(&manifest_bytes(&store).await, &secrets_a);
    assert_eq!(report.downloaded, logical.active_count());
    for (path, bytes) in &files {
        if path == "_assets/photo one.png" {
            continue;
        }
        assert_eq!(&fs::read(c.root.join(path)).unwrap(), bytes, "path {path}");
    }
    assert_eq!(
        fs::read(c.root.join("_assets/photo one.png")).unwrap(),
        a_edit
    );
    assert_eq!(fs::read(c.root.join(&conflict_path)).unwrap(), b_edit);
}

#[tokio::test]
async fn rotating_and_recovering_encrypted_assets_rewraps_entries_without_rewriting_objects() {
    const VAULT_ID: &str = "0198b000-0000-7000-8000-000000000002";
    const DEVICE_B: &str = "0198b000-0000-7000-8000-0000000000bb";
    const DEVICE_R: &str = "0198b000-0000-7000-8000-0000000000cc";

    let store = InMemory::new();
    let a = Device::new();
    let mut secrets_a = VaultSecrets::generate(
        CryptoContext::new(VAULT_ID, "keyset-assets-1", 1),
        DEVICE_ID,
    )
    .unwrap();
    let recovery_key = recovery_key();
    publish_initial_keyset(&store, PREFIX, &secrets_a, &recovery_key)
        .await
        .unwrap();
    let first_asset = binary_asset(4096, 21);
    let second_asset = binary_asset(128 * 1024 + 3, 22);
    a.write("note.md", "asset refs");
    a.write("_assets/one.png", &first_asset);
    a.write("_assets/two.bin", &second_asset);
    a.sync(&store, &secrets_a).await.unwrap();

    let initial = logical_manifest(&manifest_bytes(&store).await, &secrets_a);
    let paths = ["note.md", "_assets/one.png", "_assets/two.bin"];
    let mut initial_objects = BTreeMap::new();
    for path in paths {
        let encryption = initial.entries[path].encryption.as_ref().unwrap();
        initial_objects.insert(
            path,
            store
                .get(&object_path(PREFIX, &encryption.object_hash))
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .to_vec(),
        );
    }

    let b = Device::with_device_id(DEVICE_B);
    let mut secrets_b =
        pair_device(&store, VAULT_ID, &mut secrets_a, DEVICE_B, 1_800_000_100).await;
    rotate_keyset(&store, PREFIX, &mut secrets_a, &recovery_key)
        .await
        .unwrap();
    let rotated = logical_manifest(&manifest_bytes(&store).await, &secrets_a);
    assert_eq!(rotated.revision, initial.revision + 2);
    for path in paths {
        let before = initial.entries[path].encryption.as_ref().unwrap();
        let after = rotated.entries[path].encryption.as_ref().unwrap();
        assert_eq!(after.object_hash, before.object_hash);
        assert_ne!(after.wrapped_dek, before.wrapped_dek);
        let object = store
            .get(&object_path(PREFIX, &after.object_hash))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(&object.to_vec(), &initial_objects[path]);
    }

    assert!(matches!(
        b.sync(&store, &secrets_b).await,
        Err(SyncError::KeysetChanged)
    ));
    assert!(!b.root.join("_assets/one.png").exists());
    assert!(!b.state.exists());
    assert!(matches!(
        refresh_security(&store, PREFIX, &mut secrets_b)
            .await
            .unwrap(),
        SecurityRefresh::Refreshed {
            key_generation: 2,
            ..
        }
    ));
    let report = b.sync(&store, &secrets_b).await.unwrap();
    assert_eq!(report.downloaded, 3);
    assert_eq!(
        fs::read(b.root.join("_assets/one.png")).unwrap(),
        first_asset
    );
    assert_eq!(
        fs::read(b.root.join("_assets/two.bin")).unwrap(),
        second_asset
    );

    let recovered = recover_vault(&store, PREFIX, &recovery_key, DEVICE_R)
        .await
        .unwrap();
    assert_eq!(recovered.context().key_generation, 3);
    assert!(matches!(
        refresh_security(&store, PREFIX, &mut secrets_a).await,
        Err(SyncError::DeviceRevoked)
    ));
    let recovered_manifest = logical_manifest(&manifest_bytes(&store).await, &recovered);
    for path in paths {
        let before = rotated.entries[path].encryption.as_ref().unwrap();
        let after = recovered_manifest.entries[path]
            .encryption
            .as_ref()
            .unwrap();
        assert_eq!(after.object_hash, before.object_hash);
        assert_ne!(after.wrapped_dek, before.wrapped_dek);
    }

    let restored = Device::with_device_id(DEVICE_R);
    let report = restore_vault(
        &store,
        &restored.options(1_800_000_300, Some(&recovered), PREFIX),
    )
    .await
    .unwrap();
    assert_eq!(report.downloaded, 3);
    assert_eq!(
        fs::read(restored.root.join("_assets/one.png")).unwrap(),
        first_asset
    );
    assert_eq!(
        fs::read(restored.root.join("_assets/two.bin")).unwrap(),
        second_asset
    );
    assert_eq!(
        fs::read_to_string(restored.root.join("note.md")).unwrap(),
        "asset refs"
    );
}

#[tokio::test]
async fn encrypted_asset_deletion_plans_apply_or_preserve_exactly() {
    const VAULT_ID: &str = "0198b000-0000-7000-8000-000000000003";
    const DEVICE_B: &str = "0198b000-0000-7000-8000-0000000000bb";

    let store = InMemory::new();
    let a = Device::new();
    let mut secrets_a = VaultSecrets::generate(
        CryptoContext::new(VAULT_ID, "keyset-assets-1", 1),
        DEVICE_ID,
    )
    .unwrap();
    publish_initial_keyset(&store, PREFIX, &secrets_a, &recovery_key())
        .await
        .unwrap();
    let a_bytes = binary_asset(1024, 31);
    let b_bytes = binary_asset(2048, 32);
    let c_bytes = binary_asset(4096, 33);
    let d_bytes = binary_asset(8192, 34);
    a.write("note.md", "assets");
    a.write("_assets/a.png", &a_bytes);
    a.write("_assets/b.png", &b_bytes);
    a.write("_assets/c.jpg", &c_bytes);
    a.write("_assets/d.bin", &d_bytes);
    a.sync(&store, &secrets_a).await.unwrap();

    let b = Device::with_device_id(DEVICE_B);
    let secrets_b = pair_device(&store, VAULT_ID, &mut secrets_a, DEVICE_B, 1_800_000_100).await;
    b.sync(&store, &secrets_b).await.unwrap();

    fs::remove_file(a.root.join("_assets/a.png")).unwrap();
    fs::remove_file(a.root.join("_assets/b.png")).unwrap();
    let before_manifest = manifest_bytes(&store).await;
    let before_state = fs::read(&a.state).unwrap();
    let plan = match run_sync(&store, &a.options(1_800_000_110, Some(&secrets_a), PREFIX))
        .await
        .unwrap()
    {
        SyncOutcome::ConfirmationRequired(plan) => plan,
        SyncOutcome::Completed(report) => panic!("unexpected completed sync: {report:?}"),
    };
    assert_eq!(plan.deletions.len(), 2);
    assert!(
        plan.deletions
            .iter()
            .all(|deletion| deletion.direction == DeletionDirection::Remote)
    );
    assert_eq!(manifest_bytes(&store).await, before_manifest);
    assert_eq!(fs::read(&a.state).unwrap(), before_state);
    let report = resolve_sync(
        &store,
        &a.options(1_800_000_110, Some(&secrets_a), PREFIX),
        &plan,
        DeletionResolution::Apply,
    )
    .await
    .unwrap();
    assert_eq!(report.tombstoned, 2);
    let applied = logical_manifest(&manifest_bytes(&store).await, &secrets_a);
    for path in ["_assets/a.png", "_assets/b.png"] {
        assert!(applied.entries[path].is_tombstone());
        assert!(applied.entries[path].encryption.is_none());
    }
    let before_manifest = manifest_bytes(&store).await;
    let plan = match run_sync(&store, &b.options(1_800_000_111, Some(&secrets_b), PREFIX))
        .await
        .unwrap()
    {
        SyncOutcome::ConfirmationRequired(plan) => plan,
        SyncOutcome::Completed(report) => panic!("unexpected completed sync: {report:?}"),
    };
    assert_eq!(plan.deletions.len(), 2);
    assert!(
        plan.deletions
            .iter()
            .all(|deletion| deletion.direction == DeletionDirection::Local)
    );
    assert_eq!(manifest_bytes(&store).await, before_manifest);
    let report = resolve_sync(
        &store,
        &b.options(1_800_000_111, Some(&secrets_b), PREFIX),
        &plan,
        DeletionResolution::Apply,
    )
    .await
    .unwrap();
    assert_eq!(report.deleted_local, 2);
    assert!(!b.root.join("_assets/a.png").exists());
    assert!(!b.root.join("_assets/b.png").exists());
    assert_eq!(fs::read(b.root.join("_assets/c.jpg")).unwrap(), c_bytes);

    fs::remove_file(b.root.join("_assets/c.jpg")).unwrap();
    fs::remove_file(b.root.join("_assets/d.bin")).unwrap();
    let before_manifest = manifest_bytes(&store).await;
    let plan = match run_sync(&store, &b.options(1_800_000_120, Some(&secrets_b), PREFIX))
        .await
        .unwrap()
    {
        SyncOutcome::ConfirmationRequired(plan) => plan,
        SyncOutcome::Completed(report) => panic!("unexpected completed sync: {report:?}"),
    };
    assert_eq!(plan.deletions.len(), 2);
    assert_eq!(manifest_bytes(&store).await, before_manifest);
    let report = resolve_sync(
        &store,
        &b.options(1_800_000_120, Some(&secrets_b), PREFIX),
        &plan,
        DeletionResolution::Preserve,
    )
    .await
    .unwrap();
    assert_eq!(report.downloaded, 2);
    assert_eq!(report.deletions_kept, 2);
    assert_eq!(fs::read(b.root.join("_assets/c.jpg")).unwrap(), c_bytes);
    assert_eq!(fs::read(b.root.join("_assets/d.bin")).unwrap(), d_bytes);
    let preserved = logical_manifest(&manifest_bytes(&store).await, &secrets_b);
    assert_eq!(
        preserved.entries["_assets/c.jpg"].hash,
        blake3::hash(&c_bytes).to_hex().as_str()
    );
    assert!(!preserved.entries["_assets/c.jpg"].is_tombstone());
    assert!(!preserved.entries["_assets/d.bin"].is_tombstone());
}

#[tokio::test]
async fn corrupt_or_missing_encrypted_asset_objects_abort_before_local_writes() {
    const VAULT_ID: &str = "0198b000-0000-7000-8000-000000000004";
    const DEVICE_B: &str = "0198b000-0000-7000-8000-0000000000bb";

    let store = InMemory::new();
    let a = Device::new();
    let secrets = VaultSecrets::generate(
        CryptoContext::new(VAULT_ID, "keyset-assets-1", 1),
        DEVICE_ID,
    )
    .unwrap();
    publish_initial_keyset(&store, PREFIX, &secrets, &recovery_key())
        .await
        .unwrap();
    let asset = binary_asset(64 * 1024 + 5, 41);
    a.write("note.md", "asset");
    a.write("_assets/one.png", binary_asset(4096, 40));
    a.write("_assets/two.bin", &asset);
    a.sync(&store, &secrets).await.unwrap();

    let logical = logical_manifest(&manifest_bytes(&store).await, &secrets);
    let encryption = logical.entries["_assets/two.bin"]
        .encryption
        .as_ref()
        .unwrap();
    let path = object_path(PREFIX, &encryption.object_hash);
    let mut object = store
        .get(&path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    *object.last_mut().unwrap() ^= 0x40;
    store.put(&path, PutPayload::from(object)).await.unwrap();

    let fresh = Device::with_device_id(DEVICE_B);
    let error = fresh.sync(&store, &secrets).await.unwrap_err();
    assert!(matches!(error, SyncError::CorruptObject { .. }));
    assert!(!fresh.root.join("note.md").exists());
    assert!(!fresh.root.join("_assets/one.png").exists());
    assert!(!fresh.root.join("_assets/two.bin").exists());
    assert!(!fresh.state.exists());

    let restored = Device::with_device_id(DEVICE_B);
    let error = restore_vault(
        &store,
        &restored.options(1_800_000_400, Some(&secrets), PREFIX),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, SyncError::CorruptObject { .. }));
    assert_eq!(fs::read_dir(&restored.root).unwrap().count(), 0);
    assert!(!restored.state.exists());

    store.delete(&path).await.unwrap();
    let error = fresh.sync(&store, &secrets).await.unwrap_err();
    assert!(matches!(error, SyncError::MissingObject { .. }));
    assert!(!fresh.root.join("note.md").exists());
    assert!(!fresh.root.join("_assets/one.png").exists());
    assert!(!fresh.state.exists());
}

fn secrets_with_same_key(secrets: &VaultSecrets) -> VaultSecrets {
    let recipient = DeviceKeyPair::generate().unwrap();
    let identity = DeviceIdentity::new("cloned-test-device", &recipient).unwrap();
    let envelope = notas_core::sync::wrap_vault_key_for_device(
        secrets.vault_key(),
        secrets.device_key_pair(),
        &identity,
        secrets.context(),
    )
    .unwrap();
    let vault_key =
        notas_core::sync::unwrap_vault_key_for_device(&envelope, &recipient, secrets.context())
            .unwrap();
    VaultSecrets::new(secrets.context().clone(), vault_key, recipient, identity).unwrap()
}
