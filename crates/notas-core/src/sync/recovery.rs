//! Keyset rotation, revocation, recovery-phrase replacement, and recovery reset.

use object_store::ObjectStore;

use super::SyncError;
use super::client::{ManifestWrite, get_optional_bytes, put_bytes_create, put_manifest};
use super::crypto::{
    CryptoContext, DeviceIdentity, DeviceKeyEnvelope, DeviceKeyPair, RecoveryEnvelope, RecoveryKey,
    RecoveryPhrase, VaultKey, parse_recovery_phrase, rewrap_entry_encryption,
    unwrap_vault_key_for_device, unwrap_vault_key_from_recovery, wrap_vault_key_for_device,
    wrap_vault_key_for_recovery,
};
use super::keystore::VaultSecrets;
use super::manifest::{Manifest, keyset_device_path, keyset_recovery_path};
use super::pairing::{
    MAX_KEYSET_ATTEMPTS, constant_time_eq, decode_manifest_with_key, encode_encrypted_manifest,
    fetch_authorized_manifest, fetch_required_manifest, publish_immutable, random_identifier,
    refresh_security, validate_remote_context,
};

/// Publishes the current device and recovery envelopes with create-only writes.
///
/// An existing envelope is preserved and accepted only when it authenticates under the supplied
/// device or recovery key and unwraps the current VMK. This makes retries safe after a partial
/// publication, even though a fresh wrap would have different random bytes. Invalid or different
/// envelopes are never overwritten. No manifest or object is modified.
///
/// # Errors
///
/// Returns an error for an invalid context, cryptographic or storage failure, or
/// [`SyncError::KeysetPublicationConflict`] when an existing envelope fails validation.
pub async fn publish_initial_keyset(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &VaultSecrets,
    recovery_key: &RecoveryKey,
) -> Result<(), SyncError> {
    validate_remote_context(secrets.context())?;
    ensure_initial_device_envelope(store, prefix, secrets).await?;
    ensure_initial_recovery_envelope(store, prefix, secrets, recovery_key).await
}

async fn ensure_initial_device_envelope(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &VaultSecrets,
) -> Result<(), SyncError> {
    let path = keyset_device_path(
        prefix,
        &secrets.context().keyset_id,
        &secrets.device_identity().alias,
    );
    if let Some(existing) = get_optional_bytes(store, &path).await? {
        return validate_initial_device_envelope(&existing, secrets)
            .map_err(|_| SyncError::KeysetPublicationConflict);
    }
    let candidate = wrap_vault_key_for_device(
        secrets.vault_key(),
        secrets.device_key_pair(),
        secrets.device_identity(),
        secrets.context(),
    )?
    .to_bytes()?;
    match put_bytes_create(store, &path, candidate).await? {
        ManifestWrite::Written => Ok(()),
        ManifestWrite::Conflict => {
            let existing = get_optional_bytes(store, &path)
                .await?
                .ok_or(SyncError::KeysetPublicationConflict)?;
            validate_initial_device_envelope(&existing, secrets)
                .map_err(|_| SyncError::KeysetPublicationConflict)
        }
    }
}

fn validate_initial_device_envelope(bytes: &[u8], secrets: &VaultSecrets) -> Result<(), SyncError> {
    let envelope = DeviceKeyEnvelope::from_bytes(bytes)?;
    if envelope.recipient_alias != secrets.device_identity().alias {
        return Err(SyncError::AuthenticationFailed);
    }
    let unwrapped =
        unwrap_vault_key_for_device(&envelope, secrets.device_key_pair(), secrets.context())?;
    if constant_time_eq(unwrapped.as_bytes(), secrets.vault_key().as_bytes()) {
        Ok(())
    } else {
        Err(SyncError::AuthenticationFailed)
    }
}

async fn ensure_initial_recovery_envelope(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &VaultSecrets,
    recovery_key: &RecoveryKey,
) -> Result<(), SyncError> {
    let path = keyset_recovery_path(prefix, &secrets.context().keyset_id);
    if let Some(existing) = get_optional_bytes(store, &path).await? {
        return validate_initial_recovery_envelope(&existing, secrets, recovery_key)
            .map_err(|_| SyncError::KeysetPublicationConflict);
    }
    let candidate =
        wrap_vault_key_for_recovery(secrets.vault_key(), recovery_key, secrets.context())?
            .to_bytes()?;
    match put_bytes_create(store, &path, candidate).await? {
        ManifestWrite::Written => Ok(()),
        ManifestWrite::Conflict => {
            let existing = get_optional_bytes(store, &path)
                .await?
                .ok_or(SyncError::KeysetPublicationConflict)?;
            validate_initial_recovery_envelope(&existing, secrets, recovery_key)
                .map_err(|_| SyncError::KeysetPublicationConflict)
        }
    }
}

