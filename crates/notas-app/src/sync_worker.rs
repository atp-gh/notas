//! Dedicated sync thread with its own Tokio runtime. The object store client requires Tokio;
//! the UI communicates only through channels. Unlocked vault secrets never leave this worker.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use notas_core::config::S3Config;
use notas_core::sync::{
    DeletionResolution, ENCRYPTED_MANIFEST_SCHEMA_VERSION, Keystore as _, LocalSyncState,
    MANIFEST_SCHEMA_VERSION, Manifest, ManifestHeader, MigrationOptions, PairingChallenge,
    PairingPoll, PasswordKeystore, PendingPairing, PreparedMigration, PreparedRecoveryReplacement,
    SecretServiceKeystore, SecurityRefresh, SyncError, SyncOptions, SyncOutcome, SyncPlan,
    SyncReport, VaultSecrets, approve_pairing, begin_pairing, build_s3_store, check_connection,
    commit_recovery_replacement, create_pairing_response, load_pairing_request, load_sync_state,
    manifest_path, open_manifest, parse_recovery_phrase, prepare_migration,
    prepare_recovery_replacement, recover_vault, refresh_security, resolve_sync, restore_vault,
    revoke_device, run_sync, save_sync_state,
};
use object_store::{ObjectStore, ObjectStoreExt as _};
use zeroize::Zeroizing;

const DEBOUNCE: Duration = Duration::from_secs(2);
const PERIODIC: Duration = Duration::from_secs(5 * 60);
const PAIRING_POLL: Duration = Duration::from_secs(2);

/// Runtime configuration pushed from the UI. It contains S3 credentials, never vault keys.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SyncContext {
    pub s3: Option<S3Config>,
    pub vault_root: Option<PathBuf>,
    pub state_path: Option<PathBuf>,
    pub keystore_path: Option<PathBuf>,
    pub device_id: String,
    pub plaintext_backup_acknowledged: bool,
}

pub enum SyncCommand {
    Configure(SyncContext),
    /// Local change: debounce a sync.
    Trigger,
    /// Manual sync: run as soon as possible.
    SyncNow,
    /// Test credentials and connectivity without reading vault data or writing anything.
    TestConnection(S3Config),
    ResolveDeletion {
        plan: SyncPlan,
        resolution: DeletionResolution,
    },
    RestoreVault(SyncContext),
    Security(SecurityRequest),
}

/// A generation-bound security command. The operation ID remains stable across two-step flows.
pub struct SecurityRequest {
    pub generation: u64,
    pub operation_id: u64,
    pub command: SecurityCommand,
}

pub enum SecurityCommand {
    Unlock {
        password: Option<Zeroizing<String>>,
    },
    Lock,
    RefreshSnapshot,
    PrepareMigration {
        context: SyncContext,
        target_prefix: String,
        password: Option<Zeroizing<String>>,
    },
    ConfirmMigration {
        recovery_saved: bool,
    },
    CancelMigration,
    BeginPairing {
        context: SyncContext,
        password: Option<Zeroizing<String>>,
    },
    PollPairing,
    ConfirmNewPairing {
        presented_sas: Zeroizing<String>,
    },
    LoadPairingRequest {
        pairing_id: String,
    },
    ApprovePairing {
        presented_sas: Zeroizing<String>,
    },
    CancelPairing,
    RevokeDevice {
        alias: String,
        recovery_phrase: Zeroizing<String>,
    },
    PrepareRecoveryReplacement,
    ConfirmRecoveryReplacement {
        recovery_saved: bool,
    },
    CancelRecoveryReplacement,
    RecoverVault {
        context: SyncContext,
        recovery_phrase: Zeroizing<String>,
        password: Option<Zeroizing<String>>,
    },
    ChangePassword {
        new_password: Zeroizing<String>,
    },
    AcknowledgePlaintextBackup,
    RetryPersistence,
}

