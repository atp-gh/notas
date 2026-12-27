//! Opt-in integration test for S3-compatible encrypted sync with binary assets.
//!
//! Requires an isolated, non-production bucket and these environment variables:
//! `NOTAS_TEST_S3_ENDPOINT`, `NOTAS_TEST_S3_BUCKET`, `NOTAS_TEST_S3_ACCESS_KEY_ID`, and
//! `NOTAS_TEST_S3_SECRET_ACCESS_KEY` (optionally `NOTAS_TEST_S3_REGION` and
//! `NOTAS_TEST_S3_PATH_STYLE`). Every run uses a unique prefix under the configured bucket.
//!
//! Run with:
//! `cargo test -p notas-core --test sync_s3_e2ee_live -- --ignored --nocapture --test-threads=1`

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use futures::TryStreamExt;
use notas_core::config::S3Config;
use notas_core::sync::{
    CryptoContext, DeletionResolution, Manifest, ManifestHeader, PairingPoll, SecurityRefresh,
    SyncError, SyncOptions, SyncOutcome, SyncReport, VaultSecrets, approve_pairing, begin_pairing,
    build_s3_store, check_connection, create_pairing_response, generate_recovery_phrase,
    load_pairing_request, manifest_path, object_path, open_manifest, parse_recovery_phrase,
    publish_initial_keyset, refresh_security, resolve_sync, restore_vault, rotate_keyset, run_sync,
};
use object_store::path::Path as ObjectPath;
use object_store::{
    ObjectMeta, ObjectStore, ObjectStoreExt as _, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use tempfile::TempDir;

const DEVICE_A: &str = "0198c000-0000-7000-8000-0000000000aa";
const DEVICE_B: &str = "0198c000-0000-7000-8000-0000000000bb";
const DEVICE_C: &str = "0198c000-0000-7000-8000-0000000000cc";
const UNICODE_ASSET: &str = "_assets/截图 2026.png";

struct Device {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
    device_id: String,
}

impl Device {
    fn new(device_id: &str) -> Self {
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

    fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
        let target = self.root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(target, bytes).unwrap();
    }

    fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.root.join(path)).unwrap()
    }

    fn options<'a>(
        &'a self,
        now: i64,
        security: &'a VaultSecrets,
        prefix: &'a str,
    ) -> SyncOptions<'a> {
        SyncOptions::new(&self.root, &self.state, prefix, &self.device_id, now)
            .with_security(security)
    }

    async fn sync(
        &self,
        store: &dyn ObjectStore,
        now: i64,
        security: &VaultSecrets,
        prefix: &str,
        bootstrap: bool,
    ) -> Result<SyncReport, SyncError> {
        let mut options = self.options(now, security, prefix);
        if bootstrap {
            options = options.with_encrypted_bootstrap();
        }
        match run_sync(store, &options).await? {
            SyncOutcome::Completed(report) => Ok(report),
            SyncOutcome::ConfirmationRequired(plan) => {
                panic!("unexpected deletion confirmation: {plan:?}")
            }
        }
    }
}

fn required_env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("missing required environment variable {name}"))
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

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

async fn list_all(store: &dyn ObjectStore, prefix: &str) -> Vec<ObjectMeta> {
    let root = ObjectPath::from(prefix);
    store
        .list(Some(&root))
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
}

async fn cleanup_prefix(store: &dyn ObjectStore, prefix: &str) {
    let objects = list_all(store, prefix).await;
    for object in objects {
        let _ = store.delete(&object.location).await;
    }
}

async fn raw_manifest(store: &dyn ObjectStore, prefix: &str) -> Vec<u8> {
    store
        .get(&manifest_path(prefix))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec()
}

fn logical_manifest(bytes: &[u8], security: &VaultSecrets) -> Manifest {
    let plaintext = open_manifest(bytes, security.vault_key(), security.context()).unwrap();
    serde_json::from_slice(&plaintext).unwrap()
}

