// SPDX-License-Identifier: Apache-2.0
//! App-owned UI state machine.
//!
//! This module is pure: it owns no GPUI types and no threads, which keeps the
//! meaningful behavior testable without launching the GUI. The GPUI view feeds
//! commands and events into [`AppModel`] and renders the resulting state.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::bridge::{
    BatchReceipt, BatchRequest, BridgeCapabilities, BridgeEvent, ConnectionMode, ItemId, ItemPhase,
    ItemStatus, MessageLevel, RemoteObject,
};
#[cfg(test)]
use crate::credentials::SecretString;
use crate::credentials::{AccessCredentials, CredentialError, CredentialStore};
use crate::estimate::{estimate_costs, ArchiveDecision, CostEstimate, EstimateInputs};
use crate::scan::{scan_folder, ScanError, ScanOutcome, ScanProgress, ScanRequest, ScannedFile};
use crate::settings::{
    parse_concurrency, parse_extensions, parse_part_size_mib, AppSettings, SettingsStore,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Setup,
    Library,
    Upload,
    Browse,
    Settings,
}

impl Screen {
    pub fn title(self) -> &'static str {
        match self {
            Self::Setup => "Setup",
            Self::Library => "Library",
            Self::Upload => "Upload",
            Self::Browse => "Browse",
            Self::Settings => "Settings",
        }
    }

    pub const ALL: [Screen; 5] = [
        Screen::Setup,
        Screen::Library,
        Screen::Upload,
        Screen::Browse,
        Screen::Settings,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanPhase {
    Idle,
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryState {
    pub scan_phase: Option<ScanPhase>,
    pub folder: Option<PathBuf>,
    pub scan: Option<ScanOutcome>,
    pub progress: ScanProgress,
    pub error: Option<String>,
}

impl LibraryState {
    pub fn scan_phase(&self) -> ScanPhase {
        self.scan_phase.unwrap_or(ScanPhase::Idle)
    }

    pub fn files(&self) -> &[ScannedFile] {
        self.scan
            .as_ref()
            .map(|scan| scan.files.as_slice())
            .unwrap_or(&[])
    }

    pub fn rescan_available(&self) -> bool {
        self.folder.is_some() && !matches!(self.scan_phase(), ScanPhase::Running)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchState {
    pub connection: ConnectionMode,
    pub backend_label: String,
    pub capabilities: BridgeCapabilities,
    pub paused: bool,
    pub receipt: Option<BatchReceipt>,
    pub items: BTreeMap<ItemId, ItemStatus>,
    /// Set while the batch is running so the UI can show a live aggregate.
    pub live_total: usize,
}

impl Default for BatchState {
    fn default() -> Self {
        Self {
            connection: ConnectionMode::NotConnected,
            backend_label: String::new(),
            capabilities: BridgeCapabilities::unavailable(),
            paused: false,
            receipt: None,
            items: BTreeMap::new(),
            live_total: 0,
        }
    }
}

impl BatchState {
    pub fn done_count(&self) -> usize {
        self.items
            .values()
            .filter(|status| status.phase.is_terminal())
            .count()
    }

    pub fn failed_count(&self) -> usize {
        self.items
            .values()
            .filter(|status| matches!(status.phase, ItemPhase::Failed | ItemPhase::Conflict))
            .count()
    }

    pub fn active_count(&self) -> usize {
        self.items
            .values()
            .filter(|status| status.phase.is_active())
            .count()
    }

    pub fn bytes_done(&self) -> u64 {
        self.items.values().map(|status| status.bytes_done).sum()
    }

    pub fn bytes_total(&self) -> u64 {
        self.items.values().map(|status| status.bytes_total).sum()
    }

    pub fn fraction(&self) -> f32 {
        let total = self.bytes_total();
        if total == 0 {
            if self.items.is_empty() {
                0.0
            } else {
                self.done_count() as f32 / self.items.len() as f32
            }
        } else {
            (self.bytes_done() as f64 / total as f64).clamp(0.0, 1.0) as f32
        }
    }

    pub fn retryable(&self) -> usize {
        // Only a hard failure is a safe retry. Conflicts must not be retried,
        // and uncertain states need explicit read-only HEAD reconciliation,
        // which is deliberately a separate action.
        self.items
            .values()
            .filter(|status| status.phase == ItemPhase::Failed)
            .count()
    }

    /// Items whose completion or archive outcome is uncertain. They are shown
    /// as "Ready to reconcile", never as failed, and the only offered action is
    /// HEAD-only reconciliation.
    pub fn reconcileable(&self) -> usize {
        self.items
            .values()
            .filter(|status| {
                matches!(
                    status.phase,
                    ItemPhase::RetryPending | ItemPhase::ArchivePending
                )
            })
            .count()
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &ItemStatus> {
        self.items
            .values()
            .filter(|status| status.phase == ItemPhase::Conflict)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowseState {
    pub loading: bool,
    pub objects: Vec<RemoteObject>,
    pub truncated: bool,
    pub next_continuation_token: Option<String>,
    pub error: Option<String>,
    pub loaded_once: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsFieldError {
    Region(String),
    Bucket(String),
    Prefix(String),
    Extensions(String),
    Concurrency(String),
    PartSize(String),
    AccessKeyId(String),
}

impl SettingsFieldError {
    pub fn field(&self) -> &'static str {
        match self {
            Self::Region(_) => "region",
            Self::Bucket(_) => "bucket",
            Self::Prefix(_) => "prefix",
            Self::Extensions(_) => "extensions",
            Self::Concurrency(_) => "concurrency",
            Self::PartSize(_) => "part_size",
            Self::AccessKeyId(_) => "access_key_id",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Region(message)
            | Self::Bucket(message)
            | Self::Prefix(message)
            | Self::Extensions(message)
            | Self::Concurrency(message)
            | Self::PartSize(message)
            | Self::AccessKeyId(message) => message,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusMessage {
    pub level: MessageLevel,
    pub text: String,
}

impl StatusMessage {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            level: MessageLevel::Info,
            text: text.into(),
        }
    }

    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            level: MessageLevel::Warning,
            text: text.into(),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            level: MessageLevel::Error,
            text: text.into(),
        }
    }
}

/// The raw strings a user typed into the settings form. Keeping them in one
/// struct keeps the validator signature short and makes tests readable.
#[derive(Clone, Debug, Default)]
pub struct SettingsFormInput {
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub access_key_id: String,
    pub extensions: String,
    pub concurrency: String,
    pub part_size_mib: String,
    pub transfer_acceleration: bool,
    pub auto_archive: bool,
    pub exclusive_prefix: String,
    pub exclusive_prefix_enforced: bool,
}

impl SettingsFormInput {
    pub fn from_model(settings: &AppSettings) -> Self {
        Self {
            region: settings.region.clone(),
            bucket: settings.bucket.clone(),
            prefix: settings.prefix.clone(),
            access_key_id: settings.access_key_id.clone(),
            extensions: settings.extensions_text(),
            concurrency: settings.concurrency.to_string(),
            part_size_mib: settings.part_size_mib_text(),
            transfer_acceleration: settings.transfer_acceleration,
            auto_archive: settings.auto_archive_after_verify,
            exclusive_prefix: settings.exclusive_prefix.clone(),
            exclusive_prefix_enforced: settings.exclusive_prefix_enforced,
        }
    }
}

/// Parse and validate the settings form against the current settings, which
/// supply fallbacks for fields that fail to parse. This is pure and safe to run
/// on the GUI thread.
pub fn build_settings_form(
    current: &AppSettings,
    input: &SettingsFormInput,
) -> Result<AppSettings, Vec<SettingsFieldError>> {
    build_settings_fields(
        current,
        &input.region,
        &input.bucket,
        &input.prefix,
        &input.access_key_id,
        &input.extensions,
        &input.concurrency,
        &input.part_size_mib,
        input.transfer_acceleration,
        input.auto_archive,
        &input.exclusive_prefix,
        input.exclusive_prefix_enforced,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_settings_fields(
    current: &AppSettings,
    region: &str,
    bucket: &str,
    prefix: &str,
    access_key_id: &str,
    extensions: &str,
    concurrency: &str,
    part_size_mib: &str,
    transfer_acceleration: bool,
    auto_archive: bool,
    exclusive_prefix: &str,
    exclusive_prefix_enforced: bool,
) -> Result<AppSettings, Vec<SettingsFieldError>> {
    let mut errors = Vec::new();
    let extensions = match parse_extensions(extensions) {
        Ok(value) => Some(value),
        Err(message) => {
            errors.push(SettingsFieldError::Extensions(message));
            None
        }
    };
    let concurrency = match parse_concurrency(concurrency) {
        Ok(value) => Some(value),
        Err(message) => {
            errors.push(SettingsFieldError::Concurrency(message));
            None
        }
    };
    let part_size = match parse_part_size_mib(part_size_mib) {
        Ok(value) => Some(value),
        Err(message) => {
            errors.push(SettingsFieldError::PartSize(message));
            None
        }
    };

    let candidate = AppSettings {
        region: region.trim().to_ascii_lowercase(),
        bucket: bucket.trim().to_ascii_lowercase(),
        prefix: prefix.trim().to_owned(),
        access_key_id: access_key_id.trim().to_owned(),
        extensions: extensions.unwrap_or_else(|| current.extensions.clone()),
        concurrency: concurrency.unwrap_or(current.concurrency),
        part_size_bytes: part_size.unwrap_or(current.part_size_bytes),
        transfer_acceleration,
        auto_archive_after_verify: auto_archive,
        exclusive_prefix: exclusive_prefix.trim().to_owned(),
        exclusive_prefix_enforced,
        credential_configured: current.credential_configured,
    }
    .normalized();

    if let Err(issues) = candidate.validate() {
        for issue in issues {
            let message = issue.message;
            errors.push(match issue.field {
                "region" => SettingsFieldError::Region(message),
                "bucket" => SettingsFieldError::Bucket(message),
                "prefix" => SettingsFieldError::Prefix(message),
                "extensions" => SettingsFieldError::Extensions(message),
                "concurrency" => SettingsFieldError::Concurrency(message),
                "part_size" => SettingsFieldError::PartSize(message),
                "access_key_id" => SettingsFieldError::AccessKeyId(message),
                _ => SettingsFieldError::Region(message),
            });
        }
    }

    if errors.is_empty() {
        Ok(candidate)
    } else {
        Err(errors)
    }
}

pub struct AppModel {
    pub screen: Screen,
    pub settings: AppSettings,
    pub settings_dirty: bool,
    pub library: LibraryState,
    pub batch: BatchState,
    pub browse: BrowseState,
    pub status: Option<StatusMessage>,
    /// True when a secret is known to the Keychain (or the in-memory test
    /// store). The secret value itself is never held by the model.
    pub secret_saved: bool,
    /// The access key ID the currently saved secret is bound to. `None` means
    /// unknown or unbound; uploads fail closed until a matching binding is
    /// recorded, so an old secret can never be sent with a new key ID.
    pub secret_binding: Option<String>,
    pub secret_backend: String,
    settings_store: Box<dyn SettingsStore>,
    credentials: std::sync::Arc<dyn CredentialStore>,
    scope_revision: u64,
    view_generation: Option<u64>,
    scope_unsaved: bool,
    pub(crate) archive_affirmed: bool,
    credential_revision: u64,
    credential_write_pending: bool,
}

pub(crate) struct CredentialRequest {
    pub access_key_id: String,
    scope_revision: u64,
    credential_revision: u64,
}

impl AppModel {
    pub fn new(
        settings_store: Box<dyn SettingsStore>,
        credentials: std::sync::Arc<dyn CredentialStore>,
    ) -> Self {
        let mut model = Self {
            screen: Screen::Setup,
            settings: AppSettings::default(),
            settings_dirty: false,
            library: LibraryState::default(),
            batch: BatchState::default(),
            browse: BrowseState::default(),
            status: None,
            secret_saved: false,
            secret_binding: None,
            secret_backend: credentials.backend_name().to_owned(),
            settings_store,
            credentials,
            scope_revision: 0,
            view_generation: None,
            scope_unsaved: false,
            archive_affirmed: false,
            credential_revision: 0,
            credential_write_pending: false,
        };
        model.load_settings();
        model.secret_saved = model.settings.credential_configured;
        model.archive_affirmed = model.settings.exclusive_prefix_enforced;
        model
    }

    /// Copy the bridge's advertised capabilities into the model. The view calls
    /// this once at startup; a future reconnect event can call it again.
    pub fn sync_bridge_info(&mut self, capabilities: BridgeCapabilities, backend_label: &str) {
        self.batch.capabilities = capabilities;
        self.batch.backend_label = backend_label.to_owned();
    }

    /// Apply a bridge event without involving GPUI. This is the state receipt
    /// boundary: nothing becomes Verified, Archived or successfully uploaded
    /// unless the bridge sent the corresponding event.
    pub fn apply_bridge_event(&mut self, event: BridgeEvent) {
        match event {
            BridgeEvent::Scoped {
                scope,
                generation,
                event,
            } => {
                let mut expected = self.current_scope();
                expected.batch_id.clone_from(&scope.batch_id);
                if self.scope_unsaved || scope != expected {
                    return;
                }
                match event.as_ref() {
                    BridgeEvent::BatchAccepted(receipt) if receipt.batch_id == scope.batch_id => {}
                    BridgeEvent::HistoryLoaded(_) if scope.batch_id.is_empty() => {}
                    _ => {
                        if self.view_generation == Some(generation)
                            && self.current_scope().batch_id == scope.batch_id
                        {
                            self.apply_current_event(*event);
                        }
                        return;
                    }
                }
                if self
                    .view_generation
                    .is_some_and(|current| generation <= current)
                {
                    return;
                }
                self.clear_transfer_view();
                self.view_generation = Some(generation);
                self.batch.connection = ConnectionMode::Connected;
                self.apply_current_event(*event);
            }
            BridgeEvent::BatchAccepted(_)
            | BridgeEvent::HistoryLoaded(_)
            | BridgeEvent::ItemStatus(_)
            | BridgeEvent::BatchStarted { .. }
            | BridgeEvent::BatchFinished { .. } => {}
            event => self.apply_current_event(event),
        }
    }

    pub(crate) fn apply_current_event(&mut self, event: BridgeEvent) {
        match event {
            BridgeEvent::Scoped { .. } => {}
            BridgeEvent::HistoryLoaded(items) => {
                self.batch.items = items
                    .into_iter()
                    .map(|status| (status.id.clone(), status))
                    .collect();
                self.status = Some(StatusMessage::info(format!(
                    "Loaded {} uncertain durable record(s). No cloud request was made; use Reconcile for a read-only HEAD check.", self.batch.items.len()
                )));
            }
            BridgeEvent::ConnectionChanged { mode, detail } => {
                self.batch.connection = mode;
                self.batch.paused = mode == ConnectionMode::Paused;
                self.status = Some(StatusMessage::info(detail));
            }
            BridgeEvent::BatchStarted { total } => {
                self.batch.live_total = total;
                self.batch.paused = false;
            }
            BridgeEvent::BatchAccepted(receipt) => {
                self.status = Some(StatusMessage::info(receipt.summary()));
                self.batch.receipt = Some(receipt);
            }
            BridgeEvent::ItemStatus(status) => {
                let is_conflict = status.phase == ItemPhase::Conflict;
                let message = status.message.clone();
                self.batch.items.insert(status.id.clone(), status);
                if is_conflict && !message.is_empty() {
                    self.status = Some(StatusMessage::warning(message));
                }
            }
            BridgeEvent::BatchFinished {
                succeeded,
                failed,
                skipped,
                uncertain,
            } => {
                self.batch.paused = false;
                self.status = Some(if failed == 0 && uncertain == 0 {
                    StatusMessage::info(format!(
                        "Batch finished: {succeeded} succeeded, {skipped} skipped."
                    ))
                } else {
                    StatusMessage::warning(format!(
                        "Batch finished: {succeeded} succeeded, {failed} failed, {skipped} skipped, {uncertain} still pending or uncertain."
                    ))
                });
            }
            BridgeEvent::ListingStarted => {
                self.browse.loading = true;
                self.browse.error = None;
            }
            BridgeEvent::ListingLoaded {
                objects,
                truncated,
                next_continuation_token,
                append,
            } => {
                self.browse.loading = false;
                self.browse.loaded_once = true;
                self.browse.truncated = truncated;
                if append {
                    self.browse.objects.extend(objects);
                } else {
                    self.browse.objects = objects;
                }
                self.browse.next_continuation_token = next_continuation_token;
                self.browse.error = None;
            }
            BridgeEvent::Message { level, text } => {
                if level == MessageLevel::Error && self.browse.loading {
                    self.browse.loading = false;
                    self.browse.error = Some(text.clone());
                }
                self.status = Some(StatusMessage { level, text });
            }
        }
    }

    fn load_settings(&mut self) {
        match self.settings_store.load() {
            Ok(Some(settings)) => self.settings = settings,
            Ok(None) => {}
            Err(error) => {
                self.status = Some(StatusMessage::error(format!(
                    "Could not load saved settings: {error}. Defaults are shown."
                )));
            }
        }
    }

    /// Record the result of an out-of-band credential existence check and
    /// persist the non-secret bookkeeping flag. The flag does not prove the
    /// Keychain item still exists; it only records the last known state.
    pub fn set_secret_present(&mut self, present: bool) {
        self.secret_saved = present;
        if !present {
            // Forgetting the secret also forgets which key ID it belonged to;
            // readiness must fail closed until a new binding is validated.
            self.secret_binding = None;
        }
        if self.settings.credential_configured != present {
            self.settings.credential_configured = present;
            self.persist_nonsecret();
        }
    }

    /// Record that the secret loaded from the store is bound to
    /// `access_key_id`. Callers must only use this after the store confirmed
    /// the binding; an unknown or mismatched binding must not call it.
    pub fn set_secret_bound(&mut self, access_key_id: impl Into<String>) {
        self.secret_binding = Some(access_key_id.into());
    }

    /// True when a saved secret is bound to the configured access key ID.
    /// Used as the single readiness gate for any command that sends the
    /// secret to a storage target.
    pub fn secret_binding_is_current(&self) -> bool {
        self.secret_saved
            && self
                .secret_binding
                .as_deref()
                .is_some_and(|bound| bound == self.settings.access_key_id)
    }

    fn persist_nonsecret(&mut self) {
        if let Err(error) = self.settings_store.save(&self.settings) {
            self.status = Some(StatusMessage::warning(format!(
                "The credential state changed in memory but settings could not be written: {error}."
            )));
        }
    }

    /// Record a credential-store error without changing settings.
    pub fn report_credential_error(&mut self, error: &CredentialError) {
        self.set_secret_present(false);
        self.status = Some(StatusMessage::error(format!(
            "Could not read the credential store: {error}."
        )));
    }

    pub fn select_screen(&mut self, screen: Screen) {
        self.screen = screen;
    }

    /// The settings-derived scope that a mutation from the current selection
    /// must quote. The bridge re-validates it at dispatch.
    pub fn current_scope(&self) -> crate::bridge::ScopeToken {
        let mut scope = crate::bridge::ScopeToken::from_settings(
            &self.settings,
            self.batch
                .receipt
                .as_ref()
                .map(|receipt| receipt.batch_id.clone())
                .unwrap_or_default(),
        );
        scope.revision = self.scope_revision;
        scope
    }

    pub(crate) fn revoke_transfer_view(&mut self, bridge: &dyn crate::TransferBridge) {
        self.scope_revision = bridge.revoke_scope();
        self.credential_revision += 1;
        self.clear_transfer_view();
    }

    pub(crate) fn scope_form_edited(&mut self, bridge: &dyn crate::TransferBridge) {
        self.revoke_transfer_view(bridge);
        self.scope_unsaved = true;
        self.settings_dirty = true;
        self.settings.exclusive_prefix_enforced = false;
        self.settings.auto_archive_after_verify = false;
        self.archive_affirmed = false;
        self.status = Some(StatusMessage::warning(
            "Scope changed. Save settings before connecting or uploading. Archive requires a fresh assertion; requests already handed to storage may finish.",
        ));
    }

    pub fn set_folder(&mut self, folder: PathBuf) {
        self.library.folder = Some(folder);
        self.library.scan_phase = Some(ScanPhase::Idle);
        // A different folder means a different local identity: clear the
        // previous batch receipt and statuses so no old verified/archived
        // selection can be reused against the new folder.
        self.reset_batch();
    }

    /// Apply edited non-secret settings that were already validated by
    /// [`build_settings_form`]. This performs only a local file write; callers
    /// must keep credential-store work off the GUI thread.
    pub fn apply_nonsecret_settings(
        &mut self,
        mut candidate: AppSettings,
        bridge: &dyn crate::TransferBridge,
    ) -> Result<(), crate::settings::SettingsStoreError> {
        let access_key_changed = candidate.access_key_id != self.settings.access_key_id;
        if scope_identity_changed(&self.settings, &candidate)
            && self.settings.exclusive_prefix_enforced
        {
            candidate.exclusive_prefix_enforced = false;
            candidate.auto_archive_after_verify = false;
        }
        let scope_changed = mutating_scope_changed(&self.settings, &candidate);
        if scope_changed {
            self.revoke_transfer_view(bridge);
        }
        self.scope_unsaved = false;
        candidate.credential_configured = self.settings.credential_configured;
        if access_key_changed {
            candidate.credential_configured = false;
        }
        self.settings = candidate;
        self.archive_affirmed = self.settings.exclusive_prefix_enforced;
        self.settings_dirty = true;
        if access_key_changed {
            self.secret_saved = false;
            self.secret_binding = None;
            self.status = Some(StatusMessage::warning(
                "The access key ID changed. Save the matching secret before a cloud request.",
            ));
        }
        if scope_changed {
            self.status = Some(StatusMessage::warning(
                "The target, identity or archive authorization changed. The previous selection was cleared; requests already handed to storage may finish.",
            ));
        }
        match self.settings_store.save(&self.settings) {
            Ok(()) => {
                self.settings_dirty = false;
                Ok(())
            }
            Err(error) => {
                self.status = Some(StatusMessage::error(format!(
                    "Settings were applied in memory but could not be written: {error}."
                )));
                Err(error)
            }
        }
    }

    fn clear_transfer_view(&mut self) {
        self.batch.receipt = None;
        self.batch.items.clear();
        self.batch.live_total = 0;
        self.batch.paused = false;
        self.batch.connection = ConnectionMode::NotConnected;
        self.browse = BrowseState::default();
    }

    /// Apply edited form strings. `secret` is only written when non-empty.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn apply_settings_form(
        &mut self,
        region: &str,
        bucket: &str,
        prefix: &str,
        access_key_id: &str,
        extensions: &str,
        concurrency: &str,
        part_size_mib: &str,
        transfer_acceleration: bool,
        auto_archive: bool,
        exclusive_prefix: &str,
        exclusive_prefix_enforced: bool,
        secret: Option<&str>,
    ) -> Result<(), Vec<SettingsFieldError>> {
        let input = SettingsFormInput {
            region: region.to_owned(),
            bucket: bucket.to_owned(),
            prefix: prefix.to_owned(),
            access_key_id: access_key_id.to_owned(),
            extensions: extensions.to_owned(),
            concurrency: concurrency.to_owned(),
            part_size_mib: part_size_mib.to_owned(),
            transfer_acceleration,
            auto_archive,
            exclusive_prefix: exclusive_prefix.to_owned(),
            exclusive_prefix_enforced,
        };
        let candidate = build_settings_form(&self.settings, &input)?;
        let access_key_changed = candidate.access_key_id != self.settings.access_key_id;
        let scope_changed = mutating_scope_changed(&self.settings, &candidate);
        self.settings = candidate;
        self.settings_dirty = true;
        let mut saved_secret_now = false;

        if let Some(secret) = secret {
            let trimmed = secret.trim();
            if !trimmed.is_empty() {
                let secret = SecretString::new(trimmed);
                match self.credentials.save(&self.settings.access_key_id, &secret) {
                    Ok(()) => {
                        self.secret_saved = true;
                        self.secret_binding = Some(self.settings.access_key_id.clone());
                        self.settings.credential_configured = true;
                        saved_secret_now = true;
                        self.status = Some(StatusMessage::info(format!(
                            "Secret saved in {} and bound to the current access key ID. The app never writes it to settings or logs.",
                            self.secret_backend
                        )));
                    }
                    Err(error) => {
                        // Binding is part of saving: if it fails, the secret
                        // must not remain usable with an unknown identity.
                        self.secret_saved = false;
                        self.secret_binding = None;
                        self.settings.credential_configured = false;
                        self.status = Some(StatusMessage::error(format!(
                            "Could not save and bind the secret in {}: {error}. Save it again; the previous secret, if any, is not used.",
                            self.secret_backend
                        )));
                    }
                }
            }
        }

        if access_key_changed && !saved_secret_now {
            self.secret_saved = false;
            self.secret_binding = None;
            self.settings.credential_configured = false;
            self.status = Some(StatusMessage::warning(
                "The access key ID changed. Save the matching secret before a cloud request.",
            ));
        }

        // Any settings edit that changes the target or the exclusive-prefix
        // authorization invalidates the acceptance receipt so a queued
        // Archive/Retry command can no longer quote it; the bridge would also
        // refuse it. Other edits keep the current selection.
        if scope_changed {
            self.credential_revision += 1;
            self.clear_transfer_view();
        }

        match self.settings_store.save(&self.settings) {
            Ok(()) => {
                self.settings_dirty = false;
                Ok(())
            }
            Err(error) => {
                self.status = Some(StatusMessage::error(format!(
                    "Settings were applied in memory but could not be written: {error}."
                )));
                Ok(())
            }
        }
    }

    pub fn clear_secret(&mut self) {
        match self.credentials.delete(&self.settings.access_key_id) {
            Ok(existed) => {
                self.secret_saved = false;
                self.secret_binding = None;
                self.settings.credential_configured = false;
                self.persist_nonsecret();
                self.status = Some(StatusMessage::info(if existed {
                    format!("Secret removed from {}.", self.secret_backend)
                } else {
                    "No saved secret was found.".to_owned()
                }));
            }
            Err(error) => {
                self.status = Some(StatusMessage::error(format!(
                    "Could not remove the saved secret: {error}."
                )));
            }
        }
    }

    /// Validated cloud settings including a saved secret that is bound to the
    /// current access key ID. An unbound or mismatched binding fails closed so
    /// a stale secret can never be sent with the wrong identity.
    pub fn ready_for_remote(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        if let Err(issues) = self.settings.validate_for_remote() {
            problems.extend(issues.into_iter().map(|issue| issue.message));
        }
        if !self.secret_saved {
            problems.push("No secret access key is saved in the macOS Keychain.".to_owned());
        } else if !self.secret_binding_is_current() {
            problems.push(
                "The saved secret belongs to a different access key ID or was saved before binding was enforced. Save the secret again for the current access key ID.".to_owned(),
            );
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    /// Cloneable handle to the credential store. The UI uses it to keep
    /// Keychain work off the GPUI foreground thread.
    pub fn credential_handle(&self) -> std::sync::Arc<dyn CredentialStore> {
        self.credentials.clone()
    }

    /// Load the saved secret for a command hand-off. The value is wrapped in a
    /// redacting, zeroizing container and never stored on the model. A secret
    /// whose stored binding does not match the configured access key ID is
    /// refused before it can reach a storage adapter.
    pub fn load_credentials(
        &self,
    ) -> Result<crate::credentials::AccessCredentials, CredentialError> {
        Self::load_bound_credentials(self.credentials.as_ref(), &self.settings.access_key_id)
    }

    /// Load credentials for a specific access key ID without holding `&self`
    /// across a background boundary. This keeps Keychain work off the GUI
    /// thread while still validating the stored binding before the secret can
    /// be used.
    pub fn load_bound_credentials(
        store: &dyn CredentialStore,
        access_key_id: &str,
    ) -> Result<crate::credentials::AccessCredentials, CredentialError> {
        let secret = store
            .load(access_key_id)?
            .filter(|secret| !secret.is_empty())
            .ok_or(CredentialError::Missing)?;
        Ok(AccessCredentials::new(access_key_id.to_owned(), secret))
    }

    pub(crate) fn credential_request(&self) -> Result<CredentialRequest, &'static str> {
        if self.scope_unsaved {
            return Err("Save the edited scope settings first.");
        }
        if self.credential_write_pending {
            return Err("Wait for the credential store operation to finish.");
        }
        if self.settings.access_key_id.is_empty() {
            return Err("Enter and save an access key ID first.");
        }
        Ok(CredentialRequest {
            access_key_id: self.settings.access_key_id.clone(),
            scope_revision: self.scope_revision,
            credential_revision: self.credential_revision,
        })
    }

    pub(crate) fn credential_request_current(&self, request: &CredentialRequest) -> bool {
        !self.scope_unsaved
            && request.scope_revision == self.scope_revision
            && request.credential_revision == self.credential_revision
            && request.access_key_id == self.settings.access_key_id
    }

    pub(crate) fn begin_credential_write(
        &mut self,
        bridge: &dyn crate::TransferBridge,
    ) -> Result<CredentialRequest, &'static str> {
        self.credential_request()?;
        self.revoke_transfer_view(bridge);
        let request = self.credential_request()?;
        self.credential_write_pending = true;
        self.set_secret_present(false);
        Ok(request)
    }

    pub(crate) fn finish_credential_write(&mut self, request: &CredentialRequest) -> bool {
        self.credential_write_pending = false;
        self.credential_request_current(request)
    }

    pub(crate) fn accept_credentials(
        &mut self,
        request: &CredentialRequest,
        result: Result<AccessCredentials, CredentialError>,
    ) -> Option<AccessCredentials> {
        if !self.credential_request_current(request) {
            return None;
        }
        match result {
            Ok(credentials) if credentials.access_key_id == request.access_key_id => {
                self.set_secret_present(true);
                self.set_secret_bound(&request.access_key_id);
                Some(credentials)
            }
            Ok(_) => None,
            Err(error) => {
                self.report_credential_error(&error);
                None
            }
        }
    }

    pub(crate) fn connect_history(
        &mut self,
        bridge: &dyn crate::TransferBridge,
        credentials: AccessCredentials,
    ) -> Result<(), crate::BridgeError> {
        self.ready_for_remote()
            .map_err(|problems| crate::BridgeError::InvalidInput(problems.join(" ")))?;
        let mut scope = self.current_scope();
        scope.batch_id.clear();
        bridge.send(crate::BridgeCommand::Connect {
            settings: self.settings.clone(),
            credentials,
            scope: scope.clone(),
        })?;
        bridge.send(crate::BridgeCommand::LoadDurable { scope })
    }

    pub(crate) fn reconcile_visible(
        &self,
        bridge: &dyn crate::TransferBridge,
    ) -> Result<(), crate::BridgeError> {
        for status in self.batch.items.values().filter(|status| {
            matches!(
                status.phase,
                ItemPhase::RetryPending | ItemPhase::ArchivePending
            )
        }) {
            bridge.send(crate::BridgeCommand::Reconcile {
                item: status.id.clone(),
                scope: self.current_scope(),
            })?;
        }
        Ok(())
    }

    /// Build an upload batch only if the bridge is connected, settings are
    /// complete, the source scan has files and the per-file part counts are
    /// representable with the configured part size.
    pub fn prepare_upload_request(
        &self,
        credentials: AccessCredentials,
        manual_archive: bool,
    ) -> Result<BatchRequest, Vec<String>> {
        let mut problems = Vec::new();
        if !self.batch.capabilities.remote_transfer {
            problems.push(
                "The transfer backend is not connected in this build. No upload request was created."
                    .to_owned(),
            );
        }
        if let Err(mut issues) = self.ready_for_remote() {
            problems.append(&mut issues);
        }
        if self.library.scan_phase() != ScanPhase::Done {
            problems.push("Scan the folder and wait for the scan to finish first.".to_owned());
        } else if self.library.files().is_empty() {
            problems.push("Scan a folder with at least one matching file first.".to_owned());
        }
        if let Some(problem) = self.upload_part_problem() {
            problems.push(problem);
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(BatchRequest {
            settings: self.settings.clone(),
            scope: crate::bridge::ScopeToken {
                batch_id: String::new(),
                ..self.current_scope()
            },
            credentials,
            source_root: self.library.folder.clone(),
            files: self.library.files().to_vec(),
            manual_archive,
            auto_archive: self.settings.auto_archive_after_verify,
        })
    }

    pub fn prepare_list_ready(&self) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        if !self.batch.capabilities.remote_listing {
            problems.push(
                "Object listing is not connected in this build. No cloud request was made."
                    .to_owned(),
            );
        }
        if self.settings.bucket.is_empty() {
            problems.push("Enter a bucket before listing objects.".to_owned());
        }
        if !self.secret_saved {
            problems.push("No secret access key is saved in the macOS Keychain.".to_owned());
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }

    /// A file whose multipart plan needs more than OSS's 10,000 parts cannot be
    /// uploaded with the chosen part size. The UI reports this before a batch
    /// is handed to the bridge.
    pub fn upload_part_problem(&self) -> Option<String> {
        if self.settings.part_size_bytes == 0 {
            return Some("Part size must be greater than zero.".to_owned());
        }
        self.library.files().iter().find_map(|file| {
            let parts = file.size_bytes.div_ceil(self.settings.part_size_bytes);
            if parts > 10_000 {
                Some(format!(
                    "{} needs {parts} parts at the current part size; increase the part size to at most 10,000 parts.",
                    file.relative_path
                ))
            } else {
                None
            }
        })
    }

    /// Number of verified objects that the explicit manual archive action may
    /// copy. Auto-archive being off does not remove manual eligibility.
    pub fn manual_archive_count(&self) -> usize {
        self.archive_candidates().len()
    }

    pub fn can_archive_manually(&self) -> bool {
        self.batch.capabilities.remote_archive
            && self.batch.receipt.is_some()
            && self.settings.exclusive_prefix_enforced
            && !self.archive_candidates().is_empty()
    }

    /// Exactly the durable items that are verified and eligible for a
    /// same-key copy. This is the selection the one-click manual archive sends.
    pub fn archive_candidates(&self) -> Vec<ItemId> {
        let mut keys: Vec<ItemId> = self
            .batch
            .items
            .values()
            .filter(|status| status.phase == ItemPhase::Verified)
            .filter(|status| {
                self.library
                    .files()
                    .iter()
                    .find(|file| file.key == status.id.0)
                    .is_some_and(|file| {
                        matches!(self.archive_decision(file), ArchiveDecision::Eligible)
                    })
            })
            .map(|status| status.id.clone())
            .collect();
        keys.sort();
        keys
    }

    pub fn begin_scan(&self) -> Result<ScanRequest, Vec<String>> {
        let mut problems = Vec::new();
        let folder = match &self.library.folder {
            Some(folder) => folder.clone(),
            None => {
                problems.push("Choose a folder first.".to_owned());
                return Err(problems);
            }
        };
        if !folder.is_dir() {
            problems.push(format!(
                "The chosen folder is no longer available: {}.",
                folder.display()
            ));
        }
        if let Err(issues) = self.settings.validate() {
            problems.extend(issues.into_iter().map(|issue| issue.message));
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(ScanRequest {
            root: folder,
            prefix: self.settings.prefix.clone(),
            extensions: self.settings.extensions.clone(),
        })
    }

    /// Record a completed local scan and rebuild the estimate.
    pub fn finish_scan(&mut self, outcome: ScanOutcome) {
        self.library.progress = ScanProgress {
            files: outcome.files.len() as u64,
            bytes: outcome.total_bytes(),
        };
        self.library.error = None;
        self.library.scan_phase = Some(ScanPhase::Done);
        if let Some(folder) = &self.library.folder {
            self.library.folder = Some(folder.clone());
        }
        self.library.scan = Some(outcome);
    }

    pub fn fail_scan(&mut self, error: &ScanError) {
        self.library.scan_phase = Some(ScanPhase::Failed);
        self.library.error = Some(error.to_string());
    }

    pub fn begin_scan_ui(&mut self) {
        self.library.scan_phase = Some(ScanPhase::Running);
        self.library.scan = None;
        self.library.error = None;
        self.library.progress = ScanProgress::default();
        self.reset_batch();
    }

    pub fn reset_batch(&mut self) {
        self.clear_transfer_view();
    }

    pub fn update_scan_progress(&mut self, progress: ScanProgress) {
        self.library.progress = progress;
    }

    pub fn estimate(&self) -> CostEstimate {
        estimate_costs(
            self.library.files(),
            EstimateInputs {
                part_size_bytes: self.settings.part_size_bytes,
                verify_with_head: true,
                paid_retries: 0,
            },
        )
    }

    pub fn archive_decision(&self, file: &ScannedFile) -> ArchiveDecision {
        let status = self.batch.items.get(&ItemId::new(file.key.clone()));
        let verified = status
            .map(|status| {
                matches!(
                    status.phase,
                    ItemPhase::Verified | ItemPhase::ArchivePending
                )
            })
            .unwrap_or(false);
        crate::estimate::archive_decision(
            file.size_bytes,
            verified,
            true,
            self.settings.auto_archive_after_verify,
        )
    }

    pub fn incomplete_settings(&self) -> Vec<String> {
        let mut missing = Vec::new();
        if self.settings.bucket.is_empty() {
            missing.push("Bucket".to_owned());
        }
        if self.settings.access_key_id.is_empty() {
            missing.push("Access key ID".to_owned());
        }
        if !self.secret_saved {
            missing.push("Secret access key".to_owned());
        }
        if self.settings.transfer_acceleration {
            missing.push("Transfer acceleration is fixed off in this build".to_owned());
        }
        if self.library.folder.is_none() {
            missing.push("Source folder".to_owned());
        }
        missing
    }
}

/// True when two settings snapshots differ in a field that decides which
/// target a mutation may reach or whether an archive is authorized. Changing
/// any of these must invalidate a previously accepted batch selection.
pub fn mutating_scope_changed(previous: &AppSettings, current: &AppSettings) -> bool {
    scope_identity_changed(previous, current)
        || previous.exclusive_prefix_enforced != current.exclusive_prefix_enforced
}

fn scope_identity_changed(previous: &AppSettings, current: &AppSettings) -> bool {
    previous.bucket != current.bucket
        || previous.region != current.region
        || previous.prefix != current.prefix
        || previous.access_key_id != current.access_key_id
        || previous.exclusive_prefix.trim_end_matches('/')
            != current.exclusive_prefix.trim_end_matches('/')
}

/// Run one local scan for the UI worker thread. Callers apply the result on the
/// GPUI thread through [`finish_scan`]/[`fail_scan`].
pub fn run_scan(
    request: &ScanRequest,
    progress: impl FnMut(ScanProgress) + Send,
) -> Result<ScanOutcome, ScanError> {
    scan_folder(request, progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::memory::MemoryCredentialStore;
    use crate::settings::FileSettingsStore;

    struct TestHarness {
        _directory: tempfile::TempDir,
        settings_path: PathBuf,
        model: AppModel,
    }

    fn harness() -> TestHarness {
        let directory = tempfile::tempdir().unwrap();
        let settings_path = directory.path().join("settings.json");
        let settings = FileSettingsStore::new(settings_path.clone());
        let model = AppModel::new(
            Box::new(settings),
            std::sync::Arc::new(MemoryCredentialStore::new()),
        );
        TestHarness {
            _directory: directory,
            settings_path,
            model,
        }
    }

    fn scanned_file(key: &str, size: u64) -> ScannedFile {
        ScannedFile {
            id: 1,
            absolute_path: PathBuf::from("/tmp/x"),
            relative_path: key.to_owned(),
            key: key.to_owned(),
            size_bytes: size,
        }
    }

    #[test]
    fn settings_form_persists_nonsecret_fields_and_keeps_secret_out_of_file() {
        let mut harness = harness();
        harness
            .model
            .apply_settings_form(
                "cn-hangzhou",
                "photos",
                "raw",
                "LTAI-test",
                "jpg, raw",
                "3",
                "8",
                false,
                true,
                "raw",
                true,
                Some("top-secret-value"),
            )
            .unwrap();
        assert!(harness.model.secret_saved);
        assert!(!harness.model.settings_dirty);
        assert_eq!(harness.model.settings.prefix, "raw/");

        let path = &harness.settings_path;
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(raw.contains("LTAI-test"));
        assert!(!raw.contains("top-secret-value"));
        assert!(!raw.contains("secret_access_key"));
    }

    #[test]
    fn invalid_form_reports_all_errors_and_does_not_apply() {
        let mut harness = harness();
        let errors = harness
            .model
            .apply_settings_form(
                "BAD REGION",
                "",
                "",
                "",
                "",
                "0",
                "oops",
                false,
                false,
                "",
                false,
                None,
            )
            .unwrap_err();
        let fields: Vec<&str> = errors.iter().map(SettingsFieldError::field).collect();
        assert!(fields.contains(&"region"));
        assert!(fields.contains(&"extensions"));
        assert!(fields.contains(&"concurrency"));
        assert!(fields.contains(&"part_size"));
        assert_eq!(harness.model.settings.region, "cn-hangzhou");
    }

    #[test]
    fn ready_for_remote_needs_bucket_key_and_secret() {
        let mut harness = harness();
        assert!(harness.model.ready_for_remote().is_err());
        harness
            .model
            .apply_settings_form(
                "cn-hangzhou",
                "photos",
                "",
                "LTAI-test",
                "jpg",
                "4",
                "8",
                false,
                false,
                "",
                false,
                None,
            )
            .unwrap();
        let problems = harness.model.ready_for_remote().unwrap_err();
        assert!(problems.iter().any(|problem| problem.contains("secret")));
        harness
            .model
            .apply_settings_form(
                "cn-hangzhou",
                "photos",
                "",
                "LTAI-test",
                "jpg",
                "4",
                "8",
                false,
                false,
                "",
                false,
                Some("secret"),
            )
            .unwrap();
        assert!(harness.model.ready_for_remote().is_ok());
    }

    #[test]
    fn scan_requires_folder_and_valid_settings() {
        let harness = harness();
        let errors = harness.model.begin_scan().unwrap_err();
        assert!(errors.iter().any(|error| error.contains("folder")));
    }

    #[test]
    fn finish_scan_rebuilds_estimate_and_archive_decisions() {
        let mut harness = harness();
        harness.model.begin_scan_ui();
        let outcome = ScanOutcome {
            files: vec![
                scanned_file("raw/one.jpg", 1024),
                scanned_file("raw/two.jpg", 2048),
            ],
            skipped_nonmatching: 2,
            skipped_non_file: 0,
            read_errors: 0,
        };
        harness.model.finish_scan(outcome);
        assert_eq!(harness.model.library.scan_phase(), ScanPhase::Done);
        let estimate = harness.model.estimate();
        assert_eq!(estimate.object_count, 2);
        assert_eq!(estimate.total_bytes, 3072);
        assert_eq!(estimate.verification_heads, 2);

        let file = harness.model.library.files()[0].clone();
        assert_eq!(
            harness.model.archive_decision(&file),
            ArchiveDecision::NotVerified
        );
    }

    #[test]
    fn clear_secret_reports_state_change() {
        let mut harness = harness();
        harness
            .model
            .apply_settings_form(
                "cn-hangzhou",
                "photos",
                "",
                "LTAI-test",
                "jpg",
                "4",
                "8",
                false,
                false,
                "",
                false,
                Some("secret"),
            )
            .unwrap();
        assert!(harness.model.secret_saved);
        harness.model.clear_secret();
        assert!(!harness.model.secret_saved);
    }

    #[test]
    fn incomplete_setup_lists_human_fields() {
        let harness = harness();
        let missing = harness.model.incomplete_settings();
        assert!(missing.contains(&"Bucket".to_owned()));
        assert!(missing.contains(&"Source folder".to_owned()));
    }

    #[test]
    fn state_receipt_and_item_events_gate_archive_manually() {
        use crate::bridge::{
            BatchReceipt, BridgeCapabilities, BridgeEvent, ConnectionMode, ItemId, ItemPhase,
            ItemStatus,
        };

        let mut harness = harness();
        let all_capabilities = BridgeCapabilities {
            remote_transfer: true,
            remote_listing: true,
            remote_archive: true,
            verification: true,
        };
        harness
            .model
            .sync_bridge_info(all_capabilities, "Test bridge");
        harness
            .model
            .apply_bridge_event(BridgeEvent::ConnectionChanged {
                mode: ConnectionMode::Connected,
                detail: "Test bridge connected.".to_owned(),
            });
        harness
            .model
            .apply_settings_form(
                "cn-hangzhou",
                "photos",
                "raw",
                "LTAI-test",
                "jpg",
                "4",
                "8",
                false,
                false,
                "raw",
                true,
                Some("secret"),
            )
            .unwrap();
        let outcome = ScanOutcome {
            files: vec![scanned_file("raw/one.jpg", 1024)],
            skipped_nonmatching: 0,
            skipped_non_file: 0,
            read_errors: 0,
        };
        harness.model.finish_scan(outcome);
        let credentials = harness.model.load_credentials().unwrap();
        let request = harness
            .model
            .prepare_upload_request(credentials, false)
            .unwrap();
        assert_eq!(request.files.len(), 1);
        assert!(!request.manual_archive);
        assert!(!request.auto_archive);

        let receipt = BatchReceipt {
            batch_id: "test-batch".to_owned(),
            accepted_items: 1,
            rejected: Vec::new(),
        };
        harness
            .model
            .apply_current_event(BridgeEvent::BatchAccepted(receipt.clone()));
        assert_eq!(harness.model.batch.receipt, Some(receipt));
        assert!(harness
            .model
            .status
            .as_ref()
            .unwrap()
            .text
            .contains("accepted"));

        let id = ItemId::new("raw/one.jpg");
        harness
            .model
            .apply_current_event(BridgeEvent::ItemStatus(ItemStatus {
                id: id.clone(),
                phase: ItemPhase::Uploading,
                bytes_done: 0,
                bytes_total: 1024,
                attempts: 0,
                message: String::new(),
                archive: None,
            }));
        assert_eq!(harness.model.manual_archive_count(), 0);

        harness
            .model
            .apply_current_event(BridgeEvent::ItemStatus(ItemStatus {
                id: id.clone(),
                phase: ItemPhase::Verified,
                bytes_done: 1024,
                bytes_total: 1024,
                attempts: 0,
                message: String::new(),
                archive: None,
            }));
        assert_eq!(harness.model.manual_archive_count(), 1);
        assert!(harness.model.can_archive_manually());

        harness
            .model
            .apply_current_event(BridgeEvent::ItemStatus(ItemStatus {
                id: id.clone(),
                phase: ItemPhase::Archived,
                bytes_done: 1024,
                bytes_total: 1024,
                attempts: 0,
                message: String::new(),
                archive: None,
            }));
        assert_eq!(harness.model.manual_archive_count(), 0);
        assert!(!harness.model.can_archive_manually());
    }

    #[test]
    fn conflicts_are_reported_and_not_archive_eligible() {
        use crate::bridge::{BridgeEvent, ItemId, ItemPhase, ItemStatus, MessageLevel};

        let mut harness = harness();
        harness.model.sync_bridge_info(
            crate::bridge::BridgeCapabilities {
                remote_transfer: true,
                remote_listing: true,
                remote_archive: true,
                verification: true,
            },
            "Test bridge",
        );
        let outcome = ScanOutcome {
            files: vec![scanned_file("raw/conflict.jpg", 1024)],
            skipped_nonmatching: 0,
            skipped_non_file: 0,
            read_errors: 0,
        };
        harness.model.finish_scan(outcome);
        harness
            .model
            .apply_current_event(BridgeEvent::ItemStatus(ItemStatus {
                id: ItemId::new("raw/conflict.jpg"),
                phase: ItemPhase::Conflict,
                bytes_done: 0,
                bytes_total: 1024,
                attempts: 1,
                message: "An object with this key already exists; nothing was overwritten."
                    .to_owned(),
                archive: None,
            }));
        assert_eq!(harness.model.batch.failed_count(), 1);
        assert!(harness
            .model
            .status
            .as_ref()
            .unwrap()
            .text
            .contains("exists"));
        assert_eq!(
            harness.model.status.as_ref().unwrap().level,
            MessageLevel::Warning
        );
    }

    #[test]
    fn upload_and_list_requests_are_blocked_without_a_bridge() {
        let harness = harness();
        assert!(harness
            .model
            .prepare_upload_request(
                crate::credentials::AccessCredentials::new(
                    "LTAI-test",
                    crate::credentials::SecretString::new("secret")
                ),
                false
            )
            .unwrap_err()
            .iter()
            .any(|problem| problem.contains("not connected")));
        assert!(harness
            .model
            .prepare_list_ready()
            .unwrap_err()
            .iter()
            .any(|problem| problem.contains("not connected")));
    }

    #[test]
    fn escalation_credential_load_does_not_survive_key_change_away_and_back() {
        let mut harness = harness();
        let bridge = crate::bridge::testing::RecordingBridge::new();
        let model = &mut harness.model;
        let mut settings = model.settings.clone();
        settings.access_key_id = "LTAI-first".into();
        model
            .apply_nonsecret_settings(settings.clone(), &bridge)
            .unwrap();
        let request = model.credential_request().unwrap();
        let store = model.credential_handle();
        store
            .save(&request.access_key_id, &SecretString::new("old-fake"))
            .unwrap();
        let (captured, entered) = std::sync::mpsc::channel();
        let (release, delayed) = std::sync::mpsc::channel();
        let worker_store = store.clone();
        let id = request.access_key_id.clone();
        let worker = std::thread::spawn(move || {
            let result = AppModel::load_bound_credentials(worker_store.as_ref(), &id);
            captured.send(()).unwrap();
            delayed
                .recv_timeout(std::time::Duration::from_secs(4))
                .unwrap();
            result
        });
        entered
            .recv_timeout(std::time::Duration::from_secs(4))
            .unwrap();
        let mut other = settings.clone();
        other.access_key_id = "LTAI-other".into();
        model.apply_nonsecret_settings(other, &bridge).unwrap();
        model.apply_nonsecret_settings(settings, &bridge).unwrap();
        store
            .save(&request.access_key_id, &SecretString::new("fresh-fake"))
            .unwrap();
        let current = model.credential_request().unwrap();
        let fresh = AppModel::load_bound_credentials(store.as_ref(), &current.access_key_id);
        assert_eq!(
            model
                .accept_credentials(&current, fresh)
                .unwrap()
                .secret_access_key
                .expose_secret(),
            "fresh-fake"
        );
        release.send(()).unwrap();
        assert!(model
            .accept_credentials(&request, worker.join().unwrap())
            .is_none());
        assert!(model
            .accept_credentials(&request, Err(CredentialError::Missing))
            .is_none());
        assert!(
            model.secret_binding_is_current(),
            "a stale error must not clear the fresh state"
        );
    }

    #[test]
    fn changing_access_key_invalidates_the_saved_secret() {
        let mut harness = harness();
        harness
            .model
            .apply_settings_form(
                "cn-hangzhou",
                "photos",
                "",
                "LTAI-old",
                "jpg",
                "4",
                "8",
                false,
                false,
                "",
                false,
                Some("secret"),
            )
            .unwrap();
        assert!(harness.model.secret_saved);
        harness
            .model
            .apply_settings_form(
                "cn-hangzhou",
                "photos",
                "",
                "LTAI-new",
                "jpg",
                "4",
                "8",
                false,
                false,
                "",
                false,
                None,
            )
            .unwrap();
        assert!(!harness.model.secret_saved);
        assert!(harness
            .model
            .status
            .as_ref()
            .unwrap()
            .text
            .contains("changed"));
    }

    #[test]
    fn list_events_populate_browse_state() {
        use crate::bridge::{BridgeEvent, RemoteObject};
        let mut harness = harness();
        harness
            .model
            .apply_bridge_event(BridgeEvent::ListingStarted);
        assert!(harness.model.browse.loading);
        harness
            .model
            .apply_bridge_event(BridgeEvent::ListingLoaded {
                objects: vec![RemoteObject {
                    key: "raw/one.jpg".to_owned(),
                    size_bytes: 7,
                    class: "Standard".to_owned(),
                    last_modified: Some("2026-12-02T00:00:00Z".to_owned()),
                }],
                truncated: true,
                next_continuation_token: Some("next".to_owned()),
                append: false,
            });
        assert!(!harness.model.browse.loading);
        assert_eq!(harness.model.browse.objects.len(), 1);
        assert!(harness.model.browse.truncated);
        assert_eq!(
            harness.model.browse.next_continuation_token.as_deref(),
            Some("next")
        );

        harness
            .model
            .apply_bridge_event(BridgeEvent::ListingLoaded {
                objects: vec![RemoteObject {
                    key: "raw/two.jpg".to_owned(),
                    size_bytes: 9,
                    class: "Standard".to_owned(),
                    last_modified: None,
                }],
                truncated: false,
                next_continuation_token: None,
                append: true,
            });
        assert_eq!(harness.model.browse.objects.len(), 2);
        assert!(harness.model.browse.next_continuation_token.is_none());
    }

    #[test]
    fn oversized_multipart_plans_are_rejected_before_upload() {
        let mut harness = harness();
        harness.model.settings.part_size_bytes = 100 * 1024;
        let outcome = ScanOutcome {
            files: vec![scanned_file("raw/huge.jpg", (100 * 1024) * 10_001)],
            skipped_nonmatching: 0,
            skipped_non_file: 0,
            read_errors: 0,
        };
        harness.model.finish_scan(outcome);
        let problem = harness.model.upload_part_problem().unwrap();
        assert!(problem.contains("10,000"));
    }

    #[test]
    fn batch_aggregates_are_monotonic() {
        let mut batch = BatchState::default();
        batch.items.insert(
            ItemId::new("a"),
            ItemStatus {
                id: ItemId::new("a"),
                phase: ItemPhase::Uploading,
                bytes_done: 5,
                bytes_total: 10,
                attempts: 0,
                message: String::new(),
                archive: None,
            },
        );
        batch.items.insert(
            ItemId::new("b"),
            ItemStatus {
                id: ItemId::new("b"),
                phase: ItemPhase::Verified,
                bytes_done: 10,
                bytes_total: 10,
                attempts: 1,
                message: String::new(),
                archive: None,
            },
        );
        assert_eq!(batch.done_count(), 1);
        assert_eq!(batch.active_count(), 1);
        assert_eq!(batch.bytes_done(), 15);
        assert_eq!(batch.fraction(), 0.75);
        assert!(!batch.capabilities.remote_transfer);
    }
}