impl SecurityCommand {
    fn kind(&self) -> SecurityOperation {
        match self {
            Self::Unlock { .. } => SecurityOperation::Unlock,
            Self::Lock => SecurityOperation::Lock,
            Self::RefreshSnapshot => SecurityOperation::RefreshSnapshot,
            Self::PrepareMigration { .. } => SecurityOperation::PrepareMigration,
            Self::ConfirmMigration { .. } => SecurityOperation::ConfirmMigration,
            Self::CancelMigration => SecurityOperation::CancelMigration,
            Self::BeginPairing { .. } => SecurityOperation::BeginPairing,
            Self::PollPairing => SecurityOperation::PollPairing,
            Self::ConfirmNewPairing { .. } => SecurityOperation::ConfirmNewPairing,
            Self::LoadPairingRequest { .. } => SecurityOperation::LoadPairingRequest,
            Self::ApprovePairing { .. } => SecurityOperation::ApprovePairing,
            Self::CancelPairing => SecurityOperation::CancelPairing,
            Self::RevokeDevice { .. } => SecurityOperation::RevokeDevice,
            Self::PrepareRecoveryReplacement => SecurityOperation::PrepareRecoveryReplacement,
            Self::ConfirmRecoveryReplacement { .. } => {
                SecurityOperation::ConfirmRecoveryReplacement
            }
            Self::CancelRecoveryReplacement => SecurityOperation::CancelRecoveryReplacement,
            Self::RecoverVault { .. } => SecurityOperation::RecoverVault,
            Self::ChangePassword { .. } => SecurityOperation::ChangePassword,
            Self::AcknowledgePlaintextBackup => SecurityOperation::AcknowledgePlaintextBackup,
            Self::RetryPersistence => SecurityOperation::RetryPersistence,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecurityOperation {
    Unlock,
    Lock,
    RefreshSnapshot,
    PrepareMigration,
    ConfirmMigration,
    CancelMigration,
    BeginPairing,
    PollPairing,
    ConfirmNewPairing,
    LoadPairingRequest,
    ApprovePairing,
    CancelPairing,
    RevokeDevice,
    PrepareRecoveryReplacement,
    ConfirmRecoveryReplacement,
    CancelRecoveryReplacement,
    RecoverVault,
    ChangePassword,
    AcknowledgePlaintextBackup,
    RetryPersistence,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SecurityProtocol {
    #[default]
    Disabled,
    Legacy,
    Encrypted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VaultLockState {
    #[default]
    NotApplicable,
    Locked,
    Unlocked,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeystoreStatus {
    #[default]
    None,
    SecretService,
    PasswordFile,
    PasswordRequired,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceSnapshot {
    pub alias: String,
    pub device_id: String,
    pub paired_at: i64,
    pub current: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecuritySnapshot {
    pub protocol: SecurityProtocol,
    pub lock_state: VaultLockState,
    pub keystore: KeystoreStatus,
    pub prefix: Option<String>,
    pub vault_id: Option<String>,
    pub keyset_id: Option<String>,
    pub key_generation: u64,
    pub device_alias: Option<String>,
    pub can_unlock: bool,
    pub devices: Vec<DeviceSnapshot>,
    pub devices_error: Option<String>,
    pub plaintext_backup_prefix: Option<String>,
    pub plaintext_backup_acknowledged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingRole {
    NewDevice,
    ExistingDevice,
}

impl SecurityEvent {
    pub fn generation(&self) -> u64 {
        match self {
            Self::Snapshot { generation, .. }
            | Self::OperationSucceeded { generation, .. }
            | Self::OperationFailed { generation, .. }
            | Self::MigrationPrepared { generation, .. }
            | Self::MigrationCommitted { generation, .. }
            | Self::PairingStarted { generation, .. }
            | Self::PairingPending { generation, .. }
            | Self::PairingChallenge { generation, .. }
            | Self::RecoveryReplacementPrepared { generation, .. }
            | Self::ContextSucceeded { generation, .. } => *generation,
        }
    }
}

pub enum SecurityEvent {
    Snapshot {
        generation: u64,
        snapshot: SecuritySnapshot,
    },
    OperationSucceeded {
        generation: u64,
        operation_id: u64,
        operation: SecurityOperation,
        snapshot: SecuritySnapshot,
    },
    OperationFailed {
        generation: u64,
        operation_id: u64,
        operation: SecurityOperation,
        message: String,
        committed: bool,
        save_only: bool,
    },
    MigrationPrepared {
        generation: u64,
        operation_id: u64,
        target_prefix: String,
        recovery_phrase: Zeroizing<String>,
    },
    MigrationCommitted {
        generation: u64,
        operation_id: u64,
        context: Box<SyncContext>,
        report: Box<SyncReport>,
        synced_at: i64,
        snapshot: SecuritySnapshot,
    },
    PairingStarted {
        generation: u64,
        operation_id: u64,
        pairing_id: String,
        expires_at: i64,
    },
    PairingPending {
        generation: u64,
        operation_id: u64,
    },
    PairingChallenge {
        generation: u64,
        operation_id: u64,
        role: PairingRole,
        pairing_id: String,
        new_device_alias: String,
        presented_sas: Zeroizing<String>,
    },
    RecoveryReplacementPrepared {
        generation: u64,
        operation_id: u64,
        recovery_phrase: Zeroizing<String>,
    },
    ContextSucceeded {
        generation: u64,
        operation_id: u64,
        operation: SecurityOperation,
        context: Box<SyncContext>,
        snapshot: SecuritySnapshot,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecurityFailureKind {
    Locked,
    WrongKey,
    Revoked,
    Protocol,
    Keystore,
    Recovery,
}

pub enum SyncEvent {
    Disabled,
    ConfigError {
        message: String,
    },
    Started,
    Succeeded {
        report: SyncReport,
        synced_at: i64,
        manual: bool,
    },
    ConfirmationRequired {
        plan: SyncPlan,
    },
    PlanInvalidated,
    Failed {
        message: String,
        retry_in_secs: u64,
    },
    SecurityFailed {
        generation: u64,
        kind: SecurityFailureKind,
        message: String,
    },
    Security(SecurityEvent),
    ConnectionTested {
        result: std::result::Result<(), String>,
    },
    RestoreSucceeded {
        context: Box<SyncContext>,
        report: SyncReport,
        synced_at: i64,
    },
    RestoreFailed {
        message: String,
    },
}

enum KeystoreState {
    None,
    SecretService(SecretServiceKeystore),
    Password(PasswordKeystore),
    PasswordLocked {
        path: PathBuf,
        requires_password: bool,
    },
}

impl KeystoreState {
    fn save(&self, secrets: &VaultSecrets) -> Result<(), SyncError> {
        match self {
            Self::SecretService(keystore) => keystore.save(secrets),
            Self::Password(keystore) => keystore.save(secrets),
            Self::PasswordLocked { .. } | Self::None => Err(SyncError::KeystoreLocked),
        }
    }

    fn load(&self, vault_id: &str) -> Result<Option<VaultSecrets>, SyncError> {
        match self {
            Self::SecretService(keystore) => keystore.load(vault_id),
            Self::Password(keystore) => keystore.load(vault_id),
            Self::PasswordLocked { .. } | Self::None => Err(SyncError::KeystoreLocked),
        }
    }

    fn status(&self) -> KeystoreStatus {
        match self {
            Self::None => KeystoreStatus::None,
            Self::SecretService(_) => KeystoreStatus::SecretService,
            Self::Password(_) => KeystoreStatus::PasswordFile,
            Self::PasswordLocked {
                requires_password, ..
            } => {
                if *requires_password {
                    KeystoreStatus::PasswordRequired
                } else {
                    KeystoreStatus::PasswordFile
                }
            }
        }
    }
}

struct ActiveSync {
    context: SyncContext,
    store: Arc<dyn ObjectStore>,
    vault_root: PathBuf,
    state_path: PathBuf,
    keystore_path: PathBuf,
    prefix: String,
    device_id: String,
    protocol: SecurityProtocol,
    vault_id: Option<String>,
    local_state: LocalSyncState,
    secrets: Option<VaultSecrets>,
    migrated_secrets: Option<PreparedMigration<'static>>,
    keystore: KeystoreState,
    can_unlock: bool,
    devices: Vec<DeviceSnapshot>,
    devices_error: Option<String>,
    startup_failure: Option<(SecurityFailureKind, String)>,
}

impl ActiveSync {
    async fn from_context(context: SyncContext) -> Result<Option<Self>, SyncError> {
        let Some(s3) = context.s3.as_ref().filter(|s3| s3.is_configured()) else {
            return Ok(None);
        };
        let store = build_s3_store(s3)?;
        Self::from_context_with_store(context, store).await
    }

    async fn from_context_with_store(
        mut context: SyncContext,
        store: Arc<dyn ObjectStore>,
    ) -> Result<Option<Self>, SyncError> {
        let Some(s3) = context.s3.as_ref().filter(|s3| s3.is_configured()) else {
            return Ok(None);
        };
        let (Some(vault_root), Some(state_path), Some(keystore_path)) = (
            context.vault_root.clone(),
            context.state_path.clone(),
            context.keystore_path.clone(),
        ) else {
            return Ok(None);
        };
        let prefix = s3.normalized_prefix();
        let local_state = load_sync_state(&state_path)?;
        let remote_bytes = fetch_manifest_bytes(store.as_ref(), &prefix).await?;
        let mut remote_vault_id = None;
        let remote_header = match remote_bytes.as_deref() {
            Some(bytes) => match ManifestHeader::peek(bytes) {
                Ok(header) => {
                    remote_vault_id = Some(header.vault_id.clone());
                    Some(header)
                }
                Err(error) if local_state.protocol_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION => {
                    return Err(error);
                }
                Err(_) => {
                    let manifest: Manifest = serde_json::from_slice(bytes).map_err(|error| {
                        SyncError::InvalidManifest(format!("invalid remote manifest: {error}"))
                    })?;
                    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
                        return Err(SyncError::ProtocolMismatch {
                            expected: MANIFEST_SCHEMA_VERSION,
                            found: manifest.schema_version,
                        });
                    }
                    remote_vault_id = Some(manifest.vault_id);
                    None
                }
            },
            None => None,
        };
        if let (Some(local), Some(remote)) = (&local_state.vault_id, &remote_vault_id)
            && local != remote
        {
            return Err(SyncError::VaultIdMismatch {
                local: local.clone(),
                remote: remote.clone(),
            });
        }
        let password_file_exists = keystore_path.is_file();
        let mut encrypted_evidence = local_state.protocol_version
            == ENCRYPTED_MANIFEST_SCHEMA_VERSION
            || remote_header.is_some()
            || password_file_exists;
        let vault_id = remote_vault_id.or_else(|| local_state.vault_id.clone());

        let mut secret_service = None;
        let mut secret_probe = None;
        if !password_file_exists
            && let Some(id) = vault_id.as_deref()
            && let Ok(service) = SecretServiceKeystore::connect()
        {
            match service.load(id) {
                Ok(secrets) => {
                    encrypted_evidence |= secrets.is_some();
                    secret_probe = Some(Ok(secrets));
                }
                Err(error) if !encrypted_evidence && !s3.encryption_required => {
                    return Err(error);
                }
                Err(error) => secret_probe = Some(Err(error)),
            }
            secret_service = Some(service);
        }
        if s3.encryption_required && !encrypted_evidence {
            return Err(SyncError::EncryptionRequired);
        }
        let protocol = if s3.encryption_required || encrypted_evidence {
            SecurityProtocol::Encrypted
        } else {
            SecurityProtocol::Legacy
        };
        if protocol == SecurityProtocol::Encrypted
            && let Some(s3) = context.s3.as_mut()
        {
            s3.encryption_required = true;
        }

        let mut startup_failure = None;
        let (secrets, keystore, can_unlock) = if protocol == SecurityProtocol::Legacy {
            (None, KeystoreState::None, false)
        } else if password_file_exists {
            (
                None,
                KeystoreState::PasswordLocked {
                    path: keystore_path.clone(),
                    requires_password: true,
                },
                true,
            )
        } else if let Some(service) = secret_service {
            match secret_probe {
                Some(Ok(secrets)) => {
                    let can_unlock = secrets.is_some();
                    (secrets, KeystoreState::SecretService(service), can_unlock)
                }
                Some(Err(error)) => {
                    let kind =
                        security_failure_kind(&error).unwrap_or(SecurityFailureKind::Keystore);
                    startup_failure = Some((kind, error.to_string()));
                    (None, KeystoreState::SecretService(service), true)
                }
                None => (None, KeystoreState::SecretService(service), false),
            }
        } else {
            (
                None,
                KeystoreState::PasswordLocked {
                    path: keystore_path.clone(),
                    requires_password: true,
                },
                false,
            )
        };

        let mut active = Self {
            context,
            store,
            vault_root,
            state_path,
            keystore_path,
            prefix,
            device_id: String::new(),
            protocol,
            vault_id,
            local_state,
            secrets,
            migrated_secrets: None,
            keystore,
            can_unlock,
            devices: Vec::new(),
            devices_error: None,
            startup_failure,
        };
        active.device_id = active.context.device_id.clone();
        if active.security().is_some() {
            active.refresh_devices().await;
        }
        Ok(Some(active))
    }

    fn security(&self) -> Option<&VaultSecrets> {
        self.secrets.as_ref().or_else(|| {
            self.migrated_secrets
                .as_ref()
                .map(|migration| migration.secrets())
        })
    }

    fn security_mut(&mut self) -> Result<&mut VaultSecrets, SyncError> {
        if self.migrated_secrets.is_some() {
            let vault_id = self.vault_id.clone().ok_or(SyncError::EncryptionRequired)?;
            let secrets = self.keystore.load(&vault_id)?;
            self.secrets = secrets;
            self.migrated_secrets = None;
        }
        self.secrets.as_mut().ok_or(SyncError::EncryptionRequired)
    }

    fn options(&self, now: i64) -> SyncOptions<'_> {
        let options = SyncOptions::new(
            &self.vault_root,
            &self.state_path,
            &self.prefix,
            &self.device_id,
            now,
        );
        match self.security() {
            Some(secrets) => options.with_security(secrets),
            None => options,
        }
    }

    fn is_unlocked(&self) -> bool {
        self.protocol == SecurityProtocol::Legacy || self.security().is_some()
    }

    fn lock(&mut self) {
        self.secrets = None;
        self.migrated_secrets = None;
        if self.protocol == SecurityProtocol::Encrypted {
            let requires_password = !matches!(self.keystore, KeystoreState::SecretService(_));
            self.keystore = match &self.keystore {
                KeystoreState::SecretService(_) => SecretServiceKeystore::connect().map_or(
                    KeystoreState::PasswordLocked {
                        path: self.keystore_path.clone(),
                        requires_password: true,
                    },
                    KeystoreState::SecretService,
                ),
                _ => KeystoreState::PasswordLocked {
                    path: self.keystore_path.clone(),
                    requires_password,
                },
            };
            self.can_unlock = true;
            self.devices.clear();
            self.devices_error = None;
        }
    }

    async fn unlock(&mut self, password: Option<Zeroizing<String>>) -> Result<(), SyncError> {
        if self.protocol != SecurityProtocol::Encrypted {
            return Err(SyncError::Other(
                "plaintext sync does not have a lock".into(),
            ));
        }
        if self.security().is_some() {
            return Ok(());
        }
        let vault_id = self.vault_id.clone().ok_or(SyncError::EncryptionRequired)?;
        match &self.keystore {
            KeystoreState::SecretService(service) => {
                self.secrets = service.load(&vault_id)?;
                if self.secrets.is_none() {
                    return Err(SyncError::EncryptionRequired);
                }
            }
            KeystoreState::PasswordLocked { path, .. } => {
                let password = password.ok_or(SyncError::EncryptionRequired)?;
                let keystore = PasswordKeystore::new(path, password.as_str().to_owned());
                let secrets = keystore
                    .load(&vault_id)?
                    .ok_or(SyncError::EncryptionRequired)?;
                self.keystore = KeystoreState::Password(keystore);
                self.secrets = Some(secrets);
            }
            KeystoreState::Password(_) | KeystoreState::None => {
                return Err(SyncError::KeystoreLocked);
            }
        }
        self.can_unlock = true;
        self.refresh_devices().await;
        Ok(())
    }

    async fn refresh_devices(&mut self) {
        let Some(secrets) = self.security() else {
            self.devices.clear();
            return;
        };
        let result = read_device_list(self.store.as_ref(), &self.prefix, secrets).await;
        match result {
            Ok(devices) => {
                self.devices = devices;
                self.devices_error = None;
            }
            Err(error) => {
                self.devices.clear();
                self.devices_error = Some(error.to_string());
            }
        }
    }

    fn snapshot(&self) -> SecuritySnapshot {
        let context = self.security().map(|secrets| secrets.context());
        SecuritySnapshot {
            protocol: self.protocol,
            lock_state: match self.protocol {
                SecurityProtocol::Disabled => VaultLockState::NotApplicable,
                SecurityProtocol::Legacy => VaultLockState::NotApplicable,
                SecurityProtocol::Encrypted if self.security().is_some() => {
                    VaultLockState::Unlocked
                }
                SecurityProtocol::Encrypted => VaultLockState::Locked,
            },
            keystore: self.keystore.status(),
            prefix: Some(self.prefix.clone()),
            vault_id: context
                .as_ref()
                .map(|context| context.vault_id.clone())
                .or_else(|| self.vault_id.clone()),
            keyset_id: context
                .as_ref()
                .map(|context| context.keyset_id.clone())
                .or_else(|| self.local_state.keyset_id.clone()),
            key_generation: context
                .as_ref()
                .map_or(self.local_state.key_generation, |context| {
                    context.key_generation
                }),
            device_alias: self
                .security()
                .map(|secrets| secrets.device_identity().alias.clone())
                .or_else(|| self.local_state.device_alias.clone()),
            can_unlock: self.can_unlock,
            devices: self.devices.clone(),
            devices_error: self.devices_error.clone(),
            plaintext_backup_prefix: self.local_state.plaintext_backup_prefix.clone(),
            plaintext_backup_acknowledged: self.context.plaintext_backup_acknowledged,
        }
    }

    fn save_security(&self) -> Result<(), SyncError> {
        self.keystore
            .save(self.security().ok_or(SyncError::EncryptionRequired)?)
    }

    fn validate_adoption_identity(&self, vault_id: &str) -> Result<(), SyncError> {
        for established in [&self.local_state.vault_id, &self.vault_id]
            .into_iter()
            .flatten()
        {
            if established != vault_id {
                return Err(SyncError::VaultIdMismatch {
                    local: established.clone(),
                    remote: vault_id.to_string(),
                });
            }
        }
        Ok(())
    }

    fn prepare_adoption(&mut self, vault_id: &str) -> Result<(), SyncError> {
        self.validate_adoption_identity(vault_id)?;
        if self.local_state.protocol_version != ENCRYPTED_MANIFEST_SCHEMA_VERSION
            || self.local_state.vault_id.is_none()
        {
            self.local_state = LocalSyncState::default();
        }
        Ok(())
    }

    fn persist_adopted_state(&mut self) -> Result<(), SyncError> {
        self.validate_adoption_identity(
            &self
                .security()
                .ok_or(SyncError::EncryptionRequired)?
                .context()
                .vault_id
                .clone(),
        )?;
        let (vault_id, keyset_id, key_generation, device_alias) = {
            let secrets = self.security().ok_or(SyncError::EncryptionRequired)?;
            (
                secrets.context().vault_id.clone(),
                secrets.context().keyset_id.clone(),
                secrets.context().key_generation,
                secrets.device_identity().alias.clone(),
            )
        };
        self.local_state.schema_version = notas_core::sync::STATE_SCHEMA_VERSION;
        self.local_state.protocol_version = ENCRYPTED_MANIFEST_SCHEMA_VERSION;
        self.local_state.vault_id = Some(vault_id);
        self.local_state.key_generation = key_generation;
        self.local_state.keyset_id = Some(keyset_id);
        self.local_state.device_alias = Some(device_alias);
        if let Some(parent) = self.state_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| SyncError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        save_sync_state(&self.state_path, &self.local_state)
    }

    fn adopt_secrets(
        &mut self,
        secrets: VaultSecrets,
        keystore: KeystoreState,
    ) -> Result<(), SyncError> {
        self.prepare_adoption(&secrets.context().vault_id.clone())?;
        self.protocol = SecurityProtocol::Encrypted;
        if let Some(s3) = self.context.s3.as_mut() {
            s3.encryption_required = true;
        }
        self.vault_id = Some(secrets.context().vault_id.clone());
        self.secrets = Some(secrets);
        self.migrated_secrets = None;
        self.keystore = keystore;
        self.can_unlock = true;
        self.persist_adopted_state()
    }
}

async fn fetch_manifest_bytes(
    store: &dyn ObjectStore,
    prefix: &str,
) -> Result<Option<Vec<u8>>, SyncError> {
    match store.get(&manifest_path(prefix)).await {
        Ok(result) => Ok(Some(result.bytes().await?.to_vec())),
        Err(object_store::Error::NotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn read_device_list(
    store: &dyn ObjectStore,
    prefix: &str,
    secrets: &VaultSecrets,
) -> Result<Vec<DeviceSnapshot>, SyncError> {
    let bytes = fetch_manifest_bytes(store, prefix)
        .await?
        .ok_or(SyncError::MissingEncryptedManifest)?;
    let header = ManifestHeader::peek(&bytes)?;
    if &header.context() != secrets.context() {
        return Err(SyncError::KeysetChanged);
    }
    let plaintext = open_manifest(&bytes, secrets.vault_key(), secrets.context())?;
    let manifest: Manifest = serde_json::from_slice(&plaintext)
        .map_err(|error| SyncError::InvalidManifest(error.to_string()))?;
    let current = &secrets.device_identity().alias;
    Ok(manifest
        .devices
        .into_values()
        .map(|identity| DeviceSnapshot {
            current: &identity.alias == current,
            alias: identity.alias,
            device_id: identity.device_id,
            paired_at: identity.paired_at,
        })
        .collect())
}

fn keystore_for_new_secrets(
    path: &Path,
    password: Option<&str>,
) -> Result<KeystoreState, SyncError> {
    if path.is_file() {
        let password = password.ok_or_else(|| {
            SyncError::Keystore("a password is required for the existing password keystore".into())
        })?;
        return Ok(KeystoreState::Password(PasswordKeystore::new(
            path, password,
        )));
    }
    match SecretServiceKeystore::connect() {
        Ok(service) => Ok(KeystoreState::SecretService(service)),
        Err(_) => {
            let password = password.ok_or_else(|| {
                SyncError::SecretServiceUnavailable(
                    "Secret Service is unavailable; choose a password for encrypted storage".into(),
                )
            })?;
            Ok(KeystoreState::Password(PasswordKeystore::new(
                path, password,
            )))
        }
    }
}

struct PendingMigration {
    operation_id: u64,
    active: ActiveSync,
    prepared: PreparedMigration<'static>,
    keystore: KeystoreState,
    target_prefix: String,
    now: i64,
    report: Option<SyncReport>,
}

struct PendingNewPairing {
    operation_id: u64,
    active: ActiveSync,
    pairing: Option<PendingPairing>,
    challenge: Option<PairingChallenge>,
    password: Option<Zeroizing<String>>,
    unlocked: Option<VaultSecrets>,
    keystore: Option<KeystoreState>,
    committed: bool,
    adopted: bool,
}

struct PendingApproval {
    operation_id: u64,
    challenge: PairingChallenge,
}

struct PendingRecovery {
    operation_id: u64,
    prepared: PreparedRecoveryReplacement,
}

struct PendingRecoveryReset {
    operation_id: u64,
    active: ActiveSync,
    secrets: Option<VaultSecrets>,
    keystore: Option<KeystoreState>,
    committed: bool,
    adopted: bool,
}

struct PendingSaveRetry {
    operation_id: u64,
    operation: SecurityOperation,
}

enum PendingAdoption {
    Migration {
        operation_id: u64,
        context: Box<SyncContext>,
        report: Box<SyncReport>,
        synced_at: i64,
    },
    Context {
        operation_id: u64,
        operation: SecurityOperation,
        context: Box<SyncContext>,
    },
}

impl PendingAdoption {
    fn context(&self) -> &SyncContext {
        match self {
            Self::Migration { context, .. } | Self::Context { context, .. } => context.as_ref(),
        }
    }
}

#[derive(Debug)]
struct OperationFailure {
    message: String,
    committed: bool,
    save_only: bool,
}

impl OperationFailure {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            committed: false,
            save_only: false,
        }
    }

    fn committed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            committed: true,
            save_only: false,
        }
    }

    fn save_only(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            committed: true,
            save_only: true,
        }
    }
}

impl From<SyncError> for OperationFailure {
    fn from(error: SyncError) -> Self {
        Self::new(error.to_string())
    }
}

struct Worker {
    events: Sender<SyncEvent>,
    active: Option<ActiveSync>,
    pending_plan: Option<SyncPlan>,
    pending_migration: Option<PendingMigration>,
    pending_new_pairing: Option<PendingNewPairing>,
    pending_approval: Option<PendingApproval>,
    pending_recovery: Option<PendingRecovery>,
    pending_recovery_reset: Option<PendingRecoveryReset>,
    pending_save_retry: Option<PendingSaveRetry>,
    pending_adoption: Option<PendingAdoption>,
    retry_context: Option<SyncContext>,
    deadline: Option<Instant>,
    pairing_deadline: Option<Instant>,
    next_run_manual: bool,
    failures: u32,
    in_backoff: bool,
    generation: u64,
}

impl Worker {
    fn new(events: Sender<SyncEvent>) -> Self {
        Self {
            events,
            active: None,
            pending_plan: None,
            pending_migration: None,
            pending_new_pairing: None,
            pending_approval: None,
            pending_recovery: None,
            pending_recovery_reset: None,
            pending_save_retry: None,
            pending_adoption: None,
            retry_context: None,
            deadline: None,
            pairing_deadline: None,
            next_run_manual: false,
            failures: 0,
            in_backoff: false,
            generation: 0,
        }
    }

    fn send(&self, event: SyncEvent) {
        send(&self.events, event);
    }

    fn snapshot(&self) -> SecuritySnapshot {
        self.active
            .as_ref()
            .map_or_else(SecuritySnapshot::default, ActiveSync::snapshot)
    }

    fn emit_snapshot(&self) {
        self.send(SyncEvent::Security(SecurityEvent::Snapshot {
            generation: self.generation,
            snapshot: self.snapshot(),
        }));
    }

    fn operation_succeeded(&self, operation_id: u64, operation: SecurityOperation) {
        self.send(SyncEvent::Security(SecurityEvent::OperationSucceeded {
            generation: self.generation,
            operation_id,
            operation,
            snapshot: self.snapshot(),
        }));
    }

    fn emit_pending_adoption(&self) {
        let Some(pending) = self.pending_adoption.as_ref() else {
            return;
        };
        match pending {
            PendingAdoption::Migration {
                operation_id,
                context,
                report,
                synced_at,
            } => self.send(SyncEvent::Security(SecurityEvent::MigrationCommitted {
                generation: self.generation,
                operation_id: *operation_id,
                context: context.clone(),
                report: report.clone(),
                synced_at: *synced_at,
                snapshot: self.snapshot(),
            })),
            PendingAdoption::Context {
                operation_id,
                operation,
                context,
            } => self.send(SyncEvent::Security(SecurityEvent::ContextSucceeded {
                generation: self.generation,
                operation_id: *operation_id,
                operation: *operation,
                context: context.clone(),
                snapshot: self.snapshot(),
            })),
        }
    }

    fn security_busy(&self) -> bool {
        self.pending_migration.is_some()
            || self.pending_new_pairing.is_some()
            || self.pending_approval.is_some()
            || self.pending_recovery.is_some()
            || self.pending_recovery_reset.is_some()
            || self.pending_save_retry.is_some()
            || self.pending_adoption.is_some()
            || self.pending_plan.is_some()
    }

    fn can_sync(&self) -> bool {
        self.active.as_ref().is_some_and(ActiveSync::is_unlocked) && !self.security_busy()
    }

    fn has_committed_pending(&self) -> bool {
        self.pending_migration
            .as_ref()
            .is_some_and(|pending| pending.prepared.is_committed())
            || self
                .pending_new_pairing
                .as_ref()
                .is_some_and(|pending| pending.committed)
            || self
                .pending_recovery_reset
                .as_ref()
                .is_some_and(|pending| pending.committed)
            || self.pending_save_retry.is_some()
            || self.pending_adoption.is_some()
    }

    fn committed_pending_request(&self) -> Option<(u64, SecurityOperation)> {
        if let Some(pending) = self
            .pending_migration
            .as_ref()
            .filter(|pending| pending.prepared.is_committed())
        {
            return Some((pending.operation_id, SecurityOperation::ConfirmMigration));
        }
        if let Some(pending) = self
            .pending_new_pairing
            .as_ref()
            .filter(|pending| pending.committed)
        {
            return Some((pending.operation_id, SecurityOperation::ConfirmNewPairing));
        }
        if let Some(pending) = self
            .pending_recovery_reset
            .as_ref()
            .filter(|pending| pending.committed)
        {
            return Some((pending.operation_id, SecurityOperation::RecoverVault));
        }
        self.pending_save_retry
            .as_ref()
            .map(|pending| (pending.operation_id, pending.operation))
    }

    fn reject_committed_reconfiguration(&mut self) -> bool {
        if self.pending_adoption.is_some() {
            self.send(SyncEvent::ConfigError {
                message:
                    "finish the committed context adoption before changing vault configuration"
                        .into(),
            });
            self.emit_pending_adoption();
            return true;
        }
        let Some((operation_id, operation)) = self.committed_pending_request() else {
            return false;
        };
        self.send(SyncEvent::ConfigError {
            message: "finish the committed security persistence retry before changing vault configuration".into(),
        });
        self.send(SyncEvent::Security(SecurityEvent::OperationFailed {
            generation: self.generation,
            operation_id,
            operation,
            message: "configuration change deferred until committed credentials and local state are saved".into(),
            committed: true,
            save_only: true,
        }));
        true
    }

    fn reset_operations(&mut self) {
        if self.has_committed_pending() {
            return;
        }
        self.pending_plan = None;
        self.pending_migration = None;
        self.pending_new_pairing = None;
        self.pending_approval = None;
        self.pending_recovery = None;
        self.pending_recovery_reset = None;
        self.pending_save_retry = None;
        self.pairing_deadline = None;
        self.deadline = None;
        self.next_run_manual = false;
        self.failures = 0;
        self.in_backoff = false;
    }

    fn prepare_configure(&mut self, context: &SyncContext) -> bool {
        if self.pending_adoption.is_some() {
            if self
                .pending_adoption
                .as_ref()
                .is_some_and(|pending| pending.context() == context)
            {
                self.pending_adoption = None;
            } else {
                self.generation = self.generation.wrapping_add(1);
                self.reject_committed_reconfiguration();
                return false;
            }
        }
        if self.has_committed_pending() {
            self.generation = self.generation.wrapping_add(1);
            self.reject_committed_reconfiguration();
            return false;
        }
        self.reset_operations();
        self.retry_context = None;
        self.active = None;
        self.generation = self.generation.wrapping_add(1);
        true
    }

    async fn configure(&mut self, context: SyncContext) {
        if self.prepare_configure(&context) {
            self.attempt_configure(context, None).await;
        }
    }

    #[cfg(test)]
    async fn configure_with_store(&mut self, context: SyncContext, store: Arc<dyn ObjectStore>) {
        if self.prepare_configure(&context) {
            self.attempt_configure(context, Some(store)).await;
        }
    }

    async fn retry_configure(&mut self, context: SyncContext) {
        self.attempt_configure(context, None).await;
    }

    async fn attempt_configure(
        &mut self,
        context: SyncContext,
        store_override: Option<Arc<dyn ObjectStore>>,
    ) {
        let configured = match store_override {
            Some(store) => ActiveSync::from_context_with_store(context.clone(), store).await,
            None => ActiveSync::from_context(context.clone()).await,
        };
        match configured {
            Ok(Some(active)) => {
                let startup_failure = active.startup_failure.clone();
                self.retry_context = None;
                self.failures = 0;
                self.in_backoff = false;
                self.active = Some(active);
                if self.can_sync() {
                    self.deadline = Some(Instant::now());
                }
                self.emit_snapshot();
                if let Some((kind, message)) = startup_failure {
                    self.send(SyncEvent::SecurityFailed {
                        generation: self.generation,
                        kind,
                        message,
                    });
                }
            }
            Ok(None) => {
                self.retry_context = None;
                self.failures = 0;
                self.in_backoff = false;
                self.send(SyncEvent::Disabled);
                self.emit_snapshot();
            }
            Err(error) if security_failure_kind(&error).is_none() => {
                self.active = None;
                self.retry_context = Some(context);
                self.emit_snapshot();
                self.handle_retryable_error(&error);
            }
            Err(error) => {
                self.active = None;
                self.retry_context = None;
                let message = error.to_string();
                self.send(SyncEvent::ConfigError {
                    message: message.clone(),
                });
                self.emit_snapshot();
                if let Some(kind) = security_failure_kind(&error) {
                    self.send(SyncEvent::SecurityFailed {
                        generation: self.generation,
                        kind,
                        message,
                    });
                }
            }
        }
    }

    async fn handle_security(&mut self, request: SecurityRequest) {
        if request.generation != self.generation {
            return;
        }
        let SecurityRequest {
            operation_id,
            command,
            ..
        } = request;
        let operation = command.kind();
        let result = match command {
            SecurityCommand::Unlock { password } => self.unlock(operation_id, password).await,
            SecurityCommand::Lock => self.lock(operation_id),
            SecurityCommand::RefreshSnapshot => {
                if let Some(active) = self.active.as_mut() {
                    if let Ok(state) = load_sync_state(&active.state_path) {
                        active.local_state = state;
                    }
                    active.refresh_devices().await;
                }
                self.operation_succeeded(operation_id, SecurityOperation::RefreshSnapshot);
                Ok(())
            }
            SecurityCommand::PrepareMigration {
                context,
                target_prefix,
                password,
            } => {
                self.prepare_migration(operation_id, context, target_prefix, password)
                    .await
            }
            SecurityCommand::ConfirmMigration { recovery_saved } => {
                self.confirm_migration(operation_id, recovery_saved).await
            }
            SecurityCommand::CancelMigration => self.cancel_migration(operation_id),
            SecurityCommand::BeginPairing { context, password } => {
                self.begin_pairing(operation_id, context, password).await
            }
            SecurityCommand::PollPairing => self.poll_pairing(operation_id).await,
            SecurityCommand::ConfirmNewPairing { presented_sas } => {
                self.confirm_new_pairing(operation_id, presented_sas).await
            }
            SecurityCommand::LoadPairingRequest { pairing_id } => {
                self.load_pairing(operation_id, pairing_id).await
            }
            SecurityCommand::ApprovePairing { presented_sas } => {
                self.approve_pairing(operation_id, presented_sas).await
            }
            SecurityCommand::CancelPairing => self.cancel_pairing(operation_id),
            SecurityCommand::RevokeDevice {
                alias,
                recovery_phrase,
            } => {
                self.revoke_device(operation_id, alias, recovery_phrase)
                    .await
            }
            SecurityCommand::PrepareRecoveryReplacement => self.prepare_recovery(operation_id),
            SecurityCommand::ConfirmRecoveryReplacement { recovery_saved } => {
                self.confirm_recovery(operation_id, recovery_saved).await
            }
            SecurityCommand::CancelRecoveryReplacement => self.cancel_recovery(operation_id),
            SecurityCommand::RecoverVault {
                context,
                recovery_phrase,
                password,
            } => {
                self.recover_vault(operation_id, context, recovery_phrase, password)
                    .await
            }
            SecurityCommand::ChangePassword { new_password } => {
                self.change_password(operation_id, new_password)
            }
            SecurityCommand::AcknowledgePlaintextBackup => self.acknowledge_backup(operation_id),
            SecurityCommand::RetryPersistence => self.retry_persistence(operation_id).await,
        };
        if let Err(failure) = result {
            self.send(SyncEvent::Security(SecurityEvent::OperationFailed {
                generation: self.generation,
                operation_id,
                operation,
                message: failure.message,
                committed: failure.committed,
                save_only: failure.save_only,
            }));
        }
    }

    fn ensure_idle(&self) -> Result<(), OperationFailure> {
        if self.security_busy() {
            Err(OperationFailure::new(
                "finish or cancel the current security operation first",
            ))
        } else {
            Ok(())
        }
    }

    async fn unlock(
        &mut self,
        operation_id: u64,
        password: Option<Zeroizing<String>>,
    ) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
        active.unlock(password).await?;
        self.failures = 0;
        self.in_backoff = false;
        self.deadline = Some(Instant::now());
        self.operation_succeeded(operation_id, SecurityOperation::Unlock);
        Ok(())
    }

    fn lock(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        if self.has_committed_pending() {
            return Err(OperationFailure::save_only(
                "finish the committed persistence retry before locking or changing vaults",
            ));
        }
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
        if active.protocol != SecurityProtocol::Encrypted {
            return Err(OperationFailure::new("plaintext sync does not have a lock"));
        }
        active.lock();
        self.reset_operations();
        self.operation_succeeded(operation_id, SecurityOperation::Lock);
        Ok(())
    }

    async fn prepare_migration(
        &mut self,
        operation_id: u64,
        context: SyncContext,
        target_prefix: String,
        password: Option<Zeroizing<String>>,
    ) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        if target_prefix.trim().is_empty() {
            return Err(OperationFailure::new("enter a target prefix"));
        }
        let now = unix_now();
        self.deadline = None;
        let mut migration_active = ActiveSync::from_context(context)
            .await?
            .ok_or_else(|| OperationFailure::new("complete the S3 and vault settings first"))?;
        if migration_active.protocol != SecurityProtocol::Legacy {
            return Err(OperationFailure::new(
                "this vault already uses encrypted sync",
            ));
        }
        let final_sync = run_sync(
            migration_active.store.as_ref(),
            &migration_active.options(now),
        )
        .await;
        match final_sync {
            Ok(SyncOutcome::Completed(_)) => {
                migration_active.local_state = load_sync_state(&migration_active.state_path)?;
                self.deadline = Some(Instant::now() + PERIODIC);
            }
            Ok(SyncOutcome::ConfirmationRequired(_)) => {
                return Err(OperationFailure::new(
                    "the displayed context needs deletion confirmation; save its settings, resolve deletions there, and retry migration",
                ));
            }
            Err(error) => {
                if security_failure_kind(&error).is_none() {
                    self.handle_retryable_error(&error);
                }
                return Err(error.into());
            }
        }

        let options = MigrationOptions::owned(
            migration_active.vault_root.clone(),
            migration_active.state_path.clone(),
            migration_active.prefix.clone(),
            target_prefix.clone(),
            migration_active.device_id.clone(),
            now,
        );
        let keystore = keystore_for_new_secrets(
            &migration_active.keystore_path,
            password.as_ref().map(|password| password.as_str()),
        )?;
        let prepared = match prepare_migration(migration_active.store.as_ref(), &options).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if security_failure_kind(&error).is_none() {
                    self.handle_retryable_error(&error);
                }
                return Err(error.into());
            }
        };
        let phrase = Zeroizing::new(prepared.recovery_phrase().as_str().to_owned());
        self.pending_migration = Some(PendingMigration {
            operation_id,
            active: migration_active,
            prepared,
            keystore,
            target_prefix: target_prefix.clone(),
            now,
            report: None,
        });
        self.deadline = None;
        self.send(SyncEvent::Security(SecurityEvent::MigrationPrepared {
            generation: self.generation,
            operation_id,
            target_prefix,
            recovery_phrase: phrase,
        }));
        Ok(())
    }

    async fn confirm_migration(
        &mut self,
        operation_id: u64,
        recovery_saved: bool,
    ) -> Result<(), OperationFailure> {
        if !recovery_saved {
            return Err(OperationFailure::new(
                "confirm that the recovery phrase is saved before migrating",
            ));
        }
        let pending = self
            .pending_migration
            .as_mut()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or_else(|| {
                OperationFailure::new("the migration preparation is no longer current")
            })?;
        if pending.report.is_none() {
            let store = pending.active.store.clone();
            match pending.prepared.commit(store.as_ref()).await {
                Ok(report) => pending.report = Some(report),
                Err(error) => {
                    let committed = pending.prepared.is_committed();
                    return Err(OperationFailure {
                        message: error.to_string(),
                        committed,
                        save_only: committed,
                    });
                }
            }
        }
        pending
            .keystore
            .save(pending.prepared.secrets())
            .map_err(|error| {
                OperationFailure::save_only(format!(
                    "encrypted migration committed, but saving vault credentials failed: {error}"
                ))
            })?;
        let local_state = load_sync_state(&pending.active.state_path).map_err(|error| {
            OperationFailure::save_only(format!(
                "encrypted migration committed, but loading local state failed: {error}"
            ))
        })?;
        let report = pending.report.clone().ok_or_else(|| {
            OperationFailure::save_only("committed migration report is unavailable")
        })?;
        pending.active.prefix = pending.target_prefix.clone();
        if let Some(s3) = pending.active.context.s3.as_mut() {
            s3.prefix = pending.target_prefix.clone();
            s3.encryption_required = true;
        }
        pending.active.protocol = SecurityProtocol::Encrypted;
        pending.active.vault_id = Some(pending.prepared.secrets().context().vault_id.clone());
        pending.active.local_state = local_state;

        let mut pending = self.pending_migration.take().ok_or_else(|| {
            OperationFailure::save_only("migration state disappeared after commit")
        })?;
        pending.active.keystore = pending.keystore;
        pending.active.migrated_secrets = Some(pending.prepared);
        pending.active.secrets = None;
        pending.active.can_unlock = true;
        pending.active.refresh_devices().await;
        let context = pending.active.context.clone();
        let now = pending.now;
        self.active = Some(pending.active);
        self.pending_adoption = Some(PendingAdoption::Migration {
            operation_id,
            context: Box::new(context),
            report: Box::new(report),
            synced_at: now,
        });
        self.deadline = None;
        self.emit_pending_adoption();
        Ok(())
    }

    fn cancel_migration(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        let Some(pending) = self.pending_migration.as_ref() else {
            return Err(OperationFailure::new("no migration is prepared"));
        };
        if pending.operation_id != operation_id {
            return Err(OperationFailure::new(
                "the migration preparation is no longer current",
            ));
        }
        if pending.prepared.is_committed() {
            return Err(OperationFailure::save_only(
                "migration already committed; finish saving credentials and configuration instead",
            ));
        }
        self.pending_migration = None;
        self.deadline = Some(Instant::now());
        self.operation_succeeded(operation_id, SecurityOperation::CancelMigration);
        Ok(())
    }

    async fn begin_pairing(
        &mut self,
        operation_id: u64,
        context: SyncContext,
        password: Option<Zeroizing<String>>,
    ) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        let active = ActiveSync::from_context(context)
            .await?
            .ok_or_else(|| OperationFailure::new("complete the S3 and vault settings first"))?;
        if active.protocol != SecurityProtocol::Encrypted {
            return Err(OperationFailure::new(
                "the configured remote is not an encrypted vault",
            ));
        }
        let vault_id = active
            .vault_id
            .as_deref()
            .ok_or_else(|| OperationFailure::new("the encrypted vault ID is unavailable"))?;
        let pairing = begin_pairing(
            active.store.as_ref(),
            &active.prefix,
            vault_id,
            &active.device_id,
            unix_now(),
        )
        .await?;
        let pairing_id = pairing.request().pairing_id().to_owned();
        let expires_at = pairing.request().expires_at();
        self.pending_new_pairing = Some(PendingNewPairing {
            operation_id,
            active,
            pairing: Some(pairing),
            challenge: None,
            password,
            unlocked: None,
            keystore: None,
            committed: false,
            adopted: false,
        });
        self.deadline = None;
        self.pairing_deadline = Some(Instant::now() + PAIRING_POLL);
        self.send(SyncEvent::Security(SecurityEvent::PairingStarted {
            generation: self.generation,
            operation_id,
            pairing_id,
            expires_at,
        }));
        Ok(())
    }

    async fn poll_pairing(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        let pending = self
            .pending_new_pairing
            .as_mut()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or_else(|| OperationFailure::new("the pairing session is no longer current"))?;
        if pending.challenge.is_some() {
            return Ok(());
        }
        let Some(pairing) = pending.pairing.as_ref() else {
            return Ok(());
        };
        match pairing
            .poll(
                pending.active.store.as_ref(),
                &pending.active.prefix,
                unix_now(),
            )
            .await?
        {
            PairingPoll::Pending => {
                self.pairing_deadline = Some(Instant::now() + PAIRING_POLL);
                self.send(SyncEvent::Security(SecurityEvent::PairingPending {
                    generation: self.generation,
                    operation_id,
                }));
            }
            PairingPoll::Challenge(challenge) => {
                let pairing_id = challenge.request().pairing_id().to_owned();
                let new_device_alias = challenge.request().alias().to_owned();
                let sas = Zeroizing::new(challenge.sas().to_string());
                pending.challenge = Some(*challenge);
                self.pairing_deadline = None;
                self.send(SyncEvent::Security(SecurityEvent::PairingChallenge {
                    generation: self.generation,
                    operation_id,
                    role: PairingRole::NewDevice,
                    pairing_id,
                    new_device_alias,
                    presented_sas: sas,
                }));
            }
        }
        Ok(())
    }

    async fn confirm_new_pairing(
        &mut self,
        operation_id: u64,
        presented_sas: Zeroizing<String>,
    ) -> Result<(), OperationFailure> {
        {
            let pending = self
                .pending_new_pairing
                .as_mut()
                .filter(|pending| pending.operation_id == operation_id)
                .ok_or_else(|| OperationFailure::new("the pairing session is no longer current"))?;
            if !pending.committed {
                if pending.keystore.is_none() {
                    let keystore = keystore_for_new_secrets(
                        &pending.active.keystore_path,
                        pending.password.as_ref().map(|password| password.as_str()),
                    )
                    .map_err(|error| {
                        OperationFailure::committed(format!(
                            "the remote device may already be registered, but credential storage setup failed: {error}"
                        ))
                    })?;
                    pending.keystore = Some(keystore);
                }
                let challenge = pending
                    .challenge
                    .as_ref()
                    .ok_or_else(|| OperationFailure::new("wait for the pairing response first"))?;
                let pairing = pending.pairing.as_mut().ok_or_else(|| {
                    OperationFailure::save_only("pairing is already unlocked; retry persistence")
                })?;
                let secrets = pairing
                    .unlock(
                        pending.active.store.as_ref(),
                        &pending.active.prefix,
                        challenge,
                        &presented_sas,
                        unix_now(),
                    )
                    .await?;
                pending.unlocked = Some(secrets);
                pending.committed = true;
            }
        }
        self.persist_new_pairing(operation_id).await
    }

    async fn persist_new_pairing(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        let pending = self
            .pending_new_pairing
            .as_mut()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or_else(|| OperationFailure::new("the pairing session is no longer current"))?;
        if !pending.committed {
            return Err(OperationFailure::new(
                "pairing has not unlocked the vault secrets yet",
            ));
        }
        if !pending.adopted {
            {
                let secrets = pending.unlocked.as_ref().ok_or_else(|| {
                    OperationFailure::save_only("unlocked pairing secrets are unavailable")
                })?;
                let keystore = pending.keystore.as_ref().ok_or_else(|| {
                    OperationFailure::save_only("pairing credential storage is unavailable")
                })?;
                keystore.save(secrets).map_err(|error| {
                    OperationFailure::save_only(format!(
                        "device pairing committed, but saving vault credentials failed: {error}"
                    ))
                })?;
            }
            let secrets = pending.unlocked.take().ok_or_else(|| {
                OperationFailure::save_only("unlocked pairing secrets are unavailable")
            })?;
            let keystore = pending.keystore.take().ok_or_else(|| {
                OperationFailure::save_only("pairing credential storage is unavailable")
            })?;
            let adoption = pending.active.adopt_secrets(secrets, keystore);
            pending.adopted = true;
            adoption.map_err(|error| {
                OperationFailure::save_only(format!(
                    "device pairing committed, but updating local sync state failed: {error}"
                ))
            })?;
        } else {
            pending.active.persist_adopted_state().map_err(|error| {
                OperationFailure::save_only(format!(
                    "device pairing committed, but updating local sync state failed: {error}"
                ))
            })?;
        }
        let mut pending = self.pending_new_pairing.take().ok_or_else(|| {
            OperationFailure::save_only("pairing state disappeared after adoption")
        })?;
        pending.active.refresh_devices().await;
        let context = pending.active.context.clone();
        self.active = Some(pending.active);
        self.pending_adoption = Some(PendingAdoption::Context {
            operation_id,
            operation: SecurityOperation::ConfirmNewPairing,
            context: Box::new(context),
        });
        self.pairing_deadline = None;
        self.deadline = None;
        self.emit_pending_adoption();
        Ok(())
    }

    async fn load_pairing(
        &mut self,
        operation_id: u64,
        pairing_id: String,
    ) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        let now = unix_now();
        let challenge = {
            let active = self
                .active
                .as_mut()
                .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
            let request = load_pairing_request(
                active.store.as_ref(),
                &active.prefix,
                pairing_id.trim(),
                now,
            )
            .await?;
            let store = active.store.clone();
            let prefix = active.prefix.clone();
            let secrets = active.security_mut()?;
            create_pairing_response(store.as_ref(), &prefix, secrets, &request, now).await?
        };
        let pairing_id = challenge.request().pairing_id().to_owned();
        let new_device_alias = challenge.request().alias().to_owned();
        let sas = Zeroizing::new(challenge.sas().to_string());
        self.pending_approval = Some(PendingApproval {
            operation_id,
            challenge,
        });
        self.deadline = None;
        self.send(SyncEvent::Security(SecurityEvent::PairingChallenge {
            generation: self.generation,
            operation_id,
            role: PairingRole::ExistingDevice,
            pairing_id,
            new_device_alias,
            presented_sas: sas,
        }));
        Ok(())
    }

    async fn approve_pairing(
        &mut self,
        operation_id: u64,
        presented_sas: Zeroizing<String>,
    ) -> Result<(), OperationFailure> {
        let pending = self
            .pending_approval
            .as_ref()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or_else(|| OperationFailure::new("the pairing approval is no longer current"))?;
        {
            let active = self
                .active
                .as_mut()
                .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
            let store = active.store.clone();
            let prefix = active.prefix.clone();
            let secrets = active.security_mut()?;
            approve_pairing(
                store.as_ref(),
                &prefix,
                secrets,
                &pending.challenge,
                &presented_sas,
                unix_now(),
            )
            .await?;
        }
        self.pending_save_retry = Some(PendingSaveRetry {
            operation_id,
            operation: SecurityOperation::ApprovePairing,
        });
        self.save_after_commit(operation_id).await
    }

    fn cancel_pairing(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        let new_matches = self
            .pending_new_pairing
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id);
        let approval_matches = self
            .pending_approval
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id);
        if !new_matches && !approval_matches {
            return Err(OperationFailure::new(
                "the pairing session is no longer current",
            ));
        }
        if self
            .pending_new_pairing
            .as_ref()
            .is_some_and(|pending| pending.committed)
            || self
                .pending_save_retry
                .as_ref()
                .is_some_and(|pending| pending.operation == SecurityOperation::ApprovePairing)
        {
            return Err(OperationFailure::save_only(
                "pairing already committed; finish credential and local-state persistence instead",
            ));
        }
        self.pending_new_pairing = None;
        self.pending_approval = None;
        self.pairing_deadline = None;
        self.deadline = Some(Instant::now());
        self.operation_succeeded(operation_id, SecurityOperation::CancelPairing);
        Ok(())
    }

    async fn revoke_device(
        &mut self,
        operation_id: u64,
        alias: String,
        recovery_phrase: Zeroizing<String>,
    ) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        let recovery_key = parse_recovery_phrase(&recovery_phrase)?;
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
        let store = active.store.clone();
        let prefix = active.prefix.clone();
        let secrets = active.security_mut()?;
        revoke_device(store.as_ref(), &prefix, secrets, &alias, &recovery_key).await?;
        self.pending_save_retry = Some(PendingSaveRetry {
            operation_id,
            operation: SecurityOperation::RevokeDevice,
        });
        self.save_after_commit(operation_id).await
    }

    fn prepare_recovery(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.security().is_none())
        {
            return Err(OperationFailure::new("unlock the vault first"));
        }
        let prepared = prepare_recovery_replacement()?;
        let phrase = Zeroizing::new(prepared.recovery_phrase().as_str().to_owned());
        self.pending_recovery = Some(PendingRecovery {
            operation_id,
            prepared,
        });
        self.deadline = None;
        self.send(SyncEvent::Security(
            SecurityEvent::RecoveryReplacementPrepared {
                generation: self.generation,
                operation_id,
                recovery_phrase: phrase,
            },
        ));
        Ok(())
    }

    async fn confirm_recovery(
        &mut self,
        operation_id: u64,
        recovery_saved: bool,
    ) -> Result<(), OperationFailure> {
        if !recovery_saved {
            return Err(OperationFailure::new(
                "confirm that the new recovery phrase is saved before replacing it",
            ));
        }
        let pending = self
            .pending_recovery
            .take()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or_else(|| {
                OperationFailure::new("the recovery replacement is no longer current")
            })?;
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
        let store = active.store.clone();
        let prefix = active.prefix.clone();
        let secrets = active.security_mut()?;
        commit_recovery_replacement(store.as_ref(), &prefix, secrets, pending.prepared).await?;
        self.pending_save_retry = Some(PendingSaveRetry {
            operation_id,
            operation: SecurityOperation::ConfirmRecoveryReplacement,
        });
        self.save_after_commit(operation_id).await
    }

    fn cancel_recovery(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        if self
            .pending_save_retry
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id)
        {
            return Err(OperationFailure::save_only(
                "recovery replacement already committed; finish saving credentials instead",
            ));
        }
        let matches = self
            .pending_recovery
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id);
        if !matches {
            return Err(OperationFailure::new(
                "the recovery replacement is no longer current",
            ));
        }
        self.pending_recovery = None;
        self.deadline = Some(Instant::now());
        self.operation_succeeded(operation_id, SecurityOperation::CancelRecoveryReplacement);
        Ok(())
    }

    async fn recover_vault(
        &mut self,
        operation_id: u64,
        context: SyncContext,
        recovery_phrase: Zeroizing<String>,
        password: Option<Zeroizing<String>>,
    ) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        let recovery_key = parse_recovery_phrase(&recovery_phrase)?;
        let active = ActiveSync::from_context(context)
            .await?
            .ok_or_else(|| OperationFailure::new("complete the S3 and vault settings first"))?;
        if active.protocol != SecurityProtocol::Encrypted {
            return Err(OperationFailure::new(
                "the configured remote is not an encrypted vault",
            ));
        }
        let keystore = keystore_for_new_secrets(
            &active.keystore_path,
            password.as_ref().map(|password| password.as_str()),
        )?;
        self.pending_recovery_reset = Some(PendingRecoveryReset {
            operation_id,
            active,
            secrets: None,
            keystore: Some(keystore),
            committed: false,
            adopted: false,
        });
        let recovered = {
            let pending = self
                .pending_recovery_reset
                .as_mut()
                .expect("pending recovery reset");
            recover_vault(
                pending.active.store.as_ref(),
                &pending.active.prefix,
                &recovery_key,
                &pending.active.device_id,
            )
            .await
        };
        match recovered {
            Ok(secrets) => {
                let pending = self
                    .pending_recovery_reset
                    .as_mut()
                    .expect("pending recovery reset");
                pending.secrets = Some(secrets);
                pending.committed = true;
            }
            Err(error) => {
                self.pending_recovery_reset = None;
                return Err(error.into());
            }
        }
        self.persist_recovery_reset(operation_id).await
    }

    async fn persist_recovery_reset(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        let pending = self
            .pending_recovery_reset
            .as_mut()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or_else(|| OperationFailure::new("the recovery reset is no longer current"))?;
        if !pending.committed {
            return Err(OperationFailure::new(
                "recovery reset has not committed new vault secrets yet",
            ));
        }
        if !pending.adopted {
            {
                let secrets = pending.secrets.as_ref().ok_or_else(|| {
                    OperationFailure::save_only("recovered vault secrets are unavailable")
                })?;
                let keystore = pending.keystore.as_ref().ok_or_else(|| {
                    OperationFailure::save_only("recovery credential storage is unavailable")
                })?;
                keystore.save(secrets).map_err(|error| {
                    OperationFailure::save_only(format!(
                        "recovery reset committed, but saving vault credentials failed: {error}"
                    ))
                })?;
            }
            let secrets = pending.secrets.take().ok_or_else(|| {
                OperationFailure::save_only("recovered vault secrets are unavailable")
            })?;
            let keystore = pending.keystore.take().ok_or_else(|| {
                OperationFailure::save_only("recovery credential storage is unavailable")
            })?;
            let adoption = pending.active.adopt_secrets(secrets, keystore);
            pending.adopted = true;
            adoption.map_err(|error| {
                OperationFailure::save_only(format!(
                    "recovery reset committed, but updating local sync state failed: {error}"
                ))
            })?;
        } else {
            pending.active.persist_adopted_state().map_err(|error| {
                OperationFailure::save_only(format!(
                    "recovery reset committed, but updating local sync state failed: {error}"
                ))
            })?;
        }
        let mut pending = self.pending_recovery_reset.take().ok_or_else(|| {
            OperationFailure::save_only("recovery state disappeared after adoption")
        })?;
        pending.active.refresh_devices().await;
        let context = pending.active.context.clone();
        self.active = Some(pending.active);
        self.pending_adoption = Some(PendingAdoption::Context {
            operation_id,
            operation: SecurityOperation::RecoverVault,
            context: Box::new(context),
        });
        self.deadline = None;
        self.emit_pending_adoption();
        Ok(())
    }

    fn change_password(
        &mut self,
        operation_id: u64,
        new_password: Zeroizing<String>,
    ) -> Result<(), OperationFailure> {
        self.ensure_idle()?;
        if new_password.is_empty() {
            return Err(OperationFailure::new("enter a new password"));
        }
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
        if active.security().is_none() {
            return Err(OperationFailure::new("unlock the vault first"));
        }
        let KeystoreState::Password(keystore) = &mut active.keystore else {
            return Err(OperationFailure::new(
                "this vault uses Secret Service, not a password keystore",
            ));
        };
        keystore.change_password(new_password.as_str().to_owned())?;
        self.operation_succeeded(operation_id, SecurityOperation::ChangePassword);
        Ok(())
    }

    fn acknowledge_backup(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| OperationFailure::new("sync is not configured"))?;
        if active.local_state.plaintext_backup_prefix.is_none() {
            return Err(OperationFailure::new(
                "there is no plaintext backup to acknowledge",
            ));
        }
        active.context.plaintext_backup_acknowledged = true;
        self.operation_succeeded(operation_id, SecurityOperation::AcknowledgePlaintextBackup);
        Ok(())
    }

    async fn retry_persistence(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        if self
            .pending_migration
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id)
        {
            return self.confirm_migration(operation_id, true).await;
        }
        if self
            .pending_new_pairing
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id)
        {
            return self.persist_new_pairing(operation_id).await;
        }
        if self
            .pending_recovery_reset
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id)
        {
            return self.persist_recovery_reset(operation_id).await;
        }
        if self
            .pending_save_retry
            .as_ref()
            .is_some_and(|pending| pending.operation_id == operation_id)
        {
            return self.save_after_commit(operation_id).await;
        }
        Err(OperationFailure::new(
            "no committed persistence retry is available for this operation",
        ))
    }

    async fn save_after_commit(&mut self, operation_id: u64) -> Result<(), OperationFailure> {
        let pending = self
            .pending_save_retry
            .as_ref()
            .filter(|pending| pending.operation_id == operation_id)
            .ok_or_else(|| OperationFailure::new("the persistence retry is no longer current"))?;
        let operation = pending.operation;
        let active = self.active.as_mut().ok_or_else(|| {
            OperationFailure::save_only("sync configuration disappeared after commit")
        })?;
        active.save_security().map_err(|error| {
            OperationFailure::save_only(format!(
                "the remote security change committed, but saving vault credentials failed: {error}"
            ))
        })?;
        active.refresh_devices().await;
        self.pending_save_retry = None;
        if operation == SecurityOperation::ApprovePairing {
            self.pending_approval = None;
        }
        self.deadline = Some(Instant::now());
        self.operation_succeeded(operation_id, operation);
        Ok(())
    }

    fn handle_security_error(&mut self, error: &SyncError) -> bool {
        let Some(kind) = security_failure_kind(error) else {
            return false;
        };
        if matches!(
            kind,
            SecurityFailureKind::Locked
                | SecurityFailureKind::WrongKey
                | SecurityFailureKind::Revoked
        ) {
            if self.reject_committed_reconfiguration() {
                return true;
            }
            if let Some(active) = self.active.as_mut() {
                active.lock();
            }
            self.reset_operations();
        } else {
            self.deadline = None;
        }
        self.send(SyncEvent::SecurityFailed {
            generation: self.generation,
            kind,
            message: error.to_string(),
        });
        self.emit_snapshot();
        true
    }

    fn handle_retryable_error(&mut self, error: &SyncError) {
        if self.handle_security_error(error) {
            return;
        }
        self.failures = self.failures.saturating_add(1);
        self.in_backoff = true;
        let retry = backoff_secs(self.failures);
        self.send(SyncEvent::Failed {
            message: error.to_string(),
            retry_in_secs: retry,
        });
        self.deadline = Some(Instant::now() + Duration::from_secs(retry));
    }

    async fn run_due_sync(&mut self) {
        self.deadline = None;
        if self.active.is_none() {
            if let Some(context) = self.retry_context.clone() {
                self.retry_configure(context).await;
            }
            return;
        }
        if self.pending_plan.is_some() || !self.can_sync() {
            return;
        }
        let manual = self.next_run_manual;
        self.next_run_manual = false;
        let now = unix_now();
        self.send(SyncEvent::Started);
        let result = {
            let active = self.active.as_mut().expect("can_sync checked active");
            perform_sync(active, SyncRequest::Run, now).await
        };
        match result {
            Ok((SyncOutcome::Completed(report), refreshed)) => {
                self.after_successful_sync(now).await;
                self.send(SyncEvent::Succeeded {
                    report,
                    synced_at: now,
                    manual,
                });
                if refreshed {
                    self.emit_snapshot();
                }
                self.deadline = Some(Instant::now() + PERIODIC);
            }
            Ok((SyncOutcome::ConfirmationRequired(plan), refreshed)) => {
                self.failures = 0;
                self.in_backoff = false;
                self.pending_plan = Some(plan.clone());
                self.send(SyncEvent::ConfirmationRequired { plan });
                if refreshed {
                    self.emit_snapshot();
                }
            }
            Err(error) => self.handle_retryable_error(&error),
        }
    }

    async fn after_successful_sync(&mut self, _now: i64) {
        self.failures = 0;
        self.in_backoff = false;
        if let Some(active) = self.active.as_mut() {
            if let Ok(state) = load_sync_state(&active.state_path) {
                active.local_state = state;
            }
            active.refresh_devices().await;
        }
    }

    async fn resolve_deletion(&mut self, plan: SyncPlan, resolution: DeletionResolution) {
        if self.pending_plan.as_ref() != Some(&plan) {
            self.send(SyncEvent::PlanInvalidated);
            if let Some(current) = self.pending_plan.clone() {
                self.send(SyncEvent::ConfirmationRequired { plan: current });
            } else if self.can_sync() {
                self.next_run_manual = false;
                self.deadline = Some(Instant::now());
            } else {
                self.send(SyncEvent::Disabled);
            }
            return;
        }
        if !self.can_sync() {
            self.send(SyncEvent::SecurityFailed {
                generation: self.generation,
                kind: SecurityFailureKind::Locked,
                message: "unlock the vault before resolving deletions".into(),
            });
            return;
        }
        let now = unix_now();
        self.send(SyncEvent::Started);
        let result = {
            let active = self.active.as_mut().expect("can_sync checked active");
            perform_sync(active, SyncRequest::Resolve(&plan, resolution), now).await
        };
        match result {
            Ok((SyncOutcome::Completed(report), refreshed)) => {
                self.pending_plan = None;
                self.next_run_manual = false;
                self.after_successful_sync(now).await;
                self.send(SyncEvent::Succeeded {
                    report,
                    synced_at: now,
                    manual: true,
                });
                if refreshed {
                    self.emit_snapshot();
                }
                self.deadline = Some(Instant::now() + PERIODIC);
            }
            Ok((SyncOutcome::ConfirmationRequired(current), _)) => {
                self.pending_plan = Some(current.clone());
                self.send(SyncEvent::ConfirmationRequired { plan: current });
            }
            Err(SyncError::PlanChanged) => {
                self.pending_plan = None;
                self.failures = 0;
                self.in_backoff = false;
                self.next_run_manual = false;
                self.send(SyncEvent::PlanInvalidated);
                self.deadline = Some(Instant::now());
            }
            Err(error) => self.handle_retryable_error(&error),
        }
    }

    async fn restore(&mut self, context: SyncContext) {
        let previous_deadline = self.deadline;
        self.deadline = None;
        let now = unix_now();
        let result = match ActiveSync::from_context(context).await {
            Ok(Some(mut active)) => {
                let first = if active.protocol == SecurityProtocol::Encrypted
                    && active.security().is_none()
                {
                    Err(SyncError::EncryptionRequired)
                } else {
                    restore_vault(active.store.as_ref(), &active.options(now)).await
                };
                match first {
                    Err(SyncError::KeysetChanged) => {
                        let refreshed = async {
                            let store = active.store.clone();
                            let prefix = active.prefix.clone();
                            let refresh = {
                                let secrets = active.security_mut()?;
                                refresh_security(store.as_ref(), &prefix, secrets).await?
                            };
                            if matches!(refresh, SecurityRefresh::Refreshed { .. }) {
                                active.save_security()?;
                            }
                            Ok::<(), SyncError>(())
                        }
                        .await;
                        match refreshed {
                            Ok(()) => restore_vault(active.store.as_ref(), &active.options(now))
                                .await
                                .map(|report| (active, report)),
                            Err(error) => Err(error),
                        }
                    }
                    other => other.map(|report| (active, report)),
                }
            }
            Ok(None) => Err(SyncError::Other(
                "missing S3 or vault restore configuration".into(),
            )),
            Err(error) => Err(error),
        };
        match result {
            Ok((active, report)) => {
                self.pending_plan = None;
                self.next_run_manual = false;
                self.send(SyncEvent::RestoreSucceeded {
                    context: Box::new(active.context),
                    report,
                    synced_at: now,
                });
            }
            Err(error) => {
                self.deadline = previous_deadline;
                self.send(SyncEvent::RestoreFailed {
                    message: error.to_string(),
                });
            }
        }
    }

    async fn handle_command(&mut self, command: SyncCommand) {
        match command {
            SyncCommand::Configure(context) => self.configure(context).await,
            SyncCommand::Trigger => {
                if self.can_sync() && !self.in_backoff {
                    let target = Instant::now() + DEBOUNCE;
                    self.deadline =
                        Some(self.deadline.map_or(target, |current| current.min(target)));
                }
            }
            SyncCommand::SyncNow => {
                if let Some(plan) = self.pending_plan.clone() {
                    self.deadline = None;
                    self.send(SyncEvent::ConfirmationRequired { plan });
                } else if self.can_sync() {
                    self.in_backoff = false;
                    self.next_run_manual = true;
                    self.deadline = Some(Instant::now());
                } else if self.active.is_some() {
                    self.send(SyncEvent::SecurityFailed {
                        generation: self.generation,
                        kind: SecurityFailureKind::Locked,
                        message: "sync is locked or a security operation is pending".into(),
                    });
                } else {
                    self.send(SyncEvent::Disabled);
                }
            }
            SyncCommand::TestConnection(s3) => {
                let result = if !s3.is_configured() {
                    Err("missing S3 configuration".to_string())
                } else {
                    match build_s3_store(&s3) {
                        Ok(store) => check_connection(store.as_ref(), &s3.normalized_prefix())
                            .await
                            .map_err(|error| error.to_string()),
                        Err(error) => Err(error.to_string()),
                    }
                };
                self.send(SyncEvent::ConnectionTested { result });
            }
            SyncCommand::ResolveDeletion { plan, resolution } => {
                self.resolve_deletion(plan, resolution).await;
            }
            SyncCommand::RestoreVault(context) => self.restore(context).await,
            SyncCommand::Security(request) => self.handle_security(request).await,
        }
    }
}

