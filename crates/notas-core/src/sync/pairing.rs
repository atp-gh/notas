//! Interactive device pairing, initial keyset publication, and device-key refresh.

use std::collections::HashMap;
use std::fmt;

use bip39::Mnemonic;
use object_store::ObjectStore;
use object_store::UpdateVersion;
use serde::{Deserialize, Serialize};

use super::SyncError;
use super::client::{
    ManifestWrite, fetch_manifest, get_optional_bytes, put_bytes_create, put_manifest,
};
use super::crypto::{
    CryptoContext, DeviceIdentity, DeviceKeyEnvelope, DeviceKeyPair, ManifestHeader, VaultKey,
    decode_fixed, encode_base64, open_manifest, random_array, seal_manifest,
    unwrap_vault_key_for_device, wrap_vault_key_for_device,
};
use super::engine::{decode_remote_manifest, validate_manifest};
use super::keystore::VaultSecrets;
use super::manifest::{Manifest, keyset_device_path, pairing_request_path, pairing_response_path};

/// Current public pairing-request format version.
pub const PAIRING_REQUEST_VERSION: u32 = 1;
/// Current public pairing-response format version.
pub const PAIRING_RESPONSE_VERSION: u32 = 1;
/// Pairing requests expire ten minutes after creation.
pub const PAIRING_EXPIRY_SECS: i64 = 10 * 60;
/// Number of English BIP39 words shown as the short authentication string.
pub const PAIRING_SAS_WORDS: usize = 6;

const SAS_DOMAIN: &str = "notas/s3-e2ee/pairing-sas/v1";
pub(crate) const MAX_KEYSET_ATTEMPTS: usize = 8;

fn pairing_error(message: &'static str) -> SyncError {
    SyncError::Pairing(message.into())
}

fn validate_vault_id(vault_id: &str) -> Result<(), SyncError> {
    uuid::Uuid::parse_str(vault_id)
        .map(|_| ())
        .map_err(|_| pairing_error("invalid vault identifier"))
}

fn has_random_suffix(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn validate_pairing_id(pairing_id: &str) -> Result<(), SyncError> {
    if has_random_suffix(pairing_id, "pair-") {
        Ok(())
    } else {
        Err(pairing_error("invalid pairing identifier"))
    }
}

fn validate_alias(alias: &str) -> Result<(), SyncError> {
    if has_random_suffix(alias, "device-") {
        Ok(())
    } else {
        Err(pairing_error("invalid device alias"))
    }
}

pub(crate) fn validate_remote_context(context: &CryptoContext) -> Result<(), SyncError> {
    uuid::Uuid::parse_str(&context.vault_id)
        .map_err(|_| SyncError::InvalidManifest("invalid vault identifier".into()))?;
    if context.key_generation == 0 {
        return Err(SyncError::InvalidManifest(
            "invalid key generation zero".into(),
        ));
    }
    if context.keyset_id.is_empty()
        || context.keyset_id.len() > 128
        || !context
            .keyset_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(SyncError::InvalidManifest(
            "invalid keyset identifier".into(),
        ));
    }
    Ok(())
}

pub(crate) fn random_identifier(prefix: &str) -> Result<String, SyncError> {
    Ok(format!(
        "{prefix}{:032x}",
        u128::from_be_bytes(random_array::<16>()?)
    ))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairingRequestWire {
    version: u32,
    vault_id: String,
    pairing_id: String,
    alias: String,
    public_key: String,
    created_at: i64,
    expires_at: i64,
}

/// A validated public pairing request. It contains no persistent device identifier or label.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingRequest {
    vault_id: String,
    pairing_id: String,
    alias: String,
    public_key: [u8; 32],
    created_at: i64,
    expires_at: i64,
    exact_bytes: Vec<u8>,
}

