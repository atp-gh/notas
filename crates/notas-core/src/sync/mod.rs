//! Local-first, file-level sync against an S3-compatible object store.
//!
//! Remote layout (under the configured prefix):
//! - `manifest.json`: plaintext v1 or an authenticated v2 envelope hiding paths and metadata.
//! - `objects/<blake3>`: immutable plaintext v1 or randomized encrypted v2 blobs.
//! - `keysets/<keyset>`: immutable device and recovery VMK envelopes for encrypted vaults.
//! - `pairing/`: short-lived public requests and responses authenticated by an out-of-band SAS.
//!
//! The manifest is the single commit point and is updated with conditional writes
//! (`If-Match` / `If-None-Match`) so concurrent devices re-read and re-merge instead of
//! overwriting each other. Conflicts keep both versions by writing a conflict copy locally.
//! Potentially destructive deletion plans require exact, fingerprint-bound confirmation before
//! any blob, file, manifest, or baseline write. Explicit restore is staged outside the vault and
//! never writes the remote manifest.

mod client;
mod crypto;
mod engine;
mod keystore;
mod manifest;
mod migration;
mod pairing;
mod recovery;
mod state;

use std::path::PathBuf;

use thiserror::Error;

pub use client::{build_s3_store, check_connection};
pub use crypto::{
    CryptoContext, DEVICE_ENVELOPE_ALGORITHM, DEVICE_ENVELOPE_VERSION, DeviceIdentity,
    DeviceKeyEnvelope, DeviceKeyPair, ENCRYPTED_MANIFEST_SCHEMA_VERSION, EntryEncryption,
    MANIFEST_FORMAT, ManifestHeader, OBJECT_ENCRYPTION_VERSION, RECOVERY_ENVELOPE_VERSION,
    RecoveryEnvelope, RecoveryKey, RecoveryPhrase, SealedObject, VaultKey,
    XCHACHA20_POLY1305_ALGORITHM, generate_recovery_phrase, open_manifest, open_object,
    parse_recovery_phrase, rewrap_entry_encryption, seal_manifest, seal_object,
    unwrap_vault_key_for_device, unwrap_vault_key_from_recovery, wrap_vault_key_for_device,
    wrap_vault_key_for_recovery,
};
pub use engine::{
    DeletionDirection, DeletionResolution, PlannedDeletion, SyncOptions, SyncOutcome, SyncPlan,
    SyncReport, conflict_copy_rel_path, resolve_sync, restore_vault, run_sync,
};
#[cfg(target_os = "windows")]
pub use keystore::CredentialManagerKeystore;
#[cfg(any(test, feature = "test-util"))]
pub use keystore::InMemoryKeystore;
#[cfg(target_os = "linux")]
pub use keystore::SecretServiceKeystore;
pub use keystore::{Keystore, PASSWORD_KEYSTORE_VERSION, PasswordKeystore, VaultSecrets};
pub use manifest::{
    MANIFEST_SCHEMA_VERSION, Manifest, ManifestEntry, TOMBSTONE_TTL_SECS, manifest_path,
    object_path,
};
pub use migration::{MigrationOptions, PreparedMigration, prepare_migration};
pub use pairing::{
    PAIRING_EXPIRY_SECS, PAIRING_REQUEST_VERSION, PAIRING_RESPONSE_VERSION, PAIRING_SAS_WORDS,
    PairingChallenge, PairingPoll, PairingRequest, PairingResponse, PairingSas, PendingPairing,
    SecurityRefresh, approve_pairing, begin_pairing, create_pairing_response, load_pairing_request,
    refresh_security,
};
pub use recovery::{
    PreparedRecoveryReplacement, commit_recovery_replacement, prepare_recovery_replacement,
    publish_initial_keyset, recover_vault, revoke_device, rotate_keyset,
};
pub use state::{CachedFile, LocalSyncState, load_sync_state, save_sync_state};