enum SyncRequest<'a> {
    Run,
    Resolve(&'a SyncPlan, DeletionResolution),
}

async fn perform_sync(
    active: &mut ActiveSync,
    request: SyncRequest<'_>,
    now: i64,
) -> Result<(SyncOutcome, bool), SyncError> {
    let first = match request {
        SyncRequest::Run => run_sync(active.store.as_ref(), &active.options(now)).await,
        SyncRequest::Resolve(plan, resolution) => resolve_sync(
            active.store.as_ref(),
            &active.options(now),
            plan,
            resolution,
        )
        .await
        .map(SyncOutcome::Completed),
    };
    if !matches!(first, Err(SyncError::KeysetChanged)) {
        return first.map(|outcome| (outcome, false));
    }
    let store = active.store.clone();
    let prefix = active.prefix.clone();
    let refreshed = {
        let secrets = active.security_mut()?;
        refresh_security(store.as_ref(), &prefix, secrets).await?
    };
    let changed = matches!(refreshed, SecurityRefresh::Refreshed { .. });
    if changed {
        active.save_security()?;
    }
    let outcome = match request {
        SyncRequest::Run => run_sync(active.store.as_ref(), &active.options(now)).await?,
        SyncRequest::Resolve(plan, resolution) => SyncOutcome::Completed(
            resolve_sync(
                active.store.as_ref(),
                &active.options(now),
                plan,
                resolution,
            )
            .await?,
        ),
    };
    Ok((outcome, changed))
}