fn validate_initial_recovery_envelope(
    bytes: &[u8],
    secrets: &VaultSecrets,
    recovery_key: &RecoveryKey,
) -> Result<(), SyncError> {
    let envelope = RecoveryEnvelope::from_bytes(bytes)?;
    let unwrapped = unwrap_vault_key_from_recovery(&envelope, recovery_key, secrets.context())?;
    if constant_time_eq(unwrapped.as_bytes(), secrets.vault_key().as_bytes()) {
        Ok(())
    } else {
        Err(SyncError::AuthenticationFailed)
    }
}

/// A newly generated recovery phrase and candidate vault key with no remote side effects.
///
/// The caller must display and obtain confirmation of the phrase before consuming this value with
/// [`commit_recovery_replacement`]. Neither the phrase nor either key is serializable or cloneable.
pub struct PreparedRecoveryReplacement {
    initial_vault_key: Option<VaultKey>,
    recovery_key: RecoveryKey,
    recovery_phrase: RecoveryPhrase,
}

impl PreparedRecoveryReplacement {
    /// Returns the 24-word phrase for the one-time confirmation display.
    #[must_use]
    pub fn recovery_phrase(&self) -> &RecoveryPhrase {
        &self.recovery_phrase
    }
}

/// Generates replacement recovery material without performing any remote writes.
///
/// # Errors
///
/// Returns an error if operating-system randomness or mnemonic construction fails.
pub fn prepare_recovery_replacement() -> Result<PreparedRecoveryReplacement, SyncError> {
    let recovery_phrase = super::crypto::generate_recovery_phrase()?;
    let recovery_key = parse_recovery_phrase(recovery_phrase.as_str())?;
    Ok(PreparedRecoveryReplacement {
        initial_vault_key: Some(VaultKey::generate()?),
        recovery_key,
        recovery_phrase,
    })
}

/// Rotates to a fresh VMK and keyset while retaining the current recovery phrase.
///
/// All active entry DEKs are rewrapped without modifying sealed objects. Every remaining device
/// and the recovery key receive an envelope before the manifest CAS. The supplied recovery key is
/// authenticated against the current recovery envelope before any candidate objects are written.
///
/// # Errors
///
/// Returns an error for a wrong recovery key, authorization or authentication failure, malformed
/// remote state, immutable publication conflict, exhausted CAS retries, or storage failure.
pub async fn rotate_keyset(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &mut VaultSecrets,
    recovery_key: &RecoveryKey,
) -> Result<CryptoContext, SyncError> {
    rotate_registered_devices(
        store,
        prefix,
        secrets,
        recovery_key,
        None,
        RegisteredRotation::Rotate,
    )
    .await
}

/// Revokes another device and rotates every active entry DEK to a fresh VMK.
///
/// Self-revocation is rejected. The revoked identity moves into `revoked_devices`, its new-keyset
/// envelope is omitted, and all other devices plus the current recovery key are retained. Old
/// keysets and objects are never deleted.
///
/// # Errors
///
/// Returns an error for self-revocation, an unknown device, wrong recovery key, authorization or
/// authentication failure, immutable publication conflict, exhausted CAS retries, or storage
/// failure.
pub async fn revoke_device(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &mut VaultSecrets,
    revoked_alias: &str,
    recovery_key: &RecoveryKey,
) -> Result<CryptoContext, SyncError> {
    if secrets.device_identity().alias == revoked_alias {
        return Err(SyncError::Pairing(
            "cannot revoke the current device".into(),
        ));
    }
    rotate_registered_devices(
        store,
        prefix,
        secrets,
        recovery_key,
        None,
        RegisteredRotation::Revoke(revoked_alias),
    )
    .await
}

/// Commits a confirmed recovery replacement through a full keyset rotation.
///
/// All currently authorized devices are retained. The prepared VMK is used for the first candidate;
/// CAS retries use fresh candidates while retaining the confirmed recovery phrase. After success,
/// the old phrase cannot unwrap the current recovery envelope.
///
/// # Errors
///
/// Returns an error for authorization or authentication failure, malformed remote state,
/// immutable publication conflict, exhausted CAS retries, or storage failure.
pub async fn commit_recovery_replacement(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &mut VaultSecrets,
    prepared: PreparedRecoveryReplacement,
) -> Result<CryptoContext, SyncError> {
    let PreparedRecoveryReplacement {
        initial_vault_key,
        recovery_key,
        recovery_phrase,
    } = prepared;
    let result = rotate_registered_devices(
        store,
        prefix,
        secrets,
        &recovery_key,
        initial_vault_key,
        RegisteredRotation::ReplaceRecovery,
    )
    .await;
    drop(recovery_phrase);
    result
}

