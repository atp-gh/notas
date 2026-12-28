//! Cryptographic primitives for encrypted manifests, objects, and vault-key envelopes.

use std::borrow::Cow;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use bip39::Mnemonic;
use chacha20poly1305::{AeadInOut, KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::SyncError;

/// Public format identifier for an encrypted manifest.
pub const MANIFEST_FORMAT: &str = "notas-encrypted-manifest";
/// Schema version written to encrypted manifests.
pub const ENCRYPTED_MANIFEST_SCHEMA_VERSION: u32 = 2;
/// AEAD algorithm identifier used by JSON envelopes.
pub const XCHACHA20_POLY1305_ALGORITHM: &str = "XChaCha20-Poly1305";
/// Device envelope algorithm identifier.
pub const DEVICE_ENVELOPE_ALGORITHM: &str = "X25519-HKDF-SHA256-XChaCha20-Poly1305";
/// Current device envelope version.
pub const DEVICE_ENVELOPE_VERSION: u32 = 1;
/// Current recovery envelope version.
pub const RECOVERY_ENVELOPE_VERSION: u32 = 1;
/// Current per-object encryption version.
pub const OBJECT_ENCRYPTION_VERSION: u32 = 2;

pub(crate) const KEY_LEN: usize = 32;
pub(crate) const NONCE_LEN: usize = 24;
pub(crate) const TAG_LEN: usize = 16;
pub(crate) const WRAPPED_KEY_LEN: usize = KEY_LEN + TAG_LEN;
const HKDF_SALT: &[u8] = b"notas/s3-e2ee/hkdf-salt/v1";
const MANIFEST_KDF_DOMAIN: &[u8] = b"notas/s3-e2ee/manifest-key/v2";
const OBJECT_WRAP_KDF_DOMAIN: &[u8] = b"notas/s3-e2ee/object-wrap-key/v1";
const DEVICE_KDF_DOMAIN: &[u8] = b"notas/s3-e2ee/device-key/v1";
const RECOVERY_KDF_DOMAIN: &[u8] = b"notas/s3-e2ee/recovery-key/v1";
const MANIFEST_AAD_DOMAIN: &[u8] = b"notas/s3-e2ee/manifest-aad/v2";
const OBJECT_WRAP_AAD_DOMAIN: &[u8] = b"notas/s3-e2ee/object-wrap-aad/v1";
const DEVICE_AAD_DOMAIN: &[u8] = b"notas/s3-e2ee/device-aad/v1";
const RECOVERY_AAD_DOMAIN: &[u8] = b"notas/s3-e2ee/recovery-aad/v1";
const OBJECT_MAGIC: &[u8; 8] = b"NOTASOBJ";
const OBJECT_ALGORITHM_XCHACHA20_POLY1305: u8 = 1;
const V1_OBJECT_ENCRYPTION_VERSION: u32 = 1;
const OBJECT_METADATA_FIXED_LEN: usize = 8 + 8 + 32 + NONCE_LEN + 2 + 2;
const V2_OBJECT_HEADER_LEN: usize = 8 + 1 + 1 + NONCE_LEN;

/// Non-secret context that binds encrypted data to a vault keyset generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CryptoContext {
    /// Vault UUID or other stable vault identifier.
    pub vault_id: String,
    /// Keyset identifier used to locate device and recovery envelopes.
    pub keyset_id: String,
    /// Monotonically increasing vault key generation.
    pub key_generation: u64,
}

impl CryptoContext {
    /// Creates a cryptographic context.
    #[must_use]
    pub fn new(
        vault_id: impl Into<String>,
        keyset_id: impl Into<String>,
        key_generation: u64,
    ) -> Self {
        Self {
            vault_id: vault_id.into(),
            keyset_id: keyset_id.into(),
            key_generation,
        }
    }
}

/// A 256-bit vault master key. The key is zeroized on drop and cannot be cloned.
pub struct VaultKey([u8; KEY_LEN]);

impl VaultKey {
    /// Generates a vault key using the operating system CSPRNG.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Crypto`] if the operating system random source fails.
    pub fn generate() -> Result<Self, SyncError> {
        Ok(Self(random_array()?))
    }

    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for VaultKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VaultKey([redacted])")
    }
}

impl Drop for VaultKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for VaultKey {}

/// A 256-bit symmetric recovery key. The key is zeroized on drop and cannot be cloned.
pub struct RecoveryKey([u8; KEY_LEN]);

impl RecoveryKey {
    /// Generates an independent recovery key using the operating system CSPRNG.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Crypto`] if the operating system random source fails.
    pub fn generate() -> Result<Self, SyncError> {
        Ok(Self(random_array()?))
    }

    fn as_bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for RecoveryKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RecoveryKey([redacted])")
    }
}

impl Drop for RecoveryKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for RecoveryKey {}

/// An owned X25519 static device keypair. The private key is zeroized on drop.
pub struct DeviceKeyPair(StaticSecret);

impl DeviceKeyPair {
    /// Generates a device keypair using the operating system CSPRNG.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Crypto`] if the operating system random source fails.
    pub fn generate() -> Result<Self, SyncError> {
        Ok(Self(StaticSecret::from(random_array()?)))
    }

    /// Returns the non-secret X25519 public key bytes.
    #[must_use]
    pub fn public_key(&self) -> [u8; KEY_LEN] {
        PublicKey::from(&self.0).to_bytes()
    }

    pub(crate) fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(StaticSecret::from(bytes))
    }

    pub(crate) fn as_bytes(&self) -> &[u8; KEY_LEN] {
        self.0.as_bytes()
    }
}

impl fmt::Debug for DeviceKeyPair {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DeviceKeyPair([redacted])")
    }
}

/// Non-secret metadata for a paired device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceIdentity {
    /// Random display alias assigned during pairing.
    pub alias: String,
    /// Existing persistent Notas device UUID string.
    pub device_id: String,
    /// X25519 static public key bytes.
    pub public_key: [u8; KEY_LEN],
    /// Pairing time as seconds since the Unix epoch.
    pub paired_at: i64,
    /// Unique pairing operation identifier.
    pub pairing_id: String,
}

impl DeviceIdentity {
    /// Creates a new pairing identity for an existing Notas device identifier.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Crypto`] if randomness fails or the system clock is before the Unix epoch.
    pub fn new(device_id: impl Into<String>, key_pair: &DeviceKeyPair) -> Result<Self, SyncError> {
        let random = random_array::<16>()?;
        let paired_at = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| SyncError::Crypto("system clock is before the Unix epoch".into()))?
                .as_secs(),
        )
        .map_err(|_| SyncError::Crypto("pairing timestamp does not fit in i64".into()))?;
        Ok(Self {
            alias: format!("device-{:032x}", u128::from_be_bytes(random)),
            device_id: device_id.into(),
            public_key: key_pair.public_key(),
            paired_at,
            pairing_id: uuid::Uuid::now_v7().to_string(),
        })
    }
}

/// A recovery phrase containing 256 bits of entropy. It is never persisted by this module.
pub struct RecoveryPhrase(Zeroizing<String>);

impl RecoveryPhrase {
    /// Exposes the phrase for the one-time recovery display flow.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for RecoveryPhrase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RecoveryPhrase([redacted])")
    }
}

/// Generates a 24-word English BIP39 recovery phrase from 256 random bits.
///
/// # Errors
///
/// Returns [`SyncError::Crypto`] if randomness or mnemonic construction fails.
pub fn generate_recovery_phrase() -> Result<RecoveryPhrase, SyncError> {
    let entropy = Zeroizing::new(random_array::<KEY_LEN>()?);
    let mnemonic = Mnemonic::from_entropy(&entropy[..])
        .map_err(|_| SyncError::Crypto("failed to encode recovery entropy".into()))?;
    Ok(RecoveryPhrase(Zeroizing::new(mnemonic.to_string())))
}

/// Parses a 24-word English BIP39 phrase and validates its checksum.
///
/// # Errors
///
/// Returns [`SyncError::InvalidRecoveryPhrase`] for unknown words, a wrong word count, or a bad checksum.
pub fn parse_recovery_phrase(phrase: &str) -> Result<RecoveryKey, SyncError> {
    let mnemonic = phrase
        .parse::<Mnemonic>()
        .map_err(|_| SyncError::InvalidRecoveryPhrase)?;
    let (entropy, entropy_len) = mnemonic.to_entropy_array();
    if entropy_len != KEY_LEN {
        return Err(SyncError::InvalidRecoveryPhrase);
    }
    let entropy = Zeroizing::new(entropy);
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&entropy[..KEY_LEN]);
    Ok(RecoveryKey(key))
}

/// Per-entry encryption metadata stored inside the encrypted manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryEncryption {
    /// Wrapped-DEK format version.
    pub version: u32,
    /// BLAKE3 hex digest of the complete sealed object bytes.
    pub object_hash: String,
    /// Base64-encoded XChaCha20-Poly1305 object nonce.
    pub nonce: String,
    /// Base64-encoded nonce used to wrap the random object DEK.
    pub wrap_nonce: String,
    /// Base64-encoded wrapped DEK and authentication tag.
    pub wrapped_dek: String,
}

/// Result of sealing an object for content-addressed storage.
pub struct SealedObject {
    /// Complete compact binary object envelope, including its authentication tag.
    pub bytes: Vec<u8>,
    /// BLAKE3 hex digest of `bytes`.
    pub object_hash: String,
    /// Wrapped DEK material for the corresponding manifest entry.
    pub encryption: EntryEncryption,
}