impl PairingRequest {
    /// Parses and strictly validates a public pairing request.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Pairing`] for malformed JSON, unknown fields, invalid identifiers,
    /// public-key lengths, versions, or timestamps.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SyncError> {
        let wire: PairingRequestWire = serde_json::from_slice(bytes)
            .map_err(|_| pairing_error("invalid pairing request JSON"))?;
        if wire.version != PAIRING_REQUEST_VERSION {
            return Err(SyncError::UnsupportedCryptoVersion {
                kind: "pairing request",
                found: wire.version,
                supported: PAIRING_REQUEST_VERSION,
            });
        }
        validate_vault_id(&wire.vault_id)?;
        validate_pairing_id(&wire.pairing_id)?;
        validate_alias(&wire.alias)?;
        let public_key = decode_fixed("pairing public key", &wire.public_key)?;
        if public_key == [0; 32] {
            return Err(pairing_error("invalid pairing public key"));
        }
        let expected_expiry = wire
            .created_at
            .checked_add(PAIRING_EXPIRY_SECS)
            .ok_or_else(|| pairing_error("invalid pairing timestamps"))?;
        if wire.created_at < 0 || wire.expires_at != expected_expiry {
            return Err(pairing_error("invalid pairing timestamps"));
        }
        Ok(Self {
            vault_id: wire.vault_id,
            pairing_id: wire.pairing_id,
            alias: wire.alias,
            public_key,
            created_at: wire.created_at,
            expires_at: wire.expires_at,
            exact_bytes: bytes.to_vec(),
        })
    }

    /// Returns the exact request bytes bound into the request hash and SAS.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.exact_bytes.clone()
    }

    /// Returns the vault identifier.
    #[must_use]
    pub fn vault_id(&self) -> &str {
        &self.vault_id
    }

    /// Returns the single-use random pairing identifier.
    #[must_use]
    pub fn pairing_id(&self) -> &str {
        &self.pairing_id
    }

    /// Returns the new device's random public alias.
    #[must_use]
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Returns the new device's X25519 public key.
    #[must_use]
    pub fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    /// Returns the request creation time in Unix seconds.
    #[must_use]
    pub fn created_at(&self) -> i64 {
        self.created_at
    }

    /// Returns the request expiration time in Unix seconds.
    #[must_use]
    pub fn expires_at(&self) -> i64 {
        self.expires_at
    }
}

impl fmt::Debug for PairingRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PairingRequest")
            .field("version", &PAIRING_REQUEST_VERSION)
            .field("vault_id", &self.vault_id)
            .field("pairing_id", &self.pairing_id)
            .field("alias", &self.alias)
            .field("public_key", &encode_base64(self.public_key))
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairingResponseWire {
    version: u32,
    pairing_id: String,
    request_hash: String,
    responder_alias: String,
    responder_public_key: String,
}

/// A validated public response binding an approver to the exact request bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingResponse {
    pairing_id: String,
    request_hash: [u8; 32],
    responder_alias: String,
    responder_public_key: [u8; 32],
}

impl PairingResponse {
    /// Parses and strictly validates a public pairing response.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed JSON, unknown fields, bad versions or identifiers, and
    /// invalid hash or public-key lengths.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SyncError> {
        let wire: PairingResponseWire = serde_json::from_slice(bytes)
            .map_err(|_| pairing_error("invalid pairing response JSON"))?;
        if wire.version != PAIRING_RESPONSE_VERSION {
            return Err(SyncError::UnsupportedCryptoVersion {
                kind: "pairing response",
                found: wire.version,
                supported: PAIRING_RESPONSE_VERSION,
            });
        }
        validate_pairing_id(&wire.pairing_id)?;
        validate_alias(&wire.responder_alias)?;
        let request_hash = decode_fixed("pairing request hash", &wire.request_hash)?;
        let responder_public_key =
            decode_fixed("pairing responder public key", &wire.responder_public_key)?;
        if responder_public_key == [0; 32] {
            return Err(pairing_error("invalid pairing responder public key"));
        }
        Ok(Self {
            pairing_id: wire.pairing_id,
            request_hash,
            responder_alias: wire.responder_alias,
            responder_public_key,
        })
    }

    /// Serializes the validated response fields in canonical field order.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Pairing`] if JSON serialization fails.
    pub fn to_bytes(&self) -> Result<Vec<u8>, SyncError> {
        serde_json::to_vec(&PairingResponseWire {
            version: PAIRING_RESPONSE_VERSION,
            pairing_id: self.pairing_id.clone(),
            request_hash: encode_base64(self.request_hash),
            responder_alias: self.responder_alias.clone(),
            responder_public_key: encode_base64(self.responder_public_key),
        })
        .map_err(|_| pairing_error("failed to serialize pairing response"))
    }

    /// Returns the pairing identifier.
    #[must_use]
    pub fn pairing_id(&self) -> &str {
        &self.pairing_id
    }

    /// Returns the BLAKE3 hash of the exact request bytes.
    #[must_use]
    pub fn request_hash(&self) -> &[u8; 32] {
        &self.request_hash
    }

    /// Returns the responding device's random alias.
    #[must_use]
    pub fn responder_alias(&self) -> &str {
        &self.responder_alias
    }

    /// Returns the responding device's X25519 public key.
    #[must_use]
    pub fn responder_public_key(&self) -> &[u8; 32] {
        &self.responder_public_key
    }
}