async fn pair_device(
    store: &dyn ObjectStore,
    prefix: &str,
    vault_id: &str,
    approver: &mut VaultSecrets,
    device_id: &str,
    now: i64,
) -> VaultSecrets {
    let mut pending = begin_pairing(store, prefix, vault_id, device_id, now)
        .await
        .unwrap();
    let request = load_pairing_request(store, prefix, pending.request().pairing_id(), now)
        .await
        .unwrap();
    let approver_challenge = create_pairing_response(store, prefix, approver, &request, now)
        .await
        .unwrap();
    let PairingPoll::Challenge(new_challenge) = pending.poll(store, prefix, now).await.unwrap()
    else {
        panic!("pairing response was not visible");
    };
    approve_pairing(
        store,
        prefix,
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
            prefix,
            &new_challenge,
            &approver_challenge.sas().to_string(),
            now,
        )
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires an isolated S3-compatible endpoint configured by NOTAS_TEST_S3_* variables"]
async fn live_s3_encrypted_assets_end_to_end() {
    let endpoint = required_env("NOTAS_TEST_S3_ENDPOINT");
    let bucket = required_env("NOTAS_TEST_S3_BUCKET");
    let access_key_id = required_env("NOTAS_TEST_S3_ACCESS_KEY_ID");
    let secret_access_key = required_env("NOTAS_TEST_S3_SECRET_ACCESS_KEY");
    let region = std::env::var("NOTAS_TEST_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    let path_style = std::env::var("NOTAS_TEST_S3_PATH_STYLE")
        .map(|value| value != "false")
        .unwrap_or(true);
    let prefix = format!("notas-e2ee-live-{}", uuid::Uuid::now_v7());
    let config = S3Config {
        endpoint: endpoint.clone(),
        region,
        bucket,
        prefix: prefix.clone(),
        access_key_id,
        secret_access_key,
        path_style,
        allow_http: endpoint.starts_with("http://"),
        encryption_required: true,
    };
    let store = build_s3_store(&config).unwrap();
    check_connection(store.as_ref(), &prefix).await.unwrap();
    println!("using isolated S3 test prefix {prefix}");

    let vault_id = uuid::Uuid::now_v7().to_string();
    let a = Device::new(DEVICE_A);
    let mut secrets_a =
        VaultSecrets::generate(CryptoContext::new(&vault_id, "keyset-live-1", 1), DEVICE_A)
            .unwrap();
    let recovery_phrase = generate_recovery_phrase().unwrap();
    let recovery_key = parse_recovery_phrase(recovery_phrase.as_str()).unwrap();
    publish_initial_keyset(store.as_ref(), &prefix, &secrets_a, &recovery_key)
        .await
        .unwrap();

    let note = "![photo](../_assets/photo one.png)\n![unicode](../_assets/截图 2026.png)\n";
    let photo = binary_asset(4096, 101);
    let unicode_asset = binary_asset(777, 102);
    let large = binary_asset(3 * 1024 * 1024 + 19, 103);
    let shared = binary_asset(1024, 104);
    let nested = binary_asset(2048, 105);
    let mut expected = BTreeMap::new();
    expected.insert("notes/note.md".to_string(), note.as_bytes().to_vec());
    expected.insert("_assets/photo one.png".to_string(), photo.clone());
    expected.insert(UNICODE_ASSET.to_string(), unicode_asset);
    expected.insert("_assets/large.bin".to_string(), large);
    expected.insert("_assets/empty.dat".to_string(), Vec::new());
    expected.insert("_assets/copy-a.bin".to_string(), shared.clone());
    expected.insert("_assets/copy-b.bin".to_string(), shared);
    expected.insert("_assets/nested/scan.jpg".to_string(), nested);
    for (path, bytes) in &expected {
        a.write(path, bytes);
    }

    let report = a
        .sync(store.as_ref(), 1_800_000_000, &secrets_a, &prefix, true)
        .await
        .unwrap();
    assert_eq!(report.uploaded, expected.len());
    assert_eq!(report.active_entries, expected.len());
    let first_manifest_bytes = raw_manifest(store.as_ref(), &prefix).await;
    let first_manifest_version = {
        let result = store.get(&manifest_path(&prefix)).await.unwrap();
        UpdateVersion {
            e_tag: result.meta.e_tag.clone(),
            version: result.meta.version.clone(),
        }
    };
    let first_manifest_bytes_for_check = first_manifest_bytes.clone();

    let noop = a
        .sync(store.as_ref(), 1_800_000_001, &secrets_a, &prefix, false)
        .await
        .unwrap();
    assert_eq!(noop.uploaded, 0);
    assert_eq!(noop.downloaded, 0);
    assert!(!noop.manifest_written);
    assert_eq!(
        raw_manifest(store.as_ref(), &prefix).await,
        first_manifest_bytes
    );

    let header = ManifestHeader::peek(&first_manifest_bytes).unwrap();
    assert_eq!(header.context().vault_id, vault_id);
    assert_eq!(header.context().key_generation, 1);
    for (path, bytes) in &expected {
        assert!(!contains_bytes(&first_manifest_bytes, path.as_bytes()));
        assert!(
            !contains_bytes(
                &first_manifest_bytes,
                path.rsplit('/').next().unwrap().as_bytes()
            ),
            "manifest leaked file name from {path}"
        );
        if bytes.len() > 10 {
            assert!(!contains_bytes(&first_manifest_bytes, bytes));
        }
    }
    let logical = logical_manifest(&first_manifest_bytes, &secrets_a);
    assert_eq!(logical.entries.len(), expected.len());
    let listed = list_all(store.as_ref(), &prefix).await;
    let keys: Vec<String> = listed
        .iter()
        .map(|meta| meta.location.to_string())
        .collect();
    assert!(keys.iter().any(|key| key.ends_with("/manifest.json")));
    assert!(keys.iter().any(|key| key.contains("/keysets/")));
    for key in &keys {
        for forbidden in [
            "photo one.png",
            "截图 2026.png",
            "large.bin",
            "copy-a.bin",
            "note.md",
            "_assets/",
        ] {
            assert!(
                !key.contains(forbidden),
                "remote key {key} leaked {forbidden}"
            );
        }
    }
    let mut remote_object_keys = Vec::new();
    for (path, plaintext) in &expected {
        let entry = &logical.entries[path];
        assert_eq!(entry.hash, blake3::hash(plaintext).to_hex().as_str());
        assert_eq!(entry.size, plaintext.len() as u64);
        let encryption = entry.encryption.as_ref().unwrap();
        assert_ne!(encryption.object_hash, entry.hash);
        let object_path = object_path(&prefix, &encryption.object_hash);
        remote_object_keys.push(object_path.to_string());
        let object = store
            .get(&object_path)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(
            blake3::hash(&object).to_hex().as_str(),
            encryption.object_hash
        );
        if plaintext.len() > 10 {
            assert!(!contains_bytes(&object, plaintext));
        }
    }
    let copy_a_hash = &logical.entries["_assets/copy-a.bin"]
        .encryption
        .as_ref()
        .unwrap()
        .object_hash;
    let copy_b_hash = &logical.entries["_assets/copy-b.bin"]
        .encryption
        .as_ref()
        .unwrap()
        .object_hash;
    assert_ne!(copy_a_hash, copy_b_hash);
    let object_keys: Vec<&String> = keys
        .iter()
        .filter(|key| key.contains("/objects/"))
        .collect();
    assert_eq!(object_keys.len(), expected.len());
    for key in remote_object_keys {
        assert!(keys.contains(&key), "missing remote object {key}");
    }

    assert!(
        store
            .put_opts(
                &manifest_path(&prefix),
                PutPayload::from(b"duplicate manifest must be rejected".to_vec()),
                PutOptions {
                    mode: PutMode::Create,
                    ..Default::default()
                },
            )
            .await
            .is_err(),
        "S3 backend accepted a create-only manifest overwrite"
    );

    let b = Device::new(DEVICE_B);
    let mut secrets_b = pair_device(
        store.as_ref(),
        &prefix,
        &vault_id,
        &mut secrets_a,
        DEVICE_B,
        1_800_000_100,
    )
    .await;
    assert!(
        store
            .put_opts(
                &manifest_path(&prefix),
                PutPayload::from(b"stale manifest write must be rejected".to_vec()),
                PutOptions {
                    mode: PutMode::Update(first_manifest_version),
                    ..Default::default()
                },
            )
            .await
            .is_err(),
        "S3 backend accepted a stale ETag manifest update"
    );
    assert_ne!(
        raw_manifest(store.as_ref(), &prefix).await,
        b"stale manifest write must be rejected".to_vec()
    );
    let after_pairing = raw_manifest(store.as_ref(), &prefix).await;
    assert_ne!(after_pairing, first_manifest_bytes_for_check);
    assert!(logical_manifest(&after_pairing, &secrets_a).devices.len() >= 2);

    let report = b
        .sync(store.as_ref(), 1_800_000_101, &secrets_b, &prefix, false)
        .await
        .unwrap();
    assert_eq!(report.downloaded, expected.len());
    for (path, bytes) in &expected {
        assert_eq!(&b.read(path), bytes, "path {path}");
    }

    // Both devices edit the same binary asset; B keeps the remote version at the original path
    // and uploads its own content as a conflict copy.
    let a_edit = binary_asset(5000, 201);
    a.write("_assets/photo one.png", &a_edit);
    let report = a
        .sync(store.as_ref(), 1_800_000_200, &secrets_a, &prefix, false)
        .await
        .unwrap();
    assert_eq!(report.uploaded, 1);
    let b_edit = binary_asset(6000, 202);
    b.write("_assets/photo one.png", &b_edit);
    let report = b
        .sync(store.as_ref(), 1_800_000_201, &secrets_b, &prefix, false)
        .await
        .unwrap();
    assert_eq!(report.conflicts, 1);
    let conflict_path = report.conflict_paths.first().unwrap().clone();
    assert!(conflict_path.starts_with("_assets/photo one (conflict "));
    assert!(conflict_path.ends_with(".png"));
    assert_eq!(b.read("_assets/photo one.png"), a_edit);
    assert_eq!(b.read(&conflict_path), b_edit);
    let report = a
        .sync(store.as_ref(), 1_800_000_202, &secrets_a, &prefix, false)
        .await
        .unwrap();
    assert_eq!(report.downloaded, 1);
    assert_eq!(a.read(&conflict_path), b_edit);
    expected.insert("_assets/photo one.png".into(), a_edit.clone());
    expected.insert(conflict_path.clone(), b_edit.clone());

    rotate_keyset(store.as_ref(), &prefix, &mut secrets_a, &recovery_key)
        .await
        .unwrap();
    assert!(matches!(
        b.sync(store.as_ref(), 1_800_000_203, &secrets_b, &prefix, false)
            .await,
        Err(SyncError::KeysetChanged)
    ));
    assert!(matches!(
        refresh_security(store.as_ref(), &prefix, &mut secrets_b)
            .await
            .unwrap(),
        SecurityRefresh::Refreshed {
            key_generation: 2,
            ..
        }
    ));
    let report = b
        .sync(store.as_ref(), 1_800_000_204, &secrets_b, &prefix, false)
        .await
        .unwrap();
    assert_eq!(report.uploaded, 0);
    assert_eq!(report.downloaded, 0);

    // Update an asset under the rotated keyset so the second device must decrypt new ciphertext.
    let a_rotated_edit = binary_asset(7000, 203);
    a.write("_assets/photo one.png", &a_rotated_edit);
    let report = a
        .sync(store.as_ref(), 1_800_000_205, &secrets_a, &prefix, false)
        .await
        .unwrap();
    assert_eq!(report.uploaded, 1);
    let report = b
        .sync(store.as_ref(), 1_800_000_206, &secrets_b, &prefix, false)
        .await
        .unwrap();
    assert_eq!(report.downloaded, 1);
    assert_eq!(b.read("_assets/photo one.png"), a_rotated_edit);
    expected.insert("_assets/photo one.png".into(), a_rotated_edit.clone());

    // Two asset deletions need confirmation; applying them tombstones both entries.
    for path in ["_assets/empty.dat", UNICODE_ASSET] {
        fs::remove_file(a.root.join(path)).unwrap();
        expected.remove(path);
    }
    let before_delete = raw_manifest(store.as_ref(), &prefix).await;
    let plan = match run_sync(
        store.as_ref(),
        &a.options(1_800_000_300, &secrets_a, &prefix),
    )
    .await
    .unwrap()
    {
        SyncOutcome::ConfirmationRequired(plan) => plan,
        SyncOutcome::Completed(report) => panic!("unexpected completed sync: {report:?}"),
    };
    assert_eq!(plan.deletions.len(), 2);
    assert_eq!(
        raw_manifest(store.as_ref(), &prefix).await,
        before_delete,
        "confirmation plan must not write the remote manifest"
    );
    let report = resolve_sync(
        store.as_ref(),
        &a.options(1_800_000_300, &secrets_a, &prefix),
        &plan,
        DeletionResolution::Apply,
    )
    .await
    .unwrap();
    assert_eq!(report.tombstoned, 2);
    let before_b_delete = raw_manifest(store.as_ref(), &prefix).await;
    let plan = match run_sync(
        store.as_ref(),
        &b.options(1_800_000_301, &secrets_b, &prefix),
    )
    .await
    .unwrap()
    {
        SyncOutcome::ConfirmationRequired(plan) => plan,
        SyncOutcome::Completed(report) => panic!("unexpected completed sync: {report:?}"),
    };
    assert_eq!(plan.deletions.len(), 2);
    assert_eq!(raw_manifest(store.as_ref(), &prefix).await, before_b_delete);
    let report = resolve_sync(
        store.as_ref(),
        &b.options(1_800_000_301, &secrets_b, &prefix),
        &plan,
        DeletionResolution::Apply,
    )
    .await
    .unwrap();
    assert_eq!(report.deleted_local, 2);
    assert!(!b.root.join("_assets/empty.dat").exists());
    assert!(!b.root.join(UNICODE_ASSET).exists());

    // Preserving two other local deletions restores the encrypted binaries without tombstones.
    fs::remove_file(b.root.join("_assets/large.bin")).unwrap();
    fs::remove_file(b.root.join("_assets/nested/scan.jpg")).unwrap();
    let before_preserve = raw_manifest(store.as_ref(), &prefix).await;
    let plan = match run_sync(
        store.as_ref(),
        &b.options(1_800_000_310, &secrets_b, &prefix),
    )
    .await
    .unwrap()
    {
        SyncOutcome::ConfirmationRequired(plan) => plan,
        SyncOutcome::Completed(report) => panic!("unexpected completed sync: {report:?}"),
    };
    assert_eq!(plan.deletions.len(), 2);
    assert_eq!(raw_manifest(store.as_ref(), &prefix).await, before_preserve);
    let report = resolve_sync(
        store.as_ref(),
        &b.options(1_800_000_310, &secrets_b, &prefix),
        &plan,
        DeletionResolution::Preserve,
    )
    .await
    .unwrap();
    assert_eq!(report.downloaded, 2);
    assert_eq!(report.deletions_kept, 2);
    assert_eq!(b.read("_assets/large.bin"), expected["_assets/large.bin"]);
    assert_eq!(
        b.read("_assets/nested/scan.jpg"),
        expected["_assets/nested/scan.jpg"]
    );

    // A restored device paired under the rotated keyset downloads every active asset exactly,
    // including objects originally sealed under generation 1.
    let c = Device::new(DEVICE_C);
    let secrets_c = pair_device(
        store.as_ref(),
        &prefix,
        &vault_id,
        &mut secrets_a,
        DEVICE_C,
        1_800_000_400,
    )
    .await;
    let report = restore_vault(
        store.as_ref(),
        &c.options(1_800_000_401, &secrets_c, &prefix),
    )
    .await
    .unwrap();
    let final_logical = logical_manifest(&raw_manifest(store.as_ref(), &prefix).await, &secrets_a);
    assert_eq!(report.downloaded, final_logical.active_count());
    assert_eq!(final_logical.active_count(), expected.len());
    for (path, bytes) in &expected {
        assert_eq!(&c.read(path), bytes, "restored path {path}");
    }
    assert!(!c.root.join("_assets/empty.dat").exists());
    assert!(!c.root.join(UNICODE_ASSET).exists());
    println!(
        "verified {} active files with {} ciphertext objects",
        expected.len(),
        final_logical.active_count()
    );

    cleanup_prefix(store.as_ref(), &prefix).await;
    assert!(list_all(store.as_ref(), &prefix).await.is_empty());
    println!("cleaned up isolated S3 test prefix {prefix}");
}