/// Public encrypted-manifest metadata available without a vault key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestHeader {
    /// Vault identifier.
    pub vault_id: String,
    /// Vault key generation.
    pub key_generation: u64,
    /// Keyset identifier.
    pub keyset_id: String,
    /// Random manifest nonce.
    pub nonce: [u8; NONCE_LEN],
}

impl ManifestHeader {
    /// Parses and validates public metadata without decrypting the manifest.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed JSON, unsupported format/schema/algorithm, or invalid field lengths.
    pub fn peek(bytes: &[u8]) -> Result<Self, SyncError> {
        parse_manifest_envelope(bytes).map(|envelope| envelope.header)
    }

    /// Returns the keyset context identified by this header.
    #[must_use]
    pub fn context(&self) -> CryptoContext {
        CryptoContext::new(
            self.vault_id.clone(),
            self.keyset_id.clone(),
            self.key_generation,
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestEnvelope<'a> {
    #[serde(borrow)]
    format: Cow<'a, str>,
    schema: u32,
    #[serde(borrow)]
    algorithm: Cow<'a, str>,
    #[serde(borrow)]
    vault_id: Cow<'a, str>,
    key_generation: u64,
    #[serde(borrow)]
    keyset_id: Cow<'a, str>,
    #[serde(borrow)]
    nonce: Cow<'a, str>,
    #[serde(borrow)]
    ciphertext: Cow<'a, str>,
}

/// Encrypts logical manifest bytes into the public JSON v2 envelope.
///
/// # Errors
///
/// Returns an error if randomness, key derivation, encryption, or JSON serialization fails.
pub fn seal_manifest(
    logical_manifest: &[u8],
    vault_key: &VaultKey,
    context: &CryptoContext,
) -> Result<Vec<u8>, SyncError> {
    let nonce = random_array::<NONCE_LEN>()?;
    let header = ManifestHeader {
        vault_id: context.vault_id.clone(),
        key_generation: context.key_generation,
        keyset_id: context.keyset_id.clone(),
        nonce,
    };
    let key = derive_context_key(vault_key.as_bytes(), MANIFEST_KDF_DOMAIN, context)?;
    let aad = manifest_aad(&header)?;
    let ciphertext = aead_encrypt(&key[..], &nonce, &aad, logical_manifest)?;
    let envelope = ManifestEnvelope {
        format: Cow::Borrowed(MANIFEST_FORMAT),
        schema: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
        algorithm: Cow::Borrowed(XCHACHA20_POLY1305_ALGORITHM),
        vault_id: Cow::Owned(header.vault_id),
        key_generation: header.key_generation,
        keyset_id: Cow::Owned(header.keyset_id),
        nonce: Cow::Owned(encode_base64(nonce)),
        ciphertext: Cow::Owned(encode_base64(ciphertext)),
    };
    serde_json::to_vec(&envelope)
        .map_err(|_| SyncError::Crypto("failed to serialize encrypted manifest".into()))
}

/// Authenticates and decrypts a v2 manifest for an expected keyset context.
///
/// # Errors
///
/// Returns [`SyncError::AuthenticationFailed`] for a wrong key or tampering, and
/// [`SyncError::CryptoContextMismatch`] for a valid envelope from another context.
pub fn open_manifest(
    bytes: &[u8],
    vault_key: &VaultKey,
    expected_context: &CryptoContext,
) -> Result<Vec<u8>, SyncError> {
    parse_manifest_envelope(bytes)?.open(vault_key, expected_context)
}

/// A versioned static-static X25519 envelope containing a wrapped vault key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceKeyEnvelope {
    /// Envelope format version.
    pub version: u32,
    /// Key agreement, KDF, and AEAD algorithm identifier.
    pub algorithm: String,
    /// Vault identifier.
    pub vault_id: String,
    /// Vault key generation.
    pub key_generation: u64,
    /// Keyset identifier.
    pub keyset_id: String,
    /// Recipient's random pairing alias; persistent device UUIDs are never exposed here.
    pub recipient_alias: String,
    /// Sender's base64-encoded X25519 public key.
    pub sender_public_key: String,
    /// Recipient's base64-encoded X25519 public key.
    pub recipient_public_key: String,
    /// Base64-encoded random wrapping nonce.
    pub nonce: String,
    /// Base64-encoded wrapped vault key and authentication tag.
    pub ciphertext: String,
}

impl DeviceKeyEnvelope {
    /// Encodes this envelope as strict JSON.
    ///
    /// # Errors
    ///
    /// Returns an error if envelope fields are malformed or JSON serialization fails.
    pub fn to_bytes(&self) -> Result<Vec<u8>, SyncError> {
        self.validate()?;
        serde_json::to_vec(self)
            .map_err(|_| SyncError::Crypto("failed to serialize device envelope".into()))
    }

    /// Decodes and validates a strict JSON device envelope.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed JSON, unsupported versions/algorithms, or invalid field lengths.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SyncError> {
        let envelope: Self = serde_json::from_slice(bytes)
            .map_err(|_| SyncError::InvalidEncryptedData("invalid device envelope JSON".into()))?;
        envelope.validate()?;
        Ok(envelope)
    }

    fn validate(&self) -> Result<DeviceEnvelopeParts, SyncError> {
        if self.version != DEVICE_ENVELOPE_VERSION {
            return Err(SyncError::UnsupportedCryptoVersion {
                kind: "device envelope",
                found: self.version,
                supported: DEVICE_ENVELOPE_VERSION,
            });
        }
        if self.algorithm != DEVICE_ENVELOPE_ALGORITHM {
            return Err(SyncError::InvalidEncryptedData(
                "unsupported device envelope algorithm".into(),
            ));
        }
        let parts = DeviceEnvelopeParts {
            sender_public_key: decode_fixed("device sender public key", &self.sender_public_key)?,
            recipient_public_key: decode_fixed(
                "device recipient public key",
                &self.recipient_public_key,
            )?,
            nonce: decode_fixed("device envelope nonce", &self.nonce)?,
            ciphertext: decode_base64("device envelope ciphertext", &self.ciphertext)?,
        };
        if parts.ciphertext.len() != WRAPPED_KEY_LEN {
            return Err(SyncError::InvalidEncryptedData(
                "invalid device wrapped-key length".into(),
            ));
        }
        Ok(parts)
    }
}

struct DeviceEnvelopeParts {
    sender_public_key: [u8; KEY_LEN],
    recipient_public_key: [u8; KEY_LEN],
    nonce: [u8; NONCE_LEN],
    ciphertext: Vec<u8>,
}

/// Wraps a vault key for a recipient device using static-static X25519.
///
/// # Errors
///
/// Returns an error for non-contributory key agreement, randomness failure, or encryption failure.
pub fn wrap_vault_key_for_device(
    vault_key: &VaultKey,
    sender: &DeviceKeyPair,
    recipient: &DeviceIdentity,
    context: &CryptoContext,
) -> Result<DeviceKeyEnvelope, SyncError> {
    let sender_public_key = sender.public_key();
    let shared = sender
        .0
        .diffie_hellman(&PublicKey::from(recipient.public_key));
    if !shared.was_contributory() {
        return Err(SyncError::AuthenticationFailed);
    }
    let nonce = random_array::<NONCE_LEN>()?;
    let mut envelope = DeviceKeyEnvelope {
        version: DEVICE_ENVELOPE_VERSION,
        algorithm: DEVICE_ENVELOPE_ALGORITHM.into(),
        vault_id: context.vault_id.clone(),
        key_generation: context.key_generation,
        keyset_id: context.keyset_id.clone(),
        recipient_alias: recipient.alias.clone(),
        sender_public_key: encode_base64(sender_public_key),
        recipient_public_key: encode_base64(recipient.public_key),
        nonce: encode_base64(nonce),
        ciphertext: String::new(),
    };
    let key = derive_device_key(
        shared.as_bytes(),
        context,
        &sender_public_key,
        &recipient.public_key,
    )?;
    let aad = device_aad(&envelope, &sender_public_key, &recipient.public_key, &nonce)?;
    let ciphertext = aead_encrypt(&key[..], &nonce, &aad, vault_key.as_bytes())?;
    envelope.ciphertext = encode_base64(ciphertext);
    Ok(envelope)
}

/// Unwraps a device envelope with the recipient's static private key.
///
/// The expected context should come from the current public manifest header.
///
/// # Errors
///
/// Returns [`SyncError::AuthenticationFailed`] for the wrong recipient key or tampering.
pub fn unwrap_vault_key_for_device(
    envelope: &DeviceKeyEnvelope,
    recipient: &DeviceKeyPair,
    expected_context: &CryptoContext,
) -> Result<VaultKey, SyncError> {
    let parts = envelope.validate()?;
    if recipient.public_key() != parts.recipient_public_key {
        return Err(SyncError::AuthenticationFailed);
    }
    let context = CryptoContext::new(
        envelope.vault_id.clone(),
        envelope.keyset_id.clone(),
        envelope.key_generation,
    );
    let shared = recipient
        .0
        .diffie_hellman(&PublicKey::from(parts.sender_public_key));
    if !shared.was_contributory() {
        return Err(SyncError::AuthenticationFailed);
    }
    let key = derive_device_key(
        shared.as_bytes(),
        &context,
        &parts.sender_public_key,
        &parts.recipient_public_key,
    )?;
    let aad = device_aad(
        envelope,
        &parts.sender_public_key,
        &parts.recipient_public_key,
        &parts.nonce,
    )?;
    let plaintext = Zeroizing::new(aead_decrypt(
        &key[..],
        &parts.nonce,
        &aad,
        &parts.ciphertext,
    )?);
    let vault_key = vault_key_from_plaintext(&plaintext)?;
    if &context != expected_context {
        return Err(SyncError::CryptoContextMismatch);
    }
    Ok(vault_key)
}

