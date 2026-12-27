//! Integration tests for the sync engine against an in-memory object store.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::stream::BoxStream;
use notas_core::sync::{
    DeletionDirection, DeletionResolution, Manifest, ManifestEntry, PlannedDeletion, SyncError,
    SyncOptions, SyncOutcome, SyncPlan, SyncReport, TOMBSTONE_TTL_SECS, conflict_copy_rel_path,
    load_sync_state, manifest_path, object_path, resolve_sync, restore_vault, run_sync,
};
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt as _, PutMode, PutOptions, PutPayload, PutResult, UpdateVersion,
};
use tempfile::TempDir;

const PREFIX: &str = "notas";
const DEVICE_A: &str = "0198a000-0000-7000-8000-00000000000a";
const DEVICE_B: &str = "0198a000-0000-7000-8000-00000000000b";
const DEVICE_C: &str = "0198a000-0000-7000-8000-00000000000c";

struct Device {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
    id: String,
}

impl Device {
    fn new(id: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        fs::create_dir_all(&root).unwrap();
        let state = dir.path().join("data").join("sync_state.json");
        Self {
            _dir: dir,
            root,
            state,
            id: id.to_string(),
        }
    }

    fn write(&self, rel: &str, content: impl AsRef<[u8]>) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn remove(&self, rel: &str) {
        fs::remove_file(self.root.join(rel)).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel)).unwrap()
    }

    fn read_bytes(&self, rel: &str) -> Vec<u8> {
        fs::read(self.root.join(rel)).unwrap()
    }

    fn exists(&self, rel: &str) -> bool {
        self.root.join(rel).exists()
    }

    fn options(&self, now: i64) -> SyncOptions<'_> {
        SyncOptions::new(&self.root, &self.state, PREFIX, &self.id, now)
    }

    async fn outcome(&self, store: &dyn ObjectStore, now: i64) -> Result<SyncOutcome, SyncError> {
        run_sync(store, &self.options(now)).await
    }

    async fn sync(&self, store: &dyn ObjectStore, now: i64) -> Result<SyncReport, SyncError> {
        match self.outcome(store, now).await? {
            SyncOutcome::Completed(report) => Ok(report),
            SyncOutcome::ConfirmationRequired(plan) => {
                panic!("sync unexpectedly required deletion confirmation: {plan:?}")
            }
        }
    }

    async fn plan(&self, store: &dyn ObjectStore, now: i64) -> SyncPlan {
        match self.outcome(store, now).await.unwrap() {
            SyncOutcome::ConfirmationRequired(plan) => plan,
            SyncOutcome::Completed(report) => {
                panic!("sync unexpectedly completed without confirmation: {report:?}")
            }
        }
    }

    async fn resolve(
        &self,
        store: &dyn ObjectStore,
        plan: &SyncPlan,
        resolution: DeletionResolution,
        now: i64,
    ) -> Result<SyncReport, SyncError> {
        resolve_sync(store, &self.options(now), plan, resolution).await
    }

    async fn restore(&self, store: &dyn ObjectStore, now: i64) -> Result<SyncReport, SyncError> {
        restore_vault(store, &self.options(now)).await
    }
}

async fn fetch_manifest(store: &dyn ObjectStore) -> Option<Manifest> {
    match store.get(&manifest_path(PREFIX)).await {
        Ok(result) => {
            let bytes = result.bytes().await.unwrap();
            Some(serde_json::from_slice(&bytes).unwrap())
        }
        Err(object_store::Error::NotFound { .. }) => None,
        Err(error) => panic!("unexpected manifest error: {error}"),
    }
}

fn meta_entry(path: &str) -> ManifestEntry {
    let text = format!("path={path}");
    let hash = blake3::hash(text.as_bytes()).to_hex().to_string();
    ManifestEntry::active(hash, text.len() as u64, 0, "test")
}

#[tokio::test]
async fn initial_upload_and_fresh_device_download() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "hello");
    a.write("notes/b.md", "world");

    let report = a.sync(&store, 1_000).await.unwrap();
    assert_eq!(report.uploaded, 2);
    assert_eq!(report.active_entries, 2);
    assert!(report.manifest_written);

    let manifest = fetch_manifest(&store).await.unwrap();
    assert_eq!(manifest.active_count(), 2);
    assert_eq!(manifest.schema_version, 1);
    for entry in manifest.entries.values() {
        let blob = object_path(PREFIX, &entry.hash);
        assert!(store.head(&blob).await.is_ok());
    }

    // Nothing to do on a second run.
    let report = a.sync(&store, 1_001).await.unwrap();
    assert_eq!(report.uploaded, 0);
    assert_eq!(report.downloaded, 0);
    assert_eq!(report.active_entries, 2);
    assert!(!report.manifest_written);
    assert_eq!(
        load_sync_state(&a.state).unwrap().manifest_fingerprint,
        None
    );

    // Fresh device joins and downloads everything.
    let b = Device::new(DEVICE_B);
    let report = b.sync(&store, 1_002).await.unwrap();
    assert_eq!(report.downloaded, 2);
    assert_eq!(b.read("a.md"), "hello");
    assert_eq!(b.read("notes/b.md"), "world");
    assert!(!report.manifest_written);
    // Device id is recorded per entry when a device writes.
    assert_eq!(
        fetch_manifest(&store).await.unwrap().entries["a.md"].device_id,
        DEVICE_A
    );
}

#[tokio::test]
async fn binary_assets_round_trip_and_restore_without_utf8() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let asset: &[u8] = b"\x89PNG\r\n\x1a\n\xff\x00plain binary asset contents";
    a.write("_assets/pasted-image.png", asset);
    a.write("notes/note.md", "![pasted](../_assets/pasted-image.png)");

    let report = a.sync(&store, 1_100).await.unwrap();
    assert_eq!(report.uploaded, 2);
    assert_eq!(report.active_entries, 2);

    let b = Device::new(DEVICE_B);
    let report = b.sync(&store, 1_101).await.unwrap();
    assert_eq!(report.downloaded, 2);
    assert_eq!(b.read_bytes("_assets/pasted-image.png"), asset.to_vec());
    assert_eq!(
        b.read("notes/note.md"),
        "![pasted](../_assets/pasted-image.png)"
    );

    let restored = Device::new(DEVICE_C);
    let report = restored.restore(&store, 1_102).await.unwrap();
    assert_eq!(report.downloaded, 2);
    assert_eq!(
        restored.read_bytes("_assets/pasted-image.png"),
        asset.to_vec()
    );
    assert_eq!(
        load_sync_state(&restored.state).unwrap().base,
        fetch_manifest(&store).await.unwrap().active_entries()
    );
}

