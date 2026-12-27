//! Retained state and rendering for the Encryption page of the settings dialog.
//!
//! Turning encryption on is a one-way migration, so the page switch starts and cancels the setup
//! and stays on once a vault is encrypted.
//!
//! Secret operations are dispatched to the sync worker. This module never stores vault keys and
//! clears secret input values immediately after dispatch. Recovery QR images are generated once
//! when a phrase arrives and dropped with the confirmation flow.

use std::sync::Arc;

use async_channel::Sender;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::form::{Field, Form};
use gpui_kit::component::input::{Input, InputContentType, InputState};
use gpui_kit::component::separator::Separator;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight, Image,
    ImageFormat, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, Render,
    SharedString, Styled as _, StyledImage as _, Window, div, img, prelude::FluentBuilder as _,
    rems,
};
use qrcode::QrCode;
use zeroize::Zeroizing;

use crate::i18n::{
    keystore_password_required, keystore_system_status, optional_password_label,
    password_fallback_note, t,
};
use crate::settings::setting_row;
use crate::sync_worker::{
    DeviceSnapshot, KeystoreStatus, PairingRole, SecurityCommand, SecurityEvent,
    SecurityFailureKind, SecurityOperation, SecurityProtocol, SecurityRequest, SecuritySnapshot,
    SyncCommand, SyncContext, VaultLockState,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EncryptionFlow {
    #[default]
    Overview,
    Unlock,
    PrepareMigration,
    ConfirmMigration,
    MigrationCredentialRetry,
    MigrationSettingsRetry,
    PersistenceRetry,
    PairNewDevice,
    PairExistingDevice,
    RevokeDevice,
    PrepareRecoveryReplacement,
    ConfirmRecoveryReplacement,
    RecoveryReset,
    ChangePassword,
}

pub(crate) struct RecoveryMaterial {
    display_phrase: SharedString,
    pub(crate) qr: Arc<Image>,
}

struct PairingPresentation {
    pairing_id: String,
    new_device_alias: String,
    sas_display: Option<SharedString>,
    expires_at: Option<i64>,
}

#[derive(Clone)]
pub(crate) enum EncryptionPanelEvent {
    RetryMigrationConfiguration(Box<SyncContext>),
    RetryContextAdoption(Box<SyncContext>),
}

impl EventEmitter<EncryptionPanelEvent> for EncryptionPanel {}

pub(crate) struct EncryptionPanel {
    commands: Sender<SyncCommand>,
    context: SyncContext,
    encryption_required: bool,
    sync_active: bool,
    suspended: bool,
    suggested_target: String,
    pub(crate) snapshot: SecuritySnapshot,
    pub(crate) generation: u64,
    next_operation_id: u64,
    flow_operation_id: Option<u64>,
    pending: Option<(u64, SecurityOperation)>,
    pub(crate) flow: EncryptionFlow,
    pub(crate) error: Option<String>,
    notice: Option<String>,
    password: Entity<InputState>,
    target_prefix: Entity<InputState>,
    recovery_input: Entity<InputState>,
    pairing_id_input: Entity<InputState>,
    sas_input: Entity<InputState>,
    new_password: Entity<InputState>,
    confirm_password: Entity<InputState>,
    recovery_saved: bool,
    destructive_confirmed: bool,
    revoke_alias: Option<String>,
    pub(crate) recovery_material: Option<RecoveryMaterial>,
    pairing: Option<PairingPresentation>,
    migration_target: Option<String>,
    migration_retry: Option<SyncContext>,
    retry_operation: Option<SecurityOperation>,
    context_retry: Option<SyncContext>,
}

impl EncryptionPanel {
    pub(crate) fn new(
        commands: Sender<SyncCommand>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t("encryption.password_placeholder"))
        });
        let target_prefix = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t("encryption.target_prefix_placeholder"))
        });
        let recovery_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t("encryption.recovery_placeholder"))
        });
        let pairing_id_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t("encryption.pairing_code_placeholder"))
        });
        let sas_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t("encryption.sas_placeholder"))
        });
        let new_password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t("encryption.new_password_placeholder"))
        });
        let confirm_password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t("encryption.confirm_password_placeholder"))
        });
        Self {
            commands,
            context: SyncContext::default(),
            encryption_required: false,
            sync_active: false,
            suspended: false,
            suggested_target: String::new(),
            snapshot: SecuritySnapshot::default(),
            generation: 0,
            next_operation_id: 0,
            flow_operation_id: None,
            pending: None,
            flow: EncryptionFlow::Overview,
            error: None,
            notice: None,
            password,
            target_prefix,
            recovery_input,
            pairing_id_input,
            sas_input,
            new_password,
            confirm_password,
            recovery_saved: false,
            destructive_confirmed: false,
            revoke_alias: None,
            recovery_material: None,
            pairing: None,
            migration_target: None,
            migration_retry: None,
            retry_operation: None,
            context_retry: None,
        }
    }

    pub(crate) fn refresh_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let inputs = [
            (&self.password, "encryption.password_placeholder"),
            (&self.target_prefix, "encryption.target_prefix_placeholder"),
            (&self.recovery_input, "encryption.recovery_placeholder"),
            (
                &self.pairing_id_input,
                "encryption.pairing_code_placeholder",
            ),
            (&self.sas_input, "encryption.sas_placeholder"),
            (&self.new_password, "encryption.new_password_placeholder"),
            (
                &self.confirm_password,
                "encryption.confirm_password_placeholder",
            ),
        ];
        for (input, key) in inputs {
            input.update(cx, |state, cx| {
                state.set_placeholder(t(key), window, cx);
            });
        }
    }

    pub(crate) fn set_context(
        &mut self,
        context: SyncContext,
        encryption_required: bool,
        sync_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context = context;
        self.encryption_required = encryption_required;
        self.sync_active = sync_active;
        let target = self
            .context
            .s3
            .as_ref()
            .map(|s3| {
                let prefix = s3.normalized_prefix();
                if prefix.is_empty() {
                    "encrypted".to_string()
                } else {
                    format!("{prefix}-encrypted")
                }
            })
            .unwrap_or_default();
        // Follow the source prefix until the user types a target of their own.
        if self.target_prefix.read(cx).value().as_ref() == self.suggested_target.as_str() {
            Self::set_value(&self.target_prefix, target.clone(), window, cx);
            self.suggested_target = target;
        }
        cx.notify();
    }

    /// Hold every security action back while a restore owns the vault and its S3 context.
    pub(crate) fn set_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        self.suspended = suspended;
        cx.notify();
    }

    /// Whether saving other settings now would drop a running or half-confirmed operation.
    pub(crate) fn blocks_reconfiguration(&self) -> bool {
        self.pending.is_some() || self.recovery_material.is_some() || self.pairing.is_some()
    }

    fn set_value(
        input: &Entity<InputState>,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        input.update(cx, |input, cx| input.set_value(value, window, cx));
    }

    fn clear_secret_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [
            &self.password,
            &self.recovery_input,
            &self.sas_input,
            &self.new_password,
            &self.confirm_password,
        ] {
            Self::set_value(input, String::new(), window, cx);
        }
    }

    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_secret_inputs(window, cx);
        // Steps that have not reached the worker yet start over; dispatched ones can be resumed.
        let resumable = self.blocks_reconfiguration() || self.has_unfinished_committed_operation();
        if !resumable && self.flow != EncryptionFlow::Overview {
            self.flow = EncryptionFlow::Overview;
            self.flow_operation_id = None;
            self.error = None;
        }
        cx.notify();
    }

    pub(crate) fn advance_generation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        self.clear_secret_inputs(window, cx);
        self.pending = None;
        self.flow_operation_id = None;
        self.recovery_material = None;
        self.pairing = None;
        self.migration_target = None;
        self.migration_retry = None;
        self.retry_operation = None;
        self.context_retry = None;
        self.flow = EncryptionFlow::Overview;
        cx.notify();
    }

    pub(crate) fn has_unfinished_committed_operation(&self) -> bool {
        matches!(
            self.flow,
            EncryptionFlow::MigrationCredentialRetry
                | EncryptionFlow::MigrationSettingsRetry
                | EncryptionFlow::PersistenceRetry
        ) || self.context_retry.is_some()
    }

    pub(crate) fn set_migration_retry(
        &mut self,
        target_prefix: Option<SyncContext>,
        cx: &mut Context<Self>,
    ) {
        self.migration_retry = target_prefix;
        if self.migration_retry.is_some() {
            self.flow = EncryptionFlow::MigrationSettingsRetry;
            self.recovery_material = None;
        } else if self.flow == EncryptionFlow::MigrationSettingsRetry {
            self.flow = EncryptionFlow::Overview;
        }
        cx.notify();
    }

    pub(crate) fn set_context_retry(
        &mut self,
        context: Option<SyncContext>,
        cx: &mut Context<Self>,
    ) {
        self.context_retry = context;
        cx.notify();
    }

    pub(crate) fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.error = Some(message);
        cx.notify();
    }

    pub(crate) fn handle_security_failure(
        &mut self,
        kind: SecurityFailureKind,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let prefix = match kind {
            SecurityFailureKind::Locked => t("encryption.failure_locked"),
            SecurityFailureKind::WrongKey => t("encryption.failure_wrong_key"),
            SecurityFailureKind::Revoked => t("encryption.failure_revoked"),
            SecurityFailureKind::Protocol => t("encryption.failure_protocol"),
            SecurityFailureKind::Keystore => t("encryption.failure_keystore"),
            SecurityFailureKind::Recovery => t("encryption.failure_recovery"),
        };
        self.error = Some(format!("{prefix} {message}"));
        cx.notify();
    }

    fn next_operation(&mut self) -> u64 {
        self.next_operation_id = self.next_operation_id.wrapping_add(1);
        if self.next_operation_id == 0 {
            self.next_operation_id = 1;
        }
        self.next_operation_id
    }

    fn begin(&mut self, command: SecurityCommand, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        let operation_id = self.next_operation();
        self.flow_operation_id = Some(operation_id);
        self.send(operation_id, command, window, cx);
    }

    fn send_current(
        &mut self,
        command: SecurityCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending.is_some() {
            return;
        }
        let Some(operation_id) = self.flow_operation_id else {
            self.error = Some(t("encryption.stale_operation").to_string());
            cx.notify();
            return;
        };
        self.send(operation_id, command, window, cx);
    }

    fn send(
        &mut self,
        operation_id: u64,
        command: SecurityCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let operation = match &command {
            SecurityCommand::Unlock { .. } => SecurityOperation::Unlock,
            SecurityCommand::Lock => SecurityOperation::Lock,
            SecurityCommand::RefreshSnapshot => SecurityOperation::RefreshSnapshot,
            SecurityCommand::PrepareMigration { .. } => SecurityOperation::PrepareMigration,
            SecurityCommand::ConfirmMigration { .. } => SecurityOperation::ConfirmMigration,
            SecurityCommand::CancelMigration => SecurityOperation::CancelMigration,
            SecurityCommand::BeginPairing { .. } => SecurityOperation::BeginPairing,
            SecurityCommand::PollPairing => SecurityOperation::PollPairing,
            SecurityCommand::ConfirmNewPairing { .. } => SecurityOperation::ConfirmNewPairing,
            SecurityCommand::LoadPairingRequest { .. } => SecurityOperation::LoadPairingRequest,
            SecurityCommand::ApprovePairing { .. } => SecurityOperation::ApprovePairing,
            SecurityCommand::CancelPairing => SecurityOperation::CancelPairing,
            SecurityCommand::RevokeDevice { .. } => SecurityOperation::RevokeDevice,
            SecurityCommand::PrepareRecoveryReplacement => {
                SecurityOperation::PrepareRecoveryReplacement
            }
            SecurityCommand::ConfirmRecoveryReplacement { .. } => {
                SecurityOperation::ConfirmRecoveryReplacement
            }
            SecurityCommand::CancelRecoveryReplacement => {
                SecurityOperation::CancelRecoveryReplacement
            }
            SecurityCommand::RecoverVault { .. } => SecurityOperation::RecoverVault,
            SecurityCommand::ChangePassword { .. } => SecurityOperation::ChangePassword,
            SecurityCommand::AcknowledgePlaintextBackup => {
                SecurityOperation::AcknowledgePlaintextBackup
            }
            SecurityCommand::RetryPersistence => SecurityOperation::RetryPersistence,
        };
        let request = SecurityRequest {
            generation: self.generation,
            operation_id,
            command,
        };
        match self.commands.try_send(SyncCommand::Security(request)) {
            Ok(()) => {
                self.pending = Some((operation_id, operation));
                self.error = None;
                self.notice = None;
                self.clear_secret_inputs(window, cx);
            }
            Err(_) => {
                self.error = Some(t("error.worker_stopped").to_string());
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn secret_inputs_cleared(&self, cx: &gpui_kit::App) -> bool {
        [
            &self.password,
            &self.recovery_input,
            &self.sas_input,
            &self.new_password,
            &self.confirm_password,
        ]
        .into_iter()
        .all(|input| input.read(cx).value().is_empty())
    }

    fn password_value(&self, cx: &gpui_kit::App) -> Option<Zeroizing<String>> {
        let value = self.password.read(cx).value();
        (!value.is_empty()).then(|| Zeroizing::new(value.to_string()))
    }

    fn show(&mut self, flow: EncryptionFlow, window: &mut Window, cx: &mut Context<Self>) {
        self.flow = flow;
        self.retry_operation = None;
        self.error = None;
        self.notice = None;
        self.recovery_saved = false;
        self.destructive_confirmed = false;
        self.flow_operation_id = None;
        let input = match flow {
            EncryptionFlow::Unlock => Some(&self.password),
            EncryptionFlow::PrepareMigration => Some(&self.target_prefix),
            EncryptionFlow::PairExistingDevice => Some(&self.pairing_id_input),
            EncryptionFlow::RecoveryReset | EncryptionFlow::RevokeDevice => {
                Some(&self.recovery_input)
            }
            EncryptionFlow::ChangePassword => Some(&self.new_password),
            _ => None,
        };
        if let Some(input) = input {
            input.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn make_recovery_material(phrase: Zeroizing<String>) -> Result<RecoveryMaterial, String> {
        let code = QrCode::new(phrase.as_bytes()).map_err(|error| error.to_string())?;
        let svg = code
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(256, 256)
            .max_dimensions(256, 256)
            .build();
        let display_phrase = SharedString::from(phrase.as_str().to_owned());
        Ok(RecoveryMaterial {
            display_phrase,
            qr: Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())),
        })
    }

    fn accept_snapshot(&mut self, snapshot: SecuritySnapshot) {
        self.snapshot = snapshot;
    }

    pub(crate) fn handle_event(
        &mut self,
        event: SecurityEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = match &event {
            SecurityEvent::Snapshot { generation, .. }
            | SecurityEvent::OperationSucceeded { generation, .. }
            | SecurityEvent::OperationFailed { generation, .. }
            | SecurityEvent::MigrationPrepared { generation, .. }
            | SecurityEvent::MigrationCommitted { generation, .. }
            | SecurityEvent::PairingStarted { generation, .. }
            | SecurityEvent::PairingPending { generation, .. }
            | SecurityEvent::PairingChallenge { generation, .. }
            | SecurityEvent::RecoveryReplacementPrepared { generation, .. }
            | SecurityEvent::ContextSucceeded { generation, .. } => *generation,
        };
        let generation_changed = generation != self.generation;
        if generation_changed {
            if !matches!(event, SecurityEvent::Snapshot { .. }) || generation < self.generation {
                return;
            }
            self.generation = generation;
        }
        match event {
            SecurityEvent::Snapshot { snapshot, .. } => {
                self.accept_snapshot(snapshot);
                if generation_changed {
                    self.clear_secret_inputs(window, cx);
                    self.pending = None;
                    self.flow_operation_id = None;
                    self.recovery_material = None;
                    self.pairing = None;
                    self.migration_target = None;
                    self.migration_retry = None;
                    self.retry_operation = None;
                    self.context_retry = None;
                    self.flow = EncryptionFlow::Overview;
                }
            }
            SecurityEvent::OperationSucceeded {
                operation,
                snapshot,
                operation_id,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    return;
                }
                self.pending = None;
                self.accept_snapshot(snapshot);
                self.flow_operation_id = None;
                self.flow = EncryptionFlow::Overview;
                self.retry_operation = None;
                if operation == SecurityOperation::CancelMigration {
                    self.migration_target = None;
                }
                self.recovery_material = None;
                self.pairing = None;
                self.notice = match operation {
                    SecurityOperation::Unlock => Some(t("encryption.unlocked").to_string()),
                    SecurityOperation::Lock => Some(t("encryption.locked").to_string()),
                    SecurityOperation::ApprovePairing => {
                        Some(t("encryption.device_approved").to_string())
                    }
                    SecurityOperation::RevokeDevice => {
                        Some(t("encryption.device_revoked").to_string())
                    }
                    SecurityOperation::ConfirmRecoveryReplacement => {
                        Some(t("encryption.recovery_replaced").to_string())
                    }
                    SecurityOperation::ChangePassword => {
                        Some(t("encryption.password_changed").to_string())
                    }
                    SecurityOperation::AcknowledgePlaintextBackup => {
                        Some(t("encryption.backup_acknowledged").to_string())
                    }
                    _ => None,
                };
            }
            SecurityEvent::OperationFailed {
                operation,
                message,
                committed,
                save_only,
                operation_id,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    if save_only {
                        self.flow_operation_id = Some(operation_id);
                    } else {
                        return;
                    }
                }
                self.pending = None;
                self.error = Some(if committed {
                    crate::i18n::encryption_committed_error(&message)
                } else {
                    message
                });
                if save_only {
                    self.retry_operation = Some(operation);
                    self.flow = if operation == SecurityOperation::ConfirmMigration {
                        self.recovery_material = None;
                        EncryptionFlow::MigrationCredentialRetry
                    } else {
                        EncryptionFlow::PersistenceRetry
                    };
                } else if operation == SecurityOperation::ConfirmRecoveryReplacement {
                    self.flow = EncryptionFlow::PrepareRecoveryReplacement;
                    self.recovery_material = None;
                    self.flow_operation_id = None;
                }
            }
            SecurityEvent::MigrationPrepared {
                operation_id,
                target_prefix,
                recovery_phrase,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    return;
                }
                self.pending = None;
                self.migration_target = Some(target_prefix);
                match Self::make_recovery_material(recovery_phrase) {
                    Ok(material) => {
                        self.recovery_material = Some(material);
                        self.flow = EncryptionFlow::ConfirmMigration;
                    }
                    Err(error) => {
                        self.error = Some(crate::i18n::encryption_qr_error(&error));
                    }
                }
            }
            SecurityEvent::MigrationCommitted {
                operation_id,
                context,
                snapshot,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    self.flow_operation_id = Some(operation_id);
                }
                self.pending = None;
                self.accept_snapshot(snapshot);
                self.recovery_material = None;
                self.migration_target = None;
                self.migration_retry = Some(*context);
                self.retry_operation = None;
                self.flow = EncryptionFlow::MigrationSettingsRetry;
                self.flow_operation_id = None;
            }
            SecurityEvent::PairingStarted {
                operation_id,
                pairing_id,
                expires_at,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    return;
                }
                self.pending = None;
                self.pairing = Some(PairingPresentation {
                    pairing_id,
                    new_device_alias: String::new(),
                    sas_display: None,
                    expires_at: Some(expires_at),
                });
                self.flow = EncryptionFlow::PairNewDevice;
            }
            SecurityEvent::PairingPending { operation_id, .. } => {
                if self.flow_operation_id == Some(operation_id) {
                    self.pending = None;
                    self.notice = Some(t("encryption.pairing_waiting").to_string());
                }
            }
            SecurityEvent::PairingChallenge {
                operation_id,
                role,
                pairing_id,
                new_device_alias,
                presented_sas,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    return;
                }
                self.pending = None;
                let expires_at = self.pairing.as_ref().and_then(|pairing| pairing.expires_at);
                let sas_display = SharedString::from(presented_sas.as_str().to_owned());
                self.pairing = Some(PairingPresentation {
                    pairing_id,
                    new_device_alias,
                    sas_display: Some(sas_display),
                    expires_at,
                });
                self.flow = match role {
                    PairingRole::NewDevice => EncryptionFlow::PairNewDevice,
                    PairingRole::ExistingDevice => EncryptionFlow::PairExistingDevice,
                };
            }
            SecurityEvent::RecoveryReplacementPrepared {
                operation_id,
                recovery_phrase,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    return;
                }
                self.pending = None;
                match Self::make_recovery_material(recovery_phrase) {
                    Ok(material) => {
                        self.recovery_material = Some(material);
                        self.flow = EncryptionFlow::ConfirmRecoveryReplacement;
                    }
                    Err(error) => {
                        self.error = Some(crate::i18n::encryption_qr_error(&error));
                    }
                }
            }
            SecurityEvent::ContextSucceeded {
                operation_id,
                operation,
                snapshot,
                ..
            } => {
                if self.flow_operation_id != Some(operation_id) {
                    self.flow_operation_id = Some(operation_id);
                }
                self.pending = None;
                self.accept_snapshot(snapshot);
                self.flow = EncryptionFlow::Overview;
                self.flow_operation_id = None;
                self.pairing = None;
                self.recovery_material = None;
                self.notice = Some(match operation {
                    SecurityOperation::RecoverVault => {
                        t("encryption.recovery_reset_complete").to_string()
                    }
                    _ => t("encryption.device_ready").to_string(),
                });
            }
        }
        cx.notify();
    }

    fn loading(&self, operation: SecurityOperation) -> bool {
        self.pending == Some((self.flow_operation_id.unwrap_or(0), operation))
    }

    fn any_loading(&self) -> bool {
        self.suspended || self.pending.is_some()
    }

    fn setting_up(&self) -> bool {
        matches!(
            self.flow,
            EncryptionFlow::PrepareMigration
                | EncryptionFlow::ConfirmMigration
                | EncryptionFlow::MigrationCredentialRetry
                | EncryptionFlow::MigrationSettingsRetry
        )
    }

    fn set_encryption_enabled(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.flow {
            EncryptionFlow::Overview if enabled => {
                self.show(EncryptionFlow::PrepareMigration, window, cx);
            }
            EncryptionFlow::PrepareMigration if !enabled => {
                self.clear_secret_inputs(window, cx);
                self.show(EncryptionFlow::Overview, window, cx);
            }
            EncryptionFlow::ConfirmMigration if !enabled => {
                self.send_current(SecurityCommand::CancelMigration, window, cx);
            }
            _ => cx.notify(),
        }
    }

    fn render_switch(&self, cx: &mut Context<Self>) -> AnyElement {
        let encrypted = self.snapshot.protocol == SecurityProtocol::Encrypted;
        let required = encrypted || self.encryption_required;
        let note = if required {
            t("encryption.enabled_body")
        } else {
            t("encryption.enable_body")
        };
        let can_toggle = !required
            && self.snapshot.protocol == SecurityProtocol::Legacy
            && matches!(
                self.flow,
                EncryptionFlow::Overview
                    | EncryptionFlow::PrepareMigration
                    | EncryptionFlow::ConfirmMigration
            );
        setting_row(
            t("encryption.enable"),
            note,
            Switch::new("encryption-enabled")
                .checked(required || self.setting_up())
                .accessibility_label(t("encryption.enable"))
                .disabled(!can_toggle || self.any_loading())
                .on_change(cx.listener(|this, enabled, window, cx| {
                    this.set_encryption_enabled(*enabled, window, cx);
                })),
            cx,
        )
        .into_any_element()
    }

    /// The vault's current protection, shown while no step is open so that a step's own buttons
    /// stay in view.
    fn render_status(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.any_loading();
        let encrypted = self.snapshot.protocol == SecurityProtocol::Encrypted;
        let unlocked = encrypted && self.snapshot.lock_state == VaultLockState::Unlocked;
        let (title, body) = match self.snapshot.protocol {
            SecurityProtocol::Disabled => (
                t("encryption.status_disabled"),
                if self.sync_active {
                    t("encryption.unavailable_body")
                } else if self.encryption_required {
                    t("encryption.required_body")
                } else {
                    t("encryption.disabled_body")
                },
            ),
            SecurityProtocol::Legacy => {
                (t("encryption.status_legacy"), t("encryption.legacy_body"))
            }
            SecurityProtocol::Encrypted if unlocked => (
                t("encryption.status_unlocked"),
                t("encryption.unlocked_body"),
            ),
            SecurityProtocol::Encrypted => {
                (t("encryption.status_locked"), t("encryption.locked_body"))
            }
        };
        let keystore = match self.snapshot.keystore {
            KeystoreStatus::None => None,
            KeystoreStatus::System => Some(keystore_system_status()),
            KeystoreStatus::PasswordFile => Some(t("encryption.keystore_password_file")),
            KeystoreStatus::PasswordRequired => Some(keystore_password_required()),
        };
        v_flex()
            .gap_1()
            .child(setting_row(
                title,
                body,
                h_flex()
                    .gap_2()
                    .when(
                        self.snapshot.protocol != SecurityProtocol::Disabled,
                        |element| {
                            element.child(
                                Button::new("encryption-refresh")
                                    .label(t("encryption.refresh_status"))
                                    .ghost()
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.begin(SecurityCommand::RefreshSnapshot, window, cx);
                                    })),
                            )
                        },
                    )
                    .when(unlocked, |element| {
                        element.child(
                            Button::new("encryption-lock")
                                .label(t("encryption.lock"))
                                .outline()
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.begin(SecurityCommand::Lock, window, cx);
                                })),
                        )
                    })
                    .when(
                        encrypted && !unlocked && self.snapshot.can_unlock,
                        |element| {
                            element.child(
                                Button::new("encryption-show-unlock")
                                    .label(t("encryption.unlock"))
                                    .outline()
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show(EncryptionFlow::Unlock, window, cx);
                                    })),
                            )
                        },
                    ),
                cx,
            ))
            .when_some(keystore, |element, text| {
                element.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(text),
                )
            })
            .into_any_element()
    }

    /// One management task: its explanation, and the button that opens its steps on this page.
    fn render_task(
        &self,
        title: SharedString,
        body: SharedString,
        button: Button,
        flow: EncryptionFlow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        setting_row(
            title,
            body,
            button
                .outline()
                .disabled(self.any_loading())
                .on_click(cx.listener(move |this, _, window, cx| this.show(flow, window, cx))),
            cx,
        )
        .into_any_element()
    }

    fn render_backup(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(prefix) = self.snapshot.plaintext_backup_prefix.as_ref() else {
            return div().into_any_element();
        };
        let warning = crate::i18n::plaintext_backup_warning(prefix);
        v_flex()
            .gap_2()
            .items_start()
            .child(Alert::warning("encryption-backup-warning", warning))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t("encryption.backup_cleanup_note")),
            )
            .when(!self.snapshot.plaintext_backup_acknowledged, |element| {
                element.child(
                    Button::new("encryption-acknowledge-backup")
                        .label(t("encryption.acknowledge_backup"))
                        .outline()
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin(SecurityCommand::AcknowledgePlaintextBackup, window, cx);
                        })),
                )
            })
            .when(self.snapshot.plaintext_backup_acknowledged, |element| {
                element.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t("encryption.backup_acknowledged")),
                )
            })
            .into_any_element()
    }

    fn render_overview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let encrypted = self.snapshot.protocol == SecurityProtocol::Encrypted;
        let unlocked = self.snapshot.lock_state == VaultLockState::Unlocked;
        let mut sections = Vec::new();
        if let Some(context) = self.context_retry.clone() {
            sections.push(
                v_flex()
                    .gap_2()
                    .items_start()
                    .child(Alert::warning(
                        "encryption-context-retry",
                        t("encryption.context_retry_body"),
                    ))
                    .child(
                        Button::new("encryption-retry-context")
                            .label(t("encryption.retry_open_vault"))
                            .outline()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.emit(EncryptionPanelEvent::RetryContextAdoption(Box::new(
                                    context.clone(),
                                )));
                                this.error = None;
                            })),
                    )
                    .into_any_element(),
            );
        }
        if self.snapshot.plaintext_backup_prefix.is_some() {
            sections.push(self.render_backup(cx));
        }
        if encrypted {
            if unlocked {
                sections.push(self.render_devices(cx));
                sections.push(
                    self.render_task(
                        t("encryption.replace_recovery"),
                        t("encryption.replace_recovery_body"),
                        Button::new("encryption-show-recovery-replacement")
                            .label(t("encryption.replace_recovery_action")),
                        EncryptionFlow::PrepareRecoveryReplacement,
                        cx,
                    ),
                );
                if self.snapshot.keystore == KeystoreStatus::PasswordFile {
                    sections.push(
                        self.render_task(
                            t("encryption.change_password"),
                            t("encryption.change_password_body"),
                            Button::new("encryption-show-change-password")
                                .label(t("encryption.change_password_action")),
                            EncryptionFlow::ChangePassword,
                            cx,
                        ),
                    );
                }
            } else {
                sections.push(self.render_task(
                    t("encryption.pair_this_device"),
                    t("encryption.new_pairing_start_body"),
                    Button::new("encryption-show-new-pairing").label(t("encryption.pair_action")),
                    EncryptionFlow::PairNewDevice,
                    cx,
                ));
            }
            sections.push(
                self.render_task(
                    t("encryption.recovery_reset"),
                    t("encryption.recovery_reset_body"),
                    Button::new("encryption-show-recovery-reset")
                        .label(t("encryption.recovery_reset_action"))
                        .danger(),
                    EncryptionFlow::RecoveryReset,
                    cx,
                ),
            );
        }
        if let Some(target) = self.migration_retry.clone() {
            sections.push(self.render_migration_retry(target, cx));
        }
        v_flex()
            .gap_4()
            .children(sections.into_iter().enumerate().map(|(ix, section)| {
                v_flex()
                    .gap_4()
                    .when(ix > 0, |element| element.child(Separator::horizontal()))
                    .child(section)
            }))
            .into_any_element()
    }

    fn render_devices(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = v_flex().gap_2();
        if self.snapshot.devices.is_empty() {
            rows = rows.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        self.snapshot
                            .devices_error
                            .clone()
                            .unwrap_or_else(|| t("encryption.no_devices").to_string()),
                    ),
            );
        } else {
            for device in &self.snapshot.devices {
                rows = rows.child(self.render_device(device, cx));
            }
        }
        v_flex()
            .gap_2()
            .child(setting_row(
                t("encryption.devices"),
                t("encryption.devices_note"),
                Button::new("encryption-show-existing-pairing")
                    .label(t("encryption.approve_new_device_action"))
                    .outline()
                    .disabled(self.any_loading())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show(EncryptionFlow::PairExistingDevice, window, cx);
                    })),
                cx,
            ))
            .child(rows)
            .into_any_element()
    }

    fn render_device(&self, device: &DeviceSnapshot, cx: &mut Context<Self>) -> AnyElement {
        let alias = device.alias.clone();
        let device_label = if device.current {
            t("encryption.current_device").to_string()
        } else {
            device.device_id.clone()
        };
        h_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().truncate().child(device.alias.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .truncate()
                            .child(device_label),
                    ),
            )
            .when(!device.current, |element| {
                element.child(
                    Button::new(format!("encryption-revoke-device-{}", device.alias))
                        .label(t("encryption.revoke"))
                        .danger()
                        .outline()
                        .small()
                        .disabled(self.any_loading())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.revoke_alias = Some(alias.clone());
                            this.show(EncryptionFlow::RevokeDevice, window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    fn render_unlock(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let password_required = self.snapshot.keystore == KeystoreStatus::PasswordRequired
            || self.snapshot.keystore == KeystoreStatus::PasswordFile;
        v_flex()
            .gap_3()
            .child(self.render_heading(t("encryption.unlock"), t("encryption.unlock_body"), cx))
            .when(password_required, |element| {
                element.child(self.password_input("encryption-unlock-password", false, cx))
            })
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-unlock")
                        .label(t("encryption.unlock"))
                        .primary()
                        .loading(self.loading(SecurityOperation::Unlock))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let password = this.password_value(cx);
                            if password_required && password.is_none() {
                                this.error = Some(t("encryption.password_required").to_string());
                                cx.notify();
                                return;
                            }
                            this.begin(SecurityCommand::Unlock { password }, window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_prepare_migration(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.prepare_migration"),
                t("encryption.migration_body"),
                cx,
            ))
            .child(Alert::warning(
                "encryption-migration-pause",
                t("encryption.migration_pause_devices"),
            ))
            .child(
                Form::new()
                    .child(
                        Field::new().label(t("encryption.target_prefix")).child(
                            Input::new(&self.target_prefix)
                                .id("encryption-target-prefix")
                                .aria_label(t("encryption.target_prefix")),
                        ),
                    )
                    .child(
                        Field::new()
                            .label(optional_password_label())
                            .description(password_fallback_note())
                            .child(self.password_input("encryption-migration-password", true, cx)),
                    ),
            )
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-start-migration")
                        .label(t("encryption.finalize_and_prepare"))
                        .primary()
                        .loading(self.loading(SecurityOperation::PrepareMigration))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            let target_prefix =
                                this.target_prefix.read(cx).value().trim().to_owned();
                            let password = this.password_value(cx);
                            this.begin(
                                SecurityCommand::PrepareMigration {
                                    context: this.context.clone(),
                                    target_prefix,
                                    password,
                                },
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_recovery_material(&self, phrase_title: SharedString) -> AnyElement {
        let Some(material) = self.recovery_material.as_ref() else {
            return Alert::error(
                "encryption-missing-recovery",
                t("encryption.missing_recovery"),
            )
            .into_any_element();
        };
        h_flex()
            .items_start()
            .gap_4()
            .child(
                div()
                    .id("encryption-recovery-qr")
                    .w(rems(12.))
                    .h(rems(12.))
                    .flex_shrink_0()
                    .child(
                        img(material.qr.clone())
                            .object_fit(ObjectFit::Contain)
                            .w_full()
                            .h_full(),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(phrase_title),
                    )
                    .child(
                        div()
                            .id("encryption-recovery-phrase")
                            .text_sm()
                            .font_family("monospace")
                            .child(material.display_phrase.clone()),
                    ),
            )
            .into_any_element()
    }

    fn render_confirm_migration(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.save_recovery"),
                t("encryption.migration_confirmation_body"),
                cx,
            ))
            .when_some(self.migration_target.clone(), |element, target| {
                element.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(crate::i18n::migration_target(&target)),
                )
            })
            .child(self.render_recovery_material(t("encryption.recovery_phrase")))
            .child(
                Checkbox::new("encryption-migration-saved")
                    .label(t("encryption.recovery_saved_checkbox"))
                    .checked(self.recovery_saved)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.recovery_saved = *checked;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("encryption-cancel-migration")
                            .label(t("common.cancel"))
                            .outline()
                            .disabled(self.any_loading())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_current(SecurityCommand::CancelMigration, window, cx);
                            })),
                    )
                    .child(
                        Button::new("encryption-confirm-migration")
                            .label(t("encryption.commit_migration"))
                            .primary()
                            .loading(self.loading(SecurityOperation::ConfirmMigration))
                            .disabled(
                                self.any_loading()
                                    || !self.recovery_saved
                                    || self.recovery_material.is_none(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_current(
                                    SecurityCommand::ConfirmMigration {
                                        recovery_saved: true,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_migration_credential_retry(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(Alert::warning(
                "encryption-migration-credential-retry",
                t("encryption.migration_credential_retry"),
            ))
            .child(
                h_flex().gap_2().child(
                    Button::new("encryption-retry-migration-credentials")
                        .label(t("encryption.retry_credential_save"))
                        .primary()
                        .loading(self.loading(SecurityOperation::ConfirmMigration))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.send_current(
                                SecurityCommand::ConfirmMigration {
                                    recovery_saved: true,
                                },
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_migration_retry(&self, context: SyncContext, cx: &mut Context<Self>) -> AnyElement {
        let target = context
            .s3
            .as_ref()
            .map(|s3| s3.normalized_prefix())
            .unwrap_or_default();
        v_flex()
            .gap_2()
            .items_start()
            .child(Alert::warning(
                "encryption-migration-retry",
                crate::i18n::migration_settings_retry(&target),
            ))
            .child(
                Button::new("encryption-retry-migration-settings")
                    .label(t("encryption.retry_settings_update"))
                    .outline()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.emit(EncryptionPanelEvent::RetryMigrationConfiguration(Box::new(
                            context.clone(),
                        )));
                        this.error = None;
                    })),
            )
            .into_any_element()
    }

    fn render_persistence_retry(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let operation = self
            .retry_operation
            .unwrap_or(SecurityOperation::RetryPersistence);
        v_flex()
            .gap_3()
            .child(Alert::warning(
                "encryption-persistence-retry",
                t("encryption.persistence_retry_body"),
            ))
            .when(
                operation == SecurityOperation::ConfirmRecoveryReplacement
                    && self.recovery_material.is_some(),
                |element| {
                    element
                        .child(self.render_recovery_material(t("encryption.new_recovery_phrase")))
                },
            )
            .child(
                Button::new("encryption-retry-persistence")
                    .label(t("encryption.retry_credential_save"))
                    .primary()
                    .loading(self.loading(SecurityOperation::RetryPersistence))
                    .disabled(self.any_loading())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.send_current(SecurityCommand::RetryPersistence, window, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_pair_new(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(pairing) = self.pairing.as_ref() else {
            return self.render_pair_new_start(cx);
        };
        let code = pairing.pairing_id.clone();
        let waiting = pairing.sas_display.is_none();
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.pair_this_device"),
                t("encryption.new_pairing_body"),
                cx,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().child(t("encryption.pairing_code")))
                    .child(
                        div()
                            .id("encryption-new-pairing-code")
                            .text_sm()
                            .font_family("monospace")
                            .child(code),
                    ),
            )
            .when_some(pairing.expires_at, |element, expires| {
                element.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(crate::i18n::pairing_expiry(expires)),
                )
            })
            .when(waiting, |element| {
                element.child(
                    Button::new("encryption-poll-pairing")
                        .label(t("encryption.check_pairing"))
                        .outline()
                        .loading(self.loading(SecurityOperation::PollPairing))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.send_current(SecurityCommand::PollPairing, window, cx);
                        })),
                )
            })
            .when_some(pairing.sas_display.clone(), |element, sas| {
                element.child(self.render_sas_confirmation(
                    sas,
                    SecurityOperation::ConfirmNewPairing,
                    cx,
                ))
            })
            .child(
                Button::new("encryption-cancel-new-pairing")
                    .label(t("common.cancel"))
                    .outline()
                    .disabled(self.any_loading())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.send_current(SecurityCommand::CancelPairing, window, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_pair_new_start(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.pair_this_device"),
                t("encryption.new_pairing_start_body"),
                cx,
            ))
            .child(Alert::info(
                "encryption-new-pairing-s3",
                t("encryption.new_pairing_s3_note"),
            ))
            .child(
                Field::new()
                    .label(optional_password_label())
                    .description(password_fallback_note())
                    .child(self.password_input("encryption-new-pairing-password", true, cx)),
            )
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-begin-pairing")
                        .label(t("encryption.begin_pairing"))
                        .primary()
                        .loading(self.loading(SecurityOperation::BeginPairing))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            let context = this.context.clone();
                            let password = this.password_value(cx);
                            this.begin(
                                SecurityCommand::BeginPairing { context, password },
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_pair_existing(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(pairing) = self.pairing.as_ref()
            && let Some(sas) = pairing.sas_display.clone()
        {
            return v_flex()
                .gap_3()
                .child(self.render_heading(
                    t("encryption.approve_new_device"),
                    t("encryption.existing_pairing_confirmation_body"),
                    cx,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(pairing.new_device_alias.clone()),
                )
                .child(self.render_sas_confirmation(sas, SecurityOperation::ApprovePairing, cx))
                .child(
                    Button::new("encryption-cancel-existing-pairing")
                        .label(t("common.cancel"))
                        .outline()
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.send_current(SecurityCommand::CancelPairing, window, cx);
                        })),
                )
                .into_any_element();
        }
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.approve_new_device"),
                t("encryption.existing_pairing_body"),
                cx,
            ))
            .child(
                Field::new().label(t("encryption.pairing_code")).child(
                    Input::new(&self.pairing_id_input)
                        .id("encryption-existing-pairing-code")
                        .aria_label(t("encryption.pairing_code")),
                ),
            )
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-load-pairing")
                        .label(t("encryption.load_pairing"))
                        .primary()
                        .loading(self.loading(SecurityOperation::LoadPairingRequest))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            let pairing_id =
                                this.pairing_id_input.read(cx).value().trim().to_owned();
                            this.begin(
                                SecurityCommand::LoadPairingRequest { pairing_id },
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_sas_confirmation(
        &self,
        sas: SharedString,
        operation: SecurityOperation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        v_flex()
            .gap_3()
            .child(Alert::warning(
                "encryption-sas-warning",
                t("encryption.sas_warning"),
            ))
            .child(
                div()
                    .id("encryption-pairing-sas")
                    .text_sm()
                    .font_family("monospace")
                    .child(sas),
            )
            .child(
                Field::new().label(t("encryption.sas_input_label")).child(
                    Input::new(&self.sas_input)
                        .id("encryption-sas-input")
                        .content_type(InputContentType::Password)
                        .aria_label(t("encryption.sas_input_label")),
                ),
            )
            .child(
                Button::new(if operation == SecurityOperation::ApprovePairing {
                    "encryption-approve-pairing"
                } else {
                    "encryption-confirm-new-pairing"
                })
                .label(if operation == SecurityOperation::ApprovePairing {
                    t("encryption.approve_pairing")
                } else {
                    t("encryption.confirm_pairing")
                })
                .primary()
                .loading(self.loading(operation))
                .disabled(self.any_loading())
                .on_click(cx.listener(move |this, _, window, cx| {
                    let presented_sas = Zeroizing::new(this.sas_input.read(cx).value().to_string());
                    if presented_sas.is_empty() {
                        this.error = Some(t("encryption.sas_required").to_string());
                        cx.notify();
                        return;
                    }
                    if operation == SecurityOperation::ApprovePairing {
                        this.send_current(
                            SecurityCommand::ApprovePairing { presented_sas },
                            window,
                            cx,
                        );
                    } else {
                        this.send_current(
                            SecurityCommand::ConfirmNewPairing { presented_sas },
                            window,
                            cx,
                        );
                    }
                })),
            )
            .into_any_element()
    }

    fn render_revoke(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let alias = self.revoke_alias.clone().unwrap_or_default();
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.revoke_device"),
                t("encryption.revoke_body"),
                cx,
            ))
            .child(Alert::warning(
                "encryption-revoke-warning",
                crate::i18n::revoke_warning(&alias),
            ))
            .child(self.recovery_input("encryption-revoke-recovery", cx))
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-confirm-revoke")
                        .label(t("encryption.revoke_device"))
                        .danger()
                        .loading(self.loading(SecurityOperation::RevokeDevice))
                        .disabled(self.any_loading() || alias.is_empty())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let recovery_phrase =
                                Zeroizing::new(this.recovery_input.read(cx).value().to_string());
                            this.begin(
                                SecurityCommand::RevokeDevice {
                                    alias: alias.clone(),
                                    recovery_phrase,
                                },
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_prepare_recovery(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.replace_recovery"),
                t("encryption.replace_recovery_body"),
                cx,
            ))
            .child(Alert::warning(
                "encryption-replace-recovery-warning",
                t("encryption.replace_recovery_warning"),
            ))
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-prepare-recovery")
                        .label(t("encryption.generate_recovery"))
                        .primary()
                        .loading(self.loading(SecurityOperation::PrepareRecoveryReplacement))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin(SecurityCommand::PrepareRecoveryReplacement, window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_confirm_recovery(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.save_new_recovery"),
                t("encryption.recovery_replacement_confirmation_body"),
                cx,
            ))
            .child(self.render_recovery_material(t("encryption.new_recovery_phrase")))
            .child(
                Checkbox::new("encryption-recovery-saved")
                    .label(t("encryption.recovery_saved_checkbox"))
                    .checked(self.recovery_saved)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.recovery_saved = *checked;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("encryption-cancel-recovery")
                            .label(t("common.cancel"))
                            .outline()
                            .disabled(self.any_loading())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_current(
                                    SecurityCommand::CancelRecoveryReplacement,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("encryption-confirm-recovery")
                            .label(t("encryption.replace_recovery_confirm"))
                            .danger()
                            .loading(self.loading(SecurityOperation::ConfirmRecoveryReplacement))
                            .disabled(
                                self.any_loading()
                                    || !self.recovery_saved
                                    || self.recovery_material.is_none(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_current(
                                    SecurityCommand::ConfirmRecoveryReplacement {
                                        recovery_saved: true,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_recovery_reset(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.recovery_reset"),
                t("encryption.recovery_reset_body"),
                cx,
            ))
            .child(Alert::warning(
                "encryption-recovery-reset-warning",
                t("encryption.recovery_reset_warning"),
            ))
            .child(self.recovery_input("encryption-reset-recovery", cx))
            .child(
                Field::new()
                    .label(optional_password_label())
                    .description(password_fallback_note())
                    .child(self.password_input("encryption-reset-password", true, cx)),
            )
            .child(
                Checkbox::new("encryption-reset-confirmed")
                    .label(t("encryption.reset_confirmation_checkbox"))
                    .checked(self.destructive_confirmed)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.destructive_confirmed = *checked;
                        cx.notify();
                    })),
            )
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-confirm-reset")
                        .label(t("encryption.reset_authorization"))
                        .danger()
                        .loading(self.loading(SecurityOperation::RecoverVault))
                        .disabled(self.any_loading() || !self.destructive_confirmed)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let recovery_phrase =
                                Zeroizing::new(this.recovery_input.read(cx).value().to_string());
                            let password = this.password_value(cx);
                            let context = this.context.clone();
                            this.begin(
                                SecurityCommand::RecoverVault {
                                    context,
                                    recovery_phrase,
                                    password,
                                },
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_change_password(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(self.render_heading(
                t("encryption.change_password"),
                t("encryption.change_password_body"),
                cx,
            ))
            .child(
                Form::new()
                    .child(
                        Field::new().label(t("encryption.new_password")).child(
                            Input::new(&self.new_password)
                                .id("encryption-new-password")
                                .content_type(InputContentType::Password)
                                .aria_label(t("encryption.new_password")),
                        ),
                    )
                    .child(
                        Field::new().label(t("encryption.confirm_password")).child(
                            Input::new(&self.confirm_password)
                                .id("encryption-confirm-password")
                                .content_type(InputContentType::Password)
                                .aria_label(t("encryption.confirm_password")),
                        ),
                    ),
            )
            .child(
                h_flex().gap_2().child(self.back_button(cx)).child(
                    Button::new("encryption-change-password")
                        .label(t("encryption.change_password_confirm"))
                        .primary()
                        .loading(self.loading(SecurityOperation::ChangePassword))
                        .disabled(self.any_loading())
                        .on_click(cx.listener(|this, _, window, cx| {
                            let new = this.new_password.read(cx).value();
                            let confirmation = this.confirm_password.read(cx).value();
                            if new.is_empty() {
                                this.error = Some(t("encryption.password_required").to_string());
                                cx.notify();
                                return;
                            }
                            if new != confirmation {
                                this.error = Some(t("encryption.password_mismatch").to_string());
                                cx.notify();
                                return;
                            }
                            this.begin(
                                SecurityCommand::ChangePassword {
                                    new_password: Zeroizing::new(new.to_string()),
                                },
                                window,
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn password_input(
        &self,
        id: &'static str,
        _optional: bool,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        Input::new(&self.password)
            .id(id)
            .content_type(InputContentType::Password)
            .aria_label(t("encryption.password"))
            .into_any_element()
    }

    fn recovery_input(&self, id: &'static str, _cx: &mut Context<Self>) -> AnyElement {
        Input::new(&self.recovery_input)
            .id(id)
            .content_type(InputContentType::Password)
            .aria_label(t("encryption.recovery_phrase_input"))
            .into_any_element()
    }

    fn back_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("encryption-back")
            .label(t("common.back"))
            .outline()
            .disabled(self.any_loading())
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_secret_inputs(window, cx);
                this.show(EncryptionFlow::Overview, window, cx);
            }))
    }

    fn render_heading(
        &self,
        title: SharedString,
        body: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(body),
            )
            .into_any_element()
    }
}

impl Render for EncryptionPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.flow {
            EncryptionFlow::Overview => self.render_overview(cx),
            EncryptionFlow::Unlock => self.render_unlock(cx),
            EncryptionFlow::PrepareMigration => self.render_prepare_migration(cx),
            EncryptionFlow::ConfirmMigration => self.render_confirm_migration(cx),
            EncryptionFlow::MigrationCredentialRetry => self.render_migration_credential_retry(cx),
            EncryptionFlow::MigrationSettingsRetry => {
                let context = self.migration_retry.clone().unwrap_or_default();
                v_flex()
                    .gap_3()
                    .child(self.render_migration_retry(context, cx))
                    .child(self.back_button(cx))
                    .into_any_element()
            }
            EncryptionFlow::PersistenceRetry => self.render_persistence_retry(cx),
            EncryptionFlow::PairNewDevice => self.render_pair_new(cx),
            EncryptionFlow::PairExistingDevice => self.render_pair_existing(cx),
            EncryptionFlow::RevokeDevice => self.render_revoke(cx),
            EncryptionFlow::PrepareRecoveryReplacement => self.render_prepare_recovery(cx),
            EncryptionFlow::ConfirmRecoveryReplacement => self.render_confirm_recovery(cx),
            EncryptionFlow::RecoveryReset => self.render_recovery_reset(cx),
            EncryptionFlow::ChangePassword => self.render_change_password(cx),
        };
        // A plaintext or unconfigured vault has nothing to manage below its status.
        let show_content = self.flow != EncryptionFlow::Overview
            || self.snapshot.protocol == SecurityProtocol::Encrypted
            || self.snapshot.plaintext_backup_prefix.is_some()
            || self.migration_retry.is_some()
            || self.context_retry.is_some();
        v_flex()
            .w_full()
            .gap_4()
            .child(self.render_switch(cx))
            .when(self.flow == EncryptionFlow::Overview, |element| {
                element
                    .child(Separator::horizontal())
                    .child(self.render_status(cx))
            })
            .when_some(self.error.clone(), |element, error| {
                element.child(Alert::error("encryption-operation-error", error))
            })
            .when_some(self.notice.clone(), |element, notice| {
                element.child(Alert::info("encryption-operation-notice", notice))
            })
            .when(show_content, |element| {
                element.child(Separator::horizontal()).child(content)
            })
    }
}