/// A versioned symmetric recovery envelope containing a wrapped vault key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryEnvelope {
    /// Envelope format version.
    pub version: u32,
    /// AEAD algorithm identifier.
    pub algorithm: String,
    /// Vault identifier.
    pub vault_id: String,
    /// Vault key generation.
    pub key_generation: u64,
    /// Keyset identifier.
    pub keyset_id: String,
    /// Base64-encoded random wrapping nonce.
    pub nonce: String,
    /// Base64-encoded wrapped vault key and authentication tag.
    pub ciphertext: String,
}

impl RecoveryEnvelope {
    /// Encodes this envelope as strict JSON.
    ///
    /// # Errors
    ///
    /// Returns an error if envelope fields are malformed or JSON serialization fails.
    pub fn to_bytes(&self) -> Result<Vec<u8>, SyncError> {
        self.validate()?;
        serde_json::to_vec(self)
            .map_err(|_| SyncError::Crypto("failed to serialize recovery envelope".into()))
    }

    /// Decodes and validates a strict JSON recovery envelope.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed JSON, unsupported versions/algorithms, or invalid field lengths.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SyncError> {
        let envelope: Self = serde_json::from_slice(bytes).map_err(|_| {
            SyncError::InvalidEncryptedData("invalid recovery envelope JSON".into())
        })?;
        envelope.validate()?;
        Ok(envelope)
    }

    fn validate(&self) -> Result<RecoveryEnvelopeParts, SyncError> {
        if self.version != RECOVERY_ENVELOPE_VERSION {
            return Err(SyncError::UnsupportedCryptoVersion {
                kind: "recovery envelope",
                found: self.version,
                supported: RECOVERY_ENVELOPE_VERSION,
            });
        }
        if self.algorithm != XCHACHA20_POLY1305_ALGORITHM {
            return Err(SyncError::InvalidEncryptedData(
                "unsupported recovery envelope algorithm".into(),
            ));
        }
        let parts = RecoveryEnvelopeParts {
            nonce: decode_fixed("recovery envelope nonce", &self.nonce)?,
            ciphertext: decode_base64("recovery envelope ciphertext", &self.ciphertext)?,
        };
        if parts.ciphertext.len() != WRAPPED_KEY_LEN {
            return Err(SyncError::InvalidEncryptedData(
                "invalid recovery wrapped-key length".into(),
            ));
        }
        Ok(parts)
    }
}

struct RecoveryEnvelopeParts {
    nonce: [u8; NONCE_LEN],
    ciphertext: Vec<u8>,
}

/// Wraps a vault key with a symmetric recovery key.
///
/// # Errors
///
/// Returns an error if randomness, key derivation, or encryption fails.
pub fn wrap_vault_key_for_recovery(
    vault_key: &VaultKey,
    recovery_key: &RecoveryKey,
    context: &CryptoContext,
) -> Result<RecoveryEnvelope, SyncError> {
    let nonce = random_array::<NONCE_LEN>()?;
    let mut envelope = RecoveryEnvelope {
        version: RECOVERY_ENVELOPE_VERSION,
        algorithm: XCHACHA20_POLY1305_ALGORITHM.into(),
        vault_id: context.vault_id.clone(),
        key_generation: context.key_generation,
        keyset_id: context.keyset_id.clone(),
        nonce: encode_base64(nonce),
        ciphertext: String::new(),
    };
    let key = derive_context_key(recovery_key.as_bytes(), RECOVERY_KDF_DOMAIN, context)?;
    let aad = recovery_aad(&envelope, &nonce)?;
    let ciphertext = aead_encrypt(&key[..], &nonce, &aad, vault_key.as_bytes())?;
    envelope.ciphertext = encode_base64(ciphertext);
    Ok(envelope)
}

/// Unwraps a recovery envelope using its symmetric recovery key.
///
/// # Errors
///
/// Returns [`SyncError::AuthenticationFailed`] for a wrong recovery key or tampering.
pub fn unwrap_vault_key_from_recovery(
    envelope: &RecoveryEnvelope,
    recovery_key: &RecoveryKey,
    expected_context: &CryptoContext,
) -> Result<VaultKey, SyncError> {
    let parts = envelope.validate()?;
    let context = CryptoContext::new(
        envelope.vault_id.clone(),
        envelope.keyset_id.clone(),
        envelope.key_generation,
    );
    let key = derive_context_key(recovery_key.as_bytes(), RECOVERY_KDF_DOMAIN, &context)?;
    let aad = recovery_aad(envelope, &parts.nonce)?;
    let plaintext = Zeroizing::new(aead_decrypt(
        &key[..],
        &parts.nonce,
        &aad,
        &parts.ciphertext,
    )?);
    let vault_key = vault_key_from_plaintext(&plaintext)?;
    if &context != expected_context {
        return Err(SyncError::CryptoContextMismatch);
    }
    Ok(vault_key)
}

#[derive(Debug)]
struct ObjectHeader {
    context: CryptoContext,
    plaintext_hash: [u8; KEY_LEN],
    plaintext_size: u64,
    nonce: [u8; NONCE_LEN],
}

/// Key that wraps per-object data encryption keys under one vault keyset context.
///
/// Deriving it performs HKDF-SHA256, so a sync pass derives it once and reuses it for every
/// uploaded or downloaded object instead of re-deriving the same key per object.
pub(crate) struct ObjectWrapKey(Zeroizing<[u8; KEY_LEN]>);

impl ObjectWrapKey {
    pub(crate) fn derive(vault_key: &VaultKey, context: &CryptoContext) -> Result<Self, SyncError> {
        Ok(Self(derive_context_key(
            vault_key.as_bytes(),
            OBJECT_WRAP_KDF_DOMAIN,
            context,
        )?))
    }
}

/// Encrypts an object with a random DEK and returns a compact binary envelope.
///
/// `plaintext_hash` is the caller-supplied BLAKE3 hex digest, avoiding a second hash pass during upload.
///
/// # Errors
///
/// Returns an error for an invalid hash, oversized identifiers, randomness failure, or encryption failure.
pub fn seal_object(
    plaintext: &[u8],
    plaintext_hash: &str,
    vault_key: &VaultKey,
    context: &CryptoContext,
) -> Result<SealedObject, SyncError> {
    seal_object_inner(plaintext, plaintext_hash, Some(vault_key), context, None)
}

pub(crate) fn seal_object_with_wrap_key(
    plaintext: &[u8],
    plaintext_hash: &str,
    context: &CryptoContext,
    wrap_key: &ObjectWrapKey,
) -> Result<SealedObject, SyncError> {
    seal_object_inner(plaintext, plaintext_hash, None, context, Some(wrap_key))
}

fn seal_object_inner(
    plaintext: &[u8],
    plaintext_hash: &str,
    vault_key: Option<&VaultKey>,
    context: &CryptoContext,
    prederived_wrap_key: Option<&ObjectWrapKey>,
) -> Result<SealedObject, SyncError> {
    let plaintext_hash = parse_blake3_hash(plaintext_hash)?;
    let plaintext_size = u64::try_from(plaintext.len())
        .map_err(|_| SyncError::Crypto("object size does not fit in u64".into()))?;
    let nonce = random_array::<NONCE_LEN>()?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(V2_OBJECT_HEADER_LEN));
    bytes.extend_from_slice(OBJECT_MAGIC);
    bytes.push(OBJECT_ENCRYPTION_VERSION as u8);
    bytes.push(OBJECT_ALGORITHM_XCHACHA20_POLY1305);
    bytes.extend_from_slice(&nonce);
    let metadata = Zeroizing::new(encode_object_metadata_parts(
        context,
        &plaintext_hash,
        plaintext_size,
        &nonce,
    )?);
    let header_len = bytes.len();
    bytes.reserve(metadata.len() + plaintext.len() + TAG_LEN);
    bytes.extend_from_slice(&metadata);
    bytes.extend_from_slice(plaintext);

    let dek = Zeroizing::new(random_array::<KEY_LEN>()?);
    let cipher = new_cipher(&dek[..])?;
    let (public_header, message) = bytes.split_at_mut(header_len);
    let tag = cipher
        .encrypt_inout_detached(&XNonce::from(nonce), public_header, message.into())
        .map_err(|_| SyncError::Crypto("object encryption failed".into()))?;
    bytes.extend_from_slice(tag.as_slice());
    let bytes = std::mem::take(&mut *bytes);

    let object_hash = blake3::hash(&bytes);
    let object_hash_hex = object_hash.to_hex().to_string();
    let wrap_nonce = random_array::<NONCE_LEN>()?;
    let mut encryption = EntryEncryption {
        version: OBJECT_ENCRYPTION_VERSION,
        object_hash: object_hash_hex.clone(),
        nonce: encode_base64(nonce),
        wrap_nonce: encode_base64(wrap_nonce),
        wrapped_dek: String::new(),
    };
    let derived_wrap_key;
    let wrap_key = match prederived_wrap_key {
        Some(wrap_key) => wrap_key,
        None => {
            let Some(vault_key) = vault_key else {
                return Err(SyncError::Crypto(
                    "missing vault key for object wrap".into(),
                ));
            };
            derived_wrap_key = ObjectWrapKey::derive(vault_key, context)?;
            &derived_wrap_key
        }
    };
    let wrap_aad = object_wrap_aad(
        encryption.version,
        object_hash.as_bytes(),
        &nonce,
        context,
        &wrap_nonce,
    )?;
    let wrapped_dek = aead_encrypt(&wrap_key.0[..], &wrap_nonce, &wrap_aad, &dek[..])?;
    encryption.wrapped_dek = encode_base64(wrapped_dek);

    Ok(SealedObject {
        bytes,
        object_hash: object_hash_hex,
        encryption,
    })
}