impl fmt::Debug for PairingResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PairingResponse")
            .field("version", &PAIRING_RESPONSE_VERSION)
            .field("pairing_id", &self.pairing_id)
            .field("request_hash", &encode_base64(self.request_hash))
            .field("responder_alias", &self.responder_alias)
            .field(
                "responder_public_key",
                &encode_base64(self.responder_public_key),
            )
            .finish()
    }
}

/// Six English BIP39 words used to authenticate a pairing interaction.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingSas {
    words: [String; PAIRING_SAS_WORDS],
}

impl PairingSas {
    /// Returns the six words in display order.
    #[must_use]
    pub fn words(&self) -> &[String; PAIRING_SAS_WORDS] {
        &self.words
    }

    /// Checks a user-presented SAS using normalized whitespace and constant-time comparison.
    #[must_use]
    pub fn verify(&self, presented: &str) -> bool {
        let presented = presented.split_whitespace().collect::<Vec<_>>().join(" ");
        constant_time_eq(self.to_string().as_bytes(), presented.as_bytes())
    }
}

impl fmt::Display for PairingSas {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.words.join(" "))
    }
}

impl fmt::Debug for PairingSas {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PairingSas([redacted])")
    }
}

pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

/// The request, response, and independently computed SAS shown by both devices.
#[derive(Clone, Debug)]
pub struct PairingChallenge {
    request: PairingRequest,
    response: PairingResponse,
    sas: PairingSas,
}

impl PairingChallenge {
    fn new(request: PairingRequest, response: PairingResponse) -> Result<Self, SyncError> {
        if request.pairing_id != response.pairing_id
            || blake3::hash(&request.exact_bytes).as_bytes() != &response.request_hash
        {
            return Err(pairing_error("pairing response does not bind the request"));
        }
        let response_bytes = response.to_bytes()?;
        let mut canonical = Vec::with_capacity(
            request.vault_id.len() + request.exact_bytes.len() + response_bytes.len() + 24,
        );
        append_canonical(&mut canonical, request.vault_id.as_bytes())?;
        append_canonical(&mut canonical, &request.exact_bytes)?;
        append_canonical(&mut canonical, &response_bytes)?;
        let digest = blake3::derive_key(SAS_DOMAIN, &canonical);
        let mnemonic = Mnemonic::from_entropy(&digest)
            .map_err(|_| SyncError::Crypto("failed to encode pairing SAS".into()))?;
        let phrase = mnemonic.to_string();
        if phrase.split_whitespace().count() != 24 {
            return Err(SyncError::Crypto(
                "unexpected pairing SAS mnemonic length".into(),
            ));
        }
        let words = phrase
            .split_whitespace()
            .take(PAIRING_SAS_WORDS)
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| SyncError::Crypto("failed to construct pairing SAS".into()))?;
        Ok(Self {
            request,
            response,
            sas: PairingSas { words },
        })
    }

    /// Returns the exact request participating in this challenge.
    #[must_use]
    pub fn request(&self) -> &PairingRequest {
        &self.request
    }

    /// Returns the response participating in this challenge.
    #[must_use]
    pub fn response(&self) -> &PairingResponse {
        &self.response
    }

    /// Returns the six-word short authentication string.
    #[must_use]
    pub fn sas(&self) -> &PairingSas {
        &self.sas
    }
}