fn security_failure_kind(error: &SyncError) -> Option<SecurityFailureKind> {
    match error {
        SyncError::EncryptionRequired | SyncError::KeystoreLocked => {
            Some(SecurityFailureKind::Locked)
        }
        SyncError::AuthenticationFailed
        | SyncError::InvalidEncryptedData(_)
        | SyncError::CryptoContextMismatch
        | SyncError::PlaintextHashMismatch
        | SyncError::PlaintextSizeMismatch { .. }
        | SyncError::Crypto(_) => Some(SecurityFailureKind::WrongKey),
        SyncError::DeviceRevoked => Some(SecurityFailureKind::Revoked),
        SyncError::ProtocolMismatch { .. }
        | SyncError::MissingEncryptedManifest
        | SyncError::KeysetChanged
        | SyncError::KeysetPublicationConflict
        | SyncError::CorruptObject { .. }
        | SyncError::MissingObject { .. }
        | SyncError::ConditionalWritesUnsupported(_)
        | SyncError::UnsafeEmptyBootstrap
        | SyncError::RestoreUnavailable(_)
        | SyncError::State(_)
        | SyncError::UnsupportedCryptoVersion { .. }
        | SyncError::UnsupportedSchema { .. }
        | SyncError::KeyGenerationRollback
        | SyncError::ManifestRollback { .. }
        | SyncError::VaultIdMismatch { .. }
        | SyncError::InvalidManifest(_)
        | SyncError::Pairing(_)
        | SyncError::Migration(_) => Some(SecurityFailureKind::Protocol),
        SyncError::Keystore(_)
        | SyncError::InvalidKeystore(_)
        | SyncError::SecretServiceUnavailable(_) => Some(SecurityFailureKind::Keystore),
        SyncError::Recovery(_) | SyncError::InvalidRecoveryPhrase => {
            Some(SecurityFailureKind::Recovery)
        }
        _ => None,
    }
}