/// Authenticates, unwraps, and decrypts an object, checking its plaintext BLAKE3 hash and size.
///
/// Paths are deliberately excluded from authentication so renames do not require re-encryption.
///
/// # Errors
///
/// Returns [`SyncError::AuthenticationFailed`] for wrong keys or tampering, and
/// [`SyncError::PlaintextHashMismatch`] or [`SyncError::PlaintextSizeMismatch`] for mismatched
/// expectations. `expected_context` is the current wrapping context; the authenticated object
/// header may retain an older keyset generation after [`rewrap_entry_encryption`].
pub fn open_object(
    object_bytes: &[u8],
    expected_plaintext_hash: &str,
    expected_plaintext_size: u64,
    encryption: &EntryEncryption,
    vault_key: &VaultKey,
    expected_context: &CryptoContext,
) -> Result<Vec<u8>, SyncError> {
    open_object_inner(
        object_bytes,
        expected_plaintext_hash,
        expected_plaintext_size,
        encryption,
        Some(vault_key),
        expected_context,
        None,
    )
}

pub(crate) fn open_object_with_wrap_key(
    object_bytes: &[u8],
    expected_plaintext_hash: &str,
    expected_plaintext_size: u64,
    encryption: &EntryEncryption,
    expected_context: &CryptoContext,
    wrap_key: &ObjectWrapKey,
) -> Result<Vec<u8>, SyncError> {
    open_object_inner(
        object_bytes,
        expected_plaintext_hash,
        expected_plaintext_size,
        encryption,
        None,
        expected_context,
        Some(wrap_key),
    )
}

fn open_object_inner(
    object_bytes: &[u8],
    expected_plaintext_hash: &str,
    expected_plaintext_size: u64,
    encryption: &EntryEncryption,
    vault_key: Option<&VaultKey>,
    expected_context: &CryptoContext,
    prederived_wrap_key: Option<&ObjectWrapKey>,
) -> Result<Vec<u8>, SyncError> {
    let expected_plaintext_hash = parse_blake3_hash(expected_plaintext_hash)?;
    let entry = parse_entry_encryption(encryption)?;
    let parsed = parse_object(object_bytes)?;
    if parsed.version() != encryption.version {
        return Err(SyncError::InvalidEncryptedData(
            "object and entry encryption versions differ".into(),
        ));
    }
    let public_nonce = parsed.nonce();
    if public_nonce != entry.nonce {
        return Err(SyncError::AuthenticationFailed);
    }
    let header_len = parsed.public_header_len();
    let derived_wrap_key;
    let wrap_key = match prederived_wrap_key {
        Some(wrap_key) => wrap_key,
        None => {
            let Some(vault_key) = vault_key else {
                return Err(SyncError::Crypto(
                    "missing vault key for object wrap".into(),
                ));
            };
            derived_wrap_key = ObjectWrapKey::derive(vault_key, expected_context)?;
            &derived_wrap_key
        }
    };
    let wrap_aad = object_wrap_aad(
        encryption.version,
        &entry.object_hash,
        &entry.nonce,
        expected_context,
        &entry.wrap_nonce,
    )?;
    let dek = Zeroizing::new(aead_decrypt(
        &wrap_key.0[..],
        &entry.wrap_nonce,
        &wrap_aad,
        &entry.wrapped_dek,
    )?);
    if dek.len() != KEY_LEN {
        return Err(SyncError::InvalidEncryptedData(
            "invalid unwrapped object DEK length".into(),
        ));
    }
    let (header, mut plaintext) = match parsed {
        ParsedObject::V1 {
            header, ciphertext, ..
        } => {
            let plaintext = Zeroizing::new(aead_decrypt(
                &dek[..],
                &header.nonce,
                &object_bytes[..header_len],
                ciphertext,
            )?);
            (header, plaintext)
        }
        ParsedObject::V2 { ciphertext, .. } => {
            let mut payload = Zeroizing::new(aead_decrypt(
                &dek[..],
                &public_nonce,
                &object_bytes[..header_len],
                ciphertext,
            )?);
            let mut metadata_cursor = &payload[..];
            let header = take_object_metadata(&mut metadata_cursor)?;
            if header.nonce != public_nonce {
                return Err(SyncError::AuthenticationFailed);
            }
            let metadata_len = payload.len() - metadata_cursor.len();
            payload[..metadata_len].zeroize();
            drop(payload.drain(..metadata_len));
            (header, payload)
        }
    };

    if blake3::hash(object_bytes).as_bytes() != &entry.object_hash {
        return Err(SyncError::AuthenticationFailed);
    }
    if header.context.vault_id != expected_context.vault_id {
        return Err(SyncError::CryptoContextMismatch);
    }
    let actual_size = u64::try_from(plaintext.len())
        .map_err(|_| SyncError::Crypto("object size does not fit in u64".into()))?;
    if actual_size != header.plaintext_size || actual_size != expected_plaintext_size {
        return Err(SyncError::PlaintextSizeMismatch {
            expected: expected_plaintext_size,
            actual: actual_size,
        });
    }
    let actual_hash = blake3::hash(&plaintext);
    if actual_hash.as_bytes() != &header.plaintext_hash
        || actual_hash.as_bytes() != &expected_plaintext_hash
    {
        return Err(SyncError::PlaintextHashMismatch);
    }
    Ok(std::mem::take(&mut *plaintext))
}

/// Rewraps an object's existing DEK under a rotated vault key without re-encrypting the object.
///
/// The object hash, object nonce, version, and sealed object bytes remain unchanged. A fresh wrap
/// nonce is always generated, and all entry fields are authenticated before the DEK is reused.
///
/// # Errors
///
/// Returns [`SyncError::AuthenticationFailed`] if the old key or entry is invalid, or another
/// [`SyncError`] for malformed fields, randomness failure, or encryption failure.
pub fn rewrap_entry_encryption(
    encryption: &EntryEncryption,
    old_key: &VaultKey,
    old_context: &CryptoContext,
    new_key: &VaultKey,
    new_context: &CryptoContext,
) -> Result<EntryEncryption, SyncError> {
    let entry = parse_entry_encryption(encryption)?;
    let old_wrap_key = derive_context_key(old_key.as_bytes(), OBJECT_WRAP_KDF_DOMAIN, old_context)?;
    let old_aad = object_wrap_aad(
        encryption.version,
        &entry.object_hash,
        &entry.nonce,
        old_context,
        &entry.wrap_nonce,
    )?;
    let dek = Zeroizing::new(aead_decrypt(
        &old_wrap_key[..],
        &entry.wrap_nonce,
        &old_aad,
        &entry.wrapped_dek,
    )?);
    if dek.len() != KEY_LEN {
        return Err(SyncError::InvalidEncryptedData(
            "invalid unwrapped object DEK length".into(),
        ));
    }

    let wrap_nonce = random_array::<NONCE_LEN>()?;
    let mut rewrapped = encryption.clone();
    rewrapped.wrap_nonce = encode_base64(wrap_nonce);
    let new_wrap_key = derive_context_key(new_key.as_bytes(), OBJECT_WRAP_KDF_DOMAIN, new_context)?;
    let new_aad = object_wrap_aad(
        rewrapped.version,
        &entry.object_hash,
        &entry.nonce,
        new_context,
        &wrap_nonce,
    )?;
    let wrapped_dek = aead_encrypt(&new_wrap_key[..], &wrap_nonce, &new_aad, &dek[..])?;
    rewrapped.wrapped_dek = encode_base64(wrapped_dek);
    Ok(rewrapped)
}

/// Parsed encrypted manifest envelope whose ciphertext has not been authenticated yet.
pub(crate) struct ParsedManifestEnvelope {
    pub(crate) header: ManifestHeader,
    ciphertext: Vec<u8>,
}

impl ParsedManifestEnvelope {
    pub(crate) fn open(
        self,
        vault_key: &VaultKey,
        expected_context: &CryptoContext,
    ) -> Result<Vec<u8>, SyncError> {
        let header = self.header;
        let context = header.context();
        let key = derive_context_key(vault_key.as_bytes(), MANIFEST_KDF_DOMAIN, &context)?;
        let aad = manifest_aad(&header)?;
        let mut plaintext = Zeroizing::new(aead_decrypt(
            &key[..],
            &header.nonce,
            &aad,
            &self.ciphertext,
        )?);
        if &context != expected_context {
            return Err(SyncError::CryptoContextMismatch);
        }
        Ok(std::mem::take(&mut *plaintext))
    }
}

