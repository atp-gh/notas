//! Integration tests for encrypted-vault pairing, rotation, revocation, and recovery.

use notas_core::sync::{
    CryptoContext, DeviceKeyEnvelope, Manifest, ManifestEntry, ManifestHeader, PAIRING_EXPIRY_SECS,
    PairingPoll, PairingRequest, PairingResponse, RecoveryEnvelope, RecoveryKey, RecoveryPhrase,
    SecurityRefresh, SyncError, SyncOptions, SyncOutcome, VaultSecrets, approve_pairing,
    begin_pairing, commit_recovery_replacement, create_pairing_response, generate_recovery_phrase,
    load_pairing_request, manifest_path, object_path, open_manifest, open_object,
    parse_recovery_phrase, prepare_recovery_replacement, publish_initial_keyset, recover_vault,
    refresh_security, revoke_device, rotate_keyset, run_sync, seal_manifest, seal_object,
    unwrap_vault_key_from_recovery, wrap_vault_key_for_device,
};
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStoreExt as _, PutPayload};
use serde_json::Value;

const PREFIX: &str = "notas";
const VAULT_ID: &str = "0198a000-0000-7000-8000-000000000001";
const DEVICE_A: &str = "0198a000-0000-7000-8000-00000000000a";
const DEVICE_B: &str = "0198a000-0000-7000-8000-00000000000b";
const DEVICE_C: &str = "0198a000-0000-7000-8000-00000000000c";
const INITIAL_KEYSET: &str = "keyset-00000000000000000000000000000001";
const PLAINTEXT: &[u8] = b"encrypted lifecycle content";

struct Fixture {
    store: InMemory,
    device: VaultSecrets,
    recovery_key: RecoveryKey,
    recovery_phrase: RecoveryPhrase,
    manifest_bytes: Vec<u8>,
    object_bytes: Vec<u8>,
}

impl Fixture {
    async fn new() -> Self {
        let store = InMemory::new();
        let device =
            VaultSecrets::generate(CryptoContext::new(VAULT_ID, INITIAL_KEYSET, 1), DEVICE_A)
                .unwrap();
        let recovery_phrase = generate_recovery_phrase().unwrap();
        let recovery_key = parse_recovery_phrase(recovery_phrase.as_str()).unwrap();
        publish_initial_keyset(&store, PREFIX, &device, &recovery_key)
            .await
            .unwrap();

        let sealed = seal_object(
            PLAINTEXT,
            blake3::hash(PLAINTEXT).to_hex().as_ref(),
            device.vault_key(),
            device.context(),
        )
        .unwrap();
        let object_bytes = sealed.bytes.clone();
        put_bytes(
            &store,
            object_path(PREFIX, &sealed.object_hash),
            sealed.bytes,
        )
        .await;
        let mut entry = ManifestEntry::active(
            blake3::hash(PLAINTEXT).to_hex().to_string(),
            PLAINTEXT.len() as u64,
            100,
            DEVICE_A,
        );
        entry.encryption = Some(sealed.encryption);
        let mut manifest = Manifest::new_encrypted(VAULT_ID, device.device_identity().clone());
        manifest.revision = 1;
        manifest.entries.insert("note.md".into(), entry);
        let manifest_bytes = seal_manifest(
            &serde_json::to_vec(&manifest).unwrap(),
            device.vault_key(),
            device.context(),
        )
        .unwrap();
        put_bytes(&store, manifest_path(PREFIX), manifest_bytes.clone()).await;
        Self {
            store,
            device,
            recovery_key,
            recovery_phrase,
            manifest_bytes,
            object_bytes,
        }
    }
}

async fn put_bytes(store: &InMemory, path: ObjectPath, bytes: Vec<u8>) {
    store.put(&path, PutPayload::from(bytes)).await.unwrap();
}

async fn raw_manifest(store: &InMemory) -> Vec<u8> {
    store
        .get(&manifest_path(PREFIX))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec()
}

fn decrypt_manifest(bytes: &[u8], secrets: &VaultSecrets) -> Manifest {
    let plaintext = open_manifest(bytes, secrets.vault_key(), secrets.context()).unwrap();
    serde_json::from_slice(&plaintext).unwrap()
}