#[tokio::test]
async fn binary_asset_conflicts_keep_extensions_and_deletions_propagate() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("keep.md", "keep");
    a.write("_assets/conflict.png", b"base\x00\xff");
    a.sync(&store, 1_200).await.unwrap();
    b.sync(&store, 1_201).await.unwrap();

    a.write("_assets/conflict.png", b"remote\x00\xff");
    a.sync(&store, 1_202).await.unwrap();
    b.write("_assets/conflict.png", b"local\x00\xfe");
    let report = b.sync(&store, 1_203).await.unwrap();
    assert_eq!(report.conflicts, 1);
    let conflict_path = report.conflict_paths.first().unwrap().clone();
    assert!(conflict_path.starts_with("_assets/conflict (conflict "));
    assert!(conflict_path.ends_with(".png"));
    assert_eq!(
        b.read_bytes("_assets/conflict.png"),
        b"remote\x00\xff".to_vec()
    );
    assert_eq!(b.read_bytes(&conflict_path), b"local\x00\xfe".to_vec());

    a.sync(&store, 1_204).await.unwrap();
    a.remove("_assets/conflict.png");
    let report = a.sync(&store, 1_205).await.unwrap();
    assert_eq!(report.tombstoned, 1);
    let report = b.sync(&store, 1_206).await.unwrap();
    assert_eq!(report.deleted_local, 1);
    assert!(!b.exists("_assets/conflict.png"));
    assert_eq!(b.read_bytes(&conflict_path), b"local\x00\xfe".to_vec());
    assert!(fetch_manifest(&store).await.unwrap().entries["_assets/conflict.png"].is_tombstone());
}

#[tokio::test]
async fn local_edit_propagates_and_both_edit_creates_conflict_copy() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("note.md", "base");
    a.write("keep.md", "keep");
    a.sync(&store, 2_000).await.unwrap();
    b.sync(&store, 2_001).await.unwrap();
    assert_eq!(b.read("note.md"), "base");

    // A edits and syncs.
    a.write("note.md", "from A");
    let report = a.sync(&store, 2_010).await.unwrap();
    assert_eq!(report.uploaded, 1);

    // B edits the same file offline and syncs: remote stays, local becomes conflict copy.
    b.write("note.md", "from B");
    let report = b.sync(&store, 2_020).await.unwrap();
    assert_eq!(report.conflicts, 1);
    assert_eq!(report.uploaded, 0);
    assert_eq!(report.downloaded, 1);
    assert_eq!(b.read("note.md"), "from A");

    let manifest = fetch_manifest(&store).await.unwrap();
    let conflict_paths: Vec<&String> = manifest
        .entries
        .keys()
        .filter(|path| path.contains("(conflict "))
        .collect();
    assert_eq!(conflict_paths.len(), 1);
    let conflict_path = conflict_paths[0].clone();
    assert!(conflict_path.starts_with("note (conflict "));
    assert!(conflict_path.ends_with(".md"));
    assert!(conflict_path.contains(&notas_core::config::device_short_id(DEVICE_B)));
    assert_eq!(report.conflict_paths, vec![conflict_path.clone()]);
    assert_eq!(b.read(&conflict_path), "from B");
    assert_eq!(b.read("keep.md"), "keep");
    assert_eq!(manifest.active_count(), 3);

    // A syncs and receives the conflict copy, keeping its own version at the original path.
    let report = a.sync(&store, 2_030).await.unwrap();
    assert_eq!(report.downloaded, 1);
    assert_eq!(a.read("note.md"), "from A");
    assert_eq!(a.read(&conflict_path), "from B");

    // Both devices converge.
    let report = b.sync(&store, 2_040).await.unwrap();
    assert_eq!(report.downloaded, 0);
    assert_eq!(report.conflicts, 0);
    let report = a.sync(&store, 2_041).await.unwrap();
    assert_eq!(report.downloaded, 0);
}

#[tokio::test]
async fn fresh_device_path_collision_keeps_both_versions() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("shared.md", "remote content");
    a.sync(&store, 3_000).await.unwrap();

    // A brand new device (no baseline) has its own file at the same path.
    let c = Device::new(DEVICE_C);
    c.write("shared.md", "local content");
    let report = c.sync(&store, 3_010).await.unwrap();
    assert_eq!(report.conflicts, 1);
    assert_eq!(c.read("shared.md"), "remote content");
    let manifest = fetch_manifest(&store).await.unwrap();
    let conflict_path = manifest
        .entries
        .keys()
        .find(|path| path.contains("(conflict "))
        .unwrap();
    assert_eq!(c.read(conflict_path), "local content");
    assert_eq!(manifest.active_count(), 2);
}

#[tokio::test]
async fn deletion_propagates_and_tombstones_expire() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("a.md", "alpha");
    a.write("b.md", "beta");
    a.sync(&store, 4_000).await.unwrap();
    b.sync(&store, 4_001).await.unwrap();

    a.remove("a.md");
    let report = a.sync(&store, 4_010).await.unwrap();
    assert_eq!(report.tombstoned, 1);
    let manifest = fetch_manifest(&store).await.unwrap();
    assert!(manifest.entries["a.md"].is_tombstone());
    assert_eq!(manifest.active_count(), 1);

    // B receives the deletion.
    let report = b.sync(&store, 4_020).await.unwrap();
    assert_eq!(report.deleted_local, 1);
    assert!(!b.exists("a.md"));
    assert_eq!(b.read("b.md"), "beta");

    // Re-syncing after deleting on B is idempotent.
    let report = b.sync(&store, 4_030).await.unwrap();
    assert_eq!(report.deleted_local, 0);
    assert_eq!(report.tombstoned, 0);

    // Past the TTL the tombstone is pruned from the manifest.
    let later = 4_010 + TOMBSTONE_TTL_SECS + 10;
    let report = a.sync(&store, later).await.unwrap();
    assert!(report.manifest_written);
    let manifest = fetch_manifest(&store).await.unwrap();
    assert!(!manifest.entries.contains_key("a.md"));
    assert_eq!(manifest.active_count(), 1);
}