pub(crate) fn parse_manifest_envelope(bytes: &[u8]) -> Result<ParsedManifestEnvelope, SyncError> {
    let envelope: ManifestEnvelope<'_> = serde_json::from_slice(bytes)
        .map_err(|_| SyncError::InvalidManifest("invalid encrypted manifest JSON".into()))?;
    if envelope.format != MANIFEST_FORMAT {
        return Err(SyncError::InvalidManifest(
            "unsupported encrypted manifest format".into(),
        ));
    }
    if envelope.schema != ENCRYPTED_MANIFEST_SCHEMA_VERSION {
        return Err(SyncError::UnsupportedSchema {
            found: envelope.schema,
            supported: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
        });
    }
    if envelope.algorithm != XCHACHA20_POLY1305_ALGORITHM {
        return Err(SyncError::InvalidManifest(
            "unsupported encrypted manifest algorithm".into(),
        ));
    }
    let nonce = decode_manifest_fixed("manifest nonce", &envelope.nonce)?;
    let ciphertext = STANDARD_NO_PAD
        .decode(envelope.ciphertext.as_bytes())
        .map_err(|_| SyncError::InvalidManifest("invalid manifest ciphertext encoding".into()))?;
    if ciphertext.len() < TAG_LEN {
        return Err(SyncError::InvalidManifest(
            "manifest ciphertext is shorter than its authentication tag".into(),
        ));
    }
    Ok(ParsedManifestEnvelope {
        header: ManifestHeader {
            vault_id: envelope.vault_id.into_owned(),
            key_generation: envelope.key_generation,
            keyset_id: envelope.keyset_id.into_owned(),
            nonce,
        },
        ciphertext,
    })
}

fn manifest_aad(header: &ManifestHeader) -> Result<Vec<u8>, SyncError> {
    let mut aad = Canonical::new(MANIFEST_AAD_DOMAIN);
    aad.string(MANIFEST_FORMAT)?;
    aad.u32(ENCRYPTED_MANIFEST_SCHEMA_VERSION);
    aad.string(XCHACHA20_POLY1305_ALGORITHM)?;
    aad.string(&header.vault_id)?;
    aad.u64(header.key_generation);
    aad.string(&header.keyset_id)?;
    aad.bytes(&header.nonce)?;
    Ok(aad.0)
}

fn device_aad(
    envelope: &DeviceKeyEnvelope,
    sender_public_key: &[u8; KEY_LEN],
    recipient_public_key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>, SyncError> {
    let mut aad = Canonical::new(DEVICE_AAD_DOMAIN);
    aad.u32(envelope.version);
    aad.string(&envelope.algorithm)?;
    aad.string(&envelope.vault_id)?;
    aad.u64(envelope.key_generation);
    aad.string(&envelope.keyset_id)?;
    aad.string(&envelope.recipient_alias)?;
    aad.bytes(sender_public_key)?;
    aad.bytes(recipient_public_key)?;
    aad.bytes(nonce)?;
    Ok(aad.0)
}

fn recovery_aad(
    envelope: &RecoveryEnvelope,
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>, SyncError> {
    let mut aad = Canonical::new(RECOVERY_AAD_DOMAIN);
    aad.u32(envelope.version);
    aad.string(&envelope.algorithm)?;
    aad.string(&envelope.vault_id)?;
    aad.u64(envelope.key_generation);
    aad.string(&envelope.keyset_id)?;
    aad.bytes(nonce)?;
    Ok(aad.0)
}

struct EntryEncryptionParts {
    object_hash: [u8; KEY_LEN],
    nonce: [u8; NONCE_LEN],
    wrap_nonce: [u8; NONCE_LEN],
    wrapped_dek: Vec<u8>,
}

fn parse_entry_encryption(encryption: &EntryEncryption) -> Result<EntryEncryptionParts, SyncError> {
    if encryption.version != V1_OBJECT_ENCRYPTION_VERSION
        && encryption.version != OBJECT_ENCRYPTION_VERSION
    {
        return Err(SyncError::UnsupportedCryptoVersion {
            kind: "object encryption",
            found: encryption.version,
            supported: OBJECT_ENCRYPTION_VERSION,
        });
    }
    let parts = EntryEncryptionParts {
        object_hash: parse_blake3_hash(&encryption.object_hash)?,
        nonce: decode_fixed("object nonce", &encryption.nonce)?,
        wrap_nonce: decode_fixed("object wrap nonce", &encryption.wrap_nonce)?,
        wrapped_dek: decode_base64("wrapped object DEK", &encryption.wrapped_dek)?,
    };
    if parts.wrapped_dek.len() != WRAPPED_KEY_LEN {
        return Err(SyncError::InvalidEncryptedData(
            "invalid wrapped object DEK length".into(),
        ));
    }
    Ok(parts)
}

fn object_wrap_aad(
    version: u32,
    object_hash: &[u8; KEY_LEN],
    object_nonce: &[u8; NONCE_LEN],
    context: &CryptoContext,
    wrap_nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>, SyncError> {
    let mut aad = Canonical::new(OBJECT_WRAP_AAD_DOMAIN);
    aad.u32(version);
    add_context(&mut aad, context)?;
    aad.bytes(object_hash)?;
    aad.bytes(object_nonce)?;
    aad.bytes(wrap_nonce)?;
    Ok(aad.0)
}

fn derive_device_key(
    shared_secret: &[u8; KEY_LEN],
    context: &CryptoContext,
    sender_public_key: &[u8; KEY_LEN],
    recipient_public_key: &[u8; KEY_LEN],
) -> Result<Zeroizing<[u8; KEY_LEN]>, SyncError> {
    let mut info = Canonical::new(DEVICE_KDF_DOMAIN);
    add_context(&mut info, context)?;
    info.bytes(sender_public_key)?;
    info.bytes(recipient_public_key)?;
    derive_key(shared_secret, &info.0)
}

fn derive_context_key(
    input_key: &[u8; KEY_LEN],
    domain: &'static [u8],
    context: &CryptoContext,
) -> Result<Zeroizing<[u8; KEY_LEN]>, SyncError> {
    let mut info = Canonical::new(domain);
    add_context(&mut info, context)?;
    derive_key(input_key, &info.0)
}

fn derive_key(input_key: &[u8], info: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>, SyncError> {
    let hkdf = Hkdf::<Sha256>::new(Some(HKDF_SALT), input_key);
    let mut output = Zeroizing::new([0u8; KEY_LEN]);
    hkdf.expand(info, &mut output[..])
        .map_err(|_| SyncError::Crypto("HKDF output length is invalid".into()))?;
    Ok(output)
}

fn add_context(aad: &mut Canonical, context: &CryptoContext) -> Result<(), SyncError> {
    aad.string(&context.vault_id)?;
    aad.u64(context.key_generation);
    aad.string(&context.keyset_id)?;
    Ok(())
}

pub(crate) struct Canonical(pub(crate) Vec<u8>);

impl Canonical {
    pub(crate) fn new(domain: &'static [u8]) -> Self {
        Self(domain.to_vec())
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) -> Result<(), SyncError> {
        let len = u64::try_from(bytes.len())
            .map_err(|_| SyncError::Crypto("canonical field is too large".into()))?;
        self.0.extend_from_slice(&len.to_be_bytes());
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    pub(crate) fn string(&mut self, string: &str) -> Result<(), SyncError> {
        self.bytes(string.as_bytes())
    }

    pub(crate) fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    pub(crate) fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
}

fn new_cipher(key: &[u8]) -> Result<XChaCha20Poly1305, SyncError> {
    if key.len() != KEY_LEN {
        return Err(SyncError::Crypto("invalid XChaCha20 key length".into()));
    }
    XChaCha20Poly1305::new_from_slice(key)
        .map_err(|_| SyncError::Crypto("invalid XChaCha20 key length".into()))
}

pub(crate) fn aead_encrypt(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let cipher = new_cipher(key)?;
    let mut buffer = Vec::with_capacity(plaintext.len() + TAG_LEN);
    buffer.extend_from_slice(plaintext);
    cipher
        .encrypt_in_place(&XNonce::from(*nonce), aad, &mut buffer)
        .map_err(|_| SyncError::Crypto("AEAD encryption failed".into()))?;
    Ok(buffer)
}

pub(crate) fn aead_decrypt(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    if ciphertext.len() < TAG_LEN {
        return Err(SyncError::AuthenticationFailed);
    }
    let cipher = new_cipher(key)?;
    let mut buffer = Zeroizing::new(ciphertext.to_vec());
    cipher
        .decrypt_in_place(&XNonce::from(*nonce), aad, &mut *buffer)
        .map_err(|_| SyncError::AuthenticationFailed)?;
    Ok(std::mem::take(&mut *buffer))
}

#[cfg(test)]
fn encode_object_metadata(header: &ObjectHeader) -> Result<Vec<u8>, SyncError> {
    encode_object_metadata_parts(
        &header.context,
        &header.plaintext_hash,
        header.plaintext_size,
        &header.nonce,
    )
}

fn encode_object_metadata_parts(
    context: &CryptoContext,
    plaintext_hash: &[u8; KEY_LEN],
    plaintext_size: u64,
    nonce: &[u8; NONCE_LEN],
) -> Result<Vec<u8>, SyncError> {
    let vault_id = context.vault_id.as_bytes();
    let keyset_id = context.keyset_id.as_bytes();
    let vault_id_len = u16::try_from(vault_id.len())
        .map_err(|_| SyncError::Crypto("vault identifier is too long".into()))?;
    let keyset_id_len = u16::try_from(keyset_id.len())
        .map_err(|_| SyncError::Crypto("keyset identifier is too long".into()))?;
    let mut bytes =
        Vec::with_capacity(OBJECT_METADATA_FIXED_LEN + vault_id.len() + keyset_id.len());
    bytes.extend_from_slice(&context.key_generation.to_be_bytes());
    bytes.extend_from_slice(&plaintext_size.to_be_bytes());
    bytes.extend_from_slice(plaintext_hash);
    bytes.extend_from_slice(nonce);
    bytes.extend_from_slice(&vault_id_len.to_be_bytes());
    bytes.extend_from_slice(&keyset_id_len.to_be_bytes());
    bytes.extend_from_slice(vault_id);
    bytes.extend_from_slice(keyset_id);
    Ok(bytes)
}

#[cfg(test)]
fn encode_v1_object_header(header: &ObjectHeader) -> Result<Vec<u8>, SyncError> {
    let metadata = encode_object_metadata(header)?;
    let mut bytes = Vec::with_capacity(OBJECT_MAGIC.len() + 2 + metadata.len());
    bytes.extend_from_slice(OBJECT_MAGIC);
    bytes.push(V1_OBJECT_ENCRYPTION_VERSION as u8);
    bytes.push(OBJECT_ALGORITHM_XCHACHA20_POLY1305);
    bytes.extend_from_slice(&metadata);
    Ok(bytes)
}

enum ParsedObject<'a> {
    V1 {
        header: ObjectHeader,
        public_header_len: usize,
        ciphertext: &'a [u8],
    },
    V2 {
        nonce: [u8; NONCE_LEN],
        public_header_len: usize,
        ciphertext: &'a [u8],
    },
}

impl ParsedObject<'_> {
    fn version(&self) -> u32 {
        match self {
            Self::V1 { .. } => V1_OBJECT_ENCRYPTION_VERSION,
            Self::V2 { .. } => OBJECT_ENCRYPTION_VERSION,
        }
    }

    fn nonce(&self) -> [u8; NONCE_LEN] {
        match self {
            Self::V1 { header, .. } => header.nonce,
            Self::V2 { nonce, .. } => *nonce,
        }
    }

    fn public_header_len(&self) -> usize {
        match self {
            Self::V1 {
                public_header_len, ..
            }
            | Self::V2 {
                public_header_len, ..
            } => *public_header_len,
        }
    }
}

enum ObjectVersion {
    V1,
    V2,
}

fn parse_object(bytes: &[u8]) -> Result<ParsedObject<'_>, SyncError> {
    let mut cursor = bytes;
    if take(&mut cursor, OBJECT_MAGIC.len())? != OBJECT_MAGIC {
        return Err(SyncError::InvalidEncryptedData(
            "invalid object envelope magic".into(),
        ));
    }
    let version = match take_array::<1>(&mut cursor)?[0] {
        1 => ObjectVersion::V1,
        2 => ObjectVersion::V2,
        found => {
            return Err(SyncError::UnsupportedCryptoVersion {
                kind: "object envelope",
                found: u32::from(found),
                supported: OBJECT_ENCRYPTION_VERSION,
            });
        }
    };
    let algorithm = take_array::<1>(&mut cursor)?[0];
    if algorithm != OBJECT_ALGORITHM_XCHACHA20_POLY1305 {
        return Err(SyncError::InvalidEncryptedData(
            "unsupported object envelope algorithm".into(),
        ));
    }
    match version {
        ObjectVersion::V1 => {
            let header = take_object_metadata(&mut cursor)?;
            let public_header_len = bytes.len() - cursor.len();
            if cursor.len() < TAG_LEN {
                return Err(SyncError::InvalidEncryptedData(
                    "object ciphertext is shorter than its authentication tag".into(),
                ));
            }
            Ok(ParsedObject::V1 {
                header,
                public_header_len,
                ciphertext: cursor,
            })
        }
        ObjectVersion::V2 => {
            let nonce = take_array(&mut cursor)?;
            let public_header_len = bytes.len() - cursor.len();
            if cursor.len() < TAG_LEN {
                return Err(SyncError::InvalidEncryptedData(
                    "object ciphertext is shorter than its authentication tag".into(),
                ));
            }
            Ok(ParsedObject::V2 {
                nonce,
                public_header_len,
                ciphertext: cursor,
            })
        }
    }
}

fn take_object_metadata(cursor: &mut &[u8]) -> Result<ObjectHeader, SyncError> {
    let key_generation = u64::from_be_bytes(take_array(cursor)?);
    let plaintext_size = u64::from_be_bytes(take_array(cursor)?);
    let plaintext_hash = take_array(cursor)?;
    let nonce = take_array(cursor)?;
    let vault_id_len = usize::from(u16::from_be_bytes(take_array(cursor)?));
    let keyset_id_len = usize::from(u16::from_be_bytes(take_array(cursor)?));
    let vault_id = std::str::from_utf8(take(cursor, vault_id_len)?)
        .map_err(|_| SyncError::InvalidEncryptedData("object vault ID is not UTF-8".into()))?
        .to_owned();
    let keyset_id = std::str::from_utf8(take(cursor, keyset_id_len)?)
        .map_err(|_| SyncError::InvalidEncryptedData("object keyset ID is not UTF-8".into()))?
        .to_owned();
    Ok(ObjectHeader {
        context: CryptoContext::new(vault_id, keyset_id, key_generation),
        plaintext_hash,
        plaintext_size,
        nonce,
    })
}

fn take<'a>(cursor: &mut &'a [u8], len: usize) -> Result<&'a [u8], SyncError> {
    if cursor.len() < len {
        return Err(SyncError::InvalidEncryptedData(
            "truncated object envelope".into(),
        ));
    }
    let (head, tail) = cursor.split_at(len);
    *cursor = tail;
    Ok(head)
}