async fn pair_device(
    store: &InMemory,
    approver: &mut VaultSecrets,
    device_id: &str,
    now: i64,
) -> VaultSecrets {
    let mut pending = begin_pairing(store, PREFIX, VAULT_ID, device_id, now)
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
        panic!("pairing response was not visible")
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

fn response_path(pairing_id: &str) -> ObjectPath {
    ObjectPath::from_iter([PREFIX, "pairing", "responses", pairing_id])
}

#[tokio::test]
async fn initial_keyset_reuses_authenticated_device_envelope_and_publishes_recovery() {
    let store = InMemory::new();
    let secrets =
        VaultSecrets::generate(CryptoContext::new(VAULT_ID, INITIAL_KEYSET, 1), DEVICE_A).unwrap();
    let phrase = generate_recovery_phrase().unwrap();
    let recovery_key = parse_recovery_phrase(phrase.as_str()).unwrap();
    let device_path = ObjectPath::from_iter([
        PREFIX,
        "keysets",
        secrets.context().keyset_id.as_str(),
        "devices",
        secrets.device_identity().alias.as_str(),
    ]);
    let recovery_path = ObjectPath::from_iter([
        PREFIX,
        "keysets",
        secrets.context().keyset_id.as_str(),
        "recovery",
    ]);
    let existing_device = wrap_vault_key_for_device(
        secrets.vault_key(),
        secrets.device_key_pair(),
        secrets.device_identity(),
        secrets.context(),
    )
    .unwrap()
    .to_bytes()
    .unwrap();
    put_bytes(&store, device_path.clone(), existing_device.clone()).await;

    publish_initial_keyset(&store, PREFIX, &secrets, &recovery_key)
        .await
        .unwrap();

    let preserved = store
        .get(&device_path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(preserved.as_ref(), existing_device.as_slice());
    let recovery_bytes = store
        .get(&recovery_path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let recovery = RecoveryEnvelope::from_bytes(&recovery_bytes).unwrap();
    let unwrapped =
        unwrap_vault_key_from_recovery(&recovery, &recovery_key, secrets.context()).unwrap();
    let manifest = Manifest::new_encrypted(VAULT_ID, secrets.device_identity().clone());
    let encrypted_manifest = seal_manifest(
        &serde_json::to_vec(&manifest).unwrap(),
        secrets.vault_key(),
        secrets.context(),
    )
    .unwrap();
    assert!(open_manifest(&encrypted_manifest, &unwrapped, secrets.context()).is_ok());
}

#[tokio::test]
async fn request_response_sas_matches_and_response_mutation_mismatches() {
    let mut fixture = Fixture::new().await;
    let pending = begin_pairing(&fixture.store, PREFIX, VAULT_ID, DEVICE_B, 1_000)
        .await
        .unwrap();
    let request = load_pairing_request(
        &fixture.store,
        PREFIX,
        pending.request().pairing_id(),
        1_001,
    )
    .await
    .unwrap();
    let approver_challenge =
        create_pairing_response(&fixture.store, PREFIX, &mut fixture.device, &request, 1_001)
            .await
            .unwrap();
    let PairingPoll::Challenge(new_challenge) =
        pending.poll(&fixture.store, PREFIX, 1_001).await.unwrap()
    else {
        panic!("pairing response was not visible")
    };
    assert_eq!(approver_challenge.sas(), new_challenge.sas());

    let mut mutated: Value =
        serde_json::from_slice(&approver_challenge.response().to_bytes().unwrap()).unwrap();
    mutated["responder_alias"] = Value::String("device-ffffffffffffffffffffffffffffffff".into());
    put_bytes(
        &fixture.store,
        response_path(request.pairing_id()),
        serde_json::to_vec(&mutated).unwrap(),
    )
    .await;
    let PairingPoll::Challenge(mutated_challenge) =
        pending.poll(&fixture.store, PREFIX, 1_001).await.unwrap()
    else {
        panic!("mutated pairing response was not visible")
    };
    assert_ne!(approver_challenge.sas(), mutated_challenge.sas());
    assert!(matches!(
        approve_pairing(
            &fixture.store,
            PREFIX,
            &mut fixture.device,
            &approver_challenge,
            &mutated_challenge.sas().to_string(),
            1_001,
        )
        .await,
        Err(SyncError::Pairing(_))
    ));
    let manifest = decrypt_manifest(&raw_manifest(&fixture.store).await, &fixture.device);
    assert_eq!(manifest.devices.len(), 1);
}

#[tokio::test]
async fn expired_and_unknown_pairing_requests_are_rejected() {
    let fixture = Fixture::new().await;
    let pending = begin_pairing(&fixture.store, PREFIX, VAULT_ID, DEVICE_B, 1_000)
        .await
        .unwrap();
    let expired = load_pairing_request(
        &fixture.store,
        PREFIX,
        pending.request().pairing_id(),
        1_000 + PAIRING_EXPIRY_SECS,
    )
    .await;
    assert!(matches!(expired, Err(SyncError::Pairing(_))));

    let unknown = load_pairing_request(
        &fixture.store,
        PREFIX,
        "pair-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        1_001,
    )
    .await;
    assert!(matches!(unknown, Err(SyncError::Pairing(_))));
}

#[tokio::test]
async fn pairing_commits_once_and_replay_is_rejected() {
    let mut fixture = Fixture::new().await;
    let initial_revision = decrypt_manifest(&fixture.manifest_bytes, &fixture.device).revision;
    let mut pending = begin_pairing(&fixture.store, PREFIX, VAULT_ID, DEVICE_B, 1_000)
        .await
        .unwrap();
    let request = load_pairing_request(
        &fixture.store,
        PREFIX,
        pending.request().pairing_id(),
        1_000,
    )
    .await
    .unwrap();
    let approver_challenge =
        create_pairing_response(&fixture.store, PREFIX, &mut fixture.device, &request, 1_000)
            .await
            .unwrap();
    let PairingPoll::Challenge(new_challenge) =
        pending.poll(&fixture.store, PREFIX, 1_000).await.unwrap()
    else {
        panic!("pairing response was not visible")
    };
    approve_pairing(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &approver_challenge,
        &new_challenge.sas().to_string(),
        1_000,
    )
    .await
    .unwrap();
    approve_pairing(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &approver_challenge,
        &new_challenge.sas().to_string(),
        1_000 + PAIRING_EXPIRY_SECS,
    )
    .await
    .unwrap();
    let replay =
        create_pairing_response(&fixture.store, PREFIX, &mut fixture.device, &request, 1_001).await;
    assert!(matches!(replay, Err(SyncError::Pairing(_))));

    let unlocked = pending
        .unlock(
            &fixture.store,
            PREFIX,
            &new_challenge,
            &approver_challenge.sas().to_string(),
            1_001,
        )
        .await
        .unwrap();
    let manifest = decrypt_manifest(&raw_manifest(&fixture.store).await, &unlocked);
    assert_eq!(manifest.revision, initial_revision + 1);
    assert_eq!(manifest.used_pairing_ids.len(), 1);
    assert_eq!(manifest.devices.len(), 2);
}

#[tokio::test]
async fn successful_pairing_unlocks_new_device_without_exposing_uuid() {
    let mut fixture = Fixture::new().await;
    let mut pending = begin_pairing(&fixture.store, PREFIX, VAULT_ID, DEVICE_B, 2_000)
        .await
        .unwrap();
    let public_request: Value = serde_json::from_slice(&pending.request().to_bytes()).unwrap();
    assert!(public_request.get("device_id").is_none());
    assert!(public_request.get("label").is_none());
    assert!(
        !String::from_utf8(pending.request().to_bytes())
            .unwrap()
            .contains(DEVICE_B)
    );

    assert!(matches!(
        pending.poll(&fixture.store, PREFIX, 2_000).await.unwrap(),
        PairingPoll::Pending
    ));
    let request = load_pairing_request(
        &fixture.store,
        PREFIX,
        pending.request().pairing_id(),
        2_000,
    )
    .await
    .unwrap();
    let approver_challenge =
        create_pairing_response(&fixture.store, PREFIX, &mut fixture.device, &request, 2_000)
            .await
            .unwrap();
    let PairingPoll::Challenge(new_challenge) =
        pending.poll(&fixture.store, PREFIX, 2_000).await.unwrap()
    else {
        panic!("pairing response was not visible")
    };
    approve_pairing(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &approver_challenge,
        &new_challenge.sas().to_string(),
        2_000,
    )
    .await
    .unwrap();
    let unlocked = pending
        .unlock(
            &fixture.store,
            PREFIX,
            &new_challenge,
            &approver_challenge.sas().to_string(),
            2_000,
        )
        .await
        .unwrap();

    assert_eq!(unlocked.device_identity().device_id, DEVICE_B);
    let manifest = decrypt_manifest(&raw_manifest(&fixture.store).await, &unlocked);
    let registered = manifest
        .devices
        .get(&unlocked.device_identity().alias)
        .unwrap();
    assert_eq!(registered.device_id, unlocked.device_identity().alias);
    assert!(manifest.used_pairing_ids.contains(request.pairing_id()));
    let entry = manifest.entries.get("note.md").unwrap();
    let plaintext = open_object(
        &fixture.object_bytes,
        &entry.hash,
        entry.size,
        entry.encryption.as_ref().unwrap(),
        unlocked.vault_key(),
        unlocked.context(),
    )
    .unwrap();
    assert_eq!(plaintext, PLAINTEXT);
}

#[tokio::test]
async fn paired_device_syncs_plaintext_through_encrypted_objects() {
    let mut fixture = Fixture::new().await;
    let second = pair_device(&fixture.store, &mut fixture.device, DEVICE_B, 2_000).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let state = dir.path().join("sync_state.json");
    std::fs::create_dir_all(&root).unwrap();
    let options = SyncOptions::new(&root, &state, PREFIX, DEVICE_B, 3_000).with_security(&second);
    match run_sync(&fixture.store, &options).await.unwrap() {
        SyncOutcome::Completed(report) => assert_eq!(report.downloaded, 1),
        SyncOutcome::ConfirmationRequired(plan) => panic!("unexpected plan: {plan:?}"),
    }
    assert_eq!(std::fs::read(root.join("note.md")).unwrap(), PLAINTEXT);

    std::fs::write(root.join("note.md"), b"edited by paired device").unwrap();
    match run_sync(&fixture.store, &options).await.unwrap() {
        SyncOutcome::Completed(report) => assert_eq!(report.uploaded, 1),
        SyncOutcome::ConfirmationRequired(plan) => panic!("unexpected plan: {plan:?}"),
    }
    let logical = decrypt_manifest(&raw_manifest(&fixture.store).await, &fixture.device);
    assert_eq!(
        logical.entries["note.md"].hash,
        blake3::hash(b"edited by paired device")
            .to_hex()
            .to_string()
    );
}

#[tokio::test]
async fn offline_device_refreshes_current_keyset() {
    let mut fixture = Fixture::new().await;
    let mut second = pair_device(&fixture.store, &mut fixture.device, DEVICE_B, 2_000).await;
    let revision_before =
        decrypt_manifest(&raw_manifest(&fixture.store).await, &fixture.device).revision;
    let rotated = rotate_keyset(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &fixture.recovery_key,
    )
    .await
    .unwrap();
    assert_eq!(rotated.key_generation, 2);

    let refreshed = refresh_security(&fixture.store, PREFIX, &mut second)
        .await
        .unwrap();
    assert_eq!(
        refreshed,
        SecurityRefresh::Refreshed {
            key_generation: 2,
            keyset_id: rotated.keyset_id.clone(),
        }
    );
    assert_eq!(second.context(), &rotated);
    let manifest = decrypt_manifest(&raw_manifest(&fixture.store).await, &second);
    assert_eq!(manifest.revision, revision_before + 1);
    assert_eq!(manifest.devices.len(), 2);
    assert_eq!(
        refresh_security(&fixture.store, PREFIX, &mut second)
            .await
            .unwrap(),
        SecurityRefresh::Unchanged
    );
}

#[tokio::test]
async fn refresh_rejects_remote_generation_rollback() {
    let mut fixture = Fixture::new().await;
    rotate_keyset(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &fixture.recovery_key,
    )
    .await
    .unwrap();
    put_bytes(
        &fixture.store,
        manifest_path(PREFIX),
        fixture.manifest_bytes.clone(),
    )
    .await;
    assert!(matches!(
        refresh_security(&fixture.store, PREFIX, &mut fixture.device).await,
        Err(SyncError::KeyGenerationRollback)
    ));
}

#[tokio::test]
async fn revocation_preserves_old_content_but_denies_new_key_to_revoked_device() {
    let mut fixture = Fixture::new().await;
    let mut revoked = pair_device(&fixture.store, &mut fixture.device, DEVICE_B, 2_000).await;
    let mut offline = pair_device(&fixture.store, &mut fixture.device, DEVICE_C, 3_000).await;
    let old_manifest_bytes = raw_manifest(&fixture.store).await;
    let revision_before = decrypt_manifest(&old_manifest_bytes, &fixture.device).revision;
    let revoked_alias = revoked.device_identity().alias.clone();

    let rotated = revoke_device(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &revoked_alias,
        &fixture.recovery_key,
    )
    .await
    .unwrap();
    assert_eq!(rotated.key_generation, 2);

    let old_manifest = decrypt_manifest(&old_manifest_bytes, &revoked);
    let old_entry = old_manifest.entries.get("note.md").unwrap();
    assert_eq!(
        open_object(
            &fixture.object_bytes,
            &old_entry.hash,
            old_entry.size,
            old_entry.encryption.as_ref().unwrap(),
            revoked.vault_key(),
            revoked.context(),
        )
        .unwrap(),
        PLAINTEXT
    );
    let current_bytes = raw_manifest(&fixture.store).await;
    let current_header = ManifestHeader::peek(&current_bytes).unwrap();
    assert!(matches!(
        open_manifest(
            &current_bytes,
            revoked.vault_key(),
            &current_header.context()
        ),
        Err(SyncError::AuthenticationFailed)
    ));
    assert!(matches!(
        refresh_security(&fixture.store, PREFIX, &mut revoked).await,
        Err(SyncError::DeviceRevoked)
    ));

    assert!(matches!(
        refresh_security(&fixture.store, PREFIX, &mut offline).await,
        Ok(SecurityRefresh::Refreshed {
            key_generation: 2,
            ..
        })
    ));
    let current = decrypt_manifest(&current_bytes, &offline);
    assert_eq!(current.revision, revision_before + 1);
    assert!(!current.devices.contains_key(&revoked_alias));
    assert!(current.revoked_devices.contains_key(&revoked_alias));
    let current_entry = current.entries.get("note.md").unwrap();
    assert_eq!(
        current_entry.encryption.as_ref().unwrap().object_hash,
        old_entry.encryption.as_ref().unwrap().object_hash
    );
    assert_eq!(
        open_object(
            &fixture.object_bytes,
            &current_entry.hash,
            current_entry.size,
            current_entry.encryption.as_ref().unwrap(),
            offline.vault_key(),
            offline.context(),
        )
        .unwrap(),
        PLAINTEXT
    );
}

#[tokio::test]
async fn self_revocation_is_rejected_without_a_rotation() {
    let mut fixture = Fixture::new().await;
    let alias = fixture.device.device_identity().alias.clone();
    assert!(matches!(
        revoke_device(
            &fixture.store,
            PREFIX,
            &mut fixture.device,
            &alias,
            &fixture.recovery_key,
        )
        .await,
        Err(SyncError::Pairing(_))
    ));
    assert_eq!(fixture.device.context().key_generation, 1);
    assert_eq!(raw_manifest(&fixture.store).await, fixture.manifest_bytes);
}

#[tokio::test]
async fn concurrent_rotations_keep_all_authorized_devices_caught_up() {
    let mut fixture = Fixture::new().await;
    let second = pair_device(&fixture.store, &mut fixture.device, DEVICE_B, 2_000).await;
    let mut first = fixture.device;
    let mut second = second;
    let first_recovery = parse_recovery_phrase(fixture.recovery_phrase.as_str()).unwrap();
    let second_recovery = parse_recovery_phrase(fixture.recovery_phrase.as_str()).unwrap();

    let (first_result, second_result) = tokio::join!(
        rotate_keyset(&fixture.store, PREFIX, &mut first, &first_recovery),
        rotate_keyset(&fixture.store, PREFIX, &mut second, &second_recovery)
    );
    let first_context = first_result.unwrap();
    let second_context = second_result.unwrap();
    let current_bytes = raw_manifest(&fixture.store).await;
    let current_header = ManifestHeader::peek(&current_bytes).unwrap();
    assert_eq!(current_header.key_generation, 3);
    assert_ne!(first_context.keyset_id, second_context.keyset_id);

    if first.context().key_generation < current_header.key_generation {
        refresh_security(&fixture.store, PREFIX, &mut first)
            .await
            .unwrap();
    }
    if second.context().key_generation < current_header.key_generation {
        refresh_security(&fixture.store, PREFIX, &mut second)
            .await
            .unwrap();
    }
    assert_eq!(first.context().key_generation, 3);
    assert_eq!(second.context().key_generation, 3);
    assert_eq!(decrypt_manifest(&current_bytes, &first).devices.len(), 2);
    assert_eq!(decrypt_manifest(&current_bytes, &second).devices.len(), 2);
}

#[tokio::test]
async fn recovery_replacement_invalidates_old_phrase() {
    let mut fixture = Fixture::new().await;
    let before = raw_manifest(&fixture.store).await;
    let revision_before = decrypt_manifest(&before, &fixture.device).revision;
    let prepared = prepare_recovery_replacement().unwrap();
    assert_eq!(
        prepared
            .recovery_phrase()
            .as_str()
            .split_whitespace()
            .count(),
        24
    );
    assert_eq!(raw_manifest(&fixture.store).await, before);
    let new_recovery = parse_recovery_phrase(prepared.recovery_phrase().as_str()).unwrap();

    let rotated =
        commit_recovery_replacement(&fixture.store, PREFIX, &mut fixture.device, prepared)
            .await
            .unwrap();
    assert_eq!(rotated.key_generation, 2);
    let committed = raw_manifest(&fixture.store).await;
    assert_eq!(
        decrypt_manifest(&committed, &fixture.device).revision,
        revision_before + 1
    );
    assert!(matches!(
        recover_vault(&fixture.store, PREFIX, &fixture.recovery_key, DEVICE_C).await,
        Err(SyncError::AuthenticationFailed)
    ));
    assert_eq!(raw_manifest(&fixture.store).await, committed);

    let recovered = recover_vault(&fixture.store, PREFIX, &new_recovery, DEVICE_C)
        .await
        .unwrap();
    assert_eq!(recovered.context().key_generation, 3);
    let manifest = decrypt_manifest(&raw_manifest(&fixture.store).await, &recovered);
    assert_eq!(manifest.revision, 3);
    assert_eq!(manifest.devices.len(), 1);
    assert!(
        manifest
            .devices
            .contains_key(&recovered.device_identity().alias)
    );
}

#[tokio::test]
async fn recovery_reset_uses_current_recovery_envelope_and_leaves_only_recovered_device() {
    let mut fixture = Fixture::new().await;
    let mut old_second = pair_device(&fixture.store, &mut fixture.device, DEVICE_B, 2_000).await;
    rotate_keyset(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &fixture.recovery_key,
    )
    .await
    .unwrap();
    let before = decrypt_manifest(&raw_manifest(&fixture.store).await, &fixture.device);
    let old_entry = before.entries.get("note.md").unwrap().clone();

    let recovered = recover_vault(&fixture.store, PREFIX, &fixture.recovery_key, DEVICE_C)
        .await
        .unwrap();
    assert_eq!(recovered.context().key_generation, 3);
    assert_eq!(recovered.device_identity().device_id, DEVICE_C);
    let current_bytes = raw_manifest(&fixture.store).await;
    let current = decrypt_manifest(&current_bytes, &recovered);
    assert_eq!(current.revision, before.revision + 1);
    assert_eq!(current.devices.len(), 1);
    assert!(
        current
            .devices
            .contains_key(&recovered.device_identity().alias)
    );
    assert!(
        current
            .revoked_devices
            .contains_key(&fixture.device.device_identity().alias)
    );
    assert!(
        current
            .revoked_devices
            .contains_key(&old_second.device_identity().alias)
    );
    assert_eq!(current.entries.len(), before.entries.len());
    assert_eq!(current.entries.get("note.md").unwrap().hash, old_entry.hash);
    assert!(!current.used_pairing_ids.is_empty());
    assert_eq!(
        open_object(
            &fixture.object_bytes,
            &old_entry.hash,
            old_entry.size,
            current
                .entries
                .get("note.md")
                .unwrap()
                .encryption
                .as_ref()
                .unwrap(),
            recovered.vault_key(),
            recovered.context(),
        )
        .unwrap(),
        PLAINTEXT
    );
    assert!(matches!(
        refresh_security(&fixture.store, PREFIX, &mut fixture.device).await,
        Err(SyncError::DeviceRevoked)
    ));
    assert!(matches!(
        refresh_security(&fixture.store, PREFIX, &mut old_second).await,
        Err(SyncError::DeviceRevoked)
    ));
}

fn request_mutation_case(valid: &Value, mutate: impl FnOnce(&mut Value)) {
    let mut value = valid.clone();
    mutate(&mut value);
    assert!(PairingRequest::from_bytes(&serde_json::to_vec(&value).unwrap()).is_err());
}

fn response_mutation_case(valid: &Value, mutate: impl FnOnce(&mut Value)) {
    let mut value = valid.clone();
    mutate(&mut value);
    assert!(PairingResponse::from_bytes(&serde_json::to_vec(&value).unwrap()).is_err());
}

#[tokio::test]
async fn malformed_public_pairing_parsers_fail_closed() {
    let mut fixture = Fixture::new().await;
    let pending = begin_pairing(&fixture.store, PREFIX, VAULT_ID, DEVICE_B, 1_000)
        .await
        .unwrap();
    let request = pending.request().clone();
    let request_json: Value = serde_json::from_slice(&request.to_bytes()).unwrap();
    request_mutation_case(&request_json, |value| value["unknown"] = Value::Bool(true));
    request_mutation_case(&request_json, |value| value["version"] = Value::from(2));
    request_mutation_case(&request_json, |value| {
        value["pairing_id"] = Value::String("pair-invalid".into())
    });
    request_mutation_case(&request_json, |value| {
        value["alias"] = Value::String("device-invalid".into())
    });
    request_mutation_case(&request_json, |value| {
        value["vault_id"] = Value::String("not-a-uuid".into())
    });
    request_mutation_case(&request_json, |value| {
        value["public_key"] = Value::String("AA".into())
    });
    request_mutation_case(&request_json, |value| value["created_at"] = Value::from(-1));
    request_mutation_case(&request_json, |value| {
        value["expires_at"] = Value::from(1_001)
    });

    let challenge =
        create_pairing_response(&fixture.store, PREFIX, &mut fixture.device, &request, 1_000)
            .await
            .unwrap();
    let response_json: Value =
        serde_json::from_slice(&challenge.response().to_bytes().unwrap()).unwrap();
    response_mutation_case(&response_json, |value| value["unknown"] = Value::Bool(true));
    response_mutation_case(&response_json, |value| value["version"] = Value::from(2));
    response_mutation_case(&response_json, |value| {
        value["request_hash"] = Value::String("AA".into())
    });
    response_mutation_case(&response_json, |value| {
        value["pairing_id"] = Value::String("pair-invalid".into())
    });
    response_mutation_case(&response_json, |value| {
        value["responder_alias"] = Value::String("device-invalid".into())
    });
    response_mutation_case(&response_json, |value| {
        value["responder_public_key"] = Value::String("AA".into())
    });
}

#[tokio::test]
async fn malformed_current_device_envelope_fails_refresh_closed() {
    let mut fixture = Fixture::new().await;
    let mut second = pair_device(&fixture.store, &mut fixture.device, DEVICE_B, 2_000).await;
    let rotated = rotate_keyset(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        &fixture.recovery_key,
    )
    .await
    .unwrap();
    let path = ObjectPath::from_iter([
        PREFIX,
        "keysets",
        rotated.keyset_id.as_str(),
        "devices",
        second.device_identity().alias.as_str(),
    ]);
    let envelope = DeviceKeyEnvelope::from_bytes(
        &fixture
            .store
            .get(&path)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    let mut value = serde_json::to_value(envelope).unwrap();
    value["unexpected"] = Value::Bool(true);
    put_bytes(&fixture.store, path, serde_json::to_vec(&value).unwrap()).await;
    assert!(
        refresh_security(&fixture.store, PREFIX, &mut second)
            .await
            .is_err()
    );
}

fn mutated_bytes(valid: &[u8], mut state: u64) -> Vec<u8> {
    if valid.is_empty() {
        return Vec::new();
    }
    let mut bytes = valid.to_vec();
    for _ in 0..=(state % 4) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let index = (state as usize) % bytes.len();
        bytes[index] ^= (state >> 32) as u8 | 1;
    }
    if state.is_multiple_of(7) {
        bytes.truncate(bytes.len() / 2);
    }
    bytes
}

#[tokio::test]
async fn mutated_public_envelopes_fail_closed_or_roundtrip() {
    let mut fixture = Fixture::new().await;
    let pending = begin_pairing(&fixture.store, PREFIX, VAULT_ID, DEVICE_B, 1_000)
        .await
        .unwrap();
    let challenge = create_pairing_response(
        &fixture.store,
        PREFIX,
        &mut fixture.device,
        pending.request(),
        1_000,
    )
    .await
    .unwrap();
    let request = pending.request().to_bytes();
    let response = challenge.response().to_bytes().unwrap();
    let device_path = ObjectPath::from_iter([
        PREFIX,
        "keysets",
        INITIAL_KEYSET,
        "devices",
        fixture.device.device_identity().alias.as_str(),
    ]);
    let device = fixture
        .store
        .get(&device_path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    let recovery_path = ObjectPath::from_iter([PREFIX, "keysets", INITIAL_KEYSET, "recovery"]);
    let recovery = fixture
        .store
        .get(&recovery_path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();

    for iteration in 0..512u64 {
        let request_input = mutated_bytes(&request, iteration);
        if let Ok(parsed) = PairingRequest::from_bytes(&request_input) {
            let encoded = parsed.to_bytes();
            assert_eq!(parsed, PairingRequest::from_bytes(&encoded).unwrap());
        }

        let response_input = mutated_bytes(&response, iteration);
        if let Ok(parsed) = PairingResponse::from_bytes(&response_input) {
            let encoded = parsed.to_bytes().unwrap();
            assert_eq!(parsed, PairingResponse::from_bytes(&encoded).unwrap());
        }

        let device_input = mutated_bytes(&device, iteration);
        if let Ok(parsed) = DeviceKeyEnvelope::from_bytes(&device_input) {
            let encoded = parsed.to_bytes().unwrap();
            assert_eq!(parsed, DeviceKeyEnvelope::from_bytes(&encoded).unwrap());
        }

        let recovery_input = mutated_bytes(&recovery, iteration);
        if let Ok(parsed) = RecoveryEnvelope::from_bytes(&recovery_input) {
            let encoded = parsed.to_bytes().unwrap();
            assert_eq!(parsed, RecoveryEnvelope::from_bytes(&encoded).unwrap());
        }

        let manifest_input = mutated_bytes(&fixture.manifest_bytes, iteration);
        if let Ok(header) = ManifestHeader::peek(&manifest_input)
            && let Ok(plaintext) = open_manifest(
                &manifest_input,
                fixture.device.vault_key(),
                &header.context(),
            )
        {
            serde_json::from_slice::<Manifest>(&plaintext)
                .expect("authenticated plaintext must be a logical manifest");
        }
    }
}
