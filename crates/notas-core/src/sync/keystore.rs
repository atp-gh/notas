//! Local vault-secret storage using the operating system credential store or an encrypted
//! password file.

#[cfg(any(target_os = "linux", test, feature = "test-util"))]
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use super::SyncError;
use super::crypto::{
    Canonical, CryptoContext, DeviceIdentity, DeviceKeyPair, KEY_LEN, NONCE_LEN, TAG_LEN, VaultKey,
    WRAPPED_KEY_LEN, aead_decrypt, aead_encrypt, decode_base64, decode_fixed, encode_base64,
    random_array,
};

/// Current encrypted password-file format version.
pub const PASSWORD_KEYSTORE_VERSION: u32 = 1;

const PASSWORD_KEYSTORE_ALGORITHM: &str = "Argon2id-XChaCha20-Poly1305";
const ARGON2_VERSION_19: u32 = 19;
// These parameters target roughly 500 ms on a desktop CPU. Loads enforce the
// current safe minimum independently of the parameters stored in untrusted files.
#[cfg(not(test))]
const ARGON2_M_COST_KIB: u32 = 128 * 1024;
#[cfg(test)]
const ARGON2_M_COST_KIB: u32 = 8 * 1024;
#[cfg(not(test))]
const ARGON2_T_COST: u32 = 4;
#[cfg(test)]
const ARGON2_T_COST: u32 = 1;
const ARGON2_P_COST: u32 = 1;
#[cfg(not(test))]
const MIN_ARGON2_M_COST_KIB: u32 = 19 * 1024;
#[cfg(test)]
const MIN_ARGON2_M_COST_KIB: u32 = ARGON2_M_COST_KIB;
#[cfg(not(test))]
const MIN_ARGON2_T_COST: u32 = 2;
#[cfg(test)]
const MIN_ARGON2_T_COST: u32 = ARGON2_T_COST;
const MAX_ARGON2_M_COST_KIB: u32 = 1024 * 1024;
const MAX_ARGON2_T_COST: u32 = 16;
const MAX_ARGON2_P_COST: u32 = 16;
const SALT_LEN: usize = 16;
const FILE_PAYLOAD_AAD_DOMAIN: &[u8] = b"notas/keystore/file-payload-aad/v1";
const FILE_WRAP_AAD_DOMAIN: &[u8] = b"notas/keystore/file-wrap-aad/v1";
#[cfg(target_os = "linux")]
const SECRET_SERVICE_APPLICATION: &str = "notas";
#[cfg(target_os = "linux")]
const SECRET_SERVICE_CONTENT_TYPE: &str = "application/octet-stream";
#[cfg(target_os = "windows")]
const CREDENTIAL_TARGET_PREFIX: &str = "notas/";
#[cfg(target_os = "windows")]
const CREDENTIAL_COMMENT: &str = "Notas vault credentials";

/// Owns all key material and non-secret pairing data needed to unlock one vault.
///
/// This type deliberately has no `Clone` or serde implementation. Secrets are serialized only
/// inside keystore implementations immediately before authenticated encryption or Secret Service
/// storage.
pub struct VaultSecrets {
    context: CryptoContext,
    vault_key: VaultKey,
    device_key_pair: DeviceKeyPair,
    device_identity: DeviceIdentity,
}

impl VaultSecrets {
    /// Creates vault secrets and verifies that the identity belongs to the device keypair.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Crypto`] if the identity public key does not match the private key.
    pub fn new(
        context: CryptoContext,
        vault_key: VaultKey,
        device_key_pair: DeviceKeyPair,
        device_identity: DeviceIdentity,
    ) -> Result<Self, SyncError> {
        if device_key_pair.public_key() != device_identity.public_key {
            return Err(SyncError::Crypto(
                "device identity does not match the device keypair".into(),
            ));
        }
        Ok(Self {
            context,
            vault_key,
            device_key_pair,
            device_identity,
        })
    }

    /// Generates a vault key and device keypair for a new vault secret bundle.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system random source or system clock fails.
    pub fn generate(
        context: CryptoContext,
        device_id: impl Into<String>,
    ) -> Result<Self, SyncError> {
        let vault_key = VaultKey::generate()?;
        let device_key_pair = DeviceKeyPair::generate()?;
        let device_identity = DeviceIdentity::new(device_id, &device_key_pair)?;
        Ok(Self {
            context,
            vault_key,
            device_key_pair,
            device_identity,
        })
    }

    /// Adopts an authenticated replacement vault key and context without moving device secrets.
    ///
    /// The previous vault key is zeroized on drop; the device keypair and pairing identity remain
    /// unchanged.
    pub fn rekey(&mut self, vault_key: VaultKey, context: CryptoContext) {
        self.vault_key = vault_key;
        self.context = context;
    }

    /// Returns the vault keyset context.
    #[must_use]
    pub fn context(&self) -> &CryptoContext {
        &self.context
    }