fn take_array<const N: usize>(cursor: &mut &[u8]) -> Result<[u8; N], SyncError> {
    take(cursor, N)?.try_into().map_err(|_| {
        SyncError::InvalidEncryptedData("invalid fixed-length object header field".into())
    })
}

fn vault_key_from_plaintext(plaintext: &[u8]) -> Result<VaultKey, SyncError> {
    let bytes: [u8; KEY_LEN] = plaintext.try_into().map_err(|_| {
        SyncError::InvalidEncryptedData("invalid unwrapped vault key length".into())
    })?;
    Ok(VaultKey(bytes))
}

fn parse_blake3_hash(hex: &str) -> Result<[u8; KEY_LEN], SyncError> {
    let hash = blake3::Hash::from_hex(hex)
        .map_err(|_| SyncError::InvalidEncryptedData("invalid BLAKE3 hex digest".into()))?;
    Ok(*hash.as_bytes())
}

pub(crate) fn random_array<const N: usize>() -> Result<[u8; N], SyncError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| SyncError::Crypto("operating system random source failed".into()))?;
    Ok(bytes)
}

pub(crate) fn encode_base64(bytes: impl AsRef<[u8]>) -> String {
    STANDARD_NO_PAD.encode(bytes)
}

pub(crate) fn decode_base64(kind: &str, encoded: &str) -> Result<Vec<u8>, SyncError> {
    STANDARD_NO_PAD
        .decode(encoded)
        .map_err(|_| SyncError::InvalidEncryptedData(format!("invalid {kind} encoding")))
}

pub(crate) fn decode_fixed<const N: usize>(
    kind: &str,
    encoded: &str,
) -> Result<[u8; N], SyncError> {
    decode_base64(kind, encoded)?
        .try_into()
        .map_err(|_| SyncError::InvalidEncryptedData(format!("invalid {kind} length")))
}