/// Spawn the sync worker thread.
pub fn spawn(commands: Receiver<SyncCommand>, events: Sender<SyncEvent>) {
    let result = thread::Builder::new()
        .name("notas-sync".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(run(commands, events)),
                Err(error) => {
                    let _ = events.try_send(SyncEvent::ConfigError {
                        message: format!("failed to start sync runtime: {error}"),
                    });
                }
            }
        });
    if let Err(error) = result {
        eprintln!("failed to spawn sync worker: {error}");
    }
}

fn send(events: &Sender<SyncEvent>, event: SyncEvent) {
    let _ = events.try_send(event);
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn backoff_secs(failures: u32) -> u64 {
    match failures {
        0 | 1 => 5,
        2 => 15,
        3 => 60,
        _ => 300,
    }
}

async fn run(commands: Receiver<SyncCommand>, events: Sender<SyncEvent>) {
    let mut worker = Worker::new(events);
    loop {
        let sync_timer = async move {
            match worker.deadline {
                Some(instant) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(instant)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sync_timer);
        let pairing_timer = async move {
            match worker.pairing_deadline {
                Some(instant) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(instant)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(pairing_timer);

        tokio::select! {
            biased;
            command = commands.recv() => {
                let Ok(command) = command else { break };
                worker.handle_command(command).await;
            }
            _ = &mut sync_timer => worker.run_due_sync().await,
            _ = &mut pairing_timer => {
                worker.pairing_deadline = None;
                if let Some(operation_id) = worker.pending_new_pairing.as_ref().map(|pending| pending.operation_id) {
                    match worker.poll_pairing(operation_id).await {
                        Ok(()) => {}
                        Err(failure) => worker.send(SyncEvent::Security(SecurityEvent::OperationFailed {
                            generation: worker.generation,
                            operation_id,
                            operation: SecurityOperation::PollPairing,
                            message: failure.message,
                            committed: failure.committed,
                            save_only: failure.save_only,
                        })),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    use notas_core::sync::{CryptoContext, seal_manifest};
    use object_store::memory::InMemory;

    const TEST_DEVICE_ID: &str = "7a6a42f7-9863-4f4b-b17f-2ad13f2750a5";
    const VAULT_A: &str = "4d3d2f1e-0f7b-4f6f-b0d5-4b7eeef5f0a1";
    const VAULT_B: &str = "f5d28037-1b0c-4a2b-b37d-910f7fb927dc";

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn context_for(temp: &tempfile::TempDir) -> SyncContext {
        let vault_root = temp.path().join("vault");
        std::fs::create_dir_all(&vault_root).unwrap();
        SyncContext {
            s3: Some(S3Config {
                endpoint: String::new(),
                region: "us-east-1".into(),
                bucket: "notes".into(),
                prefix: "source".into(),
                access_key_id: "access".into(),
                secret_access_key: "secret".into(),
                path_style: true,
                allow_http: true,
                encryption_required: false,
            }),
            vault_root: Some(vault_root.clone()),
            state_path: Some(temp.path().join("state.json")),
            keystore_path: Some(temp.path().join("keystore.json")),
            device_id: TEST_DEVICE_ID.into(),
            plaintext_backup_acknowledged: false,
        }
    }

    fn active_for_test(
        context: SyncContext,
        store: Arc<dyn ObjectStore>,
        local_state: LocalSyncState,
        secrets: Option<VaultSecrets>,
        keystore: KeystoreState,
    ) -> ActiveSync {
        let prefix = context
            .s3
            .as_ref()
            .map(|s3| s3.normalized_prefix())
            .unwrap_or_default();
        let protocol = if local_state.protocol_version == ENCRYPTED_MANIFEST_SCHEMA_VERSION {
            SecurityProtocol::Encrypted
        } else {
            SecurityProtocol::Legacy
        };
        let vault_id = secrets
            .as_ref()
            .map(|secrets| secrets.context().vault_id.clone())
            .or_else(|| local_state.vault_id.clone());
        ActiveSync {
            device_id: context.device_id.clone(),
            vault_root: context.vault_root.clone().unwrap(),
            state_path: context.state_path.clone().unwrap(),
            keystore_path: context.keystore_path.clone().unwrap(),
            context,
            store,
            prefix,
            protocol,
            vault_id,
            local_state,
            secrets,
            migrated_secrets: None,
            keystore,
            can_unlock: false,
            devices: Vec::new(),
            devices_error: None,
            startup_failure: None,
        }
    }

    fn encrypted_manifest(vault_id: &str, keyset_id: &str) -> Vec<u8> {
        let secrets =
            VaultSecrets::generate(CryptoContext::new(vault_id, keyset_id, 1), TEST_DEVICE_ID)
                .unwrap();
        let manifest = Manifest::new_encrypted(vault_id, secrets.device_identity().clone());
        let logical = serde_json::to_vec(&manifest).unwrap();
        seal_manifest(&logical, secrets.vault_key(), secrets.context()).unwrap()
    }

    fn password_store(path: &Path) -> KeystoreState {
        KeystoreState::Password(PasswordKeystore::new(path, "test password"))
    }

    #[test]
    fn required_encryption_fails_closed_when_remote_is_missing() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let mut context = context_for(&temp);
            context.s3.as_mut().unwrap().encryption_required = true;

            let result = ActiveSync::from_context_with_store(
                context,
                Arc::new(InMemory::new()) as Arc<dyn ObjectStore>,
            )
            .await;

            assert!(matches!(result, Err(SyncError::EncryptionRequired)));
        });
    }

    #[test]
    fn required_encryption_never_selects_legacy_for_v1_remote() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let mut context = context_for(&temp);
            context.s3.as_mut().unwrap().encryption_required = true;
            let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            store
                .put(
                    &manifest_path("source"),
                    serde_json::to_vec(&Manifest::new(VAULT_A)).unwrap().into(),
                )
                .await
                .unwrap();

            let result = ActiveSync::from_context_with_store(context, store).await;

            match result {
                Ok(Some(active)) => {
                    assert_eq!(active.protocol, SecurityProtocol::Encrypted);
                    assert!(active.context.s3.unwrap().encryption_required);
                }
                Ok(None) => panic!("configured sync unexpectedly disabled"),
                Err(error) => assert!(matches!(error, SyncError::EncryptionRequired)),
            }
        });
    }

    #[test]
    fn password_keystore_with_fresh_state_does_not_downgrade_missing_remote() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            std::fs::write(context.keystore_path.as_ref().unwrap(), b"locked").unwrap();
            let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

            let active = ActiveSync::from_context_with_store(context, store)
                .await
                .unwrap()
                .unwrap();

            assert_eq!(active.protocol, SecurityProtocol::Encrypted);
            assert!(!active.is_unlocked());
            assert!(active.context.s3.unwrap().encryption_required);
        });
    }

    #[test]
    fn ordinary_plaintext_missing_remote_still_initializes_legacy() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);

            let active = ActiveSync::from_context_with_store(
                context,
                Arc::new(InMemory::new()) as Arc<dyn ObjectStore>,
            )
            .await
            .unwrap()
            .unwrap();

            assert_eq!(active.protocol, SecurityProtocol::Legacy);
            assert!(active.is_unlocked());
        });
    }

    #[test]
    fn ordinary_plaintext_remote_without_keystore_stays_legacy() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            store
                .put(
                    &manifest_path("source"),
                    serde_json::to_vec(&Manifest::new(VAULT_A)).unwrap().into(),
                )
                .await
                .unwrap();

            let active = ActiveSync::from_context_with_store(context, store)
                .await
                .unwrap()
                .unwrap();

            assert_eq!(active.protocol, SecurityProtocol::Legacy);
            assert!(active.is_unlocked());
        });
    }

    #[test]
    fn secret_adoption_marks_context_encryption_required() {
        let temp = tempfile::tempdir().unwrap();
        let context = context_for(&temp);
        let secrets =
            VaultSecrets::generate(CryptoContext::new(VAULT_A, "keyset-a", 1), TEST_DEVICE_ID)
                .unwrap();
        let mut active = active_for_test(
            context.clone(),
            Arc::new(InMemory::new()),
            LocalSyncState::default(),
            None,
            KeystoreState::None,
        );

        active
            .adopt_secrets(
                secrets,
                password_store(context.keystore_path.as_ref().unwrap()),
            )
            .unwrap();

        assert_eq!(active.protocol, SecurityProtocol::Encrypted);
        assert!(active.context.s3.unwrap().encryption_required);
    }

    #[test]
    fn mismatched_remote_vault_is_rejected_before_adoption() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let mut state = LocalSyncState {
                vault_id: Some(VAULT_A.into()),
                ..Default::default()
            };
            state.base.insert("a.md".into(), "hash-a".into());
            save_sync_state(context.state_path.as_ref().unwrap(), &state).unwrap();
            let store = Arc::new(InMemory::new());
            store
                .put(
                    &manifest_path("source"),
                    encrypted_manifest(VAULT_B, "keyset-b").into(),
                )
                .await
                .unwrap();

            let result = ActiveSync::from_context_with_store(context.clone(), store).await;
            assert!(matches!(
                result,
                Err(SyncError::VaultIdMismatch { local, remote })
                    if local == VAULT_A && remote == VAULT_B
            ));
            let persisted = load_sync_state(context.state_path.as_ref().unwrap()).unwrap();
            assert_eq!(
                persisted.base.get("a.md").map(String::as_str),
                Some("hash-a")
            );
        });
    }

    #[test]
    fn fresh_adoption_resets_legacy_baseline_without_erasing_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let context = context_for(&temp);
        let mut state = LocalSyncState {
            vault_id: Some(VAULT_A.into()),
            last_synced_at: Some(100),
            ..Default::default()
        };
        state.base.insert("a.md".into(), "hash-a".into());
        let mut active = active_for_test(
            context,
            Arc::new(InMemory::new()),
            state,
            None,
            KeystoreState::None,
        );

        assert!(matches!(
            active.prepare_adoption(VAULT_B),
            Err(SyncError::VaultIdMismatch { .. })
        ));
        assert_eq!(
            active.local_state.base.get("a.md").map(String::as_str),
            Some("hash-a")
        );

        active.prepare_adoption(VAULT_A).unwrap();
        assert!(active.local_state.base.is_empty());
        assert!(active.local_state.files.is_empty());
        assert_eq!(active.local_state.last_synced_at, None);
    }

    #[test]
    fn committed_migration_survives_state_and_configuration_retries() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            std::fs::write(context.vault_root.as_ref().unwrap().join("a.md"), "alpha").unwrap();
            let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            let initial = active_for_test(
                context.clone(),
                store.clone(),
                LocalSyncState::default(),
                None,
                KeystoreState::None,
            );
            run_sync(store.as_ref(), &initial.options(100))
                .await
                .unwrap();
            let synced_state = load_sync_state(context.state_path.as_ref().unwrap()).unwrap();
            let options = MigrationOptions::owned(
                context.vault_root.clone().unwrap(),
                context.state_path.clone().unwrap(),
                "source".into(),
                "target".into(),
                TEST_DEVICE_ID.into(),
                200,
            );
            let prepared = prepare_migration(store.as_ref(), &options).await.unwrap();
            prepared.commit(store.as_ref()).await.unwrap();
            let state_path = context.state_path.clone().unwrap();
            std::fs::remove_file(&state_path).unwrap();
            std::fs::create_dir(&state_path).unwrap();
            let active = active_for_test(
                context.clone(),
                store.clone(),
                synced_state,
                None,
                KeystoreState::None,
            );
            let (event_tx, _event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.generation = 1;
            worker.pending_migration = Some(PendingMigration {
                operation_id: 41,
                active,
                prepared,
                keystore: password_store(context.keystore_path.as_ref().unwrap()),
                target_prefix: "target".into(),
                now: 200,
                report: None,
            });

            let failure = worker.confirm_migration(41, true).await.unwrap_err();
            assert!(failure.committed && failure.save_only);
            assert!(
                worker
                    .pending_migration
                    .as_ref()
                    .unwrap()
                    .prepared
                    .is_committed()
            );
            assert!(worker.cancel_migration(41).unwrap_err().committed);
            let generation = worker.generation;
            worker.configure(SyncContext::default()).await;
            assert_eq!(worker.generation, generation + 1);
            assert!(
                worker
                    .pending_migration
                    .as_ref()
                    .unwrap()
                    .prepared
                    .is_committed()
            );

            std::fs::remove_dir(&state_path).unwrap();
            worker.retry_persistence(41).await.unwrap();
            assert!(worker.pending_migration.is_none());
            assert_eq!(worker.active.as_ref().unwrap().prefix, "target");
            assert!(
                worker
                    .active
                    .as_ref()
                    .unwrap()
                    .context
                    .s3
                    .as_ref()
                    .unwrap()
                    .encryption_required
            );
            assert_eq!(
                load_sync_state(&state_path).unwrap().protocol_version,
                ENCRYPTED_MANIFEST_SCHEMA_VERSION
            );
        });
    }

    #[test]
    fn committed_rotation_retry_only_saves_current_secrets() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let secrets = VaultSecrets::generate(
                CryptoContext::new(VAULT_A, "keyset-new", 2),
                TEST_DEVICE_ID,
            )
            .unwrap();
            let keystore_path = context.keystore_path.clone().unwrap();
            std::fs::create_dir(&keystore_path).unwrap();
            let mut active = active_for_test(
                context.clone(),
                Arc::new(InMemory::new()),
                LocalSyncState {
                    protocol_version: ENCRYPTED_MANIFEST_SCHEMA_VERSION,
                    vault_id: Some(VAULT_A.into()),
                    key_generation: 2,
                    keyset_id: Some("keyset-new".into()),
                    device_alias: Some(secrets.device_identity().alias.clone()),
                    ..Default::default()
                },
                Some(secrets),
                password_store(&keystore_path),
            );
            active.vault_id = Some(VAULT_A.into());
            let (event_tx, _event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.active = Some(active);
            worker.pending_save_retry = Some(PendingSaveRetry {
                operation_id: 52,
                operation: SecurityOperation::ConfirmRecoveryReplacement,
            });

            let failure = worker.save_after_commit(52).await.unwrap_err();
            assert!(failure.committed && failure.save_only);
            assert!(worker.pending_save_retry.is_some());
            std::fs::remove_dir(&keystore_path).unwrap();
            worker.retry_persistence(52).await.unwrap();
            assert!(worker.pending_save_retry.is_none());
            assert!(context.keystore_path.as_ref().unwrap().is_file());
        });
    }

    #[test]
    fn unlocked_pairing_retry_never_unlocks_twice() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let secrets =
                VaultSecrets::generate(CryptoContext::new(VAULT_A, "keyset-a", 1), TEST_DEVICE_ID)
                    .unwrap();
            let keystore_path = context.keystore_path.clone().unwrap();
            std::fs::create_dir(&keystore_path).unwrap();
            let mut local_state = LocalSyncState::default();
            local_state
                .base
                .insert("legacy.md".into(), "legacy-hash".into());
            let pending_active = active_for_test(
                context.clone(),
                Arc::new(InMemory::new()),
                local_state,
                None,
                KeystoreState::None,
            );
            let (event_tx, _event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.pending_new_pairing = Some(PendingNewPairing {
                operation_id: 63,
                active: pending_active,
                pairing: None,
                challenge: None,
                password: None,
                unlocked: Some(secrets),
                keystore: Some(password_store(&keystore_path)),
                committed: true,
                adopted: false,
            });

            let failure = worker.persist_new_pairing(63).await.unwrap_err();
            assert!(failure.committed && failure.save_only);
            assert!(
                worker
                    .pending_new_pairing
                    .as_ref()
                    .unwrap()
                    .unlocked
                    .is_some()
            );
            assert!(worker.cancel_pairing(63).unwrap_err().committed);
            std::fs::remove_dir(&keystore_path).unwrap();
            worker.retry_persistence(63).await.unwrap();
            assert!(worker.pending_new_pairing.is_none());
            let active = worker.active.as_ref().unwrap();
            assert!(active.security().is_some());
            assert!(active.local_state.base.is_empty());
            assert_eq!(active.local_state.vault_id.as_deref(), Some(VAULT_A));
            assert!(active.context.s3.as_ref().unwrap().encryption_required);
        });
    }

    #[test]
    fn recovery_reset_retry_preserves_recovered_secrets_and_adoption() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let secrets = VaultSecrets::generate(
                CryptoContext::new(VAULT_A, "keyset-recovered", 3),
                TEST_DEVICE_ID,
            )
            .unwrap();
            let keystore_path = context.keystore_path.clone().unwrap();
            std::fs::create_dir(&keystore_path).unwrap();
            let mut local_state = LocalSyncState::default();
            local_state
                .base
                .insert("legacy.md".into(), "legacy-hash".into());
            let active = active_for_test(
                context.clone(),
                Arc::new(InMemory::new()),
                local_state,
                None,
                KeystoreState::None,
            );
            let (event_tx, _event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.pending_recovery_reset = Some(PendingRecoveryReset {
                operation_id: 74,
                active,
                secrets: Some(secrets),
                keystore: Some(password_store(&keystore_path)),
                committed: true,
                adopted: false,
            });

            let failure = worker.persist_recovery_reset(74).await.unwrap_err();
            assert!(failure.committed && failure.save_only);
            assert!(
                worker
                    .pending_recovery_reset
                    .as_ref()
                    .unwrap()
                    .secrets
                    .is_some()
            );
            let generation = worker.generation;
            worker.configure(SyncContext::default()).await;
            assert_eq!(worker.generation, generation + 1);
            assert!(worker.pending_recovery_reset.is_some());

            std::fs::remove_dir(&keystore_path).unwrap();
            worker.retry_persistence(74).await.unwrap();
            assert!(worker.pending_recovery_reset.is_none());
            let active = worker.active.as_ref().unwrap();
            assert!(active.security().is_some());
            assert!(active.local_state.base.is_empty());
            assert_eq!(active.local_state.vault_id.as_deref(), Some(VAULT_A));
            assert!(active.context.s3.as_ref().unwrap().encryption_required);
        });
    }

    #[test]
    fn manifest_transport_failure_retries_configuration_instead_of_legacy_fallback() {
        block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let body = serde_json::to_string(&Manifest::new(VAULT_A)).unwrap();
            let succeed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server_succeed = succeed.clone();
            let server = thread::spawn(move || {
                for _ in 0..20 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = [0; 8192];
                    let _ = stream.read(&mut request);
                    let successful = server_succeed.load(std::sync::atomic::Ordering::SeqCst);
                    let response = if successful {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = stream.write_all(response.as_bytes());
                    if successful {
                        break;
                    }
                }
            });
            let temp = tempfile::tempdir().unwrap();
            let mut context = context_for(&temp);
            context.s3.as_mut().unwrap().endpoint = format!("http://{address}");
            let (event_tx, _event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.configure(context.clone()).await;
            assert!(worker.active.is_none());
            assert!(worker.retry_context.is_some());
            assert!(worker.deadline.is_some());

            succeed.store(true, std::sync::atomic::Ordering::SeqCst);
            worker.retry_configure(context).await;
            assert_eq!(
                worker.active.as_ref().unwrap().protocol,
                SecurityProtocol::Legacy
            );
            assert!(worker.retry_context.is_none());
            server.join().unwrap();
        });
    }

    #[test]
    fn nonmatching_configure_reemits_migration_completion_at_current_generation() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let secrets =
                VaultSecrets::generate(CryptoContext::new(VAULT_A, "keyset-a", 1), TEST_DEVICE_ID)
                    .unwrap();
            let active = active_for_test(
                context.clone(),
                Arc::new(InMemory::new()),
                LocalSyncState::default(),
                Some(secrets),
                password_store(context.keystore_path.as_ref().unwrap()),
            );
            let (event_tx, event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.generation = 1;
            worker.active = Some(active);
            worker.pending_adoption = Some(PendingAdoption::Migration {
                operation_id: 81,
                context: Box::new(context.clone()),
                report: Box::new(SyncReport::default()),
                synced_at: 200,
            });

            worker.configure(SyncContext::default()).await;
            assert_eq!(worker.generation, 2);
            assert!(worker.pending_adoption.is_some());
            assert!(worker.active.as_ref().unwrap().security().is_some());
            let mut completion_found = false;
            while let Ok(event) = event_rx.try_recv() {
                if let SyncEvent::Security(SecurityEvent::MigrationCommitted {
                    generation,
                    operation_id,
                    context: completed,
                    ..
                }) = event
                {
                    completion_found =
                        generation == 2 && operation_id == 81 && completed.as_ref() == &context;
                }
            }
            assert!(completion_found);
        });
    }

    #[test]
    fn configuration_save_failure_keeps_adoption_through_later_mismatch() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let active = active_for_test(
                context.clone(),
                Arc::new(InMemory::new()),
                LocalSyncState::default(),
                None,
                KeystoreState::None,
            );
            let (event_tx, event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.active = Some(active);
            worker.pending_adoption = Some(PendingAdoption::Migration {
                operation_id: 82,
                context: Box::new(context.clone()),
                report: Box::new(SyncReport::default()),
                synced_at: 200,
            });
            worker.configure(SyncContext::default()).await;
            worker.configure(SyncContext::default()).await;

            assert!(worker.pending_adoption.is_some());
            assert_eq!(worker.generation, 2);
            let mut completions = 0;
            while let Ok(event) = event_rx.try_recv() {
                if matches!(
                    event,
                    SyncEvent::Security(SecurityEvent::MigrationCommitted { .. })
                ) {
                    completions += 1;
                }
            }
            assert_eq!(completions, 2);
            assert!(worker.active.is_some());
        });
    }

    #[test]
    fn nonmatching_configure_reemits_context_completion_without_losing_secrets() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let context = context_for(&temp);
            let secrets =
                VaultSecrets::generate(CryptoContext::new(VAULT_A, "keyset-a", 1), TEST_DEVICE_ID)
                    .unwrap();
            let active = active_for_test(
                context.clone(),
                Arc::new(InMemory::new()),
                LocalSyncState::default(),
                Some(secrets),
                password_store(context.keystore_path.as_ref().unwrap()),
            );
            let (event_tx, event_rx) = async_channel::unbounded();
            let mut worker = Worker::new(event_tx);
            worker.generation = 1;
            worker.active = Some(active);
            worker.pending_adoption = Some(PendingAdoption::Context {
                operation_id: 83,
                operation: SecurityOperation::ConfirmNewPairing,
                context: Box::new(context.clone()),
            });

            worker.configure(SyncContext::default()).await;
            assert_eq!(worker.generation, 2);
            assert!(worker.pending_adoption.is_some());
            assert!(worker.active.as_ref().unwrap().security().is_some());
            let mut completion_found = false;
            while let Ok(event) = event_rx.try_recv() {
                if let SyncEvent::Security(SecurityEvent::ContextSucceeded {
                    generation,
                    operation_id,
                    context: completed,
                    ..
                }) = event
                {
                    completion_found =
                        generation == 2 && operation_id == 83 && completed.as_ref() == &context;
                }
            }
            assert!(completion_found);
        });
    }

    #[test]
    fn exact_context_configure_acknowledges_both_adoption_kinds() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let mut context = context_for(&temp);
            context.s3.as_mut().unwrap().encryption_required = true;
            std::fs::write(context.keystore_path.as_ref().unwrap(), b"locked").unwrap();
            let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            store
                .put(
                    &manifest_path("source"),
                    encrypted_manifest(VAULT_A, "keyset-a").into(),
                )
                .await
                .unwrap();

            for operation in [
                SecurityOperation::ConfirmMigration,
                SecurityOperation::ConfirmNewPairing,
            ] {
                let active = active_for_test(
                    context.clone(),
                    store.clone(),
                    LocalSyncState::default(),
                    None,
                    KeystoreState::None,
                );
                let (event_tx, _event_rx) = async_channel::unbounded();
                let mut worker = Worker::new(event_tx);
                worker.active = Some(active);
                worker.pending_adoption = if operation == SecurityOperation::ConfirmMigration {
                    Some(PendingAdoption::Migration {
                        operation_id: 84,
                        context: Box::new(context.clone()),
                        report: Box::new(SyncReport::default()),
                        synced_at: 200,
                    })
                } else {
                    Some(PendingAdoption::Context {
                        operation_id: 85,
                        operation,
                        context: Box::new(context.clone()),
                    })
                };
                worker
                    .configure_with_store(context.clone(), store.clone())
                    .await;
                assert!(worker.pending_adoption.is_none());
                assert!(worker.active.as_ref().unwrap().context == context);
                assert!(worker.retry_context.is_none());
            }
        });
    }

    #[test]
    fn backoff_schedule_grows_then_caps() {
        assert_eq!(backoff_secs(1), 5);
        assert_eq!(backoff_secs(2), 15);
        assert_eq!(backoff_secs(3), 60);
        assert_eq!(backoff_secs(4), 300);
        assert_eq!(backoff_secs(20), 300);
    }

    #[test]
    fn security_errors_are_distinct_from_retryable_network_errors() {
        assert_eq!(
            security_failure_kind(&SyncError::AuthenticationFailed),
            Some(SecurityFailureKind::WrongKey)
        );
        assert_eq!(security_failure_kind(&SyncError::PlanChanged), None);
        assert_eq!(
            security_failure_kind(&SyncError::ManifestRollback {
                remote: 3,
                local: 4,
            }),
            Some(SecurityFailureKind::Protocol)
        );
    }

    #[test]
    fn connection_test_completes_http_request_on_worker_runtime() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            let _ = stream.read(&mut request);
            let body = concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                "<Error><Code>NoSuchKey</Code><Message>Not found</Message></Error>"
            );
            let response = format!(
                "HTTP/1.1 404 Not Found\r\n\
                 Content-Type: application/xml\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });

        let (command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        spawn(command_rx, event_tx);
        command_tx
            .try_send(SyncCommand::TestConnection(S3Config {
                endpoint: format!("http://{address}"),
                region: "us-east-1".into(),
                bucket: "my-bucket".into(),
                prefix: "buckets".into(),
                access_key_id: "test".into(),
                secret_access_key: "test".into(),
                path_style: true,
                allow_http: true,
                encryption_required: false,
            }))
            .unwrap();

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let receiver = thread::spawn(move || {
            let _ = result_tx.send(event_rx.recv_blocking());
        });
        let received = result_rx.recv_timeout(Duration::from_secs(5));

        drop(command_tx);
        let _ = TcpStream::connect(address);
        server.join().unwrap();
        receiver.join().unwrap();

        match received {
            Ok(Ok(SyncEvent::ConnectionTested { result })) => result.unwrap(),
            Ok(Ok(_)) => panic!("unexpected sync event"),
            Ok(Err(error)) => panic!("sync worker stopped before answering: {error}"),
            Err(error) => panic!("sync worker did not answer: {error}"),
        }
    }
}