#[tokio::test]
async fn edit_beats_delete_and_resurrects_the_note() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("doc.md", "base");
    a.sync(&store, 5_000).await.unwrap();
    b.sync(&store, 5_001).await.unwrap();

    // A deletes the only note and confirms the whole-vault deletion.
    a.remove("doc.md");
    let plan = a.plan(&store, 5_010).await;
    a.resolve(&store, &plan, DeletionResolution::Apply, 5_011)
        .await
        .unwrap();
    assert!(fetch_manifest(&store).await.unwrap().entries["doc.md"].is_tombstone());

    // B edits it offline after the deletion.
    b.write("doc.md", "edited on B");
    let report = b.sync(&store, 5_020).await.unwrap();
    assert_eq!(report.uploaded, 1);
    assert_eq!(report.downloaded, 0);
    assert_eq!(report.conflicts, 0);
    assert_eq!(report.deletions_kept, 1);
    assert_eq!(report.deletions_kept_paths, vec!["doc.md"]);
    assert_eq!(b.read("doc.md"), "edited on B");
    let manifest = fetch_manifest(&store).await.unwrap();
    assert!(!manifest.entries["doc.md"].is_tombstone());

    // A receives the resurrected edit.
    let report = a.sync(&store, 5_030).await.unwrap();
    assert_eq!(report.downloaded, 1);
    assert_eq!(a.read("doc.md"), "edited on B");
}

#[tokio::test]
async fn remote_edit_wins_over_local_delete() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("doc.md", "base");
    a.sync(&store, 6_000).await.unwrap();
    b.sync(&store, 6_001).await.unwrap();

    // B edits remotely, then A deletes locally without syncing in between.
    b.write("doc.md", "newer remote");
    b.sync(&store, 6_010).await.unwrap();
    a.remove("doc.md");
    let report = a.sync(&store, 6_020).await.unwrap();
    assert_eq!(report.downloaded, 1);
    assert_eq!(report.deletions_kept, 1);
    assert_eq!(report.deletions_kept_paths, vec!["doc.md"]);
    assert_eq!(a.read("doc.md"), "newer remote");
}

#[tokio::test]
async fn new_files_from_both_devices_merge() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("a.md", "a");
    a.sync(&store, 7_000).await.unwrap();
    b.sync(&store, 7_001).await.unwrap();

    b.write("from-b.md", "b");
    b.sync(&store, 7_010).await.unwrap();
    a.write("from-a.md", "a2");
    a.sync(&store, 7_020).await.unwrap();

    assert_eq!(a.read("from-b.md"), "b");
    assert_eq!(a.read("from-a.md"), "a2");
    b.sync(&store, 7_030).await.unwrap();
    assert_eq!(b.read("from-a.md"), "a2");
    assert_eq!(fetch_manifest(&store).await.unwrap().active_count(), 3);
}

#[tokio::test]
async fn vault_id_mismatch_and_schema_guards_abort_without_writes() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "alpha");
    a.sync(&store, 8_000).await.unwrap();

    // A device with a different existing vault id refuses to merge.
    let b = Device::new(DEVICE_B);
    b.write("b.md", "beta");
    fs::create_dir_all(b.state.parent().unwrap()).unwrap();
    let mismatched = serde_json::json!({
        "schema_version": 1,
        "vault_id": "some-other-vault",
        "last_synced_at": null,
        "base": {},
        "files": {}
    });
    fs::write(&b.state, serde_json::to_vec(&mismatched).unwrap()).unwrap();
    let error = b.sync(&store, 8_010).await.unwrap_err();
    assert!(matches!(error, SyncError::VaultIdMismatch { .. }));
    assert!(!b.exists("a.md"));
    let manifest = fetch_manifest(&store).await.unwrap();
    assert!(!manifest.entries.contains_key("b.md"));

    // A newer remote schema is rejected.
    let mut manifest = manifest;
    manifest.schema_version = 99;
    store
        .put(
            &manifest_path(PREFIX),
            PutPayload::from(serde_json::to_vec(&manifest).unwrap()),
        )
        .await
        .unwrap();
    let error = a.sync(&store, 8_020).await.unwrap_err();
    assert!(matches!(
        error,
        SyncError::UnsupportedSchema { found: 99, .. }
    ));

    // Invalid JSON is rejected.
    store
        .put(
            &manifest_path(PREFIX),
            PutPayload::from(b"{not json".to_vec()),
        )
        .await
        .unwrap();
    let error = a.sync(&store, 8_030).await.unwrap_err();
    assert!(matches!(error, SyncError::InvalidManifest(_)));
}

#[tokio::test]
async fn manifest_with_missing_blob_fails_before_local_changes() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "alpha");
    a.sync(&store, 9_000).await.unwrap();

    let mut manifest = fetch_manifest(&store).await.unwrap();
    manifest
        .entries
        .insert("ghost.md".into(), meta_entry("ghost.md"));
    store
        .put(
            &manifest_path(PREFIX),
            PutPayload::from(serde_json::to_vec(&manifest).unwrap()),
        )
        .await
        .unwrap();

    let b = Device::new(DEVICE_B);
    b.write("local.md", "local");
    let error = b.sync(&store, 9_010).await.unwrap_err();
    assert!(matches!(error, SyncError::MissingObject { .. }));
    // Local files untouched, local-only file not uploaded.
    assert_eq!(b.read("local.md"), "local");
    assert!(!b.exists("a.md"));
    assert!(
        !fetch_manifest(&store)
            .await
            .unwrap()
            .entries
            .contains_key("local.md")
    );
}