fn decode_manifest_fixed<const N: usize>(kind: &str, encoded: &str) -> Result<[u8; N], SyncError> {
    STANDARD_NO_PAD
        .decode(encoded)
        .map_err(|_| SyncError::InvalidManifest(format!("invalid {kind} encoding")))?
        .try_into()
        .map_err(|_| SyncError::InvalidManifest(format!("invalid {kind} length")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> CryptoContext {
        CryptoContext::new("vault-test", "keyset-test", 7)
    }

    fn paired_device(device_id: &str) -> (DeviceKeyPair, DeviceIdentity) {
        let pair = DeviceKeyPair::generate().unwrap();
        let identity = DeviceIdentity::new(device_id, &pair).unwrap();
        (pair, identity)
    }

    fn flip_last_base64_byte(value: &mut serde_json::Value, field: &str) {
        let encoded = value[field].as_str().unwrap();
        let mut decoded = STANDARD_NO_PAD.decode(encoded).unwrap();
        let last = decoded.last_mut().unwrap();
        *last ^= 1;
        value[field] = STANDARD_NO_PAD.encode(decoded).into();
    }

    fn seal_v1_object(
        plaintext: &[u8],
        plaintext_hash: &str,
        vault_key: &VaultKey,
        context: &CryptoContext,
    ) -> SealedObject {
        let header = ObjectHeader {
            context: context.clone(),
            plaintext_hash: parse_blake3_hash(plaintext_hash).unwrap(),
            plaintext_size: plaintext.len() as u64,
            nonce: random_array().unwrap(),
        };
        let nonce = header.nonce;
        let mut bytes = encode_v1_object_header(&header).unwrap();
        let header_len = bytes.len();
        bytes.extend_from_slice(plaintext);
        let dek = Zeroizing::new(random_array::<KEY_LEN>().unwrap());
        let cipher = new_cipher(&dek[..]).unwrap();
        let (public_header, message) = bytes.split_at_mut(header_len);
        let tag = cipher
            .encrypt_inout_detached(&XNonce::from(nonce), public_header, message.into())
            .unwrap();
        bytes.extend_from_slice(tag.as_slice());
        let object_hash = blake3::hash(&bytes);
        let wrap_nonce = random_array::<NONCE_LEN>().unwrap();
        let mut encryption = EntryEncryption {
            version: V1_OBJECT_ENCRYPTION_VERSION,
            object_hash: object_hash.to_hex().to_string(),
            nonce: encode_base64(nonce),
            wrap_nonce: encode_base64(wrap_nonce),
            wrapped_dek: String::new(),
        };
        let wrap_key =
            derive_context_key(vault_key.as_bytes(), OBJECT_WRAP_KDF_DOMAIN, context).unwrap();
        let wrap_aad = object_wrap_aad(
            encryption.version,
            object_hash.as_bytes(),
            &nonce,
            context,
            &wrap_nonce,
        )
        .unwrap();
        let wrapped_dek = aead_encrypt(&wrap_key[..], &wrap_nonce, &wrap_aad, &dek[..]).unwrap();
        encryption.wrapped_dek = encode_base64(wrapped_dek);
        SealedObject {
            bytes,
            object_hash: object_hash.to_hex().to_string(),
            encryption,
        }
    }

    #[test]
    fn xchacha20_poly1305_matches_draft_standard_vector() {
        // draft-irtf-cfrg-xchacha, Appendix A.1.
        const KEY: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d,
            0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b,
            0x9c, 0x9d, 0x9e, 0x9f,
        ];
        const NONCE: [u8; 24] = [
            0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x4c, 0x4d,
            0x4e, 0x4f, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57,
        ];
        const AAD: &[u8] = &[
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        const PLAINTEXT: &[u8] = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        const EXPECTED: &[u8] = &[
            0xbd, 0x6d, 0x17, 0x9d, 0x3e, 0x83, 0xd4, 0x3b, 0x95, 0x76, 0x57, 0x94, 0x93, 0xc0,
            0xe9, 0x39, 0x57, 0x2a, 0x17, 0x00, 0x25, 0x2b, 0xfa, 0xcc, 0xbe, 0xd2, 0x90, 0x2c,
            0x21, 0x39, 0x6c, 0xbb, 0x73, 0x1c, 0x7f, 0x1b, 0x0b, 0x4a, 0xa6, 0x44, 0x0b, 0xf3,
            0xa8, 0x2f, 0x4e, 0xda, 0x7e, 0x39, 0xae, 0x64, 0xc6, 0x70, 0x8c, 0x54, 0xc2, 0x16,
            0xcb, 0x96, 0xb7, 0x2e, 0x12, 0x13, 0xb4, 0x52, 0x2f, 0x8c, 0x9b, 0xa4, 0x0d, 0xb5,
            0xd9, 0x45, 0xb1, 0x1b, 0x69, 0xb9, 0x82, 0xc1, 0xbb, 0x9e, 0x3f, 0x3f, 0xac, 0x2b,
            0xc3, 0x69, 0x48, 0x8f, 0x76, 0xb2, 0x38, 0x35, 0x65, 0xd3, 0xff, 0xf9, 0x21, 0xf9,
            0x66, 0x4c, 0x97, 0x63, 0x7d, 0xa9, 0x76, 0x88, 0x12, 0xf6, 0x15, 0xc6, 0x8b, 0x13,
            0xb5, 0x2e, 0xc0, 0x87, 0x59, 0x24, 0xc1, 0xc7, 0x98, 0x79, 0x47, 0xde, 0xaf, 0xd8,
            0x78, 0x0a, 0xcf, 0x49,
        ];

        let encrypted = aead_encrypt(&KEY, &NONCE, AAD, PLAINTEXT).unwrap();
        assert_eq!(encrypted, EXPECTED);
        assert_eq!(
            aead_decrypt(&KEY, &NONCE, AAD, &encrypted).unwrap(),
            PLAINTEXT
        );
    }

    #[test]
    fn manifest_round_trip_is_randomized_and_peekable() {
        let key = VaultKey::generate().unwrap();
        let context = context();
        let logical = br#"{"entries":{"note.md":{"hash":"abc"}}}"#;

        let first = seal_manifest(logical, &key, &context).unwrap();
        let second = seal_manifest(logical, &key, &context).unwrap();

        assert_ne!(first, second);
        assert_eq!(ManifestHeader::peek(&first).unwrap().context(), context);
        assert_eq!(open_manifest(&first, &key, &context).unwrap(), logical);
        assert_eq!(open_manifest(&second, &key, &context).unwrap(), logical);
    }

    #[test]
    fn manifest_wrong_key_and_tampering_have_generic_authentication_failure() {
        let key = VaultKey::generate().unwrap();
        let wrong_key = VaultKey::generate().unwrap();
        let context = context();
        let sealed = seal_manifest(b"secret manifest", &key, &context).unwrap();

        let wrong_key_error = open_manifest(&sealed, &wrong_key, &context).unwrap_err();
        assert!(matches!(wrong_key_error, SyncError::AuthenticationFailed));

        let mut json: serde_json::Value = serde_json::from_slice(&sealed).unwrap();
        flip_last_base64_byte(&mut json, "ciphertext");
        let tampered = serde_json::to_vec(&json).unwrap();
        let tamper_error = open_manifest(&tampered, &key, &context).unwrap_err();
        assert!(matches!(tamper_error, SyncError::AuthenticationFailed));
    }

    #[test]
    fn manifest_rejects_tampered_headers_and_future_versions() {
        let key = VaultKey::generate().unwrap();
        let context = context();
        let sealed = seal_manifest(b"secret manifest", &key, &context).unwrap();

        let mut header: serde_json::Value = serde_json::from_slice(&sealed).unwrap();
        header["vault_id"] = "another-vault".into();
        let tampered_header = serde_json::to_vec(&header).unwrap();
        assert!(matches!(
            open_manifest(&tampered_header, &key, &context),
            Err(SyncError::AuthenticationFailed)
        ));

        let mut version: serde_json::Value = serde_json::from_slice(&sealed).unwrap();
        version["schema"] = (ENCRYPTED_MANIFEST_SCHEMA_VERSION + 1).into();
        let future = serde_json::to_vec(&version).unwrap();
        assert!(matches!(
            ManifestHeader::peek(&future),
            Err(SyncError::UnsupportedSchema {
                found,
                supported: ENCRYPTED_MANIFEST_SCHEMA_VERSION
            }) if found == ENCRYPTED_MANIFEST_SCHEMA_VERSION + 1
        ));
    }

    #[test]
    fn object_round_trip_uses_fresh_deks_and_nonces() {
        let key = VaultKey::generate().unwrap();
        let context = context();
        let plaintext = b"renames do not change object encryption";
        let plaintext_hash = blake3::hash(plaintext).to_hex().to_string();

        let first = seal_object(plaintext, &plaintext_hash, &key, &context).unwrap();
        let second = seal_object(plaintext, &plaintext_hash, &key, &context).unwrap();

        assert_ne!(first.bytes, second.bytes);
        assert_ne!(first.object_hash, second.object_hash);
        assert_eq!(first.encryption.object_hash, first.object_hash);
        assert_eq!(
            open_object(
                &first.bytes,
                &plaintext_hash,
                plaintext.len() as u64,
                &first.encryption,
                &key,
                &context,
            )
            .unwrap(),
            plaintext
        );
    }

    #[test]
    fn v2_object_does_not_expose_the_plaintext_blake3_digest() {
        let key = VaultKey::generate().unwrap();
        let context = context();
        let plaintext = b"a dictionary-friendly known plaintext";
        let plaintext_hash = blake3::hash(plaintext);
        let plaintext_hash_hex = plaintext_hash.to_hex().to_string();

        let sealed = seal_object(plaintext, &plaintext_hash_hex, &key, &context).unwrap();

        assert_eq!(sealed.encryption.version, OBJECT_ENCRYPTION_VERSION);
        assert_eq!(sealed.bytes[OBJECT_MAGIC.len()], 2);
        assert!(
            !sealed
                .bytes
                .windows(KEY_LEN)
                .any(|window| window == plaintext_hash.as_bytes())
        );
        assert_eq!(
            open_object(
                &sealed.bytes,
                &plaintext_hash_hex,
                plaintext.len() as u64,
                &sealed.encryption,
                &key,
                &context,
            )
            .unwrap(),
            plaintext
        );
    }

    #[test]
    fn entry_rewrap_preserves_object_bytes_under_a_rotated_vault_key() {
        let old_key = VaultKey::generate().unwrap();
        let new_key = VaultKey::generate().unwrap();
        let old_context = context();
        let new_context = CryptoContext::new("vault-test", "keyset-two", 8);
        let plaintext = b"the same DEK survives vault key rotation";
        let plaintext_hash = blake3::hash(plaintext).to_hex().to_string();
        let sealed = seal_object(plaintext, &plaintext_hash, &old_key, &old_context).unwrap();

        let rewrapped = rewrap_entry_encryption(
            &sealed.encryption,
            &old_key,
            &old_context,
            &new_key,
            &new_context,
        )
        .unwrap();

        assert_eq!(rewrapped.version, sealed.encryption.version);
        assert_eq!(rewrapped.object_hash, sealed.encryption.object_hash);
        assert_eq!(rewrapped.nonce, sealed.encryption.nonce);
        assert_ne!(rewrapped.wrap_nonce, sealed.encryption.wrap_nonce);
        assert_ne!(rewrapped.wrapped_dek, sealed.encryption.wrapped_dek);
        assert_eq!(
            open_object(
                &sealed.bytes,
                &plaintext_hash,
                plaintext.len() as u64,
                &rewrapped,
                &new_key,
                &new_context,
            )
            .unwrap(),
            plaintext
        );
        assert!(matches!(
            open_object(
                &sealed.bytes,
                &plaintext_hash,
                plaintext.len() as u64,
                &rewrapped,
                &old_key,
                &old_context,
            ),
            Err(SyncError::AuthenticationFailed)
        ));
    }

    #[test]
    fn historical_v1_objects_open_and_rewrap_without_changing_version() {
        let old_key = VaultKey::generate().unwrap();
        let new_key = VaultKey::generate().unwrap();
        let old_context = context();
        let new_context = CryptoContext::new("vault-test", "keyset-two", 8);
        let plaintext = b"historical plaintext with a public v1 digest";
        let plaintext_hash = blake3::hash(plaintext).to_hex().to_string();
        let sealed = seal_v1_object(plaintext, &plaintext_hash, &old_key, &old_context);
        assert_eq!(
            open_object(
                &sealed.bytes,
                &plaintext_hash,
                plaintext.len() as u64,
                &sealed.encryption,
                &old_key,
                &old_context,
            )
            .unwrap(),
            plaintext
        );

        let rewrapped = rewrap_entry_encryption(
            &sealed.encryption,
            &old_key,
            &old_context,
            &new_key,
            &new_context,
        )
        .unwrap();

        assert_eq!(rewrapped.version, V1_OBJECT_ENCRYPTION_VERSION);
        assert_eq!(rewrapped.object_hash, sealed.encryption.object_hash);
        assert_eq!(rewrapped.nonce, sealed.encryption.nonce);
        assert_eq!(
            open_object(
                &sealed.bytes,
                &plaintext_hash,
                plaintext.len() as u64,
                &rewrapped,
                &new_key,
                &new_context,
            )
            .unwrap(),
            plaintext
        );
    }

    #[test]
    fn object_wrong_key_and_tampering_have_generic_authentication_failure() {
        let key = VaultKey::generate().unwrap();
        let wrong_key = VaultKey::generate().unwrap();
        let context = context();
        let plaintext = b"object plaintext";
        let plaintext_hash = blake3::hash(plaintext).to_hex().to_string();
        let sealed = seal_object(plaintext, &plaintext_hash, &key, &context).unwrap();

        assert!(matches!(
            open_object(
                &sealed.bytes,
                &plaintext_hash,
                plaintext.len() as u64,
                &sealed.encryption,
                &wrong_key,
                &context,
            ),
            Err(SyncError::AuthenticationFailed)
        ));

        let mut tampered = sealed.bytes.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(matches!(
            open_object(
                &tampered,
                &plaintext_hash,
                plaintext.len() as u64,
                &sealed.encryption,
                &key,
                &context,
            ),
            Err(SyncError::AuthenticationFailed)
        ));
    }

    #[test]
    fn object_checks_expected_plaintext_hash_and_size() {
        let key = VaultKey::generate().unwrap();
        let context = context();
        let plaintext = b"content checked after authentication";
        let plaintext_hash = blake3::hash(plaintext).to_hex().to_string();
        let wrong_hash = blake3::hash(b"different").to_hex().to_string();
        let sealed = seal_object(plaintext, &plaintext_hash, &key, &context).unwrap();

        assert!(matches!(
            open_object(
                &sealed.bytes,
                &plaintext_hash,
                plaintext.len() as u64 + 1,
                &sealed.encryption,
                &key,
                &context,
            ),
            Err(SyncError::PlaintextSizeMismatch { .. })
        ));
        assert!(matches!(
            open_object(
                &sealed.bytes,
                &wrong_hash,
                plaintext.len() as u64,
                &sealed.encryption,
                &key,
                &context,
            ),
            Err(SyncError::PlaintextHashMismatch)
        ));
    }

    #[test]
    fn object_rejects_header_tampering_and_future_versions() {
        let key = VaultKey::generate().unwrap();
        let context = context();
        let plaintext = b"authenticated public header";
        let plaintext_hash = blake3::hash(plaintext).to_hex().to_string();
        let sealed = seal_object(plaintext, &plaintext_hash, &key, &context).unwrap();

        let mut tampered_header = sealed.bytes.clone();
        tampered_header[18] ^= 1;
        assert!(matches!(
            open_object(
                &tampered_header,
                &plaintext_hash,
                plaintext.len() as u64,
                &sealed.encryption,
                &key,
                &context,
            ),
            Err(SyncError::AuthenticationFailed)
        ));

        let mut future = sealed.bytes.clone();
        future[OBJECT_MAGIC.len()] = OBJECT_ENCRYPTION_VERSION as u8 + 1;
        assert!(matches!(
            open_object(
                &future,
                &plaintext_hash,
                plaintext.len() as u64,
                &sealed.encryption,
                &key,
                &context,
            ),
            Err(SyncError::UnsupportedCryptoVersion {
                kind: "object envelope",
                found: 3,
                supported: OBJECT_ENCRYPTION_VERSION
            })
        ));
    }

    #[test]
    fn device_envelope_round_trip_and_wrong_recipient_failure() {
        let vault_key = VaultKey::generate().unwrap();
        let context = context();
        let (sender, _) = paired_device("sender");
        let recipient_device_id = "11111111-1111-4111-8111-111111111111";
        let (recipient, recipient_identity) = paired_device(recipient_device_id);
        let (wrong_recipient, _) = paired_device("wrong-recipient");
        assert_eq!(recipient_identity.alias.len(), "device-".len() + 32);
        let envelope =
            wrap_vault_key_for_device(&vault_key, &sender, &recipient_identity, &context).unwrap();
        assert_eq!(envelope.recipient_alias, recipient_identity.alias);
        let encoded = envelope.to_bytes().unwrap();
        assert!(
            !String::from_utf8(encoded.clone())
                .unwrap()
                .contains(&recipient_identity.device_id)
        );
        let decoded = DeviceKeyEnvelope::from_bytes(&encoded).unwrap();
        let unwrapped = unwrap_vault_key_for_device(&decoded, &recipient, &context).unwrap();
        let manifest = seal_manifest(b"device round trip", &vault_key, &context).unwrap();

        assert_eq!(
            open_manifest(&manifest, &unwrapped, &context).unwrap(),
            b"device round trip"
        );
        assert!(matches!(
            unwrap_vault_key_for_device(&decoded, &wrong_recipient, &context),
            Err(SyncError::AuthenticationFailed)
        ));
    }

    #[test]
    fn recovery_envelope_round_trip_and_wrong_key_failure() {
        let vault_key = VaultKey::generate().unwrap();
        let recovery_key = RecoveryKey::generate().unwrap();
        let wrong_recovery_key = RecoveryKey::generate().unwrap();
        let context = context();
        let envelope = wrap_vault_key_for_recovery(&vault_key, &recovery_key, &context).unwrap();
        let decoded = RecoveryEnvelope::from_bytes(&envelope.to_bytes().unwrap()).unwrap();
        let unwrapped = unwrap_vault_key_from_recovery(&decoded, &recovery_key, &context).unwrap();
        let manifest = seal_manifest(b"recovery round trip", &vault_key, &context).unwrap();

        assert_eq!(
            open_manifest(&manifest, &unwrapped, &context).unwrap(),
            b"recovery round trip"
        );
        assert!(matches!(
            unwrap_vault_key_from_recovery(&decoded, &wrong_recovery_key, &context),
            Err(SyncError::AuthenticationFailed)
        ));
    }

    #[test]
    fn recovery_phrase_round_trip_and_checksum_rejection() {
        let phrase = generate_recovery_phrase().unwrap();
        assert_eq!(phrase.as_str().split_whitespace().count(), 24);
        let recovery_key = parse_recovery_phrase(phrase.as_str()).unwrap();
        let vault_key = VaultKey::generate().unwrap();
        let context = context();
        let envelope = wrap_vault_key_for_recovery(&vault_key, &recovery_key, &context).unwrap();
        let reparsed_key = parse_recovery_phrase(phrase.as_str()).unwrap();
        let unwrapped = unwrap_vault_key_from_recovery(&envelope, &reparsed_key, &context).unwrap();
        let manifest = seal_manifest(b"phrase round trip", &vault_key, &context).unwrap();
        assert_eq!(
            open_manifest(&manifest, &unwrapped, &context).unwrap(),
            b"phrase round trip"
        );

        let invalid_checksum = format!("{}abandon", "abandon ".repeat(23));
        assert!(matches!(
            parse_recovery_phrase(&invalid_checksum),
            Err(SyncError::InvalidRecoveryPhrase)
        ));
    }

    #[test]
    fn secret_debug_output_is_redacted() {
        assert_eq!(
            format!("{:?}", VaultKey::generate().unwrap()),
            "VaultKey([redacted])"
        );
        assert_eq!(
            format!("{:?}", RecoveryKey::generate().unwrap()),
            "RecoveryKey([redacted])"
        );
        assert_eq!(
            format!("{:?}", DeviceKeyPair::generate().unwrap()),
            "DeviceKeyPair([redacted])"
        );
        assert_eq!(
            format!("{:?}", generate_recovery_phrase().unwrap()),
            "RecoveryPhrase([redacted])"
        );
    }
}