fn append_canonical(output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), SyncError> {
    let length = u64::try_from(bytes.len())
        .map_err(|_| SyncError::Crypto("pairing SAS input is too large".into()))?;
    output.extend_from_slice(&length.to_be_bytes());
    output.extend_from_slice(bytes);
    Ok(())
}

/// Result of polling for an approver's public response.
#[derive(Clone, Debug)]
pub enum PairingPoll {
    /// No response has been published yet.
    Pending,
    /// A response is available and its SAS can be shown for local confirmation.
    Challenge(Box<PairingChallenge>),
}

/// Owns a new device's private key while pairing is awaiting confirmation.
///
/// This type is deliberately not cloneable or serializable. The caller must store it only in a
/// secure pending-session state and must not persist its private key in plaintext.
pub struct PendingPairing {
    request: PairingRequest,
    device_id: String,
    key_pair: Option<DeviceKeyPair>,
}

impl PendingPairing {
    /// Returns the public request published for this pending session.
    #[must_use]
    pub fn request(&self) -> &PairingRequest {
        &self.request
    }

    /// Polls the response object and computes this device's independent SAS.
    ///
    /// # Errors
    ///
    /// Returns an error for an expired request, malformed or mismatched responses, and storage
    /// failures. No key envelope is read or unwrapped by this method.
    pub async fn poll(
        &self,
        store: &dyn ObjectStore,
        prefix: &str,
        now: i64,
    ) -> Result<PairingPoll, SyncError> {
        ensure_request_active(&self.request, now)?;
        let Some(bytes) = get_optional_bytes(
            store,
            &pairing_response_path(prefix, &self.request.pairing_id),
        )
        .await?
        else {
            return Ok(PairingPoll::Pending);
        };
        let response = PairingResponse::from_bytes(&bytes)?;
        let challenge = PairingChallenge::new(self.request.clone(), response)?;
        Ok(PairingPoll::Challenge(Box::new(challenge)))
    }

    /// Unlocks the current keyset only after explicit local SAS confirmation.
    ///
    /// The pending key remains available for retry after an error. Success consumes the private
    /// key into [`VaultSecrets`] and verifies both the device alias and consumed pairing ID in the
    /// decrypted registry.
    ///
    /// # Errors
    ///
    /// Returns an error for SAS mismatch, expiration, missing or malformed key envelopes,
    /// authentication failures, storage failures, or an uncommitted pairing registry entry.
    pub async fn unlock(
        &mut self,
        store: &dyn ObjectStore,
        prefix: &str,
        challenge: &PairingChallenge,
        presented_sas: &str,
        now: i64,
    ) -> Result<VaultSecrets, SyncError> {
        if !challenge.sas.verify(presented_sas) {
            return Err(pairing_error("pairing SAS mismatch"));
        }
        if challenge.request != self.request {
            return Err(pairing_error(
                "pairing challenge belongs to another session",
            ));
        }
        ensure_request_active(&self.request, now)?;
        let key_pair = self
            .key_pair
            .as_ref()
            .ok_or_else(|| pairing_error("pairing session has already been unlocked"))?;
        let (bytes, _) = fetch_required_manifest(store, prefix).await?;
        let context = ManifestHeader::peek(&bytes)?.context();
        validate_remote_context(&context)?;
        if context.vault_id != self.request.vault_id {
            return Err(SyncError::VaultIdMismatch {
                local: self.request.vault_id.clone(),
                remote: context.vault_id,
            });
        }
        let envelope_bytes = get_optional_bytes(
            store,
            &keyset_device_path(prefix, &context.keyset_id, &self.request.alias),
        )
        .await?
        .ok_or_else(|| pairing_error("pairing key envelope is not yet available"))?;
        let envelope = DeviceKeyEnvelope::from_bytes(&envelope_bytes)?;
        if envelope.recipient_alias != self.request.alias {
            return Err(SyncError::AuthenticationFailed);
        }
        let vault_key = unwrap_vault_key_for_device(&envelope, key_pair, &context)?;
        let manifest = decode_manifest_with_key(&bytes, &vault_key, &context)?;
        let registered = manifest
            .devices
            .get(&self.request.alias)
            .ok_or_else(|| pairing_error("paired device is not yet registered"))?;
        if registered.public_key != self.request.public_key
            || registered.pairing_id != self.request.pairing_id
            || registered.paired_at != self.request.created_at
            || !manifest.used_pairing_ids.contains(&self.request.pairing_id)
        {
            return Err(pairing_error("paired device registry binding is invalid"));
        }
        let identity = DeviceIdentity {
            alias: self.request.alias.clone(),
            device_id: self.device_id.clone(),
            public_key: self.request.public_key,
            paired_at: self.request.created_at,
            pairing_id: self.request.pairing_id.clone(),
        };
        let key_pair = self
            .key_pair
            .take()
            .ok_or_else(|| pairing_error("pairing session has already been unlocked"))?;
        VaultSecrets::new(context, vault_key, key_pair, identity)
    }
}