#[tokio::test]
async fn corrupt_remote_blob_is_rejected() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "alpha");
    a.sync(&store, 10_000).await.unwrap();
    let manifest = fetch_manifest(&store).await.unwrap();
    let hash = &manifest.entries["a.md"].hash;
    store
        .put(
            &object_path(PREFIX, hash),
            PutPayload::from(b"tampered".to_vec()),
        )
        .await
        .unwrap();

    let b = Device::new(DEVICE_B);
    let error = b.sync(&store, 10_010).await.unwrap_err();
    assert!(matches!(error, SyncError::CorruptObject { .. }));
    assert!(!b.exists("a.md"));
}

/// Wrapper that injects a competing manifest update on the first manifest write,
/// exercising the engine's conditional-write retry path.
#[derive(Debug)]
struct ConflictingStore {
    inner: Arc<InMemory>,
    armed: AtomicBool,
    injected: AtomicBool,
}

impl ConflictingStore {
    fn new(inner: Arc<InMemory>) -> Self {
        Self {
            inner,
            armed: AtomicBool::new(true),
            injected: AtomicBool::new(false),
        }
    }
}

impl std::fmt::Display for ConflictingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "conflicting-memory-store")
    }
}

#[async_trait]
impl ObjectStore for ConflictingStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        if location == &manifest_path(PREFIX)
            && self.armed.swap(false, Ordering::SeqCst)
            && !self.injected.swap(true, Ordering::SeqCst)
        {
            // Simulate another device committing a manifest change first.
            let other_content = b"from other device".to_vec();
            let other_hash = blake3::hash(&other_content).to_hex().to_string();
            let blob_path = object_path(PREFIX, &other_hash);
            self.inner
                .put_opts(
                    &blob_path,
                    PutPayload::from(other_content.clone()),
                    PutOptions {
                        mode: PutMode::Overwrite,
                        ..Default::default()
                    },
                )
                .await?;
            let current = self.inner.get(&manifest_path(PREFIX)).await?;
            let version = UpdateVersion {
                e_tag: current.meta.e_tag.clone(),
                version: current.meta.version.clone(),
            };
            let bytes = current.bytes().await?;
            let mut manifest: Manifest = serde_json::from_slice(&bytes).unwrap();
            manifest.entries.insert(
                "other.md".into(),
                ManifestEntry::active(other_hash, other_content.len() as u64, 1, DEVICE_B),
            );
            let serialized = serde_json::to_vec(&manifest).unwrap();
            self.inner
                .put_opts(
                    &manifest_path(PREFIX),
                    PutPayload::from(serialized),
                    PutOptions {
                        mode: PutMode::Update(version),
                        ..Default::default()
                    },
                )
                .await?;
        }
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjectPath,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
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

struct LocalRaceStore {
    inner: Arc<InMemory>,
    armed: AtomicBool,
    mutate: Box<dyn Fn() + Send + Sync>,
}

impl LocalRaceStore {
    fn new(inner: Arc<InMemory>, mutate: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            inner,
            armed: AtomicBool::new(true),
            mutate: Box::new(mutate),
        }
    }
}

impl std::fmt::Debug for LocalRaceStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LocalRaceStore")
    }
}

impl std::fmt::Display for LocalRaceStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("local-race-memory-store")
    }
}

#[async_trait]
impl ObjectStore for LocalRaceStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        options: PutOptions,
    ) -> object_store::Result<PutResult> {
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
        let result = self.inner.get_opts(location, options).await?;
        if location == &manifest_path(PREFIX) && self.armed.swap(false, Ordering::SeqCst) {
            (self.mutate)();
        }
        Ok(result)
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
async fn download_race_preserves_changed_local_content_through_conflict_handling() {
    let inner = Arc::new(InMemory::new());
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("note.md", "base");
    a.sync(inner.as_ref(), 10_000).await.unwrap();
    b.sync(inner.as_ref(), 10_001).await.unwrap();
    a.write("note.md", "remote edit");
    a.sync(inner.as_ref(), 10_010).await.unwrap();

    let root = b.root.clone();
    let store = LocalRaceStore::new(inner, move || {
        fs::write(root.join("note.md"), "raced local edit").unwrap();
    });
    let report = b.sync(&store, 10_020).await.unwrap();

    assert_eq!(b.read("note.md"), "remote edit");
    assert_eq!(report.conflicts, 1);
    assert_eq!(report.conflict_paths.len(), 1);
    assert_eq!(b.read(&report.conflict_paths[0]), "raced local edit");
}

#[tokio::test]
async fn delete_race_preserves_changed_local_content() {
    let inner = Arc::new(InMemory::new());
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("note.md", "base");
    a.write("keep.md", "keep");
    a.sync(inner.as_ref(), 10_100).await.unwrap();
    b.sync(inner.as_ref(), 10_101).await.unwrap();
    a.remove("note.md");
    a.sync(inner.as_ref(), 10_110).await.unwrap();

    let root = b.root.clone();
    let store = LocalRaceStore::new(inner, move || {
        fs::write(root.join("note.md"), "raced local edit").unwrap();
    });
    let report = b.sync(&store, 10_120).await.unwrap();

    assert_eq!(b.read("note.md"), "raced local edit");
    assert_eq!(report.deleted_local, 0);
    assert_eq!(report.deletions_kept_paths, vec!["note.md"]);
}

#[tokio::test]
async fn conflict_destination_race_never_overwrites_the_new_file() {
    let inner = Arc::new(InMemory::new());
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("note.md", "base");
    a.sync(inner.as_ref(), 10_200).await.unwrap();
    b.sync(inner.as_ref(), 10_201).await.unwrap();
    a.write("note.md", "remote edit");
    a.sync(inner.as_ref(), 10_210).await.unwrap();
    b.write("note.md", "local edit");

    let now = 10_220;
    let occupied = conflict_copy_rel_path(
        "note.md",
        DEVICE_B,
        now,
        &BTreeSet::from(["note.md".to_string()]),
    );
    let root = b.root.clone();
    let raced_path = occupied.clone();
    let store = LocalRaceStore::new(inner, move || {
        fs::write(root.join(&raced_path), "independent raced file").unwrap();
    });
    let report = b.sync(&store, now).await.unwrap();

    assert_eq!(b.read("note.md"), "remote edit");
    assert_eq!(b.read(&occupied), "independent raced file");
    assert_eq!(report.conflict_paths.len(), 1);
    assert_ne!(report.conflict_paths[0], occupied);
    assert_eq!(b.read(&report.conflict_paths[0]), "local edit");
}

#[tokio::test]
async fn confirmed_plan_local_delete_race_aborts_before_any_mutation() {
    let inner = Arc::new(InMemory::new());
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, path);
    }
    a.sync(inner.as_ref(), 10_300).await.unwrap();
    b.sync(inner.as_ref(), 10_301).await.unwrap();
    a.remove("a.md");
    a.remove("b.md");
    let remote_plan = a.plan(inner.as_ref(), 10_310).await;
    a.resolve(
        inner.as_ref(),
        &remote_plan,
        DeletionResolution::Apply,
        10_311,
    )
    .await
    .unwrap();
    let plan = b.plan(inner.as_ref(), 10_320).await;
    let manifest_before = fetch_manifest(inner.as_ref()).await.unwrap();
    let state_before = fs::read(&b.state).unwrap();

    let root = b.root.clone();
    let store = LocalRaceStore::new(inner.clone(), move || {
        fs::write(root.join("a.md"), "raced local edit").unwrap();
    });
    let error = b
        .resolve(&store, &plan, DeletionResolution::Apply, 10_321)
        .await
        .unwrap_err();

    assert!(matches!(error, SyncError::PlanChanged));
    assert_eq!(b.read("a.md"), "raced local edit");
    assert_eq!(b.read("b.md"), "b.md");
    assert_eq!(
        fetch_manifest(inner.as_ref()).await.unwrap(),
        manifest_before
    );
    assert_eq!(fs::read(&b.state).unwrap(), state_before);
}