    /// Returns the vault master key without exposing its bytes.
    #[must_use]
    pub fn vault_key(&self) -> &VaultKey {
        &self.vault_key
    }

    /// Returns the device's static keypair.
    #[must_use]
    pub fn device_key_pair(&self) -> &DeviceKeyPair {
        &self.device_key_pair
    }

    /// Returns the non-secret device pairing identity.
    #[must_use]
    pub fn device_identity(&self) -> &DeviceIdentity {
        &self.device_identity
    }
}

impl fmt::Debug for VaultSecrets {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VaultSecrets([redacted])")
    }
}

/// Abstract local storage for a vault's secret bundle.
///
/// Implementations must not silently fall back to plaintext storage.
pub trait Keystore: Send + Sync {
    /// Loads and authenticates the secrets for `vault_id`, or returns `None` if no entry exists.
    ///
    /// # Errors
    ///
    /// Returns an error for storage failures, malformed data, wrong credentials, or tampering.
    fn load(&self, vault_id: &str) -> Result<Option<VaultSecrets>, SyncError>;

    /// Saves secrets under their context's vault identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization, encryption, or the backing storage operation fails.
    fn save(&self, secrets: &VaultSecrets) -> Result<(), SyncError>;
}

/// Linux FreeDesktop Secret Service storage over a pure-Rust D-Bus implementation.
///
/// Construction probes the service explicitly. Applications that want the encrypted-file fallback
/// should construct [`PasswordKeystore`] themselves after handling the returned error; this type
/// never falls back silently and never writes a plaintext file.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct SecretServiceKeystore;

#[cfg(target_os = "linux")]
impl SecretServiceKeystore {
    /// Connects with an encrypted Diffie-Hellman Secret Service session.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::SystemKeystoreUnavailable`] if D-Bus or a Secret Service provider is unavailable.
    pub fn connect() -> Result<Self, SyncError> {
        secret_service::blocking::SecretService::connect(secret_service::EncryptionType::Dh)
            .map(|_| Self)
            .map_err(|error| SyncError::SystemKeystoreUnavailable(error.to_string()))
    }

    fn service() -> Result<secret_service::blocking::SecretService<'static>, SyncError> {
        secret_service::blocking::SecretService::connect(secret_service::EncryptionType::Dh)
            .map_err(map_secret_service_error)
    }

    fn attributes(vault_id: &str) -> HashMap<&str, &str> {
        HashMap::from([
            ("application", SECRET_SERVICE_APPLICATION),
            ("vault_id", vault_id),
        ])
    }
}

#[cfg(target_os = "linux")]
impl Keystore for SecretServiceKeystore {
    fn load(&self, vault_id: &str) -> Result<Option<VaultSecrets>, SyncError> {
        let service = Self::service()?;
        let found = service
            .search_items(Self::attributes(vault_id))
            .map_err(map_secret_service_error)?;
        let Some(item) = found.unlocked.first() else {
            if found.locked.is_empty() {
                return Ok(None);
            }
            return Err(SyncError::KeystoreLocked);
        };
        let bytes = Zeroizing::new(item.get_secret().map_err(map_secret_service_error)?);
        let secrets = deserialize_secrets(&bytes[..])?;
        if secrets.context.vault_id != vault_id {
            return Err(SyncError::CryptoContextMismatch);
        }
        Ok(Some(secrets))
    }

    fn save(&self, secrets: &VaultSecrets) -> Result<(), SyncError> {
        let service = Self::service()?;
        let collection = service
            .get_default_collection()
            .map_err(map_secret_service_error)?;
        let plaintext = serialize_secrets(secrets)?;
        let label = format!("Notas vault {}", secrets.context.vault_id);
        collection
            .create_item(
                &label,
                Self::attributes(&secrets.context.vault_id),
                &plaintext[..],
                true,
                SECRET_SERVICE_CONTENT_TYPE,
            )
            .map_err(map_secret_service_error)?;
        Ok(())
    }
}

/// Windows Credential Manager storage for the signed-in user.
///
/// Each vault is one generic credential named `notas/<vault-id>`. Windows protects the blob with
/// DPAPI for the current user and keeps it on this machine only. Construction probes the
/// credential service without reading or writing entries. Applications that want the
/// encrypted-file fallback should construct [`PasswordKeystore`] themselves after handling the
/// returned error; this type never falls back silently and never writes a plaintext file.
#[cfg(target_os = "windows")]
#[derive(Debug)]
pub struct CredentialManagerKeystore;

#[cfg(target_os = "windows")]
impl CredentialManagerKeystore {
    /// Connects to the Credential Manager of the current logon session.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::SystemKeystoreUnavailable`] if the Credential Manager service cannot
    /// be reached.
    pub fn connect() -> Result<Self, SyncError> {
        platform_credentials::probe(CREDENTIAL_TARGET_PREFIX).map(|_| Self)
    }