/// The credential store provided by the operating system: Secret Service on Linux and Credential
/// Manager on Windows, the two desktop platforms Notas supports. Applications fall back to
/// [`PasswordKeystore`] only after its `connect()` fails.
#[cfg(target_os = "linux")]
pub type SystemKeystore = SecretServiceKeystore;
#[cfg(target_os = "windows")]
pub type SystemKeystore = CredentialManagerKeystore;

/// Version of the local sync state file.
pub const STATE_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Error)]
pub enum SyncError {
    #[error(transparent)]
    ObjectStore(#[from] object_store::Error),
    #[error(transparent)]
    Vault(#[from] crate::vault::VaultError),
    #[error("invalid remote manifest: {0}")]
    InvalidManifest(String),
    #[error("remote manifest schema version {found} is newer than supported version {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("sync protocol mismatch: expected schema {expected}, found schema {found}")]
    ProtocolMismatch { expected: u32, found: u32 },
    #[error("encrypted vault keys are required")]
    EncryptionRequired,
    #[error("the established encrypted vault manifest is missing")]
    MissingEncryptedManifest,
    #[error("remote vault keyset changed; refresh the device key before syncing")]
    KeysetChanged,
    #[error("remote vault key generation is older than the last generation seen locally")]
    KeyGenerationRollback,
    #[error("remote manifest revision {remote} is older than persisted revision {local}")]
    ManifestRollback { remote: u64, local: u64 },
    #[error("this device is not authorized for the encrypted vault")]
    DeviceRevoked,
    #[error("device pairing failed: {0}")]
    Pairing(String),
    #[error("encrypted vault recovery failed: {0}")]
    Recovery(String),
    #[error("encrypted vault migration failed: {0}")]
    Migration(String),
    #[error("immutable keyset publication conflicted")]
    KeysetPublicationConflict,
    #[error("remote manifest belongs to a different vault (local {local}, remote {remote})")]
    VaultIdMismatch { local: String, remote: String },
    #[error("remote object {hash} is corrupt (actual hash {actual})")]
    CorruptObject { hash: String, actual: String },
    #[error("remote manifest references a missing object {hash}")]
    MissingObject { hash: String },
    #[error("{0}")]
    ConditionalWritesUnsupported(String),
    #[error("manifest update conflicted after {attempts} attempts")]
    ManifestConflict { attempts: usize },
    #[error("sync plan changed; rebuild it before resolving deletions")]
    PlanChanged,
    #[error(
        "refusing to initialize an empty vault from non-fresh sync state without a remote manifest"
    )]
    UnsafeEmptyBootstrap,
    #[error("remote vault restore is unavailable: {0}")]
    RestoreUnavailable(String),
    #[error("restore target is not empty: {0:?}")]
    RestoreTargetNotEmpty(PathBuf),
    #[error("file changed on disk during sync: {path}")]
    LocalChanged { path: String },
    #[error("invalid sync state: {0}")]
    State(String),
    #[error("encrypted data authentication failed")]
    AuthenticationFailed,
    #[error("invalid encrypted data: {0}")]
    InvalidEncryptedData(String),
    #[error("unsupported {kind} version {found}; supported version is {supported}")]
    UnsupportedCryptoVersion {
        kind: &'static str,
        found: u32,
        supported: u32,
    },
    #[error("cryptographic context does not match the expected vault keyset")]
    CryptoContextMismatch,
    #[error("decrypted object plaintext hash does not match the expected BLAKE3 digest")]
    PlaintextHashMismatch,
    #[error("decrypted object size mismatch: expected {expected}, actual {actual}")]
    PlaintextSizeMismatch { expected: u64, actual: u64 },
    #[error("invalid 24-word recovery phrase or checksum")]
    InvalidRecoveryPhrase,
    #[error("cryptographic operation failed: {0}")]
    Crypto(String),
    #[error("keystore operation failed: {0}")]
    Keystore(String),
    #[error("invalid keystore data: {0}")]
    InvalidKeystore(String),
    #[error("the operating system credential store is unavailable: {0}")]
    SystemKeystoreUnavailable(String),
    #[error("vault credentials are locked")]
    KeystoreLocked,
    #[error("i/o error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Other(String),
}