#[tokio::test]
async fn manifest_cas_conflict_retries_and_merges_concurrent_change() {
    let inner = Arc::new(InMemory::new());
    let a = Device::new(DEVICE_A);
    a.write("a.md", "v1");
    a.sync(inner.as_ref(), 11_000).await.unwrap();

    // Local change that will trigger a manifest write.
    a.write("a.md", "v2");

    let conflicting = ConflictingStore::new(inner.clone());
    let report = a.sync(&conflicting, 11_010).await.unwrap();
    assert!(conflicting.injected.load(Ordering::SeqCst));
    assert!(report.manifest_written);
    assert!(
        report.downloaded >= 1,
        "concurrent file should be downloaded on retry"
    );

    // Both the local update and the concurrent remote file are present everywhere.
    assert_eq!(a.read("a.md"), "v2");
    assert_eq!(a.read("other.md"), "from other device");
    let manifest = fetch_manifest(inner.as_ref()).await.unwrap();
    assert_eq!(manifest.active_count(), 2);
    assert_eq!(manifest.entries["a.md"].device_id, DEVICE_A);
    assert_eq!(manifest.entries["other.md"].device_id, DEVICE_B);
    // The original content for a.md and the other device's blob exist.
    for entry in manifest.entries.values() {
        assert!(inner.head(&object_path(PREFIX, &entry.hash)).await.is_ok());
    }
}

#[tokio::test]
async fn missing_manifest_bootstrap_never_deletes_local_files() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "alpha");
    a.sync(&store, 12_000).await.unwrap();
    // Wipe the whole remote prefix (manifest and blobs).
    for path in ["manifest.json", "objects"] {
        let _ = store
            .delete(&ObjectPath::from(format!("{PREFIX}/{path}")))
            .await;
    }
    let result = a.sync(&store, 12_010).await.unwrap();
    assert_eq!(a.read("a.md"), "alpha");
    assert_eq!(result.active_entries, 1);
    let manifest = fetch_manifest(&store).await.unwrap();
    assert_eq!(
        manifest.entries["a.md"].hash,
        blake3::hash(b"alpha").to_hex().to_string()
    );
}

#[tokio::test]
async fn one_file_ordinary_delete_completes_without_confirmation() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    a.write("a.md", "alpha");
    a.write("keep.md", "keep");
    a.sync(&store, 13_000).await.unwrap();
    b.sync(&store, 13_001).await.unwrap();

    a.remove("a.md");
    let report = a.sync(&store, 13_010).await.unwrap();
    assert_eq!(report.tombstoned_paths, vec!["a.md"]);
    assert_eq!(report.active_entries, 1);

    let report = b.sync(&store, 13_020).await.unwrap();
    assert_eq!(report.deleted_local_paths, vec!["a.md"]);
    assert!(!b.exists("a.md"));
    assert_eq!(b.read("keep.md"), "keep");
}

#[tokio::test]
async fn two_local_deletions_require_directional_confirmation() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, path);
    }
    a.sync(&store, 14_000).await.unwrap();
    a.remove("a.md");
    a.remove("b.md");

    let plan = a.plan(&store, 14_010).await;
    assert_eq!(
        plan.deletions,
        vec![
            PlannedDeletion {
                path: "a.md".into(),
                direction: DeletionDirection::Remote,
            },
            PlannedDeletion {
                path: "b.md".into(),
                direction: DeletionDirection::Remote,
            },
        ]
    );
    assert_eq!(plan.report.tombstoned_paths, vec!["a.md", "b.md"]);
    assert_eq!(plan.report.active_entries, 1);
    assert!(a.exists("keep.md"));
}