    fn target(vault_id: &str) -> String {
        format!("{CREDENTIAL_TARGET_PREFIX}{vault_id}")
    }
}

#[cfg(target_os = "windows")]
impl Keystore for CredentialManagerKeystore {
    fn load(&self, vault_id: &str) -> Result<Option<VaultSecrets>, SyncError> {
        let Some(bytes) = platform_credentials::read(&Self::target(vault_id))? else {
            return Ok(None);
        };
        let secrets = deserialize_secrets(&bytes[..])?;
        if secrets.context.vault_id != vault_id {
            return Err(SyncError::CryptoContextMismatch);
        }
        Ok(Some(secrets))
    }

    fn save(&self, secrets: &VaultSecrets) -> Result<(), SyncError> {
        let plaintext = serialize_secrets(secrets)?;
        platform_credentials::write(
            &Self::target(&secrets.context.vault_id),
            &secrets.device_identity().alias,
            &plaintext,
        )
    }
}

/// Generic-credential access for Windows Credential Manager.
///
/// Every entry is one vault, so the store never needs to enumerate secrets to find one, and
/// writing an existing target replaces it instead of accumulating stale copies.
#[cfg(target_os = "windows")]
mod platform_credentials {
    use std::io;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredEnumerateW, CredFree, CredReadW, CredWriteW,
    };
    use zeroize::Zeroizing;

    #[cfg(test)]
    use windows_sys::Win32::Security::Credentials::CredDeleteW;

    use super::SyncError;

    /// NUL-terminated UTF-16 copy of `text` for the wide credential APIs.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// Last error set by a credential function that has just returned zero.
    ///
    /// # Safety
    ///
    /// Call immediately after the failing function, before any other Win32 call.
    unsafe fn last_error() -> u32 {
        unsafe { GetLastError() }
    }

    fn unavailable(action: &str, code: u32) -> SyncError {
        let reason = io::Error::from_raw_os_error(code as i32);
        SyncError::SystemKeystoreUnavailable(format!(
            "Windows Credential Manager could not {action}: {reason}"
        ))
    }

    /// Enumerates the credentials whose target starts with `prefix` and releases the result at
    /// once. Returns the number of matches, or the Win32 error code on failure. The filter API
    /// compares a prefix only when the filter ends in a wildcard.
    fn enumerate(prefix: &str) -> Result<u32, u32> {
        let filter = wide(&format!("{prefix}*"));
        let mut count = 0u32;
        let mut credentials: *mut *mut CREDENTIALW = null_mut();
        // SAFETY: `filter` is NUL-terminated and both out-pointers are valid for the call.
        let status = unsafe { CredEnumerateW(filter.as_ptr(), 0, &mut count, &mut credentials) };
        if status == 0 {
            // SAFETY: called immediately after the failed call above.
            return Err(unsafe { last_error() });
        }
        if !credentials.is_null() {
            // SAFETY: the buffer was allocated by the credential manager and CredFree is its release.
            unsafe { CredFree(credentials.cast()) };
        }
        Ok(count)
    }

    /// Whether the Credential Manager service answers this logon session.
    pub(super) fn probe(prefix: &str) -> Result<(), SyncError> {
        match enumerate(prefix) {
            Ok(_) => Ok(()),
            // A prefix without matches fails with ERROR_NOT_FOUND, which still proves the
            // service answered.
            Err(ERROR_NOT_FOUND) => Ok(()),
            Err(code) => Err(unavailable("enumerate credentials", code)),
        }
    }

    /// Reads the blob stored under `target`, or `None` when no entry exists.
    pub(super) fn read(target: &str) -> Result<Option<Zeroizing<Vec<u8>>>, SyncError> {
        let name = wide(target);
        let mut credential: *mut CREDENTIALW = null_mut();
        // SAFETY: `name` is NUL-terminated and `credential` is a valid out-pointer.
        let status = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if status == 0 {
            // SAFETY: called immediately after the failed call above.
            let code = unsafe { last_error() };
            return if code == ERROR_NOT_FOUND {
                Ok(None)
            } else {
                Err(unavailable("read the vault credential", code))
            };
        }
        // SAFETY: on success `credential` points at a credential manager allocation that stays
        // valid until CredFree; the blob length is read from that same allocation.
        let bytes = unsafe {
            let size = (*credential).CredentialBlobSize as usize;
            let blob = (*credential).CredentialBlob;
            if size == 0 || blob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(blob, size).to_vec()
            }
        };
        // SAFETY: `credential` was returned by the successful `CredReadW` above.
        unsafe { CredFree(credential.cast()) };
        Ok(Some(Zeroizing::new(bytes)))
    }

    /// Stores `bytes` under `target` for the current user on this machine, replacing any entry
    /// stored there before.
    pub(super) fn write(target: &str, user: &str, bytes: &[u8]) -> Result<(), SyncError> {
        let Some(size) = u32::try_from(bytes.len())
            .ok()
            .filter(|size| *size <= CRED_MAX_CREDENTIAL_BLOB_SIZE)
        else {
            return Err(SyncError::Keystore(format!(
                "vault credentials of {} bytes exceed the Windows credential limit of {CRED_MAX_CREDENTIAL_BLOB_SIZE} bytes",
                bytes.len()
            )));
        };
        let name = wide(target);
        let comment = wide(super::CREDENTIAL_COMMENT);
        let user = wide(user);
        let credential = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: name.as_ptr() as *mut u16,
            Comment: comment.as_ptr() as *mut u16,
            LastWritten: Default::default(),
            CredentialBlobSize: size,
            CredentialBlob: bytes.as_ptr() as *mut u8,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: null_mut(),
            TargetAlias: null_mut(),
            UserName: user.as_ptr() as *mut u16,
        };
        // SAFETY: every string member is NUL-terminated and outlives the call, and the API only
        // reads the struct and the blob it points at.
        let status = unsafe { CredWriteW(&credential, 0) };
        if status == 0 {
            // SAFETY: called immediately after the failed call above.
            return Err(unavailable("store the vault credential", unsafe {
                last_error()
            }));
        }
        Ok(())
    }

    /// Number of credentials whose target starts with `prefix`.
    #[cfg(test)]
    pub(super) fn count(prefix: &str) -> Result<usize, u32> {
        match enumerate(prefix) {
            Ok(count) => Ok(count as usize),
            Err(ERROR_NOT_FOUND) => Ok(0),
            Err(code) => Err(code),
        }
    }

    /// Deletes the entry stored under `target`; a missing entry is not an error.
    #[cfg(test)]
    pub(super) fn delete(target: &str) {
        let name = wide(target);
        // SAFETY: `name` is NUL-terminated; a missing entry only makes the call return zero.
        unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) };
    }
}