impl fmt::Debug for PendingPairing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingPairing")
            .field("request", &self.request)
            .field("device_id", &self.device_id)
            .field("key_pair", &"[redacted]")
            .finish()
    }
}

/// Creates and publishes a single-use pairing request with a ten-minute expiry.
///
/// # Errors
///
/// Returns an error for invalid identifiers, randomness or storage failures, or an existing
/// request at the randomly generated path.
pub async fn begin_pairing(
    store: &dyn ObjectStore,
    prefix: &str,
    vault_id: &str,
    device_id: &str,
    now: i64,
) -> Result<PendingPairing, SyncError> {
    validate_vault_id(vault_id)?;
    uuid::Uuid::parse_str(device_id)
        .map_err(|_| pairing_error("invalid local device identifier"))?;
    let expires_at = now
        .checked_add(PAIRING_EXPIRY_SECS)
        .ok_or_else(|| pairing_error("invalid pairing timestamps"))?;
    if now < 0 {
        return Err(pairing_error("invalid pairing timestamps"));
    }
    let key_pair = DeviceKeyPair::generate()?;
    let request = PairingRequestWire {
        version: PAIRING_REQUEST_VERSION,
        vault_id: vault_id.to_string(),
        pairing_id: random_identifier("pair-")?,
        alias: random_identifier("device-")?,
        public_key: encode_base64(key_pair.public_key()),
        created_at: now,
        expires_at,
    };
    let bytes = serde_json::to_vec(&request)
        .map_err(|_| pairing_error("failed to serialize pairing request"))?;
    let request = PairingRequest::from_bytes(&bytes)?;
    if put_bytes_create(
        store,
        &pairing_request_path(prefix, &request.pairing_id),
        bytes,
    )
    .await?
        == ManifestWrite::Conflict
    {
        return Err(pairing_error("pairing request already exists"));
    }
    Ok(PendingPairing {
        request,
        device_id: device_id.to_string(),
        key_pair: Some(key_pair),
    })
}

/// Loads a pairing request by ID and rejects unknown or expired requests.
///
/// # Errors
///
/// Returns [`SyncError::Pairing`] when the request is unknown, expired, malformed, or not yet
/// valid, and propagates storage failures.
pub async fn load_pairing_request(
    store: &dyn ObjectStore,
    prefix: &str,
    pairing_id: &str,
    now: i64,
) -> Result<PairingRequest, SyncError> {
    validate_pairing_id(pairing_id)?;
    let bytes = get_optional_bytes(store, &pairing_request_path(prefix, pairing_id))
        .await?
        .ok_or_else(|| pairing_error("unknown pairing request"))?;
    let request = PairingRequest::from_bytes(&bytes)?;
    if request.pairing_id != pairing_id {
        return Err(pairing_error("pairing request identifier mismatch"));
    }
    ensure_request_active(&request, now)?;
    Ok(request)
}

