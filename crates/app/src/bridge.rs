// SPDX-License-Identifier: Apache-2.0
//! The app-owned bridge between the GPUI front end and the transfer engine.
//!
//! This is the stable seam the integrator will connect to `objport-core`. It
//! deliberately contains no cloud request code. The only implementation
//! compiled into the shipped app is [`UnavailableBridge`]: it accepts
//! local-only commands and answers every remote command with a plain
//! "not connected" event. This is how the UI avoids simulating upload success.
//!
//! # Contract
//!
//! * [`TransferBridge::send`] never blocks on network or disk; it queues a
//!   [`BridgeCommand`].
//! * Progress, receipts, listings and errors arrive as [`BridgeEvent`] values on
//!   the channel returned by [`TransferBridge::events`]. The GPUI layer awaits
//!   that channel on its foreground executor, so the UI thread is never blocked.
//! * [`BatchRequest`] owns validated settings, scanned files and a single
//!   [`crate::credentials::AccessCredentials`] value. The credentials type is
//!   move-only in spirit and redacts its `Debug` output.
//! * [`BridgeEvent::BatchAccepted`] carries the state receipt; the bridge must
//!   emit it only after it has durably accepted work.
//! * A conflict is reported as [`ItemPhase::Conflict`], never as success.
//!
//! The future adapter is expected to translate [`BatchRequest`] into
//! `objport_core::Engine::scan` (or accept the already-scanned file list),
//! `Engine::upload_key`, `Engine::snapshot` and `Engine::transition_key`, and
//! translate `objport_core::Event` back into [`BridgeEvent`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_channel::Receiver;

use crate::credentials::AccessCredentials;
use crate::estimate::ArchiveDecision;
use crate::scan::ScannedFile;
use crate::settings::AppSettings;

/// Stable object identity within this app. The integrator maps it to the
/// engine's `ObjectKey`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(pub String);

impl ItemId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Per-object phase. Every phase has an English label and a next-step hint that
/// the UI can show without inventing state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemPhase {
    Pending,
    Uploading,
    Paused,
    Verifying,
    Verified,
    ArchivePending,
    Archived,
    ArchiveSkipped,
    Skipped,
    Failed,
    Conflict,
    RetryPending,
}