#[tokio::test]
async fn two_remote_deletions_require_directional_confirmation() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, path);
    }
    a.sync(&store, 15_000).await.unwrap();
    b.sync(&store, 15_001).await.unwrap();
    a.remove("a.md");
    a.remove("b.md");
    let remote_plan = a.plan(&store, 15_010).await;
    a.resolve(&store, &remote_plan, DeletionResolution::Apply, 15_011)
        .await
        .unwrap();

    let plan = b.plan(&store, 15_020).await;
    assert_eq!(
        plan.deletions,
        vec![
            PlannedDeletion {
                path: "a.md".into(),
                direction: DeletionDirection::Local,
            },
            PlannedDeletion {
                path: "b.md".into(),
                direction: DeletionDirection::Local,
            },
        ]
    );
    assert_eq!(plan.report.deleted_local_paths, vec!["a.md", "b.md"]);
    assert_eq!(b.read("a.md"), "a.md");
    assert_eq!(b.read("b.md"), "b.md");
}

#[tokio::test]
async fn deleting_only_vault_file_requires_confirmation() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("only.md", "only");
    a.sync(&store, 16_000).await.unwrap();
    a.remove("only.md");

    let plan = a.plan(&store, 16_010).await;
    assert_eq!(plan.deletions.len(), 1);
    assert_eq!(plan.deletions[0].direction, DeletionDirection::Remote);
    assert_eq!(plan.report.active_entries, 0);
    assert_eq!(plan.report.tombstoned_paths, vec!["only.md"]);
    assert!(!fetch_manifest(&store).await.unwrap().entries["only.md"].is_tombstone());
}

#[tokio::test]
async fn confirmation_blocks_every_write_and_apply_executes_the_exact_plan() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, path);
    }
    a.sync(&store, 17_000).await.unwrap();
    b.sync(&store, 17_001).await.unwrap();
    b.write("remote.md", "remote");
    b.sync(&store, 17_002).await.unwrap();

    a.remove("a.md");
    a.remove("b.md");
    a.write("local.md", "local");
    let manifest_before = fetch_manifest(&store).await.unwrap();
    let state_before = fs::read(&a.state).unwrap();
    let local_hash = blake3::hash(b"local").to_hex().to_string();
    let plan = a.plan(&store, 17_010).await;

    assert_eq!(plan.report.uploaded_paths, vec!["local.md"]);
    assert_eq!(plan.report.downloaded_paths, vec!["remote.md"]);
    assert_eq!(plan.report.tombstoned_paths, vec!["a.md", "b.md"]);
    assert!(!a.exists("a.md"));
    assert!(!a.exists("b.md"));
    assert!(!a.exists("remote.md"));
    assert_eq!(fs::read(&a.state).unwrap(), state_before);
    assert_eq!(fetch_manifest(&store).await.unwrap(), manifest_before);
    assert!(matches!(
        store.head(&object_path(PREFIX, &local_hash)).await,
        Err(object_store::Error::NotFound { .. })
    ));

    // Resolution uses the plan timestamp even when the caller's clock has advanced.
    let report = a
        .resolve(&store, &plan, DeletionResolution::Apply, 17_099)
        .await
        .unwrap();
    assert_eq!(report.uploaded_paths, vec!["local.md"]);
    assert_eq!(report.downloaded_paths, vec!["remote.md"]);
    assert_eq!(report.tombstoned_paths, vec!["a.md", "b.md"]);
    assert!(!a.exists("a.md"));
    assert!(!a.exists("b.md"));
    assert_eq!(a.read("remote.md"), "remote");
    assert_eq!(a.read("local.md"), "local");
    let manifest = fetch_manifest(&store).await.unwrap();
    assert!(manifest.entries["a.md"].is_tombstone());
    assert!(manifest.entries["b.md"].is_tombstone());
    let state = load_sync_state(&a.state).unwrap();
    assert_eq!(state.last_synced_at, Some(17_010));
    assert_eq!(state.base, manifest.active_entries());
}

#[tokio::test]
async fn preserve_reverses_local_absences_into_downloads() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, format!("contents of {path}"));
    }
    a.sync(&store, 18_000).await.unwrap();
    a.remove("a.md");
    a.remove("b.md");
    let plan = a.plan(&store, 18_010).await;

    let report = a
        .resolve(&store, &plan, DeletionResolution::Preserve, 18_020)
        .await
        .unwrap();
    assert_eq!(report.downloaded_paths, vec!["a.md", "b.md"]);
    assert_eq!(report.deletions_kept_paths, vec!["a.md", "b.md"]);
    assert_eq!(report.tombstoned, 0);
    assert!(!report.manifest_written);
    assert_eq!(a.read("a.md"), "contents of a.md");
    assert_eq!(a.read("b.md"), "contents of b.md");
    assert_eq!(fetch_manifest(&store).await.unwrap().active_count(), 3);
}

#[tokio::test]
async fn preserve_resurrects_remote_tombstones_from_local_files() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, format!("contents of {path}"));
    }
    a.sync(&store, 19_000).await.unwrap();
    b.sync(&store, 19_001).await.unwrap();
    a.remove("a.md");
    a.remove("b.md");
    let remote_plan = a.plan(&store, 19_010).await;
    a.resolve(&store, &remote_plan, DeletionResolution::Apply, 19_011)
        .await
        .unwrap();
    let plan = b.plan(&store, 19_020).await;

    let report = b
        .resolve(&store, &plan, DeletionResolution::Preserve, 19_030)
        .await
        .unwrap();
    assert_eq!(report.uploaded_paths, vec!["a.md", "b.md"]);
    assert_eq!(report.deletions_kept_paths, vec!["a.md", "b.md"]);
    assert_eq!(report.deleted_local, 0);
    assert!(report.manifest_written);
    assert_eq!(b.read("a.md"), "contents of a.md");
    assert_eq!(b.read("b.md"), "contents of b.md");
    let manifest = fetch_manifest(&store).await.unwrap();
    assert_eq!(manifest.active_count(), 3);
    assert!(!manifest.entries["a.md"].is_tombstone());
    assert!(!manifest.entries["b.md"].is_tombstone());
}