fn ensure_request_active(request: &PairingRequest, now: i64) -> Result<(), SyncError> {
    if now < request.created_at {
        return Err(pairing_error("pairing request is not yet valid"));
    }
    if now >= request.expires_at {
        return Err(pairing_error("pairing request has expired"));
    }
    Ok(())
}

/// Publishes the approver's response and returns the SAS challenge for display.
///
/// No vault key is published by this step. The caller must obtain independent SAS confirmation
/// before calling [`approve_pairing`].
///
/// # Errors
///
/// Returns an error for replayed or expired requests, unauthorized approvers, response conflicts,
/// manifest/keyset changes, and storage or cryptographic failures.
pub async fn create_pairing_response(
    store: &dyn ObjectStore,
    prefix: &str,
    approver: &mut VaultSecrets,
    request: &PairingRequest,
    now: i64,
) -> Result<PairingChallenge, SyncError> {
    ensure_request_active(request, now)?;
    if request.vault_id != approver.context().vault_id {
        return Err(SyncError::VaultIdMismatch {
            local: approver.context().vault_id.clone(),
            remote: request.vault_id.clone(),
        });
    }
    refresh_security(store, prefix, approver).await?;
    let (manifest, _) = fetch_authorized_manifest(store, prefix, approver).await?;
    if manifest.used_pairing_ids.contains(&request.pairing_id) {
        return Err(pairing_error("pairing identifier has already been used"));
    }
    let response = PairingResponse {
        pairing_id: request.pairing_id.clone(),
        request_hash: *blake3::hash(&request.exact_bytes).as_bytes(),
        responder_alias: approver.device_identity().alias.clone(),
        responder_public_key: approver.device_identity().public_key,
    };
    let response_bytes = response.to_bytes()?;
    publish_immutable(
        store,
        &pairing_response_path(prefix, &request.pairing_id),
        &response_bytes,
    )
    .await
    .map_err(|error| match error {
        SyncError::KeysetPublicationConflict => {
            pairing_error("a different pairing response already exists")
        }
        other => other,
    })?;
    PairingChallenge::new(request.clone(), response)
}