/// Argon2id-password-protected file storage with a randomly encrypted file key.
///
/// The password only wraps the random file key. Changing the password therefore leaves the
/// encrypted vault-secret payload and its nonce untouched.
pub struct PasswordKeystore {
    path: PathBuf,
    password: Zeroizing<String>,
}

impl PasswordKeystore {
    /// Creates a password-backed keystore handle without accessing the filesystem.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, password: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            password: Zeroizing::new(password.into()),
        }
    }

    /// Returns the encrypted file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Changes the password by rewrapping only the random file key.
    ///
    /// # Errors
    ///
    /// Returns an error if the old password is wrong, the file is missing or corrupt, randomness
    /// fails, or the replacement file cannot be written atomically with mode `0600` on Unix.
    pub fn change_password(&mut self, new_password: impl Into<String>) -> Result<(), SyncError> {
        let new_password = Zeroizing::new(new_password.into());
        let Some((mut envelope, parts)) = self.read()? else {
            return Err(SyncError::Keystore(
                "cannot change a password before creating the keystore".into(),
            ));
        };
        let old_kek = derive_file_kek(&self.password, &envelope, &parts)?;
        let wrap_aad = file_wrap_aad(&envelope, &parts)?;
        let file_key = Zeroizing::new(aead_decrypt(
            &old_kek[..],
            &parts.wrap_nonce,
            &wrap_aad,
            &parts.wrapped_file_key,
        )?);
        if file_key.len() != KEY_LEN {
            return Err(SyncError::InvalidKeystore(
                "invalid unwrapped file-key length".into(),
            ));
        }

        envelope.salt = encode_base64(random_array::<SALT_LEN>()?);
        envelope.m_cost_kib = ARGON2_M_COST_KIB;
        envelope.t_cost = ARGON2_T_COST;
        envelope.p_cost = ARGON2_P_COST;
        envelope.wrap_nonce = encode_base64(random_array::<NONCE_LEN>()?);
        let new_parts = envelope.validate()?;
        let new_kek = derive_file_kek(&new_password, &envelope, &new_parts)?;
        let new_wrap_aad = file_wrap_aad(&envelope, &new_parts)?;
        let wrapped_file_key = aead_encrypt(
            &new_kek[..],
            &new_parts.wrap_nonce,
            &new_wrap_aad,
            &file_key[..],
        )?;
        envelope.wrapped_file_key = encode_base64(wrapped_file_key);
        self.write(&envelope)?;
        self.password = new_password;
        Ok(())
    }

    fn read(&self) -> Result<Option<(PasswordFileEnvelope, PasswordFileParts)>, SyncError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(SyncError::Io {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        let envelope: PasswordFileEnvelope = serde_json::from_slice(&bytes)
            .map_err(|_| SyncError::InvalidKeystore("invalid password keystore JSON".into()))?;
        let parts = envelope.validate()?;
        Ok(Some((envelope, parts)))
    }

    fn write(&self, envelope: &PasswordFileEnvelope) -> Result<(), SyncError> {
        envelope.validate()?;
        let bytes = serde_json::to_vec(envelope)
            .map_err(|_| SyncError::Keystore("failed to serialize password keystore".into()))?;
        crate::fsutil::write_atomic_file(&self.path, &bytes, Some(0o600)).map_err(|source| {
            SyncError::Io {
                path: self.path.clone(),
                source,
            }
        })
    }
}