#[derive(Clone, Copy)]
enum RegisteredRotation<'a> {
    Rotate,
    Revoke(&'a str),
    ReplaceRecovery,
}

async fn rotate_registered_devices(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &mut VaultSecrets,
    recovery_key: &RecoveryKey,
    mut initial_vault_key: Option<VaultKey>,
    rotation: RegisteredRotation<'_>,
) -> Result<CryptoContext, SyncError> {
    for _ in 0..MAX_KEYSET_ATTEMPTS {
        let (mut manifest, version) = match fetch_authorized_manifest(store, prefix, secrets).await
        {
            Ok(remote) => remote,
            Err(SyncError::KeysetChanged) => {
                refresh_security(store, prefix, secrets).await?;
                continue;
            }
            Err(error) => return Err(error),
        };

        if let RegisteredRotation::Revoke(alias) = rotation
            && !manifest.devices.contains_key(alias)
        {
            if manifest.revoked_devices.contains_key(alias) {
                return Ok(secrets.context().clone());
            }
            return Err(SyncError::Pairing("unknown device alias".into()));
        }
        if !matches!(rotation, RegisteredRotation::ReplaceRecovery) {
            verify_current_recovery_key(store, prefix, secrets, recovery_key).await?;
        }

        let candidate_context = next_keyset_context(secrets.context())?;
        let candidate_key = match initial_vault_key.take() {
            Some(key) => key,
            None => VaultKey::generate()?,
        };
        rewrap_active_entries(
            &mut manifest,
            secrets.vault_key(),
            secrets.context(),
            &candidate_key,
            &candidate_context,
        )?;
        if let RegisteredRotation::Revoke(alias) = rotation {
            let identity = manifest
                .devices
                .remove(alias)
                .ok_or_else(|| SyncError::Pairing("unknown device alias".into()))?;
            manifest.revoked_devices.insert(alias.to_string(), identity);
        }
        manifest.bump_revision()?;

        let mut envelopes = Vec::with_capacity(manifest.devices.len() + 1);
        for identity in manifest.devices.values() {
            let envelope = wrap_vault_key_for_device(
                &candidate_key,
                secrets.device_key_pair(),
                identity,
                &candidate_context,
            )?;
            envelopes.push((
                keyset_device_path(prefix, &candidate_context.keyset_id, &identity.alias),
                envelope.to_bytes()?,
            ));
        }
        let recovery =
            wrap_vault_key_for_recovery(&candidate_key, recovery_key, &candidate_context)?;
        envelopes.push((
            keyset_recovery_path(prefix, &candidate_context.keyset_id),
            recovery.to_bytes()?,
        ));
        for (path, bytes) in &envelopes {
            publish_immutable(store, path, bytes).await?;
        }

        let bytes = encode_encrypted_manifest(&manifest, &candidate_key, &candidate_context)?;
        match put_manifest(store, prefix, bytes, Some(version)).await? {
            ManifestWrite::Written => {
                secrets.rekey(candidate_key, candidate_context.clone());
                return Ok(candidate_context);
            }
            ManifestWrite::Conflict => continue,
        }
    }
    Err(SyncError::ManifestConflict {
        attempts: MAX_KEYSET_ATTEMPTS,
    })
}

fn next_keyset_context(current: &CryptoContext) -> Result<CryptoContext, SyncError> {
    let key_generation = current
        .key_generation
        .checked_add(1)
        .ok_or_else(|| SyncError::Recovery("key generation is exhausted".into()))?;
    Ok(CryptoContext::new(
        current.vault_id.clone(),
        random_identifier("keyset-")?,
        key_generation,
    ))
}

fn rewrap_active_entries(
    manifest: &mut Manifest,
    old_key: &VaultKey,
    old_context: &CryptoContext,
    new_key: &VaultKey,
    new_context: &CryptoContext,
) -> Result<(), SyncError> {
    for entry in manifest.entries.values_mut() {
        if entry.is_tombstone() {
            continue;
        }
        let encryption = entry.encryption.as_ref().ok_or_else(|| {
            SyncError::InvalidManifest("encrypted entry is missing object metadata".into())
        })?;
        entry.encryption = Some(rewrap_entry_encryption(
            encryption,
            old_key,
            old_context,
            new_key,
            new_context,
        )?);
    }
    Ok(())
}