/// Adds a device after explicit SAS confirmation and commits its registry entry with CAS.
///
/// The response must already have been returned by [`create_pairing_response`]. A caller should
/// pass the SAS independently presented by the other device, not automatically copy remote data.
/// Concurrent manifest updates are merged and retried; a keyset rotation is refreshed before a
/// retry. Success is returned only after the registry commit, or when that exact request is
/// already committed.
///
/// # Errors
///
/// Returns an error for SAS mismatch, expiration, replay, authorization or authentication
/// failures, immutable envelope conflicts, exhausted CAS retries, and storage failures.
pub async fn approve_pairing(
    store: &dyn ObjectStore,
    prefix: &str,
    approver: &mut VaultSecrets,
    challenge: &PairingChallenge,
    presented_sas: &str,
    now: i64,
) -> Result<(), SyncError> {
    if !challenge.sas.verify(presented_sas) {
        return Err(pairing_error("pairing SAS mismatch"));
    }
    let request = &challenge.request;
    if challenge.response.responder_alias != approver.device_identity().alias
        || challenge.response.responder_public_key != approver.device_identity().public_key
    {
        return Err(pairing_error(
            "pairing response belongs to another approver",
        ));
    }
    if request.vault_id != approver.context().vault_id {
        return Err(SyncError::VaultIdMismatch {
            local: approver.context().vault_id.clone(),
            remote: request.vault_id.clone(),
        });
    }

    let mut published_envelopes: HashMap<(String, String), Vec<u8>> = HashMap::new();
    for _ in 0..MAX_KEYSET_ATTEMPTS {
        let (mut manifest, version) = match fetch_authorized_manifest(store, prefix, approver).await
        {
            Ok(remote) => remote,
            Err(SyncError::KeysetChanged) => {
                refresh_security(store, prefix, approver).await?;
                continue;
            }
            Err(error) => return Err(error),
        };
        if manifest.used_pairing_ids.contains(&request.pairing_id) {
            let Some(identity) = manifest.devices.get(&request.alias) else {
                return Err(pairing_error("pairing identifier has already been used"));
            };
            if identity.public_key == request.public_key
                && identity.pairing_id == request.pairing_id
                && identity.paired_at == request.created_at
            {
                return Ok(());
            }
            return Err(pairing_error("pairing identifier has already been used"));
        }
        if manifest.devices.contains_key(&request.alias) {
            return Err(pairing_error("pairing alias is already registered"));
        }
        ensure_request_active(request, now)?;

        let identity = DeviceIdentity {
            alias: request.alias.clone(),
            device_id: request.alias.clone(),
            public_key: request.public_key,
            paired_at: request.created_at,
            pairing_id: request.pairing_id.clone(),
        };
        let context = approver.context().clone();
        let cache_key = (context.keyset_id.clone(), request.alias.clone());
        let envelope_bytes = if let Some(bytes) = published_envelopes.get(&cache_key) {
            bytes.clone()
        } else {
            let bytes = wrap_vault_key_for_device(
                approver.vault_key(),
                approver.device_key_pair(),
                &identity,
                &context,
            )?
            .to_bytes()?;
            published_envelopes.insert(cache_key.clone(), bytes.clone());
            bytes
        };
        manifest.devices.insert(identity.alias.clone(), identity);
        manifest.used_pairing_ids.insert(request.pairing_id.clone());
        manifest.bump_revision()?;
        publish_immutable(
            store,
            &keyset_device_path(prefix, &context.keyset_id, &request.alias),
            &envelope_bytes,
        )
        .await?;

        let bytes = encode_encrypted_manifest(&manifest, approver.vault_key(), &context)?;
        match put_manifest(store, prefix, bytes, Some(version)).await? {
            ManifestWrite::Written => return Ok(()),
            ManifestWrite::Conflict => continue,
        }
    }
    Err(SyncError::ManifestConflict {
        attempts: MAX_KEYSET_ATTEMPTS,
    })
}

/// Outcome of checking the public manifest header for a keyset change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecurityRefresh {
    /// The local context already names the current keyset.
    Unchanged,
    /// A newer keyset was unwrapped, authenticated, and adopted.
    Refreshed {
        /// Adopted keyset generation.
        key_generation: u64,
        /// Adopted immutable keyset identifier.
        keyset_id: String,
    },
}

/// Refreshes an offline device's vault key from its current-keyset envelope.
///
/// A matching context is a no-op. Lower generations and inconsistent keyset IDs are rejected. A
/// missing current device envelope, missing registry entry, or recipient mismatch returns
/// [`SyncError::DeviceRevoked`]. Local secrets are rekeyed only after the new manifest authenticates
/// and confirms authorization.
///
/// # Errors
///
/// Returns an error for rollback, revocation, malformed remote data, authentication failure, or
/// storage failure.
pub async fn refresh_security(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &mut VaultSecrets,
) -> Result<SecurityRefresh, SyncError> {
    let (bytes, _) = fetch_required_manifest(store, prefix).await?;
    let remote = ManifestHeader::peek(&bytes)?.context();
    validate_remote_context(&remote)?;
    let local = secrets.context();
    if remote.vault_id != local.vault_id {
        return Err(SyncError::VaultIdMismatch {
            local: local.vault_id.clone(),
            remote: remote.vault_id,
        });
    }
    if remote.key_generation < local.key_generation {
        return Err(SyncError::KeyGenerationRollback);
    }
    if &remote == local {
        return Ok(SecurityRefresh::Unchanged);
    }
    if remote.key_generation == local.key_generation || remote.keyset_id == local.keyset_id {
        return Err(SyncError::CryptoContextMismatch);
    }
    let envelope_bytes = get_optional_bytes(
        store,
        &keyset_device_path(prefix, &remote.keyset_id, &secrets.device_identity().alias),
    )
    .await?
    .ok_or(SyncError::DeviceRevoked)?;
    let envelope = DeviceKeyEnvelope::from_bytes(&envelope_bytes)?;
    if envelope.recipient_alias != secrets.device_identity().alias {
        return Err(SyncError::DeviceRevoked);
    }
    let vault_key = unwrap_vault_key_for_device(&envelope, secrets.device_key_pair(), &remote)?;
    let manifest = decode_manifest_with_key(&bytes, &vault_key, &remote)?;
    authorize_manifest(&manifest, &remote, secrets.device_identity())?;
    secrets.rekey(vault_key, remote.clone());
    Ok(SecurityRefresh::Refreshed {
        key_generation: remote.key_generation,
        keyset_id: remote.keyset_id,
    })
}