impl Keystore for PasswordKeystore {
    fn load(&self, vault_id: &str) -> Result<Option<VaultSecrets>, SyncError> {
        let Some((envelope, parts)) = self.read()? else {
            return Ok(None);
        };
        let kek = derive_file_kek(&self.password, &envelope, &parts)?;
        let wrap_aad = file_wrap_aad(&envelope, &parts)?;
        let file_key = Zeroizing::new(aead_decrypt(
            &kek[..],
            &parts.wrap_nonce,
            &wrap_aad,
            &parts.wrapped_file_key,
        )?);
        if file_key.len() != KEY_LEN {
            return Err(SyncError::InvalidKeystore(
                "invalid unwrapped file-key length".into(),
            ));
        }
        let payload_aad = file_payload_aad(&envelope, &parts)?;
        let plaintext = Zeroizing::new(aead_decrypt(
            &file_key[..],
            &parts.payload_nonce,
            &payload_aad,
            &parts.ciphertext,
        )?);
        let secrets = deserialize_secrets(&plaintext[..])?;
        if secrets.context.vault_id != envelope.vault_id || secrets.context.vault_id != vault_id {
            return Err(SyncError::CryptoContextMismatch);
        }
        Ok(Some(secrets))
    }

    fn save(&self, secrets: &VaultSecrets) -> Result<(), SyncError> {
        let file_key = Zeroizing::new(random_array::<KEY_LEN>()?);
        let payload_nonce = random_array::<NONCE_LEN>()?;
        let salt = random_array::<SALT_LEN>()?;
        let wrap_nonce = random_array::<NONCE_LEN>()?;
        let plaintext = serialize_secrets(secrets)?;
        let mut envelope = PasswordFileEnvelope {
            version: PASSWORD_KEYSTORE_VERSION,
            algorithm: PASSWORD_KEYSTORE_ALGORITHM.into(),
            vault_id: secrets.context.vault_id.clone(),
            argon2_version: ARGON2_VERSION_19,
            salt: encode_base64(salt),
            m_cost_kib: ARGON2_M_COST_KIB,
            t_cost: ARGON2_T_COST,
            p_cost: ARGON2_P_COST,
            wrap_nonce: encode_base64(wrap_nonce),
            wrapped_file_key: String::new(),
            payload_nonce: encode_base64(payload_nonce),
            ciphertext: String::new(),
        };
        let mut parts = PasswordFileParts {
            salt,
            wrap_nonce,
            wrapped_file_key: Vec::new(),
            payload_nonce,
            ciphertext: Vec::new(),
        };
        let payload_aad = file_payload_aad(&envelope, &parts)?;
        let ciphertext = aead_encrypt(&file_key[..], &payload_nonce, &payload_aad, &plaintext[..])?;
        envelope.ciphertext = encode_base64(&ciphertext);
        parts.ciphertext = ciphertext;

        let kek = derive_file_kek(&self.password, &envelope, &parts)?;
        let wrap_aad = file_wrap_aad(&envelope, &parts)?;
        let wrapped_file_key = aead_encrypt(&kek[..], &parts.wrap_nonce, &wrap_aad, &file_key[..])?;
        envelope.wrapped_file_key = encode_base64(wrapped_file_key);
        self.write(&envelope)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordFileEnvelope {
    version: u32,
    algorithm: String,
    vault_id: String,
    argon2_version: u32,
    salt: String,
    m_cost_kib: u32,
    t_cost: u32,
    p_cost: u32,
    wrap_nonce: String,
    wrapped_file_key: String,
    payload_nonce: String,
    ciphertext: String,
}

impl PasswordFileEnvelope {
    fn validate(&self) -> Result<PasswordFileParts, SyncError> {
        if self.version != PASSWORD_KEYSTORE_VERSION {
            return Err(SyncError::UnsupportedCryptoVersion {
                kind: "password keystore",
                found: self.version,
                supported: PASSWORD_KEYSTORE_VERSION,
            });
        }
        if self.algorithm != PASSWORD_KEYSTORE_ALGORITHM {
            return Err(SyncError::InvalidKeystore(
                "unsupported password keystore algorithm".into(),
            ));
        }
        let parts = PasswordFileParts {
            salt: decode_fixed("password keystore salt", &self.salt)
                .map_err(|_| SyncError::InvalidKeystore("invalid password salt".into()))?,
            wrap_nonce: decode_fixed("password wrap nonce", &self.wrap_nonce)
                .map_err(|_| SyncError::InvalidKeystore("invalid password wrap nonce".into()))?,
            wrapped_file_key: decode_base64("wrapped file key", &self.wrapped_file_key)
                .map_err(|_| SyncError::InvalidKeystore("invalid wrapped file key".into()))?,
            payload_nonce: decode_fixed("password payload nonce", &self.payload_nonce)
                .map_err(|_| SyncError::InvalidKeystore("invalid password payload nonce".into()))?,
            ciphertext: decode_base64("password payload", &self.ciphertext)
                .map_err(|_| SyncError::InvalidKeystore("invalid password payload".into()))?,
        };
        if parts.wrapped_file_key.len() != WRAPPED_KEY_LEN {
            return Err(SyncError::InvalidKeystore(
                "invalid wrapped file-key length".into(),
            ));
        }
        if parts.ciphertext.len() < TAG_LEN {
            return Err(SyncError::InvalidKeystore(
                "password payload is shorter than its authentication tag".into(),
            ));
        }
        Ok(parts)
    }
}

struct PasswordFileParts {
    salt: [u8; SALT_LEN],
    wrap_nonce: [u8; NONCE_LEN],
    wrapped_file_key: Vec<u8>,
    payload_nonce: [u8; NONCE_LEN],
    ciphertext: Vec<u8>,
}

fn derive_file_kek(
    password: &str,
    envelope: &PasswordFileEnvelope,
    parts: &PasswordFileParts,
) -> Result<Zeroizing<[u8; KEY_LEN]>, SyncError> {
    if envelope.argon2_version != ARGON2_VERSION_19
        || envelope.m_cost_kib < MIN_ARGON2_M_COST_KIB
        || envelope.m_cost_kib > MAX_ARGON2_M_COST_KIB
        || envelope.t_cost < MIN_ARGON2_T_COST
        || envelope.t_cost > MAX_ARGON2_T_COST
        || envelope.p_cost == 0
        || envelope.p_cost > MAX_ARGON2_P_COST
    {
        return Err(SyncError::InvalidKeystore(
            "unsupported Argon2id version or parameters".into(),
        ));
    }
    let params = Params::new(
        envelope.m_cost_kib,
        envelope.t_cost,
        envelope.p_cost,
        Some(KEY_LEN),
    )
    .map_err(|_| SyncError::InvalidKeystore("invalid Argon2id parameters".into()))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut kek = Zeroizing::new([0u8; KEY_LEN]);
    argon2
        .hash_password_into(password.as_bytes(), &parts.salt, &mut kek[..])
        .map_err(|_| SyncError::Keystore("Argon2id key derivation failed".into()))?;
    Ok(kek)
}

fn file_payload_aad(
    envelope: &PasswordFileEnvelope,
    parts: &PasswordFileParts,
) -> Result<Vec<u8>, SyncError> {
    let mut aad = Canonical::new(FILE_PAYLOAD_AAD_DOMAIN);
    aad.u32(envelope.version);
    aad.string(&envelope.algorithm)?;
    aad.string(&envelope.vault_id)?;
    aad.bytes(&parts.payload_nonce)?;
    Ok(aad.0)
}

fn file_wrap_aad(
    envelope: &PasswordFileEnvelope,
    parts: &PasswordFileParts,
) -> Result<Vec<u8>, SyncError> {
    let payload_hash = blake3::hash(&parts.ciphertext);
    let mut aad = Canonical::new(FILE_WRAP_AAD_DOMAIN);
    aad.u32(envelope.version);
    aad.string(&envelope.algorithm)?;
    aad.string(&envelope.vault_id)?;
    aad.u32(envelope.argon2_version);
    aad.u32(envelope.m_cost_kib);
    aad.u32(envelope.t_cost);
    aad.u32(envelope.p_cost);
    aad.bytes(&parts.salt)?;
    aad.bytes(&parts.wrap_nonce)?;
    aad.bytes(&parts.payload_nonce)?;
    aad.bytes(payload_hash.as_bytes())?;
    Ok(aad.0)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredVaultSecrets {
    context: CryptoContext,
    vault_key: [u8; KEY_LEN],
    device_private_key: [u8; KEY_LEN],
    device_identity: DeviceIdentity,
}

impl StoredVaultSecrets {
    fn from_secrets(secrets: &VaultSecrets) -> Self {
        Self {
            context: secrets.context.clone(),
            vault_key: *secrets.vault_key.as_bytes(),
            device_private_key: *secrets.device_key_pair.as_bytes(),
            device_identity: secrets.device_identity.clone(),
        }
    }

    fn to_secrets(&self) -> Result<VaultSecrets, SyncError> {
        VaultSecrets::new(
            self.context.clone(),
            VaultKey::from_bytes(self.vault_key),
            DeviceKeyPair::from_bytes(self.device_private_key),
            self.device_identity.clone(),
        )
    }
}

impl Drop for StoredVaultSecrets {
    fn drop(&mut self) {
        self.vault_key.zeroize();
        self.device_private_key.zeroize();
    }
}

fn serialize_secrets(secrets: &VaultSecrets) -> Result<Zeroizing<Vec<u8>>, SyncError> {
    let stored = StoredVaultSecrets::from_secrets(secrets);
    let bytes = serde_json::to_vec(&stored)
        .map_err(|_| SyncError::Keystore("failed to serialize vault secrets".into()))?;
    Ok(Zeroizing::new(bytes))
}

fn deserialize_secrets(bytes: &[u8]) -> Result<VaultSecrets, SyncError> {
    let stored: StoredVaultSecrets = serde_json::from_slice(bytes)
        .map_err(|_| SyncError::InvalidKeystore("invalid stored vault secrets".into()))?;
    stored.to_secrets()
}

#[cfg(target_os = "linux")]
fn map_secret_service_error(error: secret_service::Error) -> SyncError {
    match error {
        secret_service::Error::Locked => SyncError::KeystoreLocked,
        secret_service::Error::Unavailable => {
            SyncError::SystemKeystoreUnavailable(error.to_string())
        }
        other => SyncError::Keystore(format!("secret service operation failed: {other}")),
    }
}

/// In-memory keystore for tests. Production builds do not include this implementation unless the
/// `test-util` feature is explicitly enabled.
#[cfg(any(test, feature = "test-util"))]
#[derive(Default)]
pub struct InMemoryKeystore {
    entries: std::sync::Mutex<HashMap<String, Zeroizing<Vec<u8>>>>,
}

#[cfg(any(test, feature = "test-util"))]
impl Keystore for InMemoryKeystore {
    fn load(&self, vault_id: &str) -> Result<Option<VaultSecrets>, SyncError> {
        let entries = self
            .entries
            .lock()
            .map_err(|_| SyncError::Keystore("in-memory keystore lock is poisoned".into()))?;
        let Some(bytes) = entries.get(vault_id) else {
            return Ok(None);
        };
        deserialize_secrets(bytes).map(Some)
    }

    fn save(&self, secrets: &VaultSecrets) -> Result<(), SyncError> {
        let bytes = serialize_secrets(secrets)?;
        self.entries
            .lock()
            .map_err(|_| SyncError::Keystore("in-memory keystore lock is poisoned".into()))?
            .insert(secrets.context.vault_id.clone(), bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::crypto::{open_manifest, seal_manifest};

    fn context() -> CryptoContext {
        CryptoContext::new("vault-keystore-test", "keyset-one", 3)
    }

    #[test]
    fn password_keystore_round_trip_wrong_password_and_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault-keys.json");
        let secrets = VaultSecrets::generate(context(), "device-one").unwrap();
        let manifest =
            seal_manifest(b"stored secrets", secrets.vault_key(), secrets.context()).unwrap();
        let store = PasswordKeystore::new(&path, "correct horse battery staple");

        assert!(
            store
                .load(secrets.context().vault_id.as_str())
                .unwrap()
                .is_none()
        );
        store.save(&secrets).unwrap();
        let loaded = store
            .load(&secrets.context.vault_id)
            .unwrap()
            .expect("saved secrets must load");
        assert_eq!(loaded.context(), secrets.context());
        assert_eq!(loaded.device_identity(), secrets.device_identity());
        assert_eq!(
            open_manifest(&manifest, loaded.vault_key(), loaded.context()).unwrap(),
            b"stored secrets"
        );

        let wrong_password = PasswordKeystore::new(&path, "wrong password");
        assert!(matches!(
            wrong_password.load(&secrets.context.vault_id),
            Err(SyncError::AuthenticationFailed)
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn password_change_only_rewraps_the_file_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault-keys.json");
        let secrets = VaultSecrets::generate(context(), "device-one").unwrap();
        let manifest =
            seal_manifest(b"rewrapped secrets", secrets.vault_key(), secrets.context()).unwrap();
        let mut store = PasswordKeystore::new(&path, "old password");
        store.save(&secrets).unwrap();
        let before: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();

        store.change_password("new password").unwrap();

        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(before["ciphertext"], after["ciphertext"]);
        assert_eq!(before["payload_nonce"], after["payload_nonce"]);
        assert_ne!(before["wrapped_file_key"], after["wrapped_file_key"]);
        assert_ne!(before["salt"], after["salt"]);

        let old_password = PasswordKeystore::new(&path, "old password");
        assert!(matches!(
            old_password.load(&secrets.context.vault_id),
            Err(SyncError::AuthenticationFailed)
        ));
        let loaded = store
            .load(&secrets.context.vault_id)
            .unwrap()
            .expect("new password must load");
        assert_eq!(
            open_manifest(&manifest, loaded.vault_key(), loaded.context()).unwrap(),
            b"rewrapped secrets"
        );
    }

    #[test]
    fn password_keystore_rejects_payload_tampering() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault-keys.json");
        let secrets = VaultSecrets::generate(context(), "device-one").unwrap();
        let store = PasswordKeystore::new(&path, "password");
        store.save(&secrets).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut ciphertext =
            decode_base64("test ciphertext", json["ciphertext"].as_str().unwrap()).unwrap();
        *ciphertext.last_mut().unwrap() ^= 1;
        json["ciphertext"] = encode_base64(ciphertext).into();
        std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();

        assert!(matches!(
            store.load(&secrets.context.vault_id),
            Err(SyncError::AuthenticationFailed)
        ));
    }

    #[test]
    fn rekey_rotates_the_vault_key_without_changing_device_secrets() {
        let mut secrets = VaultSecrets::generate(context(), "device-one").unwrap();
        let old_manifest =
            seal_manifest(b"old generation", secrets.vault_key(), secrets.context()).unwrap();
        let identity = secrets.device_identity().clone();
        let public_key = secrets.device_key_pair().public_key();
        let rotated_context = CryptoContext::new(
            secrets.context().vault_id.clone(),
            "keyset-two",
            secrets.context().key_generation + 1,
        );

        secrets.rekey(VaultKey::generate().unwrap(), rotated_context.clone());

        assert_eq!(secrets.context(), &rotated_context);
        assert_eq!(secrets.device_identity(), &identity);
        assert_eq!(secrets.device_key_pair().public_key(), public_key);
        let rotated_manifest =
            seal_manifest(b"new generation", secrets.vault_key(), secrets.context()).unwrap();
        assert_eq!(
            open_manifest(&rotated_manifest, secrets.vault_key(), secrets.context()).unwrap(),
            b"new generation"
        );
        assert!(matches!(
            open_manifest(&old_manifest, secrets.vault_key(), &context()),
            Err(SyncError::AuthenticationFailed)
        ));
    }

    #[test]
    fn in_memory_keystore_round_trip_uses_real_serialization() {
        let store = InMemoryKeystore::default();
        let secrets = VaultSecrets::generate(context(), "device-one").unwrap();
        let manifest = seal_manifest(b"memory", secrets.vault_key(), secrets.context()).unwrap();
        store.save(&secrets).unwrap();

        let loaded = store
            .load(&secrets.context.vault_id)
            .unwrap()
            .expect("saved secrets must load");
        assert_eq!(
            open_manifest(&manifest, loaded.vault_key(), loaded.context()).unwrap(),
            b"memory"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn credential_blob_over_the_windows_limit_is_rejected_without_storing_it() {
        use windows_sys::Win32::Security::Credentials::CRED_MAX_CREDENTIAL_BLOB_SIZE;

        let oversized = vec![0u8; CRED_MAX_CREDENTIAL_BLOB_SIZE as usize + 1];
        let error = platform_credentials::write("notas/test", "device", &oversized).unwrap_err();
        assert!(matches!(error, SyncError::Keystore(message) if message.contains("2560")));
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "stores a throwaway entry in the signed-in user's Credential Manager"]
    fn credential_manager_round_trip_replaces_and_deletes() {
        let vault_id = format!("test-{}", uuid::Uuid::now_v7());
        let target = CredentialManagerKeystore::target(&vault_id);
        platform_credentials::delete(&target);

        let store = CredentialManagerKeystore::connect().expect("Credential Manager must answer");
        let secrets = VaultSecrets::generate(
            CryptoContext::new(vault_id.clone(), "keyset-one", 3),
            "device-one",
        )
        .unwrap();
        assert!(store.load(&vault_id).unwrap().is_none());

        let before = platform_credentials::count(CREDENTIAL_TARGET_PREFIX).unwrap();
        store.save(&secrets).unwrap();
        let after_save = platform_credentials::count(CREDENTIAL_TARGET_PREFIX).unwrap();
        assert_eq!(after_save, before + 1);

        // Saving again replaces the vault's entry instead of accumulating stale copies.
        store.save(&secrets).unwrap();
        assert_eq!(
            platform_credentials::count(CREDENTIAL_TARGET_PREFIX).unwrap(),
            after_save
        );

        let loaded = store
            .load(&vault_id)
            .unwrap()
            .expect("saved secrets must load");
        assert_eq!(loaded.context(), secrets.context());
        assert_eq!(loaded.device_identity(), secrets.device_identity());
        assert!(store.load("test-unrelated-vault").unwrap().is_none());

        platform_credentials::delete(&target);
        assert!(store.load(&vault_id).unwrap().is_none());
        assert_eq!(
            platform_credentials::count(CREDENTIAL_TARGET_PREFIX).unwrap(),
            before
        );
    }
}