#[tokio::test]
async fn preserve_reverses_mixed_deletion_directions() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    for path in ["keep.md", "local.md", "remote.md"] {
        a.write(path, format!("contents of {path}"));
    }
    a.sync(&store, 20_000).await.unwrap();
    b.sync(&store, 20_001).await.unwrap();
    b.remove("remote.md");
    b.sync(&store, 20_010).await.unwrap();
    a.remove("local.md");
    let plan = a.plan(&store, 20_020).await;
    assert_eq!(
        plan.deletions,
        vec![
            PlannedDeletion {
                path: "local.md".into(),
                direction: DeletionDirection::Remote,
            },
            PlannedDeletion {
                path: "remote.md".into(),
                direction: DeletionDirection::Local,
            },
        ]
    );

    let report = a
        .resolve(&store, &plan, DeletionResolution::Preserve, 20_030)
        .await
        .unwrap();
    assert_eq!(report.downloaded_paths, vec!["local.md"]);
    assert_eq!(report.uploaded_paths, vec!["remote.md"]);
    assert_eq!(report.deletions_kept_paths, vec!["local.md", "remote.md"]);
    assert_eq!(a.read("local.md"), "contents of local.md");
    assert_eq!(a.read("remote.md"), "contents of remote.md");
    assert_eq!(fetch_manifest(&store).await.unwrap().active_count(), 3);
}

#[tokio::test]
async fn local_content_change_invalidates_plan_without_writes() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, path);
    }
    a.sync(&store, 21_000).await.unwrap();
    a.remove("a.md");
    a.remove("b.md");
    let plan = a.plan(&store, 21_010).await;
    a.write("a.md", "changed after planning");
    let manifest_before = fetch_manifest(&store).await.unwrap();
    let state_before = fs::read(&a.state).unwrap();

    let error = a
        .resolve(&store, &plan, DeletionResolution::Apply, 21_020)
        .await
        .unwrap_err();
    assert!(matches!(error, SyncError::PlanChanged));
    assert_eq!(a.read("a.md"), "changed after planning");
    assert!(!a.exists("b.md"));
    assert_eq!(fetch_manifest(&store).await.unwrap(), manifest_before);
    assert_eq!(fs::read(&a.state).unwrap(), state_before);
}

#[tokio::test]
async fn remote_version_change_invalidates_plan_without_writes() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    let b = Device::new(DEVICE_B);
    for path in ["a.md", "b.md", "keep.md"] {
        a.write(path, path);
    }
    a.sync(&store, 22_000).await.unwrap();
    b.sync(&store, 22_001).await.unwrap();
    a.remove("a.md");
    a.remove("b.md");
    let plan = a.plan(&store, 22_010).await;
    b.write("new.md", "new remote");
    b.sync(&store, 22_020).await.unwrap();
    let manifest_before = fetch_manifest(&store).await.unwrap();
    let state_before = fs::read(&a.state).unwrap();

    let error = a
        .resolve(&store, &plan, DeletionResolution::Apply, 22_030)
        .await
        .unwrap_err();
    assert!(matches!(error, SyncError::PlanChanged));
    assert!(!a.exists("a.md"));
    assert!(!a.exists("b.md"));
    assert!(!a.exists("new.md"));
    assert_eq!(fetch_manifest(&store).await.unwrap(), manifest_before);
    assert!(!manifest_before.entries["a.md"].is_tombstone());
    assert!(!manifest_before.entries["b.md"].is_tombstone());
    assert_eq!(fs::read(&a.state).unwrap(), state_before);
}

#[tokio::test]
async fn recreated_empty_root_with_surviving_baseline_cannot_bootstrap() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "alpha");
    a.write("b.md", "beta");
    a.sync(&store, 23_000).await.unwrap();
    let state_before = fs::read(&a.state).unwrap();
    fs::remove_dir_all(&a.root).unwrap();
    fs::create_dir(&a.root).unwrap();

    let plan = a.plan(&store, 23_005).await;
    assert_eq!(plan.deletions.len(), 2);
    assert!(!plan.report.initialized_empty);
    assert_eq!(plan.report.active_entries, 0);
    assert_eq!(fs::read(&a.state).unwrap(), state_before);
    assert_eq!(fetch_manifest(&store).await.unwrap().active_count(), 2);

    store.delete(&manifest_path(PREFIX)).await.unwrap();
    let error = a.sync(&store, 23_010).await.unwrap_err();
    assert!(matches!(error, SyncError::UnsafeEmptyBootstrap));
    assert_eq!(fs::read_dir(&a.root).unwrap().count(), 0);
    assert_eq!(fs::read(&a.state).unwrap(), state_before);
    assert!(fetch_manifest(&store).await.is_none());
}

#[tokio::test]
async fn normal_sync_rejects_a_missing_vault_root() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "alpha");
    a.sync(&store, 24_000).await.unwrap();
    let manifest_before = fetch_manifest(&store).await.unwrap();
    let state_before = fs::read(&a.state).unwrap();
    fs::remove_dir_all(&a.root).unwrap();

    let error = a.sync(&store, 24_010).await.unwrap_err();
    assert!(matches!(error, SyncError::Vault(_)));
    assert!(!a.root.exists());
    assert_eq!(fetch_manifest(&store).await.unwrap(), manifest_before);
    assert_eq!(fs::read(&a.state).unwrap(), state_before);
}

#[tokio::test]
async fn only_fresh_empty_state_initializes_an_empty_remote_vault() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);

    let report = a.sync(&store, 25_000).await.unwrap();
    assert!(report.initialized_empty);
    assert!(report.manifest_written);
    assert_eq!(report.active_entries, 0);
    assert_eq!(fetch_manifest(&store).await.unwrap().active_count(), 0);
    assert_eq!(load_sync_state(&a.state).unwrap().base.len(), 0);

    // Once initialized, this is no longer fresh state and cannot recreate a deleted manifest.
    let state_before = fs::read(&a.state).unwrap();
    store.delete(&manifest_path(PREFIX)).await.unwrap();
    let error = a.sync(&store, 25_010).await.unwrap_err();
    assert!(matches!(error, SyncError::UnsafeEmptyBootstrap));
    assert_eq!(fs::read(&a.state).unwrap(), state_before);
    assert!(fetch_manifest(&store).await.is_none());
}