pub(crate) async fn fetch_required_manifest(
    store: &dyn ObjectStore,
    prefix: &str,
) -> Result<(Vec<u8>, UpdateVersion), SyncError> {
    fetch_manifest(store, prefix)
        .await?
        .ok_or(SyncError::MissingEncryptedManifest)
}

pub(crate) async fn fetch_authorized_manifest(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &VaultSecrets,
) -> Result<(Manifest, UpdateVersion), SyncError> {
    let (bytes, version) = fetch_required_manifest(store, prefix).await?;
    let (manifest, context) = decode_remote_manifest(&bytes, Some(secrets))?;
    let context = context.ok_or(SyncError::EncryptionRequired)?;
    validate_remote_context(&context)?;
    validate_manifest(&manifest)?;
    authorize_manifest(&manifest, &context, secrets.device_identity())?;
    Ok((manifest, version))
}

pub(crate) fn authorize_manifest(
    manifest: &Manifest,
    context: &CryptoContext,
    identity: &DeviceIdentity,
) -> Result<(), SyncError> {
    if manifest.vault_id != context.vault_id {
        return Err(SyncError::VaultIdMismatch {
            local: context.vault_id.clone(),
            remote: manifest.vault_id.clone(),
        });
    }
    let Some(authorized) = manifest.devices.get(&identity.alias) else {
        return Err(SyncError::DeviceRevoked);
    };
    if authorized.public_key != identity.public_key {
        return Err(SyncError::DeviceRevoked);
    }
    Ok(())
}

pub(crate) fn decode_manifest_with_key(
    bytes: &[u8],
    vault_key: &VaultKey,
    context: &CryptoContext,
) -> Result<Manifest, SyncError> {
    let plaintext = open_manifest(bytes, vault_key, context)?;
    let manifest = serde_json::from_slice(&plaintext)
        .map_err(|_| SyncError::InvalidManifest("failed to parse encrypted manifest".into()))?;
    validate_manifest(&manifest)?;
    if manifest.vault_id != context.vault_id {
        return Err(SyncError::VaultIdMismatch {
            local: context.vault_id.clone(),
            remote: manifest.vault_id,
        });
    }
    Ok(manifest)
}

pub(crate) fn encode_encrypted_manifest(
    manifest: &Manifest,
    vault_key: &VaultKey,
    context: &CryptoContext,
) -> Result<Vec<u8>, SyncError> {
    validate_manifest(manifest)?;
    let logical = serde_json::to_vec(manifest)
        .map_err(|_| SyncError::Other("failed to serialize manifest".into()))?;
    seal_manifest(&logical, vault_key, context)
}

pub(crate) async fn publish_immutable(
    store: &dyn ObjectStore,
    path: &object_store::path::Path,
    bytes: &[u8],
) -> Result<(), SyncError> {
    match put_bytes_create(store, path, bytes.to_vec()).await? {
        ManifestWrite::Written => Ok(()),
        ManifestWrite::Conflict => {
            let existing = get_optional_bytes(store, path)
                .await?
                .ok_or(SyncError::KeysetPublicationConflict)?;
            if existing == bytes {
                Ok(())
            } else {
                Err(SyncError::KeysetPublicationConflict)
            }
        }
    }
}