impl ItemPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Verified
                | Self::Archived
                | Self::ArchiveSkipped
                | Self::Skipped
                | Self::Failed
                | Self::Conflict
        )
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Uploading | Self::Verifying | Self::ArchivePending
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Uploading => "Uploading",
            Self::Paused => "Paused",
            Self::Verifying => "Verifying",
            Self::Verified => "Verified",
            Self::ArchivePending => "Archiving",
            Self::Archived => "Archived",
            Self::ArchiveSkipped => "Archive skipped",
            Self::Skipped => "Skipped",
            Self::Failed => "Failed",
            Self::Conflict => "Conflict",
            Self::RetryPending => "Ready to retry",
        }
    }

    pub fn next_step(self) -> &'static str {
        match self {
            Self::Pending => "Start the batch to begin.",
            Self::Uploading => "Waiting for the current part to finish.",
            Self::Paused => "Resume when you are ready.",
            Self::Verifying => "Waiting for server-side verification.",
            Self::Verified => "Upload verified. Archive manually if desired.",
            Self::ArchivePending => "Waiting for the archive copy to finish.",
            Self::Archived => "Stored in the archive class.",
            Self::ArchiveSkipped => "Kept in Standard. Review the reason shown.",
            Self::Skipped => "Skipped by the operator. Nothing was overwritten.",
            Self::Failed => "Retry to try again. Nothing is retried automatically.",
            Self::Conflict => {
                "A conflicting object already exists. Do not overwrite; inspect it first."
            }
            Self::RetryPending => "Retry will reuse recorded progress where safe.",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemStatus {
    pub id: ItemId,
    pub phase: ItemPhase,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub attempts: u32,
    pub message: String,
    pub archive: Option<ArchiveDecision>,
}

impl ItemStatus {
    pub fn fraction(&self) -> f32 {
        if self.bytes_total == 0 {
            0.0
        } else {
            (self.bytes_done as f64 / self.bytes_total as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionMode {
    NotConnected,
    Connected,
    Paused,
}

impl ConnectionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotConnected => "Not connected",
            Self::Connected => "Connected",
            Self::Paused => "Paused",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeCapabilities {
    pub remote_transfer: bool,
    pub remote_listing: bool,
    pub remote_archive: bool,
    pub verification: bool,
}

impl BridgeCapabilities {
    pub const fn unavailable() -> Self {
        Self {
            remote_transfer: false,
            remote_listing: false,
            remote_archive: false,
            verification: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteObject {
    pub key: String,
    pub size_bytes: u64,
    pub class: String,
    pub last_modified: Option<String>,
}

/// Stable listing request signature. `credentials` is moved into the command;
/// `continuation_token` is echoed by the adapter so the UI can append pages.
#[derive(Debug)]
pub struct ListRequest {
    pub settings: AppSettings,
    pub credentials: AccessCredentials,
    pub continuation_token: Option<String>,
    pub max_keys: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeEvent {
    /// Stamped by the worker that actually opened the view, not by the UI.
    Scoped {
        scope: ScopeToken,
        generation: u64,
        event: Box<BridgeEvent>,
    },
    HistoryLoaded(Vec<ItemStatus>),
    ConnectionChanged {
        mode: ConnectionMode,
        detail: String,
    },
    BatchStarted {
        total: usize,
    },
    /// Durable acceptance receipt. Emitted only after the bridge has accepted
    /// work; it is not a progress event.
    BatchAccepted(BatchReceipt),
    ItemStatus(ItemStatus),
    BatchFinished {
        succeeded: usize,
        failed: usize,
        skipped: usize,
        /// Items still paused, pending, or in an uncertain outcome. These are
        /// not failures; they need resume, retry or a later reconcile.
        uncertain: usize,
    },
    ListingStarted,
    ListingLoaded {
        objects: Vec<RemoteObject>,
        truncated: bool,
        next_continuation_token: Option<String>,
        /// True when this page follows a continuation token and should be
        /// appended to the existing object list.
        append: bool,
    },
    Message {
        level: MessageLevel,
        text: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeError {
    NotConnected,
    Unsupported(String),
    InvalidInput(String),
    Conflict(String),
    Other(String),
}

impl BridgeError {
    pub fn user_message(&self) -> String {
        match self {
            Self::NotConnected => {
                "The transfer backend is not connected in this build. No upload or listing request was made."
                    .to_owned()
            }
            Self::Unsupported(what) => format!("This build cannot do that yet: {what}."),
            Self::InvalidInput(detail) => format!("Check the settings: {detail}."),
            Self::Conflict(detail) => format!("Conflict: {detail}. Nothing was overwritten."),
            Self::Other(detail) => detail.clone(),
        }
    }
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Display mirrors the operator-facing text; `user_message` stays the
        // single source of truth so the UI and logs never diverge.
        formatter.write_str(&self.user_message())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsCheck {
    pub accepted: bool,
    pub detail: String,
}

impl SettingsCheck {
    pub fn unavailable() -> Self {
        Self {
            accepted: false,
            detail: "Settings were not checked against the cloud: no backend is connected."
                .to_owned(),
        }
    }
}

#[derive(Debug)]
pub struct BatchRequest {
    /// Settings frozen at the moment the user started the batch.
    pub settings: AppSettings,
    /// Target/identity scope frozen with the same settings. The bridge refuses
    /// the request if the two disagree or if a previously queued action no
    /// longer matches the engine it would reach.
    pub scope: ScopeToken,
    pub credentials: AccessCredentials,
    /// Root of the scanned folder, used by the engine's own durable scan.
    pub source_root: Option<PathBuf>,
    pub files: Vec<ScannedFile>,
    /// The explicit one-click batch archive choice. Kept separate from
    /// `auto_archive`, which is an opt-in setting.
    pub manual_archive: bool,
    pub auto_archive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchReceipt {
    pub batch_id: String,
    pub accepted_items: usize,
    pub rejected: Vec<Rejection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub id: ItemId,
    pub reason: String,
}

impl BatchReceipt {
    pub fn summary(&self) -> String {
        if self.accepted_items == 0 {
            format!(
                "Batch not started: {} item(s) were rejected.",
                self.rejected.len()
            )
        } else if self.rejected.is_empty() {
            format!("Batch accepted: {} item(s).", self.accepted_items)
        } else {
            format!(
                "Batch accepted {} item(s); {} item(s) rejected and will not be sent.",
                self.accepted_items,
                self.rejected.len()
            )
        }
    }
}

/// A settings-derived identity for an action that can mutate a target.
///
/// The UI builds this from the settings the operator currently sees and the
/// acceptance receipt of the batch the action belongs to. The bridge validates
/// it against the engine it would dispatch to: a queued action from an older
/// bucket, region, prefix or exclusive-prefix assertion is refused instead of
/// being sent to a previously selected target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeToken {
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub access_key_id: String,
    pub exclusive_prefix: String,
    pub exclusive_prefix_enforced: bool,
    /// The accepted-batch receipt this action belongs to. Empty for a
    /// reconnect-time scope that is only allowed to reconcile HEAD.
    pub batch_id: String,
    pub revision: u64,
}

impl ScopeToken {
    pub fn from_settings(settings: &AppSettings, batch_id: impl Into<String>) -> Self {
        Self {
            bucket: settings.bucket.clone(),
            region: settings.region.clone(),
            prefix: settings.prefix.clone(),
            access_key_id: settings.access_key_id.clone(),
            exclusive_prefix: settings.exclusive_prefix.clone(),
            exclusive_prefix_enforced: settings.exclusive_prefix_enforced,
            batch_id: batch_id.into(),
            revision: 0,
        }
    }

    pub fn exclusive_prefix_asserted(&self) -> bool {
        self.exclusive_prefix_enforced && !self.exclusive_prefix.is_empty()
    }
}

/// Commands accepted by the bridge.
pub enum BridgeCommand {
    Connect {
        settings: AppSettings,
        credentials: AccessCredentials,
        scope: ScopeToken,
    },
    Disconnect,
    UploadStart(Box<BatchRequest>),
    Pause,
    Resume,
    Retry {
        item: ItemId,
        scope: ScopeToken,
    },
    RetryAllFailed {
        scope: ScopeToken,
    },
    SkipConflict(ItemId),
    /// One-click manual archive of exactly these durable, verified items.
    ArchiveBatch {
        items: Vec<ItemId>,
        scope: ScopeToken,
    },
    ArchiveItem {
        item: ItemId,
        scope: ScopeToken,
    },
    /// Read-only HEAD reconciliation of one uncertain item. Never dispatches a
    /// copy or a completion; it only asks the engine to compare HEAD evidence
    /// with durable state.
    Reconcile {
        item: ItemId,
        scope: ScopeToken,
    },
    /// Load durable statuses for the current scope without any cloud request.
    /// This is the explicit reconnect/reopen action that surfaces uncertain
    /// history as read-only reconciliation candidates.
    LoadDurable {
        scope: ScopeToken,
    },
    ListRefresh(ListRequest),
    Shutdown,
}

impl std::fmt::Debug for BridgeCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Connect { .. } => "Connect",
            Self::Disconnect => "Disconnect",
            Self::UploadStart(_) => "UploadStart",
            Self::Pause => "Pause",
            Self::Resume => "Resume",
            Self::Retry { .. } => "Retry",
            Self::RetryAllFailed { .. } => "RetryAllFailed",
            Self::SkipConflict(_) => "SkipConflict",
            Self::ArchiveBatch { .. } => "ArchiveBatch",
            Self::ArchiveItem { .. } => "ArchiveItem",
            Self::Reconcile { .. } => "Reconcile",
            Self::LoadDurable { .. } => "LoadDurable",
            Self::ListRefresh(_) => "ListRefresh",
            Self::Shutdown => "Shutdown",
        };
        write!(formatter, "BridgeCommand({name})")
    }
}

pub trait TransferBridge: Send + Sync + 'static {
    fn capabilities(&self) -> BridgeCapabilities;
    fn send(&self, command: BridgeCommand) -> Result<(), BridgeError>;
    /// Synchronously revoke authority to start additional requests. Requests
    /// already handed to an adapter can still finish.
    fn revoke_scope(&self) -> u64;
    /// Check settings without making a cloud request.
    fn check_settings(&self, settings: &AppSettings) -> SettingsCheck;
    fn events(&self) -> Receiver<BridgeEvent>;
    /// Recent events for a reconnecting UI, oldest first.
    fn recent_events(&self) -> Vec<BridgeEvent>;
    fn shutdown(&self);
    fn backend_label(&self) -> &'static str;
}

pub const RECENT_EVENT_CAPACITY: usize = 200;

/// Wrapper that keeps a bridge's advertised label and capabilities stable for
/// the UI. Used when the production engine cannot start and the placeholder
/// must stand in while still explaining the real reason.
pub struct DescribedBridge<B> {
    inner: B,
    label: &'static str,
    capabilities: BridgeCapabilities,
}

impl<B: TransferBridge> DescribedBridge<B> {
    pub fn new(inner: B) -> Self {
        Self {
            capabilities: inner.capabilities(),
            label: inner.backend_label(),
            inner,
        }
    }
}

impl TransferBridge for DescribedBridge<UnavailableBridge> {
    fn capabilities(&self) -> BridgeCapabilities {
        self.capabilities.clone()
    }

    fn send(&self, command: BridgeCommand) -> Result<(), BridgeError> {
        self.inner.send(command)
    }

    fn revoke_scope(&self) -> u64 {
        self.inner.revoke_scope()
    }

    fn check_settings(&self, settings: &AppSettings) -> SettingsCheck {
        self.inner.check_settings(settings)
    }

    fn events(&self) -> Receiver<BridgeEvent> {
        self.inner.events()
    }

    fn recent_events(&self) -> Vec<BridgeEvent> {
        self.inner.recent_events()
    }

    fn shutdown(&self) {
        self.inner.shutdown()
    }

    fn backend_label(&self) -> &'static str {
        self.label
    }
}

// ---------------------------------------------------------------------------
// Production bridge: unavailable
// ---------------------------------------------------------------------------

/// The only bridge compiled for the shipped app until the integrator connects
/// `objport-core` or an OSS adapter.
///
/// It runs a small worker thread so the command/event shape is exercised in
/// production code, but it has no network code. Remote commands produce an
/// explicit error event and nothing else. `Pause` and `Shutdown` are the only
/// commands that are acknowledged, and they are acknowledged as local actions.
pub struct UnavailableBridge {
    commands: std::sync::mpsc::Sender<BridgeCommand>,
    receiver: Receiver<BridgeEvent>,
    recent: std::sync::Arc<Mutex<Vec<BridgeEvent>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    closed: AtomicBool,
}

impl UnavailableBridge {
    pub fn start() -> Self {
        Self::start_unavailable(
            "No transfer backend is connected in this build; no upload or listing request was made."
                .to_owned(),
        )
    }

    /// Placeholder that explains why the production engine is unavailable.
    pub fn start_unavailable(detail: String) -> Self {
        let (events_tx, events_rx) = async_channel::unbounded();
        let (commands_tx, commands_rx) = std::sync::mpsc::channel::<BridgeCommand>();
        let recent = std::sync::Arc::new(Mutex::new(Vec::<BridgeEvent>::new()));
        let worker_recent = recent.clone();
        let worker_detail = detail.clone();
        let worker = std::thread::Builder::new()
            .name("objport-unavailable-bridge".to_owned())
            .spawn(move || {
                for command in commands_rx {
                    let event = match command {
                        BridgeCommand::Shutdown => break,
                        BridgeCommand::Pause => BridgeEvent::Message {
                            level: MessageLevel::Warning,
                            text: "Nothing to pause: no transfer is connected.".to_owned(),
                        },
                        BridgeCommand::Resume
                        | BridgeCommand::Disconnect
                        | BridgeCommand::Retry { .. }
                        | BridgeCommand::RetryAllFailed { .. }
                        | BridgeCommand::Reconcile { .. }
                        | BridgeCommand::LoadDurable { .. }
                        | BridgeCommand::SkipConflict(_) => BridgeEvent::Message {
                            level: MessageLevel::Warning,
                            text: "No transfer is connected; the command had no effect.".to_owned(),
                        },
                        BridgeCommand::Connect { .. } => BridgeEvent::Message {
                            level: MessageLevel::Error,
                            text: worker_detail.clone(),
                        },
                        BridgeCommand::UploadStart(_) => BridgeEvent::Message {
                            level: MessageLevel::Error,
                            text: format!("No file was sent and no upload is simulated. {worker_detail}"),
                        },
                        BridgeCommand::ListRefresh(_) => BridgeEvent::Message {
                            level: MessageLevel::Error,
                            text: "Listing is not connected in this build. The object list is empty because no cloud request was made."
                                .to_owned(),
                        },
                        BridgeCommand::ArchiveBatch { .. }
                        | BridgeCommand::ArchiveItem { .. } => {
                            BridgeEvent::Message {
                                level: MessageLevel::Error,
                                text: "Archive is not connected in this build. No object was copied or transitioned."
                                    .to_owned(),
                            }
                        }
                    };
                    push_recent(&worker_recent, event.clone());
                    let _ = events_tx.try_send(event);
                }
            })
            .ok();

        Self {
            commands: commands_tx,
            receiver: events_rx,
            recent,
            worker: Mutex::new(worker),
            closed: AtomicBool::new(false),
        }
    }
}

pub(crate) fn push_recent(recent: &Mutex<Vec<BridgeEvent>>, event: BridgeEvent) {
    if let Ok(mut events) = recent.lock() {
        events.push(event);
        if events.len() > RECENT_EVENT_CAPACITY {
            let excess = events.len() - RECENT_EVENT_CAPACITY;
            events.drain(0..excess);
        }
    }
}

impl TransferBridge for UnavailableBridge {
    fn revoke_scope(&self) -> u64 {
        0
    }

    fn capabilities(&self) -> BridgeCapabilities {
        BridgeCapabilities::unavailable()
    }

    fn send(&self, command: BridgeCommand) -> Result<(), BridgeError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(BridgeError::Other("The app is shutting down.".to_owned()));
        }
        if matches!(command, BridgeCommand::Shutdown) {
            self.closed.store(true, Ordering::SeqCst);
        }
        self.commands
            .send(command)
            .map_err(|_| BridgeError::Other("The bridge worker has stopped.".to_owned()))
    }

    fn check_settings(&self, _settings: &AppSettings) -> SettingsCheck {
        SettingsCheck::unavailable()
    }

    fn events(&self) -> Receiver<BridgeEvent> {
        self.receiver.clone()
    }

    fn recent_events(&self) -> Vec<BridgeEvent> {
        self.recent
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }

    fn shutdown(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.commands.send(BridgeCommand::Shutdown);
        let worker = self.worker.lock().ok().and_then(|mut worker| worker.take());
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    fn backend_label(&self) -> &'static str {
        "No transfer backend connected (compile-time placeholder)"
    }
}

// ---------------------------------------------------------------------------
// Test bridge: recording
// ---------------------------------------------------------------------------

/// Recorded command log and manual event injection. Test-only.
#[cfg(test)]
pub mod testing {
    use super::*;

    pub struct RecordingBridge {
        pub commands: Mutex<Vec<RecordedCommand>>,
        events: async_channel::Sender<BridgeEvent>,
        receiver: Receiver<BridgeEvent>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum RecordedCommand {
        Connect,
        Upload {
            files: usize,
            manual_archive: bool,
            auto_archive: bool,
            source_root: bool,
        },
        Pause,
        Resume,
        Retry(ItemId),
        RetryAllFailed,
        SkipConflict(ItemId),
        ArchiveBatch(Vec<ItemId>),
        ArchiveItem(ItemId),
        Reconcile(ItemId),
        LoadDurable,
        List {
            max_keys: u32,
            append: bool,
        },
        Shutdown,
    }

    impl Default for RecordingBridge {
        fn default() -> Self {
            Self::new()
        }
    }

    impl RecordingBridge {
        pub fn new() -> Self {
            let (events, receiver) = async_channel::unbounded();
            Self {
                commands: Mutex::new(Vec::new()),
                events,
                receiver,
            }
        }

        pub fn push(&self, event: BridgeEvent) {
            let _ = self.events.try_send(event);
        }

        pub fn recorded(&self) -> Vec<RecordedCommand> {
            self.commands
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default()
        }
    }

    impl TransferBridge for RecordingBridge {
        fn revoke_scope(&self) -> u64 {
            0
        }

        fn capabilities(&self) -> BridgeCapabilities {
            BridgeCapabilities {
                remote_transfer: true,
                remote_listing: true,
                remote_archive: true,
                verification: true,
            }
        }

        fn send(&self, command: BridgeCommand) -> Result<(), BridgeError> {
            let recorded = match command {
                BridgeCommand::Connect { .. } => RecordedCommand::Connect,
                BridgeCommand::UploadStart(request) => RecordedCommand::Upload {
                    files: request.files.len(),
                    manual_archive: request.manual_archive,
                    auto_archive: request.auto_archive,
                    source_root: request.source_root.is_some(),
                },
                BridgeCommand::Pause => RecordedCommand::Pause,
                BridgeCommand::Resume => RecordedCommand::Resume,
                BridgeCommand::Retry { item, .. } => RecordedCommand::Retry(item),
                BridgeCommand::RetryAllFailed { .. } => RecordedCommand::RetryAllFailed,
                BridgeCommand::SkipConflict(id) => RecordedCommand::SkipConflict(id),
                BridgeCommand::ArchiveBatch { items, .. } => RecordedCommand::ArchiveBatch(items),
                BridgeCommand::ArchiveItem { item, .. } => RecordedCommand::ArchiveItem(item),
                BridgeCommand::Reconcile { item, .. } => RecordedCommand::Reconcile(item),
                BridgeCommand::LoadDurable { .. } => RecordedCommand::LoadDurable,
                BridgeCommand::ListRefresh(request) => RecordedCommand::List {
                    max_keys: request.max_keys,
                    append: request.continuation_token.is_some(),
                },
                BridgeCommand::Shutdown => RecordedCommand::Shutdown,
                BridgeCommand::Disconnect => return Ok(()),
            };
            self.commands.lock().unwrap().push(recorded);
            Ok(())
        }

        fn check_settings(&self, settings: &AppSettings) -> SettingsCheck {
            match settings.validate_for_remote() {
                Ok(()) => SettingsCheck {
                    accepted: true,
                    detail: "Settings accepted by the test bridge.".to_owned(),
                },
                Err(issues) => SettingsCheck {
                    accepted: false,
                    detail: issues
                        .iter()
                        .map(|issue| issue.message.clone())
                        .collect::<Vec<_>>()
                        .join(" "),
                },
            }
        }

        fn events(&self) -> Receiver<BridgeEvent> {
            self.receiver.clone()
        }

        fn recent_events(&self) -> Vec<BridgeEvent> {
            Vec::new()
        }

        fn shutdown(&self) {}

        fn backend_label(&self) -> &'static str {
            "Recording test bridge"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn wait_for_message(receiver: &Receiver<BridgeEvent>) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            while let Ok(event) = receiver.try_recv() {
                if let BridgeEvent::Message { text, .. } = event {
                    return Some(text);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn batch() -> BatchRequest {
        use crate::credentials::{AccessCredentials, SecretString};
        BatchRequest {
            settings: AppSettings::default(),
            scope: crate::bridge::ScopeToken::from_settings(&AppSettings::default(), ""),
            credentials: AccessCredentials::new("LTAI-test", SecretString::new("secret")),
            source_root: None,
            files: Vec::new(),
            manual_archive: false,
            auto_archive: false,
        }
    }

    #[test]
    fn unavailable_bridge_rejects_remote_commands_without_simulating_success() {
        let bridge = UnavailableBridge::start();
        let receiver = bridge.events();
        bridge
            .send(BridgeCommand::UploadStart(Box::new(batch())))
            .unwrap();
        let text = wait_for_message(&receiver).expect("upload rejection event");
        assert!(text.contains("No file was sent"));
        assert!(text.contains("no upload is simulated"));
        assert!(!bridge.capabilities().remote_transfer);

        bridge
            .send(BridgeCommand::ListRefresh(ListRequest {
                settings: AppSettings::default(),
                credentials: batch().credentials,
                continuation_token: None,
                max_keys: 100,
            }))
            .unwrap();
        let text = wait_for_message(&receiver).expect("list rejection event");
        assert!(text.contains("no cloud request was made"));

        bridge
            .send(BridgeCommand::ArchiveBatch {
                items: vec![ItemId::new("x")],
                scope: crate::bridge::ScopeToken::from_settings(&AppSettings::default(), "b"),
            })
            .unwrap();
        let text = wait_for_message(&receiver).expect("archive rejection event");
        assert!(text.contains("No object was copied"));
        bridge.shutdown();
    }

    #[test]
    fn unavailable_bridge_settings_check_is_not_a_cloud_check() {
        let bridge = UnavailableBridge::start();
        let check = bridge.check_settings(&AppSettings::default());
        assert!(!check.accepted);
        assert!(check.detail.contains("not checked"));
        bridge.shutdown();
    }

    #[test]
    fn unavailable_bridge_keeps_recent_events_and_closes() {
        let bridge = UnavailableBridge::start();
        bridge.send(BridgeCommand::Pause).unwrap();
        assert!(wait_for_message(&bridge.events()).is_some());
        assert!(!bridge.recent_events().is_empty());
        bridge.shutdown();
        assert!(bridge.send(BridgeCommand::Pause).is_err());
    }

    #[test]
    fn phase_labels_and_next_steps_are_english_and_honest() {
        assert_eq!(ItemPhase::Uploading.label(), "Uploading");
        assert!(ItemPhase::Failed
            .next_step()
            .contains("Nothing is retried automatically"));
        assert!(ItemPhase::Verified.next_step().contains("Archive manually"));
        assert!(ItemPhase::Conflict.next_step().contains("Do not overwrite"));
        assert!(ItemPhase::Conflict.is_terminal());
        assert!(!ItemPhase::RetryPending.is_terminal());
    }

    #[test]
    fn item_status_fraction_is_bounded() {
        let status = ItemStatus {
            id: ItemId::new("a"),
            phase: ItemPhase::Uploading,
            bytes_done: 5,
            bytes_total: 10,
            attempts: 0,
            message: String::new(),
            archive: None,
        };
        assert_eq!(status.fraction(), 0.5);
        let over = ItemStatus {
            bytes_done: 20,
            ..status.clone()
        };
        assert_eq!(over.fraction(), 1.0);
        let empty = ItemStatus {
            bytes_total: 0,
            ..status
        };
        assert_eq!(empty.fraction(), 0.0);
    }

    #[test]
    fn receipt_summary_reports_partial_rejection() {
        let receipt = BatchReceipt {
            batch_id: "b1".to_owned(),
            accepted_items: 2,
            rejected: vec![Rejection {
                id: ItemId::new("x"),
                reason: "over limit".to_owned(),
            }],
        };
        assert!(receipt.summary().contains("accepted 2"));
        assert!(receipt.summary().contains("rejected"));
        let empty = BatchReceipt {
            batch_id: "b2".to_owned(),
            accepted_items: 0,
            rejected: vec![],
        };
        assert!(empty.summary().contains("not started"));
    }

    #[test]
    fn bridge_error_messages_are_plain_english() {
        assert!(BridgeError::NotConnected
            .user_message()
            .contains("not connected"));
        assert!(BridgeError::Conflict("same key".into())
            .user_message()
            .contains("Nothing was overwritten"));
    }

    #[test]
    fn recording_bridge_records_manual_and_auto_flags_separately() {
        use crate::credentials::{AccessCredentials, SecretString};
        use testing::{RecordedCommand, RecordingBridge};

        let bridge = RecordingBridge::new();
        let mut request = batch();
        request.manual_archive = true;
        request.auto_archive = false;
        bridge
            .send(BridgeCommand::UploadStart(Box::new(request)))
            .unwrap();
        assert_eq!(
            bridge.recorded(),
            vec![RecordedCommand::Upload {
                files: 0,
                manual_archive: true,
                auto_archive: false,
                source_root: false,
            }]
        );
        assert!(bridge.capabilities().remote_archive);
        let credentials = AccessCredentials::new("LTAI", SecretString::new("x"));
        bridge
            .send(BridgeCommand::ListRefresh(ListRequest {
                settings: AppSettings::default(),
                credentials,
                continuation_token: Some("next".to_owned()),
                max_keys: 500,
            }))
            .unwrap();
        assert_eq!(
            bridge.recorded().last(),
            Some(&RecordedCommand::List {
                max_keys: 500,
                append: true
            })
        );
        let _ = Arc::new(());
    }
}