#[tokio::test]
async fn restore_downloads_active_files_and_replaces_old_baseline() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "alpha");
    a.write("nested/b.md", "beta");
    a.sync(&store, 26_000).await.unwrap();
    let manifest_before = fetch_manifest(&store).await.unwrap();
    let b = Device::new(DEVICE_B);
    fs::remove_dir(&b.root).unwrap();
    fs::create_dir_all(b.state.parent().unwrap()).unwrap();
    fs::write(&b.state, b"old baseline is deliberately ignored").unwrap();

    let report = b.restore(&store, 26_010).await.unwrap();
    assert_eq!(report.downloaded, 2);
    assert_eq!(report.downloaded_paths, vec!["a.md", "nested/b.md"]);
    assert_eq!(report.active_entries, 2);
    assert!(!report.manifest_written);
    assert_eq!(b.read("a.md"), "alpha");
    assert_eq!(b.read("nested/b.md"), "beta");
    let state = load_sync_state(&b.state).unwrap();
    assert_eq!(state.base, manifest_before.active_entries());
    assert_eq!(state.vault_id, Some(manifest_before.vault_id.clone()));
    assert_eq!(state.last_synced_at, Some(26_010));
    assert_eq!(fetch_manifest(&store).await.unwrap(), manifest_before);
}

#[tokio::test]
async fn restore_missing_manifest_leaves_target_and_baseline_untouched() {
    let store = InMemory::new();
    let b = Device::new(DEVICE_B);
    fs::create_dir_all(b.state.parent().unwrap()).unwrap();
    fs::write(&b.state, b"previous baseline").unwrap();

    let error = b.restore(&store, 27_000).await.unwrap_err();
    assert!(matches!(error, SyncError::RestoreUnavailable(_)));
    assert_eq!(fs::read_dir(&b.root).unwrap().count(), 0);
    assert_eq!(fs::read(&b.state).unwrap(), b"previous baseline");
}

#[tokio::test]
async fn restore_empty_manifest_leaves_target_and_baseline_untouched() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.sync(&store, 28_000).await.unwrap();
    let manifest_before = fetch_manifest(&store).await.unwrap();
    let b = Device::new(DEVICE_B);
    fs::create_dir_all(b.state.parent().unwrap()).unwrap();
    fs::write(&b.state, b"previous baseline").unwrap();

    let error = b.restore(&store, 28_010).await.unwrap_err();
    assert!(matches!(error, SyncError::RestoreUnavailable(_)));
    assert_eq!(fs::read_dir(&b.root).unwrap().count(), 0);
    assert_eq!(fs::read(&b.state).unwrap(), b"previous baseline");
    assert_eq!(fetch_manifest(&store).await.unwrap(), manifest_before);
}

#[tokio::test]
async fn restore_rejects_nonempty_target_without_modifying_it() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("remote.md", "remote");
    a.sync(&store, 29_000).await.unwrap();
    let b = Device::new(DEVICE_B);
    b.write("local.md", "local");
    fs::create_dir_all(b.state.parent().unwrap()).unwrap();
    fs::write(&b.state, b"previous baseline").unwrap();

    let error = b.restore(&store, 29_010).await.unwrap_err();
    assert!(matches!(error, SyncError::RestoreTargetNotEmpty(_)));
    assert_eq!(b.read("local.md"), "local");
    assert!(!b.exists("remote.md"));
    assert_eq!(fs::read(&b.state).unwrap(), b"previous baseline");
}

#[tokio::test]
async fn restore_download_failure_leaves_empty_target_and_old_baseline_untouched() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("a.md", "available");
    a.write("z.md", "missing");
    a.sync(&store, 30_000).await.unwrap();
    let manifest_before = fetch_manifest(&store).await.unwrap();
    store
        .delete(&object_path(PREFIX, &manifest_before.entries["z.md"].hash))
        .await
        .unwrap();
    let b = Device::new(DEVICE_B);
    fs::create_dir_all(b.state.parent().unwrap()).unwrap();
    fs::write(&b.state, b"previous baseline").unwrap();

    let error = b.restore(&store, 30_010).await.unwrap_err();
    assert!(matches!(error, SyncError::MissingObject { .. }));
    assert_eq!(fs::read_dir(&b.root).unwrap().count(), 0);
    assert_eq!(fs::read(&b.state).unwrap(), b"previous baseline");
    assert_eq!(fetch_manifest(&store).await.unwrap(), manifest_before);
}

#[tokio::test]
async fn restore_accepts_an_existing_truly_empty_root() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("remote.md", "remote");
    a.sync(&store, 31_000).await.unwrap();
    let b = Device::new(DEVICE_B);

    let report = b.restore(&store, 31_010).await.unwrap();
    assert_eq!(report.downloaded_paths, vec!["remote.md"]);
    assert_eq!(b.read("remote.md"), "remote");
    assert_eq!(
        load_sync_state(&b.state).unwrap().base,
        fetch_manifest(&store).await.unwrap().active_entries()
    );
}

#[tokio::test]
async fn restore_hash_failure_leaves_target_and_baseline_untouched() {
    let store = InMemory::new();
    let a = Device::new(DEVICE_A);
    a.write("remote.md", "expected");
    a.sync(&store, 32_000).await.unwrap();
    let manifest = fetch_manifest(&store).await.unwrap();
    store
        .put(
            &object_path(PREFIX, &manifest.entries["remote.md"].hash),
            PutPayload::from(b"tampered".to_vec()),
        )
        .await
        .unwrap();
    let b = Device::new(DEVICE_B);
    fs::create_dir_all(b.state.parent().unwrap()).unwrap();
    fs::write(&b.state, b"previous baseline").unwrap();

    let error = b.restore(&store, 32_010).await.unwrap_err();
    assert!(matches!(error, SyncError::CorruptObject { .. }));
    assert_eq!(fs::read_dir(&b.root).unwrap().count(), 0);
    assert_eq!(fs::read(&b.state).unwrap(), b"previous baseline");
}