async fn verify_current_recovery_key(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &VaultSecrets,
    recovery_key: &RecoveryKey,
) -> Result<(), SyncError> {
    let bytes = get_optional_bytes(
        store,
        &keyset_recovery_path(prefix, &secrets.context().keyset_id),
    )
    .await?
    .ok_or_else(|| SyncError::Recovery("current recovery envelope is missing".into()))?;
    let envelope = RecoveryEnvelope::from_bytes(&bytes)?;
    let unwrapped = unwrap_vault_key_from_recovery(&envelope, recovery_key, secrets.context())?;
    if constant_time_eq(unwrapped.as_bytes(), secrets.vault_key().as_bytes()) {
        Ok(())
    } else {
        Err(SyncError::AuthenticationFailed)
    }
}

/// Recovers a vault into a new Notas device identity and resets authorization to that device.
///
/// The supplied recovery key unwraps the current recovery envelope on every attempt, including
/// after concurrent rotations. File entries and tombstones are retained and active DEKs are
/// rewrapped to a fresh VMK without touching sealed objects. Every former device is revoked, and
/// only the recovered device receives a candidate-keyset envelope. The same recovery key wraps the
/// candidate recovery envelope. Success returns unlocked secrets only after the manifest CAS.
///
/// # Errors
///
/// Returns an error for an invalid new device UUID, wrong recovery key, malformed remote state,
/// immutable publication conflict, exhausted CAS retries, or storage and cryptographic failures.
pub async fn recover_vault(
    store: &dyn ObjectStore,
    prefix: &str,
    recovery_key: &RecoveryKey,
    new_device_id: &str,
) -> Result<VaultSecrets, SyncError> {
    uuid::Uuid::parse_str(new_device_id)
        .map_err(|_| SyncError::Recovery("invalid new device identifier".into()))?;
    let key_pair = DeviceKeyPair::generate()?;
    let identity = DeviceIdentity::new(new_device_id, &key_pair)?;

    for _ in 0..MAX_KEYSET_ATTEMPTS {
        let (bytes, version) = fetch_required_manifest(store, prefix).await?;
        let context = super::crypto::ManifestHeader::peek(&bytes)?.context();
        validate_remote_context(&context)?;
        let recovery_bytes =
            get_optional_bytes(store, &keyset_recovery_path(prefix, &context.keyset_id))
                .await?
                .ok_or_else(|| {
                    SyncError::Recovery("current recovery envelope is missing".into())
                })?;
        let recovery_envelope = RecoveryEnvelope::from_bytes(&recovery_bytes)?;
        let current_key =
            unwrap_vault_key_from_recovery(&recovery_envelope, recovery_key, &context)?;
        let mut manifest = decode_manifest_with_key(&bytes, &current_key, &context)?;
        if manifest.devices.contains_key(&identity.alias)
            || manifest.revoked_devices.contains_key(&identity.alias)
        {
            return Err(SyncError::Recovery(
                "recovered device alias collision".into(),
            ));
        }

        let candidate_context = next_keyset_context(&context)?;
        let candidate_key = VaultKey::generate()?;
        rewrap_active_entries(
            &mut manifest,
            &current_key,
            &context,
            &candidate_key,
            &candidate_context,
        )?;
        let former_devices = std::mem::take(&mut manifest.devices);
        manifest.revoked_devices.extend(former_devices);
        manifest
            .devices
            .insert(identity.alias.clone(), identity.clone());
        manifest.bump_revision()?;

        let device =
            wrap_vault_key_for_device(&candidate_key, &key_pair, &identity, &candidate_context)?;
        publish_immutable(
            store,
            &keyset_device_path(prefix, &candidate_context.keyset_id, &identity.alias),
            &device.to_bytes()?,
        )
        .await?;
        let recovery =
            wrap_vault_key_for_recovery(&candidate_key, recovery_key, &candidate_context)?;
        publish_immutable(
            store,
            &keyset_recovery_path(prefix, &candidate_context.keyset_id),
            &recovery.to_bytes()?,
        )
        .await?;

        let bytes = encode_encrypted_manifest(&manifest, &candidate_key, &candidate_context)?;
        match put_manifest(store, prefix, bytes, Some(version)).await? {
            ManifestWrite::Written => {
                return VaultSecrets::new(candidate_context, candidate_key, key_pair, identity);
            }
            ManifestWrite::Conflict => continue,
        }
    }
    Err(SyncError::ManifestConflict {
        attempts: MAX_KEYSET_ATTEMPTS,
    })
}
