// SPDX-License-Identifier: Apache-2.0
//! Production bridge over `objport-core` and `objport-oss`.
//!
//! The bridge owns one engine for the current target and manifest. It keeps all
//! cloud and SQLite work on a dedicated worker runtime, publishes
//! [`BridgeEvent`]s to the GPUI thread, and never claims success that the engine
//! did not durably report. A broadcast lag triggers a full snapshot refresh, so
//! missed events are recovered from durable state instead of being guessed.
//!
//! Pause is advisory at engine checkpoints. A timed-out or interrupted write is
//! reported as uncertain (never as a failed/unapplied write), and retry performs
//! HEAD reconciliation before continuing. Archive transitions are attempted only
//! when the operator explicitly asserts an externally enforced exclusive prefix.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use async_channel::{Receiver, Sender};
use async_trait::async_trait;
use objport_core::engine::is_legacy_collision_failure;
use objport_core::{
    AbortRequest, Checksum, CompleteRequest, CompletedMultipart, Engine, EngineConfig,
    Error as CoreError, Event as CoreEvent, FileFingerprint, HeadObject, HeadRequest,
    InitiateRequest, InitiateResult, ListPartsPage, ListPartsRequest, ObjectKey, ObjectSnapshot,
    ObjectStatus, PrepareRequest, PreparedCreate, ScanPlanner, Storage, StorageClass, StorageError,
    StorageHandle, Target, TransitionOutcome, TransitionReason, TransitionRequest,
    TransitionResult, UploadPartRequest, UploadReport, UploadedPart,
};
use objport_oss::{Credentials, OssConfig, OssStorage};
use sha2::{Digest, Sha256};

use crate::bridge::{
    push_recent, BatchReceipt, BatchRequest, BridgeCapabilities, BridgeCommand, BridgeError,
    BridgeEvent, ConnectionMode, ItemId, ItemPhase, ItemStatus, ListRequest, MessageLevel,
    Rejection, ScopeToken, TransferBridge,
};
use crate::credentials::AccessCredentials;
use crate::settings::AppSettings;

/// Builds a storage handle for one target. Production uses [`OssStorageFactory`];
/// tests inject a fake without touching the network.
pub trait StorageFactory: Send + Sync + 'static {
    fn build(
        &self,
        settings: &AppSettings,
        credentials: AccessCredentials,
    ) -> Result<StorageHandle, BridgeError>;
}

/// Real Alibaba Cloud OSS storage. Building the client performs no I/O.
#[derive(Debug, Default)]
pub struct OssStorageFactory;

impl StorageFactory for OssStorageFactory {
    fn build(
        &self,
        settings: &AppSettings,
        credentials: AccessCredentials,
    ) -> Result<StorageHandle, BridgeError> {
        let mut config = OssConfig::new(&settings.bucket, &settings.region);
        if settings.exclusive_prefix_enforced {
            config = config.with_exclusive_prefix(&settings.exclusive_prefix);
        }
        let AccessCredentials {
            access_key_id,
            secret_access_key,
        } = credentials;
        let credentials =
            Credentials::new(access_key_id, secret_access_key.expose_secret().to_owned());
        let storage = OssStorage::new(config, credentials)
            .map_err(|error| BridgeError::InvalidInput(error.message().to_owned()))?;
        Ok(Arc::new(storage))
    }
}

#[derive(Clone)]
pub struct EngineBridgeOptions {
    pub manifest_path: PathBuf,
    pub storage_factory: Arc<dyn StorageFactory>,
    pub archive_class: StorageClass,
}

impl EngineBridgeOptions {
    pub fn production() -> Self {
        Self {
            manifest_path: default_manifest_path(),
            storage_factory: Arc::new(OssStorageFactory),
            archive_class: StorageClass::DeepColdArchive,
        }
    }
}

pub fn default_manifest_path() -> PathBuf {
    crate::settings::default_settings_path().with_file_name("manifest.sqlite")
}

pub struct EngineBridge {
    commands: Sender<BridgeCommand>,
    events: Receiver<BridgeEvent>,
    recent: Arc<Mutex<Vec<BridgeEvent>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    closed: AtomicBool,
    revision: Arc<AtomicU64>,
}

impl EngineBridge {
    pub fn start(options: EngineBridgeOptions) -> Result<Self, BridgeError> {
        let (commands_tx, commands_rx) = async_channel::unbounded::<BridgeCommand>();
        let (events_tx, events_rx) = async_channel::unbounded::<BridgeEvent>();
        let recent = Arc::new(Mutex::new(Vec::<BridgeEvent>::new()));
        let revision = Arc::new(AtomicU64::new(0));
        let sink = EventSink {
            sender: events_tx,
            recent: recent.clone(),
            revision: revision.clone(),
            stamp: None,
        };
        let worker = std::thread::Builder::new()
            .name("objport-engine-bridge".to_owned())
            .spawn(move || run_worker(options, commands_rx, sink))
            .map_err(|error| {
                BridgeError::Other(format!("Could not start the transfer worker: {error}"))
            })?;
        Ok(Self {
            commands: commands_tx,
            events: events_rx,
            recent,
            worker: Mutex::new(Some(worker)),
            closed: AtomicBool::new(false),
            revision,
        })
    }
}

impl Drop for EngineBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl TransferBridge for EngineBridge {
    fn revoke_scope(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn capabilities(&self) -> BridgeCapabilities {
        BridgeCapabilities {
            remote_transfer: true,
            // The OSS adapter deliberately exposes no ListObjects operation.
            // The app does not fake a remote listing.
            remote_listing: false,
            // Archive is supported, but the UI and the bridge both require an
            // explicit externally enforced exclusive prefix before a copy.
            remote_archive: true,
            verification: true,
        }
    }

    fn send(&self, command: BridgeCommand) -> Result<(), BridgeError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(BridgeError::Other("The app is shutting down.".to_owned()));
        }
        if matches!(command, BridgeCommand::Shutdown) {
            self.closed.store(true, Ordering::SeqCst);
        }
        self.commands.try_send(command).map_err(|error| {
            BridgeError::Other(format!("The transfer worker is unavailable: {error}"))
        })
    }

    fn check_settings(&self, settings: &AppSettings) -> crate::bridge::SettingsCheck {
        match settings.validate_for_remote() {
            Ok(()) => crate::bridge::SettingsCheck {
                accepted: true,
                detail: "Settings are locally valid. No cloud request was made.".to_owned(),
            },
            Err(issues) => crate::bridge::SettingsCheck {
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
        self.events.clone()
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
        let _ = self.commands.try_send(BridgeCommand::Shutdown);
        // Never join here: this is called from the GPUI thread or Drop. The
        // worker exits on its own after finishing any dispatched task.
        if let Ok(mut worker) = self.worker.lock() {
            let _ = worker.take();
        }
    }

    fn backend_label(&self) -> &'static str {
        "OSS via objport-core (local engine)"
    }
}

#[derive(Clone)]
struct EventSink {
    sender: Sender<BridgeEvent>,
    recent: Arc<Mutex<Vec<BridgeEvent>>>,
    revision: Arc<AtomicU64>,
    stamp: Option<(ScopeToken, u64)>,
}

impl EventSink {
    fn emit(&self, event: BridgeEvent) {
        let event = match &self.stamp {
            Some((scope, generation)) => BridgeEvent::Scoped {
                scope: scope.clone(),
                generation: *generation,
                event: Box::new(event),
            },
            None => event,
        };
        push_recent(&self.recent, event.clone());
        let _ = self.sender.try_send(event);
    }

    fn current(&self) -> bool {
        self.stamp
            .as_ref()
            .is_some_and(|(scope, _)| self.has_revision(scope.revision))
    }

    fn has_revision(&self, revision: u64) -> bool {
        self.revision.load(Ordering::SeqCst) == revision
    }

    fn matches_generation(&self, generation: u64) -> bool {
        self.stamp
            .as_ref()
            .is_some_and(|(_, stamped)| *stamped == generation)
    }

    fn message(&self, level: MessageLevel, text: impl Into<String>) {
        self.emit(BridgeEvent::Message {
            level,
            text: text.into(),
        });
    }
}

#[derive(Default)]
struct SharedState {
    items: BTreeMap<String, ItemStatus>,
    paused: BTreeSet<String>,
    sizes: BTreeMap<String, u64>,
    last_batch: Vec<String>,
    /// Local identity selected for each key in the accepted batch. Archive and
    /// retry checks compare the durable snapshot with this, so a changed RAW
    /// or a different folder cannot act through an old verified record.
    batch_sources: BTreeMap<String, SourceIdentity>,
    /// Durable rows published by an explicit Reopen durable state action.
    /// These are read-only history: reconcile may refresh them with HEAD, but
    /// Archive and Retry still require an accepted current batch.
    durable_sources: BTreeMap<String, SourceIdentity>,
    /// Accepted batch receipt ID. Every scoped mutation must quote it, which
    /// invalidates commands queued before the operator changed settings.
    batch_id: String,
    /// Monotonic generation of the accepted engine scope. Background work
    /// carries the generation it started with and refuses to publish after a
    /// reconnect, a settings revision or an authorization revocation.
    generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceIdentity {
    path: PathBuf,
    fingerprint: FileFingerprint,
}

impl SourceIdentity {
    fn matches(&self, snapshot: &ObjectSnapshot) -> bool {
        snapshot.source_path == self.path && snapshot.fingerprint == self.fingerprint
    }

    fn matches_file(&self, checksum: &Checksum) -> bool {
        let matches_metadata = |metadata: std::io::Result<std::fs::Metadata>| {
            metadata.is_ok_and(|metadata| {
                metadata.is_file()
                    && FileFingerprint::from_metadata(&metadata)
                        .is_ok_and(|fingerprint| fingerprint == self.fingerprint)
            })
        };
        if !matches_metadata(std::fs::symlink_metadata(&self.path)) {
            return false;
        }
        let Ok(file) = std::fs::File::open(&self.path) else {
            return false;
        };
        if !matches_metadata(file.metadata()) {
            return false;
        }
        let mut reader = file.take(self.fingerprint.size.saturating_add(1));
        let mut sha256 = Sha256::new();
        std::io::copy(&mut reader, &mut sha256).is_ok_and(|size| size == self.fingerprint.size)
            && format!("{:x}", sha256.finalize()) == checksum.value()
            && matches_metadata(std::fs::symlink_metadata(&self.path))
    }
}

/// Checks authorization at the adapter handoff, including auto-archive and
/// copies that reached core's asynchronous preflight before a settings edit.
struct ScopedStorage {
    inner: StorageHandle,
    authority: Arc<AtomicU64>,
    revision: u64,
    shared: Arc<Mutex<SharedState>>,
}

impl ScopedStorage {
    fn admit(&self) -> Result<(), StorageError> {
        if self.authority.load(Ordering::SeqCst) == self.revision {
            Ok(())
        } else {
            Err(StorageError::Unsupported {
                message: "Settings changed before adapter handoff; this request was not sent"
                    .into(),
            })
        }
    }
}

#[async_trait]
impl Storage for ScopedStorage {
    fn target(&self) -> &Target {
        self.inner.target()
    }

    async fn prepare_create(
        &self,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        self.admit()?;
        self.inner.prepare_create(request).await
    }

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        self.admit()?;
        self.inner.initiate_multipart(request).await
    }

    async fn upload_part(
        &self,
        request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        self.admit()?;
        self.inner.upload_part(request).await
    }

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        self.admit()?;
        self.inner.list_parts(request).await
    }

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        self.admit()?;
        self.inner.complete_multipart(request).await
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        self.admit()?;
        self.inner.abort_multipart(request).await
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        // Let an already sent mutation reconcile its outcome with HEAD.
        self.inner.head_object(request).await
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        self.admit()?;
        let local = source_identity_for(&self.shared, request.key);
        let checksum = request.metadata.sha256.clone();
        let unchanged = tokio::task::spawn_blocking(move || {
            local.is_some_and(|local| local.matches_file(&checksum))
        })
        .await
        .unwrap_or(false);
        if !unchanged {
            return Err(StorageError::Unsupported {
                message: "The selected file changed before Copy; this request was not sent".into(),
            });
        }
        self.admit()?;
        self.inner.copy_transition(request).await
    }
}

struct WorkerState {
    options: EngineBridgeOptions,
    sink: EventSink,
    shared: Arc<Mutex<SharedState>>,
    engine: Option<Arc<Engine>>,
    active: Arc<AtomicBool>,
    /// Settings-derived target identity of the currently open engine. The
    /// batch ID is intentionally empty here.
    engine_scope: Option<ScopeToken>,
    /// The exact accepted batch scope (including its receipt ID).
    accepted_scope: Option<ScopeToken>,
}

fn run_worker(options: EngineBridgeOptions, commands: Receiver<BridgeCommand>, sink: EventSink) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("objport-engine")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            sink.message(
                MessageLevel::Error,
                format!("Could not start the transfer runtime: {error}"),
            );
            return;
        }
    };
    runtime.block_on(async move {
        let mut worker = WorkerState {
            options,
            sink,
            shared: Arc::new(Mutex::new(SharedState::default())),
            engine: None,
            active: Arc::new(AtomicBool::new(false)),
            engine_scope: None,
            accepted_scope: None,
        };
        while let Ok(command) = commands.recv().await {
            match command {
                BridgeCommand::Shutdown => break,
                command => worker.handle(command).await,
            }
        }
        worker.engine = None;
    });
}

impl WorkerState {
    async fn handle(&mut self, command: BridgeCommand) {
        match command {
            BridgeCommand::Connect {
                settings,
                credentials,
                scope,
            } => self.connect(settings, credentials, scope),
            BridgeCommand::Disconnect => self.disconnect(),
            BridgeCommand::UploadStart(request) => self.start_upload(*request).await,
            BridgeCommand::Pause => self.pause(),
            BridgeCommand::Resume => self.resume().await,
            BridgeCommand::Retry { item, scope } => self.retry(vec![item], scope).await,
            BridgeCommand::RetryAllFailed { scope } => self.retry_failed(scope).await,
            BridgeCommand::SkipConflict(item) => {
                if !self.sink.current() || self.accepted_scope.is_none() {
                    return;
                }
                let mut shared = lock(&self.shared);
                if let Some(status) = shared.items.get_mut(item.as_str()) {
                    if status.phase == ItemPhase::Conflict {
                        status.phase = ItemPhase::Skipped;
                        status.message =
                            "Skipped by the operator. Nothing was overwritten.".to_owned();
                        let status = status.clone();
                        drop(shared);
                        self.publish(status);
                    }
                }
            }
            BridgeCommand::ArchiveBatch { items, scope } => self.archive_batch(items, scope).await,
            BridgeCommand::ArchiveItem { item, scope } => {
                self.archive_batch(vec![item], scope).await
            }
            BridgeCommand::Reconcile { item, scope } => self.reconcile(item, scope).await,
            BridgeCommand::LoadDurable { scope } => self.load_durable(scope),
            BridgeCommand::ListRefresh(request) => self.list(request),
            BridgeCommand::Shutdown => {}
        }
    }

    fn connect(
        &mut self,
        settings: AppSettings,
        credentials: AccessCredentials,
        scope: ScopeToken,
    ) {
        if self.active.load(Ordering::SeqCst) {
            self.sink.message(
                MessageLevel::Warning,
                "A transfer is running; wait for it to finish before reconnecting.",
            );
            return;
        }
        if !self.sink.has_revision(scope.revision)
            || !scope_matches_settings(&scope, &settings)
            || credentials.access_key_id != settings.access_key_id
        {
            self.sink.message(
                MessageLevel::Error,
                "The connection scope does not match the settings. Reopen settings, save them, then reconnect.",
            );
            return;
        }
        // A new connection starts a new generation: any Archive/Retry action
        // queued under the previous target or authorization is invalidated.
        let generation = self.begin_generation();
        match self.open_engine(&settings, credentials, false, scope.revision) {
            Ok(_) => {
                self.engine_scope = Some(ScopeToken {
                    batch_id: String::new(),
                    ..scope
                });
                self.sink.stamp = self.engine_scope.clone().map(|scope| (scope, generation));
            }
            Err(error) => {
                self.engine_scope = None;
                self.accepted_scope = None;
                self.sink.message(MessageLevel::Error, error.user_message());
                self.sink.emit(BridgeEvent::ConnectionChanged {
                    mode: ConnectionMode::NotConnected,
                    detail: "The OSS client could not be configured.".to_owned(),
                });
            }
        }
    }

    /// Advance the shared generation and clear everything that belonged to the
    /// previous target/authorization. The durable manifest is never touched
    /// here; only the in-memory selection and queued view are invalidated.
    fn begin_generation(&mut self) -> u64 {
        self.sink.stamp = None;
        self.engine_scope = None;
        self.accepted_scope = None;
        let mut shared = lock(&self.shared);
        shared.generation = shared.generation.wrapping_add(1);
        shared.items.clear();
        shared.paused.clear();
        shared.sizes.clear();
        shared.last_batch.clear();
        shared.batch_sources.clear();
        shared.durable_sources.clear();
        shared.batch_id.clear();
        shared.generation
    }

    fn accepted_scope_matches(&self, scope: &ScopeToken) -> bool {
        self.accepted_scope.as_ref().is_some_and(|accepted| {
            same_target(accepted, scope) && accepted.batch_id == scope.batch_id
        })
    }

    fn engine_scope_matches(&self, scope: &ScopeToken) -> bool {
        self.sink.has_revision(scope.revision)
            && self
                .engine_scope
                .as_ref()
                .is_some_and(|engine| same_target(engine, scope))
    }

    fn disconnect(&mut self) {
        if self.active.load(Ordering::SeqCst) {
            self.sink.message(
                MessageLevel::Warning,
                "A transfer is running; wait for it to finish before disconnecting.",
            );
            return;
        }
        self.engine = None;
        self.engine_scope = None;
        self.accepted_scope = None;
        // Closing the engine revokes any authorization carried by queued
        // actions; a later command must reconnect with the current settings.
        self.begin_generation();
        self.sink.emit(BridgeEvent::ConnectionChanged {
            mode: ConnectionMode::NotConnected,
            detail: "Engine closed. The durable manifest is unchanged.".to_owned(),
        });
    }

    async fn start_upload(&mut self, request: BatchRequest) {
        if self
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.sink.message(
                MessageLevel::Warning,
                "A transfer is already running. Wait for it to finish, then start the next batch.",
            );
            return;
        }
        if !self.sink.has_revision(request.scope.revision)
            || !scope_matches_settings(&request.scope, &request.settings)
            || request.credentials.access_key_id != request.settings.access_key_id
        {
            self.active.store(false, Ordering::SeqCst);
            self.sink.message(
                MessageLevel::Error,
                "The upload scope does not match the settings snapshot. Nothing was sent; review the settings and start the batch again.",
            );
            return;
        }
        // Every upload starts a fresh generation. Archive/Retry commands
        // queued for a previous batch or authorization are refused at dispatch.
        let generation = self.begin_generation();
        let engine = match self.open_engine(
            &request.settings,
            request.credentials,
            request.auto_archive,
            request.scope.revision,
        ) {
            Ok(engine) => engine,
            Err(error) => {
                self.active.store(false, Ordering::SeqCst);
                self.sink.message(MessageLevel::Error, error.user_message());
                return;
            }
        };
        let Some(root) = request.source_root.clone() else {
            self.active.store(false, Ordering::SeqCst);
            self.sink.message(
                MessageLevel::Error,
                "No source folder is selected; rescan the library before uploading.",
            );
            return;
        };
        let planner = match ScanPlanner::new(request.settings.extensions.clone()) {
            Ok(planner) => planner,
            Err(error) => {
                self.active.store(false, Ordering::SeqCst);
                self.sink.message(
                    MessageLevel::Error,
                    format!("Could not build the scan plan: {error}"),
                );
                return;
            }
        };
        let prefix = request.settings.prefix.clone();
        let scan_engine = engine.clone();
        let scan = tokio::task::spawn_blocking(move || {
            scan_engine.scan(&planner, &root, prefix.trim_end_matches('/'))
        })
        .await;
        let scan = match scan {
            Ok(Ok(report)) => report,
            Ok(Err(error)) => {
                self.active.store(false, Ordering::SeqCst);
                self.sink.message(
                    MessageLevel::Error,
                    format!("The engine scan failed: {error}"),
                );
                return;
            }
            Err(error) => {
                self.active.store(false, Ordering::SeqCst);
                self.sink.message(
                    MessageLevel::Error,
                    format!("The engine scan task failed: {error}"),
                );
                return;
            }
        };

        let mut rejected = Vec::new();
        let mut accepted = Vec::new();
        let mut sizes = BTreeMap::new();
        let mut sources = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for file in &request.files {
            let key = match ObjectKey::new(file.key.clone()) {
                Ok(key) => key,
                Err(error) => {
                    rejected.push(Rejection {
                        id: ItemId::new(file.key.clone()),
                        reason: format!("Invalid object key: {error}"),
                    });
                    continue;
                }
            };
            if !seen.insert(key.as_str().to_owned()) {
                rejected.push(Rejection {
                    id: ItemId::new(key.as_str()),
                    reason: "Duplicate object key in the batch.".to_owned(),
                });
                continue;
            }
            // The local identity selected now must be the identity the durable
            // record describes. A different folder, or an edited RAW with the
            // same key, must not adopt an old verified/archived status or
            // disturb the old object.
            let local = match std::fs::metadata(&file.absolute_path) {
                Ok(metadata) => match FileFingerprint::from_metadata(&metadata) {
                    Ok(fingerprint) => SourceIdentity {
                        path: file.absolute_path.clone(),
                        fingerprint,
                    },
                    Err(error) => {
                        rejected.push(Rejection {
                            id: ItemId::new(key.as_str()),
                            reason: format!("Could not read the selected file identity: {error}"),
                        });
                        continue;
                    }
                },
                Err(error) => {
                    rejected.push(Rejection {
                        id: ItemId::new(key.as_str()),
                        reason: format!(
                            "The selected file is no longer readable at {}: {error}",
                            file.absolute_path.display()
                        ),
                    });
                    continue;
                }
            };
            match engine.snapshot_key(&key) {
                Ok(Some(snapshot)) => {
                    if snapshot.source_path != local.path
                        || snapshot.fingerprint != local.fingerprint
                    {
                        rejected.push(Rejection {
                            id: ItemId::new(key.as_str()),
                            reason: format!(
                                "The selected file differs from the durable source for {key} ({}). Nothing was changed; choose the folder/file that produced the existing record, or restart that key deliberately from the manifest's own status.",
                                snapshot.source_path.display()
                            ),
                        });
                        continue;
                    }
                    sizes.insert(key.as_str().to_owned(), file.size_bytes);
                    sources.insert(key.as_str().to_owned(), local);
                    accepted.push(key);
                }
                Ok(None) => rejected.push(Rejection {
                    id: ItemId::new(key.as_str()),
                    reason: "Not registered by the engine scan; rescan the folder.".to_owned(),
                }),
                Err(error) => rejected.push(Rejection {
                    id: ItemId::new(key.as_str()),
                    reason: format!("Could not read the durable manifest: {error}"),
                }),
            }
        }

        if !self.sink.has_revision(request.scope.revision) {
            self.active.store(false, Ordering::SeqCst);
            return;
        }
        if accepted.is_empty() {
            self.active.store(false, Ordering::SeqCst);
            self.sink.message(
                MessageLevel::Error,
                format!(
                    "No upload was accepted. The engine scan found {} matching file(s), and {} requested file(s) were rejected.",
                    scan.discovered,
                    rejected.len()
                ),
            );
            return;
        }

        let receipt = BatchReceipt {
            batch_id: uuid_like_id(),
            accepted_items: accepted.len(),
            rejected,
        };
        {
            let mut shared = lock(&self.shared);
            shared.items.clear();
            shared.paused.clear();
            shared.sizes = sizes;
            shared.last_batch = accepted.iter().map(|key| key.as_str().to_owned()).collect();
            shared.batch_sources = sources;
            shared.batch_id = receipt.batch_id.clone();
        }
        self.accepted_scope = Some(ScopeToken {
            batch_id: receipt.batch_id.clone(),
            ..request.scope.clone()
        });
        self.engine_scope = Some(ScopeToken {
            batch_id: String::new(),
            ..request.scope
        });
        self.sink.stamp = self.accepted_scope.clone().map(|scope| (scope, generation));
        self.sink.emit(BridgeEvent::BatchAccepted(receipt));
        self.sink.emit(BridgeEvent::BatchStarted {
            total: accepted.len(),
        });

        let concurrency = request.settings.concurrency.clamp(1, 16) as usize;
        let manual_archive = request.manual_archive;
        self.spawn_listener(engine.clone(), generation);
        self.spawn_upload_batch(engine, accepted, concurrency, manual_archive, generation);
    }

    fn spawn_upload_batch(
        &self,
        engine: Arc<Engine>,
        keys: Vec<ObjectKey>,
        concurrency: usize,
        manual_archive: bool,
        generation: u64,
    ) {
        let sink = self.sink.clone();
        let shared = self.shared.clone();
        let active = self.active.clone();
        let archive_class = self.options.archive_class;
        tokio::spawn(async move {
            run_upload_batch(
                engine,
                keys,
                concurrency,
                manual_archive,
                archive_class,
                sink,
                shared,
                active,
                generation,
            )
            .await;
        });
    }

    fn pause(&mut self) {
        if !self.sink.current() || self.accepted_scope.is_none() {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.sink.message(
                MessageLevel::Warning,
                "Nothing to pause: no engine is connected.",
            );
            return;
        };
        engine.pause_uploads();
        self.sink.emit(BridgeEvent::ConnectionChanged {
            mode: ConnectionMode::Paused,
            detail:
                "Pause requested. In-flight parts finish normally; a paused upload resumes from durable records."
                    .to_owned(),
        });
    }

    async fn resume(&mut self) {
        if !self.sink.current() || self.accepted_scope.is_none() {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.sink.message(
                MessageLevel::Warning,
                "Nothing to resume: no engine is connected.",
            );
            return;
        };
        engine.resume_uploads();
        let paused: Vec<String> = lock(&self.shared).paused.iter().cloned().collect();
        self.sink.emit(BridgeEvent::ConnectionChanged {
            mode: ConnectionMode::Connected,
            detail: "Resume requested. Paused uploads continue from durable records.".to_owned(),
        });
        if paused.is_empty() {
            return;
        }
        if self
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.sink.message(
                MessageLevel::Warning,
                "A transfer is already running; paused items will resume after it finishes.",
            );
            return;
        }
        let mut keys = Vec::new();
        for key in paused {
            // A pause set from an older authorization must not resume bytes
            // under the current one.
            if !is_selected_key(&self.shared, key.as_str()) {
                continue;
            }
            match ObjectKey::new(key) {
                Ok(key) => keys.push(key),
                Err(error) => self.sink.message(
                    MessageLevel::Warning,
                    format!("Skipping an invalid paused key: {error}"),
                ),
            }
        }
        if keys.is_empty() {
            self.active.store(false, Ordering::SeqCst);
            self.sink.message(
                MessageLevel::Info,
                "No paused item belongs to the current batch; nothing was resumed. Start the current batch to upload.",
            );
            return;
        }
        let concurrency = engine.config().max_concurrent_uploads.max(1);
        self.sink
            .emit(BridgeEvent::BatchStarted { total: keys.len() });
        let generation = lock(&self.shared).generation;
        self.spawn_upload_batch(engine, keys, concurrency, false, generation);
    }

    async fn retry_failed(&mut self, scope: ScopeToken) {
        let items: Vec<ItemId> = {
            let shared = lock(&self.shared);
            shared
                .items
                .values()
                .filter(|status| {
                    matches!(
                        status.phase,
                        ItemPhase::Failed | ItemPhase::Conflict | ItemPhase::RetryPending
                    )
                })
                .map(|status| status.id.clone())
                .collect()
        };
        if items.is_empty() {
            self.sink.message(
                MessageLevel::Info,
                "No failed or uncertain items are ready for retry.",
            );
            return;
        }
        self.retry(items, scope).await;
    }

    async fn retry(&mut self, items: Vec<ItemId>, scope: ScopeToken) {
        if items.is_empty() {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.sink.message(
                MessageLevel::Error,
                "No engine is connected. Reconnect before retrying.",
            );
            return;
        };
        if !self.accepted_scope_matches(&scope) || !self.engine_scope_matches(&scope) {
            self.sink.message(
                MessageLevel::Warning,
                "Retry was refused: the selected batch or settings target changed after this action was queued. Nothing was sent; select the current batch again.",
            );
            return;
        }
        if self
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.sink.message(
                MessageLevel::Warning,
                "A transfer is already running; retry after it finishes.",
            );
            return;
        }
        let generation = lock(&self.shared).generation;
        let sink = self.sink.clone();
        let shared = self.shared.clone();
        let active = self.active.clone();
        let concurrency = engine.config().max_concurrent_uploads.max(1);
        tokio::spawn(async move {
            if lock(&shared).generation != generation {
                active.store(false, Ordering::SeqCst);
                return;
            }
            let mut keys = Vec::new();
            let mut skipped_conflict = 0_usize;
            for item in items {
                let status = lock(&shared).items.get(item.as_str()).cloned();
                if matches!(
                    status.as_ref().map(|status| status.phase),
                    Some(ItemPhase::Conflict)
                ) {
                    skipped_conflict += 1;
                    sink.message(
                        MessageLevel::Warning,
                        format!(
                            "{} is a conflict with an object ObjPort does not own. Nothing was overwritten; skip it or resolve it outside ObjPort.",
                            item.as_str()
                        ),
                    );
                    continue;
                }
                if let Ok(key) = ObjectKey::new(item.0.clone()) {
                    keys.push(key);
                }
            }
            if keys.is_empty() {
                active.store(false, Ordering::SeqCst);
                if skipped_conflict > 0 {
                    sink.message(
                        MessageLevel::Warning,
                        "Retry did not run: every selected item is a conflict and cannot be overwritten.",
                    );
                }
                return;
            }
            sink.emit(BridgeEvent::BatchStarted { total: keys.len() });
            run_retry_batch(engine, keys, concurrency, sink, shared, active, generation).await;
        });
    }

    async fn archive_batch(&mut self, items: Vec<ItemId>, scope: ScopeToken) {
        if items.is_empty() {
            self.sink.message(
                MessageLevel::Info,
                "No verified object was selected for archive.",
            );
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.sink.message(
                MessageLevel::Error,
                "No engine is connected. Reconnect with current settings before archiving.",
            );
            return;
        };
        // The scope binds this request to the target and exclusive-prefix
        // authorization that were current when the operator clicked. A queued
        // action from a previous bucket/region/prefix/authorization is refused
        // instead of being sent to the previously selected target.
        if !self.accepted_scope_matches(&scope) || !self.engine_scope_matches(&scope) {
            self.sink.message(
                MessageLevel::Warning,
                "Archive was refused: the selected batch, target or exclusive-prefix authorization changed after this action was queued. Nothing was copied.",
            );
            return;
        }
        if !scope.exclusive_prefix_asserted() || engine.config().exclusive_prefix.is_none() {
            self.sink.message(
                MessageLevel::Warning,
                "Archive was not attempted: no externally enforced exclusive prefix is configured for the current engine. Uploads are unaffected.",
            );
            return;
        }
        if self
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.sink.message(
                MessageLevel::Warning,
                "A transfer is already running; archive after it finishes.",
            );
            return;
        }
        let generation = lock(&self.shared).generation;
        let mut keys = Vec::new();
        for item in items {
            let Ok(key) = ObjectKey::new(item.0.clone()) else {
                continue;
            };
            let snapshot = engine.snapshot_key(&key).ok().flatten();
            match snapshot {
                Some(snapshot)
                    if snapshot.status == ObjectStatus::Verified
                        && source_identity_for(&self.shared, &key).is_some_and(|local| local.matches(&snapshot)) =>
                {
                    keys.push(key);
                }
                Some(snapshot) => self.sink.message(
                    MessageLevel::Warning,
                    format!(
                        "{} is not archived because its durable status or local source identity does not match the selected batch (status {}; only verified, owned files from this batch are eligible).",
                        key,
                        snapshot.status.as_str()
                    ),
                ),
                None => self.sink.message(
                    MessageLevel::Warning,
                    format!("{key} is not in the durable manifest; nothing was copied."),
                ),
            }
        }
        if keys.is_empty() {
            self.active.store(false, Ordering::SeqCst);
            self.sink.message(
                MessageLevel::Warning,
                "Archive did not run: no selected object is durably verified for the current batch and target.",
            );
            return;
        }
        let sink = self.sink.clone();
        let shared = self.shared.clone();
        let active = self.active.clone();
        let class = self.options.archive_class;
        let concurrency = engine.config().max_concurrent_uploads.max(1);
        tokio::spawn(async move {
            archive_keys(
                engine,
                keys,
                class,
                concurrency,
                sink,
                shared,
                active,
                None,
                generation,
            )
            .await;
        });
    }

    /// Explicit, read-only re-read of the durable manifest for the current
    /// target. It performs no cloud request and dispatches no mutation; it only
    /// publishes durable statuses so uncertain history is visible after a
    /// reconnect. This is separate from Retry, which may reconcile with HEAD.
    fn load_durable(&mut self, scope: ScopeToken) {
        let Some(engine) = self.engine.clone() else {
            self.sink.message(
                MessageLevel::Error,
                "No engine is open. Connect with current settings before loading durable state.",
            );
            return;
        };
        if !self.engine_scope_matches(&scope)
            || self.accepted_scope.is_some()
            || self.active.load(Ordering::SeqCst)
        {
            self.sink.message(
                MessageLevel::Warning,
                "Durable state was not loaded: the target settings differ from the open engine. Reconnect before reopening the manifest.",
            );
            return;
        }
        match engine.snapshot() {
            Ok(snapshots) => {
                let mut statuses = Vec::new();
                let mut sources = BTreeMap::new();
                for snapshot in snapshots.iter().filter(|snapshot| {
                    uncertain(snapshot.status) && key_in_prefix(&snapshot.key, &scope.prefix)
                }) {
                    // Durable statuses are read-only history. They are
                    // published even when the current folder differs, but the
                    // bridge records the manifest's own source identity so a
                    // read-only reconcile only runs for that exact file.
                    sources.insert(
                        snapshot.key.as_str().to_owned(),
                        SourceIdentity {
                            path: snapshot.source_path.clone(),
                            fingerprint: snapshot.fingerprint.clone(),
                        },
                    );
                    statuses.push(status_from_snapshot(snapshot, engine.config().part_size));
                }
                lock(&self.shared).durable_sources = sources;
                self.sink.emit(BridgeEvent::HistoryLoaded(statuses));
            }
            Err(error) => self.sink.message(
                MessageLevel::Error,
                format!("Could not load durable state: {error}. Nothing was changed."),
            ),
        }
    }

    /// Read-only HEAD reconciliation of one durably uncertain item. It never
    /// replays Complete or a copy; it only refreshes durable status from HEAD.
    async fn reconcile(&mut self, item: ItemId, scope: ScopeToken) {
        let Some(engine) = self.engine.clone() else {
            self.sink.message(
                MessageLevel::Error,
                "No engine is open. Connect before reconciling.",
            );
            return;
        };
        // Reconcile is read-only, but it still must not act after the operator
        // changed the target or revoked the exclusive-prefix assertion. It may
        // run for a durable row loaded by an explicit reopen even when no
        // current batch was accepted; Archive and Retry cannot.
        if !self.engine_scope_matches(&scope) {
            self.sink.message(
                MessageLevel::Warning,
                "Reconcile was refused: the target or exclusive-prefix authorization changed after this action was queued. Nothing was sent.",
            );
            return;
        }
        if (scope.batch_id.is_empty() && self.accepted_scope.is_some())
            || (!scope.batch_id.is_empty() && !self.accepted_scope_matches(&scope))
        {
            self.sink.message(
                MessageLevel::Warning,
                "Reconcile was refused: the selected batch changed after this action was queued. Nothing was sent.",
            );
            return;
        }
        let Ok(key) = ObjectKey::new(item.0.clone()) else {
            self.sink.message(
                MessageLevel::Warning,
                "Reconcile was refused: the item key is not valid.",
            );
            return;
        };
        let snapshot = engine.snapshot_key(&key).ok().flatten();
        let Some(snapshot) = snapshot else {
            self.sink.message(
                MessageLevel::Warning,
                "Reconcile was refused: the item is not in the durable manifest.",
            );
            return;
        };
        if !uncertain(snapshot.status) {
            self.sink.message(
                MessageLevel::Info,
                format!(
                    "{} is {} and is not an uncertain status; reconcile is not needed. No request was made.",
                    key,
                    snapshot.status.as_str()
                ),
            );
            return;
        }
        let history = scope.batch_id.is_empty();
        let source = if history {
            durable_source_for(&self.shared, &key)
        } else {
            source_identity_for(&self.shared, &key)
        };
        if !key_in_prefix(&key, &scope.prefix)
            || !source.is_some_and(|local| local.matches(&snapshot))
        {
            self.sink.message(
                MessageLevel::Warning,
                format!(
                    "{} was not reconciled: the selected local source does not match the durable record. Nothing was sent.",
                    key
                ),
            );
            return;
        }
        if self
            .active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.sink.message(
                MessageLevel::Warning,
                "A transfer is already running; reconcile after it finishes.",
            );
            return;
        }
        self.sink.message(
            MessageLevel::Info,
            format!(
                "Read-only HEAD reconciliation started for {key}. No completion or copy is dispatched; uncertain state is never converted to success without HEAD evidence."
            ),
        );
        if self.sink.current() {
            let result = engine.reconcile(&key).await;
            let resolved = match result {
                Ok(resolved) => Some(resolved),
                Err(error) => {
                    self.sink.message(
                        MessageLevel::Warning,
                        format!(
                            "HEAD could not verify {key}: {error}. No upload or copy was replayed."
                        ),
                    );
                    engine.snapshot_key(&key).ok().flatten()
                }
            };
            if let Some(resolved) = resolved {
                let status = status_from_snapshot(&resolved, engine.config().part_size);
                if history {
                    self.sink.emit(BridgeEvent::ItemStatus(status));
                } else {
                    self.publish(status);
                }
            }
        }
        self.active.store(false, Ordering::SeqCst);
    }

    fn list(&self, _request: ListRequest) {
        self.sink.message(
            MessageLevel::Error,
            "Remote listing is not available: the OSS adapter exposes no ListObjects operation. No cloud request was made and the object list stays empty.",
        );
    }

    fn open_engine(
        &mut self,
        settings: &AppSettings,
        credentials: AccessCredentials,
        auto: bool,
        revision: u64,
    ) -> Result<Arc<Engine>, BridgeError> {
        // Drop the previous engine first: it owns the process-wide manifest
        // lock, and a rebuild must release it before opening the same file.
        self.engine = None;
        let storage = self.options.storage_factory.build(settings, credentials)?;
        let mut config = EngineConfig {
            part_size: settings.part_size_bytes,
            max_concurrent_parts: 2,
            max_concurrent_uploads: settings.concurrency.clamp(1, 16) as usize,
            max_buffer_bytes: settings
                .part_size_bytes
                .saturating_mul(2)
                .saturating_mul(settings.concurrency.clamp(1, 16) as u64),
            upload_class: StorageClass::Standard,
            auto_transition: None,
            exclusive_prefix: None,
            ..EngineConfig::default()
        };
        if settings.exclusive_prefix_enforced {
            config.exclusive_prefix = Some(settings.exclusive_prefix.clone());
            if auto {
                config.auto_transition = Some(self.options.archive_class);
            }
        }
        let storage = Arc::new(ScopedStorage {
            inner: storage,
            authority: self.sink.revision.clone(),
            revision,
            shared: self.shared.clone(),
        });
        let engine =
            Engine::open(storage, &self.options.manifest_path, config).map_err(|error| {
                BridgeError::Other(format!("Could not open the transfer engine: {error}"))
            })?;
        let engine = Arc::new(engine);
        self.engine = Some(engine.clone());
        Ok(engine)
    }

    fn spawn_listener(&self, engine: Arc<Engine>, generation: u64) {
        let weak = Arc::downgrade(&engine);
        let sink = self.sink.clone();
        let shared = self.shared.clone();
        tokio::spawn(async move {
            listen_engine(weak, sink, shared, generation).await;
        });
    }

    fn publish(&self, status: ItemStatus) {
        publish_status(&self.shared, &self.sink, status);
    }
}

async fn listen_engine(
    weak: Weak<Engine>,
    sink: EventSink,
    shared: Arc<Mutex<SharedState>>,
    generation: u64,
) {
    let Some(engine) = weak.upgrade() else {
        return;
    };
    let mut receiver = engine.subscribe();
    drop(engine);
    loop {
        match receiver.recv().await {
            Ok(event) => {
                if !sink.current() || lock(&shared).generation != generation {
                    // The operator changed scope or revoked authorization; do
                    // not let an old engine's events change the current view.
                    break;
                }
                apply_core_event(&event, &shared, &sink)
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                sink.message(
                    MessageLevel::Warning,
                    format!(
                        "The bridge missed {skipped} engine event(s); refreshing durable state from the manifest."
                    ),
                );
                if let Some(engine) = weak.upgrade() {
                    if lock(&shared).generation != generation {
                        break;
                    }
                    let part_size = engine.config().part_size;
                    refresh_snapshots(&engine, part_size, &shared, &sink, generation);
                } else {
                    break;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

fn apply_core_event(event: &CoreEvent, shared: &Arc<Mutex<SharedState>>, sink: &EventSink) {
    match event {
        CoreEvent::ScanCompleted { .. } | CoreEvent::ObjectRegistered { .. } => {}
        CoreEvent::UploadStarted {
            key,
            part_size,
            part_count,
            ..
        } => {
            let _ = part_size;
            let _ = part_count;
            set_phase(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Uploading,
                "Upload started. Parts are scheduled within the configured bound.".to_owned(),
            );
        }
        CoreEvent::PartUploaded {
            key, size, number, ..
        } => {
            let state = lock(shared);
            let total = total_for(&state, key.as_str());
            let attempts = state
                .items
                .get(key.as_str())
                .map(|status| status.attempts)
                .unwrap_or(0);
            let done = state
                .items
                .get(key.as_str())
                .map(|status| status.bytes_done.saturating_add(*size))
                .unwrap_or(*size)
                .min(total);
            let status = ItemStatus {
                id: ItemId::new(key.as_str()),
                phase: ItemPhase::Uploading,
                bytes_done: done,
                bytes_total: total,
                attempts,
                message: format!("Part {number} uploaded."),
                archive: None,
            };
            drop(state);
            publish_status(shared, sink, status);
        }
        CoreEvent::UploadRetry {
            key,
            number,
            attempt,
            delay_millis,
            ..
        } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Uploading,
                format!("Part {number} will retry (attempt {attempt}) after {delay_millis} ms."),
            );
        }
        CoreEvent::UploadPaused {
            key,
            parts_uploaded,
            parts_total,
        } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Paused,
                format!(
                    "Paused after {parts_uploaded} of {parts_total} part(s). Resume continues from durable records."
                ),
            );
        }
        CoreEvent::UploadAmbiguous {
            key,
            stage,
            message,
        } => {
            let stage = match stage {
                objport_core::AmbiguousStage::Complete => "completion",
                objport_core::AmbiguousStage::Transition => "archive copy",
            };
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::RetryPending,
                format!(
                    "{stage} outcome is uncertain: {message}. This is not a failed or unapplied write; retry checks HEAD first and nothing is replayed automatically."
                ),
            );
        }
        CoreEvent::ObjectVerified {
            key, class, sha256, ..
        } => {
            set_verified(
                shared,
                sink,
                key.as_str(),
                format!(
                    "Verified by HEAD in {class}: owned SHA-256 {} matches.",
                    short(sha256.value())
                ),
            );
        }
        CoreEvent::TransitionPending { key, class } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::ArchivePending,
                format!("Archive copy to {class} dispatched; waiting for HEAD reconciliation."),
            );
        }
        CoreEvent::ObjectArchived {
            key,
            class,
            crc_present,
        } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Archived,
                if *crc_present {
                    format!("Archived in {class}; HEAD reconciled with owned metadata and CRC64.")
                } else {
                    format!(
                        "Archived in {class}; HEAD has no CRC64 after the copy, so integrity rests on the owned SHA-256 metadata."
                    )
                },
            );
        }
        CoreEvent::TransitionSkipped { key, class, reason } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::ArchiveSkipped,
                format!(
                    "Kept in Standard instead of {class}: {}.",
                    reason_label(*reason)
                ),
            );
        }
        CoreEvent::UploadFailed { key, message } => {
            let phase = if is_conflict_message(message) {
                ItemPhase::Conflict
            } else {
                ItemPhase::Failed
            };
            set_message(
                shared,
                sink,
                key.as_str(),
                phase,
                if phase == ItemPhase::Conflict {
                    format!("{message}. Nothing was overwritten.")
                } else {
                    message.clone()
                },
            );
        }
        CoreEvent::UploadSkippedRemoteExisting { key, message } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Skipped,
                format!("{message}. The remote object was left untouched."),
            );
        }
        CoreEvent::UploadAborted { key } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Skipped,
                "Upload aborted by the operator; no object was completed.".to_owned(),
            );
        }
        CoreEvent::ObjectRestarted { key } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Pending,
                "A fresh attempt was started for this object.".to_owned(),
            );
        }
        CoreEvent::TransitionFailed { key, message } => {
            set_message(
                shared,
                sink,
                key.as_str(),
                ItemPhase::Verified,
                format!("Archive did not complete; the object remains verified: {message}"),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_upload_batch(
    engine: Arc<Engine>,
    keys: Vec<ObjectKey>,
    concurrency: usize,
    manual_archive: bool,
    archive_class: StorageClass,
    sink: EventSink,
    shared: Arc<Mutex<SharedState>>,
    active: Arc<AtomicBool>,
    generation: u64,
) {
    let queue = Arc::new(Mutex::new(VecDeque::from(keys.clone())));
    let workers = concurrency.clamp(1, 16).min(keys.len().max(1));
    let mut futures = Vec::with_capacity(workers);
    for _ in 0..workers {
        let engine = engine.clone();
        let sink = sink.clone();
        let shared = shared.clone();
        let queue = queue.clone();
        futures.push(async move {
            loop {
                if !sink.current() || lock(&shared).generation != generation {
                    break;
                }
                let key = queue.lock().ok().and_then(|mut queue| queue.pop_front());
                let Some(key) = key else {
                    break;
                };
                seed_from_snapshot(&engine, &key, &shared, &sink);
                let result = engine.upload_key(&key).await;
                if lock(&shared).generation != generation {
                    break;
                }
                let total = total_for(&lock(&shared), key.as_str());
                let phase = match &result {
                    Ok(report) => status_from_report(report, total, None),
                    Err(error) => status_from_error(&key, error, total),
                };
                publish_status(&shared, &sink, phase);
            }
        });
    }
    futures_util::future::join_all(futures).await;

    if !sink.current() || lock(&shared).generation != generation {
        // The scope changed while this batch was in flight. Do not publish a
        // summary or start an archive step for the previous target.
        active.store(false, Ordering::SeqCst);
        return;
    }

    // Durable refresh catches any missed event before the summary is computed.
    refresh_snapshots(
        &engine,
        engine.config().part_size,
        &shared,
        &sink,
        generation,
    );
    let summary = summarize(&shared, &keys);
    let paused = !lock(&shared).paused.is_empty();
    let manual_engine = if !manual_archive {
        drop(engine);
        active.store(false, Ordering::SeqCst);
        None
    } else {
        Some(engine)
    };
    sink.emit(BridgeEvent::BatchFinished {
        succeeded: summary.succeeded,
        failed: summary.failed,
        skipped: summary.skipped,
        uncertain: summary.uncertain,
    });
    sink.emit(BridgeEvent::ConnectionChanged {
        mode: if paused {
            ConnectionMode::Paused
        } else {
            ConnectionMode::Connected
        },
        detail: if paused {
            "Batch stopped with paused items. Resume continues from durable records.".to_owned()
        } else {
            "Batch finished. Durable state was refreshed from the manifest.".to_owned()
        },
    });

    if let Some(engine) = manual_engine {
        if engine.config().exclusive_prefix.is_none() {
            sink.message(
                MessageLevel::Warning,
                "Uploads finished, but the requested archive was not attempted because no externally enforced exclusive prefix is configured.",
            );
            drop(engine);
            active.store(false, Ordering::SeqCst);
        } else {
            let verified: Vec<ObjectKey> = {
                let state = lock(&shared);
                keys.iter()
                    .filter(|key| {
                        state
                            .items
                            .get(key.as_str())
                            .is_some_and(|status| status.phase == ItemPhase::Verified)
                    })
                    .filter(|key| {
                        // Only files from this accepted batch whose selected
                        // local identity is unchanged may be archived.
                        engine
                            .snapshot_key(key)
                            .ok()
                            .flatten()
                            .is_some_and(|snapshot| {
                                state
                                    .batch_sources
                                    .get(key.as_str())
                                    .is_some_and(|local| local.matches(&snapshot))
                            })
                    })
                    .cloned()
                    .collect()
            };
            archive_keys(
                engine,
                verified,
                archive_class,
                concurrency,
                sink.clone(),
                shared.clone(),
                active.clone(),
                Some("manual"),
                generation,
            )
            .await;
        }
    }
}

async fn run_retry_batch(
    engine: Arc<Engine>,
    keys: Vec<ObjectKey>,
    concurrency: usize,
    sink: EventSink,
    shared: Arc<Mutex<SharedState>>,
    active: Arc<AtomicBool>,
    generation: u64,
) {
    let queue = Arc::new(Mutex::new(VecDeque::from(keys.clone())));
    let workers = concurrency.clamp(1, 16).min(keys.len().max(1));
    let mut futures = Vec::with_capacity(workers);
    for _ in 0..workers {
        let engine = engine.clone();
        let sink = sink.clone();
        let shared = shared.clone();
        let queue = queue.clone();
        futures.push(async move {
            loop {
                if !sink.current() || lock(&shared).generation != generation {
                    break;
                }
                let key = queue.lock().ok().and_then(|mut queue| queue.pop_front());
                let Some(key) = key else {
                    break;
                };
                let snapshot = engine.snapshot_key(&key).ok().flatten();
                let total = total_for(&lock(&shared), key.as_str());
                // Retry may only touch selected files still bound to the
                // accepted batch and unchanged on disk. This keeps a changed
                // RAW or an old manifest row from another folder out of a
                // retry that was queued for this batch.
                let in_batch = lock(&shared).last_batch.iter().any(|key_text| key_text == key.as_str());
                let identity_ok = snapshot
                    .as_ref()
                    .is_some_and(|snapshot| source_identity_for(&shared, &key).is_some_and(|local| local.matches(snapshot)));
                if !in_batch || !identity_ok {
                    set_message(
                        &shared,
                        &sink,
                        key.as_str(),
                        ItemPhase::Failed,
                        "Retry was refused: this object is not part of the accepted batch or its local source identity changed. Nothing was sent."
                            .to_owned(),
                    );
                    continue;
                }
                match snapshot {
                    None => set_message(
                        &shared,
                        &sink,
                        key.as_str(),
                        ItemPhase::Failed,
                        "Retry could not find this object in the durable manifest.".to_owned(),
                    ),
                    // A legacy HEAD/Complete collision is reopened by core with a
                    // fresh HEAD; do not mark it as Conflict and do not restart
                    // its tracked upload here.
                    Some(snapshot) if is_conflict_message(
                        &snapshot.last_error.clone().unwrap_or_default(),
                        ) &&
                        !is_legacy_collision_failure(
                            &key,
                            &snapshot.last_error.clone().unwrap_or_default(),
                        ) =>
                    {
                        set_message(
                            &shared,
                            &sink,
                            key.as_str(),
                            ItemPhase::Conflict,
                            "Retry refused: this key conflicts with an object ObjPort does not own. Nothing was overwritten.".to_owned(),
                        );
                    }
                    Some(snapshot) => match snapshot.status {
                        ObjectStatus::CompleteUncertain => match engine.reconcile(&key).await {
                            Ok(resolved) if resolved.status == ObjectStatus::Verified => {
                                set_verified(
                                    &shared,
                                    &sink,
                                    key.as_str(),
                                    "Retry reconciled an uncertain completion with HEAD: the object is verified.".to_owned(),
                                );
                            }
                            Ok(resolved) => {
                                publish_status(
                                    &shared,
                                    &sink,
                                    status_from_snapshot(&resolved, engine.config().part_size),
                                );
                            }
                            Err(error) => set_uncertain_from_error(
                                &shared,
                                &sink,
                                &key,
                                &error,
                                total,
                            ),
                        },
                        ObjectStatus::TransitionPending | ObjectStatus::TransitionUncertain => {
                            match engine.reconcile(&key).await {
                                Ok(resolved) => publish_status(
                                    &shared,
                                    &sink,
                                    status_from_snapshot(&resolved, engine.config().part_size),
                                ),
                                Err(error) => set_uncertain_from_error(
                                    &shared,
                                    &sink,
                                    &key,
                                    &error,
                                    total,
                                ),
                            }
                        }
                        ObjectStatus::Failed
                            if snapshot.last_error.as_deref().is_some_and(|message| {
                                is_legacy_collision_failure(&key, message)
                            }) =>
                        {
                            // Let core reopen this row with a fresh HEAD instead
                            // of eager abort/restart.
                            seed_from_snapshot(&engine, &key, &shared, &sink);
                            let result = engine.upload_key(&key).await;
                            let status = match &result {
                                Ok(report) => status_from_report(report, total, None),
                                Err(error) => status_from_error(&key, error, total),
                            };
                            publish_status(&shared, &sink, status);
                        }
                        ObjectStatus::Failed | ObjectStatus::Aborted => {
                            match engine.restart_key(&key).await {
                                Ok(true) => {
                                    seed_from_snapshot(&engine, &key, &shared, &sink);
                                    let result = engine.upload_key(&key).await;
                                    let status = match &result {
                                        Ok(report) => {
                                            status_from_report(report, total, None)
                                        }
                                        Err(error) => status_from_error(&key, error, total),
                                    };
                                    publish_status(&shared, &sink, status);
                                }
                                Ok(false) => set_message(
                                    &shared,
                                    &sink,
                                    key.as_str(),
                                    ItemPhase::Pending,
                                    "Nothing was restarted; the durable record changed.".to_owned(),
                                ),
                                Err(error) => set_uncertain_from_error(
                                    &shared,
                                    &sink,
                                    &key,
                                    &error,
                                    total,
                                ),
                            }
                        }
                        _ => {
                            seed_from_snapshot(&engine, &key, &shared, &sink);
                            let result = engine.upload_key(&key).await;
                            let status = match &result {
                                Ok(report) => status_from_report(report, total, None),
                                Err(error) => status_from_error(&key, error, total),
                            };
                            publish_status(&shared, &sink, status);
                        }
                    },
                }
            }
        });
    }
    futures_util::future::join_all(futures).await;
    if !sink.current() || lock(&shared).generation != generation {
        active.store(false, Ordering::SeqCst);
        return;
    }
    refresh_snapshots(
        &engine,
        engine.config().part_size,
        &shared,
        &sink,
        generation,
    );
    let summary = summarize(&shared, &keys);
    sink.emit(BridgeEvent::BatchFinished {
        succeeded: summary.succeeded,
        failed: summary.failed,
        skipped: summary.skipped,
        uncertain: summary.uncertain,
    });
    let paused = !lock(&shared).paused.is_empty();
    sink.emit(BridgeEvent::ConnectionChanged {
        mode: if paused {
            ConnectionMode::Paused
        } else {
            ConnectionMode::Connected
        },
        detail: "Retry finished; durable state was refreshed from the manifest.".to_owned(),
    });
    active.store(false, Ordering::SeqCst);
}

#[allow(clippy::too_many_arguments)]
async fn archive_keys(
    engine: Arc<Engine>,
    keys: Vec<ObjectKey>,
    class: StorageClass,
    concurrency: usize,
    sink: EventSink,
    shared: Arc<Mutex<SharedState>>,
    active: Arc<AtomicBool>,
    label: Option<&'static str>,
    generation: u64,
) {
    let queue = Arc::new(Mutex::new(VecDeque::from(keys.clone())));
    let workers = concurrency.clamp(1, 16).min(keys.len().max(1));
    let mut futures = Vec::with_capacity(workers);
    for _ in 0..workers {
        let engine = engine.clone();
        let sink = sink.clone();
        let shared = shared.clone();
        let queue = queue.clone();
        futures.push(async move {
            loop {
                // A generation change revokes the exclusive-prefix
                // authorization; do not start another copy under it.
                if !sink.current() || lock(&shared).generation != generation {
                    break;
                }
                let key = queue.lock().ok().and_then(|mut queue| queue.pop_front());
                let Some(key) = key else {
                    break;
                };
                set_message(
                    &shared,
                    &sink,
                    key.as_str(),
                    ItemPhase::ArchivePending,
                    format!("Archive copy to {class} requested; no success is claimed until HEAD confirms it."),
                );
                // Re-check the ownership/selection binding at the dispatch
                // boundary: a verified record from another folder or a file
                // edited after acceptance must never be copied under this
                // authorization.
                let local = source_identity_for(&shared, &key);
                let current = engine.snapshot_key(&key).ok().flatten();
                let still_bound = tokio::task::spawn_blocking(move || local.zip(current).is_some_and(|(local, snapshot)| {
                    snapshot.status == ObjectStatus::Verified && local.matches(&snapshot)
                        && (snapshot.fingerprint.size > crate::settings::ARCHIVE_COPY_MAX_BYTES
                            || snapshot.sha256.as_ref().is_some_and(|sha| local.matches_file(sha)))
                })).await.unwrap_or(false);
                if !sink.current() {
                    break;
                }
                if !still_bound {
                    set_message(
                        &shared,
                        &sink,
                        key.as_str(),
                        ItemPhase::Verified,
                        "Archive was not performed: the durable record, local source identity or batch selection changed. Nothing was copied."
                            .to_owned(),
                    );
                    continue;
                }
                match engine.transition_key(&key, class).await {
                    Ok(report) => {
                        let status = match report.outcome {
                            TransitionOutcome::Archived | TransitionOutcome::AlreadyArchived => {
                                phase_status(
                                    &shared,
                                    key.as_str(),
                                    ItemPhase::Archived,
                                    format!(
                                        "Archived in {class}; HEAD reconciled. {}",
                                        match report.crc_after_copy {
                                            Some(true) => "CRC64 present.",
                                            Some(false) => "No CRC64 after copy; SHA-256 metadata is the owned evidence.",
                                            None => "Copy result had no CRC64 evidence.",
                                        }
                                    ),
                                )
                            }
                            TransitionOutcome::NotEligible(reason) => phase_status(
                                &shared,
                                key.as_str(),
                                ItemPhase::ArchiveSkipped,
                                format!(
                                    "Kept in Standard: {}.",
                                    reason_label(reason)
                                ),
                            ),
                        };
                        publish_status(&shared, &sink, status);
                    }
                    Err(error) => {
                        let status = match &error {
                            CoreError::Ambiguous(message) => phase_status(
                                &shared,
                                key.as_str(),
                                ItemPhase::ArchivePending,
                                format!(
                                    "Archive outcome is uncertain: {message}. No success is claimed; retry reconciles with HEAD and does not replay the copy blindly."
                                ),
                            ),
                            other => phase_status(
                                &shared,
                                key.as_str(),
                                ItemPhase::Verified,
                                format!(
                                    "Archive was not performed; the object remains verified: {other}"
                                ),
                            ),
                        };
                        publish_status(&shared, &sink, status);
                    }
                }
            }
        });
    }
    futures_util::future::join_all(futures).await;
    if !sink.current() || lock(&shared).generation != generation {
        sink.message(MessageLevel::Warning, "Archive stopped starting new copies because settings changed. Requests already handed to storage may have finished.");
        drop(engine);
        active.store(false, Ordering::SeqCst);
        return;
    }
    refresh_snapshots(
        &engine,
        engine.config().part_size,
        &shared,
        &sink,
        generation,
    );
    let archived = keys
        .iter()
        .filter(|key| {
            lock(&shared)
                .items
                .get(key.as_str())
                .is_some_and(|status| status.phase == ItemPhase::Archived)
        })
        .count();
    sink.message(
        MessageLevel::Info,
        match label {
            Some(kind) => format!(
                "Manual {kind} archive finished: {archived} of {} selected object(s) archived; the rest remain in Standard or need attention.",
                keys.len()
            ),
            None => format!(
                "Archive finished: {archived} of {} selected object(s) archived; the rest remain in Standard or need attention.",
                keys.len()
            ),
        },
    );
    active.store(false, Ordering::SeqCst);
}

fn seed_from_snapshot(
    engine: &Engine,
    key: &ObjectKey,
    shared: &Arc<Mutex<SharedState>>,
    sink: &EventSink,
) {
    if !is_selected_key(shared, key.as_str()) {
        return;
    }
    if let Ok(Some(snapshot)) = engine.snapshot_key(key) {
        publish_status(
            shared,
            sink,
            status_from_snapshot(&snapshot, engine.config().part_size),
        );
    }
}

fn refresh_snapshots(
    engine: &Engine,
    part_size: u64,
    shared: &Arc<Mutex<SharedState>>,
    sink: &EventSink,
    generation: u64,
) {
    if lock(shared).generation != generation {
        return;
    }
    match engine.snapshot() {
        Ok(snapshots) => {
            for snapshot in snapshots {
                // A refresh must only refresh the selected batch. Rows from
                // another folder or an older authorization never enter this
                // view merely because they share the target scope.
                if !is_selected_key(shared, snapshot.key.as_str()) {
                    continue;
                }
                if let Some(local) = source_identity_for(shared, &snapshot.key) {
                    if !local.matches(&snapshot) {
                        continue;
                    }
                }
                publish_status(shared, sink, status_from_snapshot(&snapshot, part_size));
            }
        }
        Err(error) => sink.message(
            MessageLevel::Warning,
            format!("Could not refresh durable state: {error}"),
        ),
    }
}

/// True when `key` belongs to the accepted batch. A bridge with no accepted
/// batch has no selected keys, so a stray listener cannot invent one.
fn is_selected_key(shared: &Arc<Mutex<SharedState>>, key: &str) -> bool {
    let state = lock(shared);
    state.last_batch.iter().any(|selected| selected == key)
}

fn source_identity_for(
    shared: &Arc<Mutex<SharedState>>,
    key: &ObjectKey,
) -> Option<SourceIdentity> {
    lock(shared).batch_sources.get(key.as_str()).cloned()
}

fn durable_source_for(shared: &Arc<Mutex<SharedState>>, key: &ObjectKey) -> Option<SourceIdentity> {
    lock(shared).durable_sources.get(key.as_str()).cloned()
}

fn same_target(left: &ScopeToken, right: &ScopeToken) -> bool {
    left.bucket == right.bucket
        && left.region == right.region
        && left.prefix == right.prefix
        && left.access_key_id == right.access_key_id
        && left.revision == right.revision
        && left.exclusive_prefix.trim_end_matches('/')
            == right.exclusive_prefix.trim_end_matches('/')
        && left.exclusive_prefix_enforced == right.exclusive_prefix_enforced
}

fn scope_matches_settings(scope: &ScopeToken, settings: &AppSettings) -> bool {
    scope.bucket == settings.bucket
        && scope.region == settings.region
        && scope.prefix == settings.prefix
        && scope.access_key_id == settings.access_key_id
        && scope.exclusive_prefix.trim_end_matches('/')
            == settings.exclusive_prefix.trim_end_matches('/')
        && scope.exclusive_prefix_enforced == settings.exclusive_prefix_enforced
}

fn uncertain(status: ObjectStatus) -> bool {
    matches!(
        status,
        ObjectStatus::CompleteUncertain
            | ObjectStatus::TransitionPending
            | ObjectStatus::TransitionUncertain
    )
}

fn key_in_prefix(key: &ObjectKey, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    prefix.is_empty()
        || key
            .as_str()
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(crate) fn status_from_snapshot(snapshot: &ObjectSnapshot, part_size: u64) -> ItemStatus {
    let total = snapshot.fingerprint.size;
    let (phase, message) = match snapshot.status {
        ObjectStatus::Pending => (ItemPhase::Pending, "Registered but not started.".to_owned()),
        ObjectStatus::Uploading => (
            ItemPhase::Uploading,
            format!(
                "Durable progress: {} of {} part(s).",
                snapshot.parts_uploaded, snapshot.parts_total
            ),
        ),
        ObjectStatus::Paused => (
            ItemPhase::Paused,
            format!(
                "Paused after {} of {} part(s). Resume continues from durable records.",
                snapshot.parts_uploaded, snapshot.parts_total
            ),
        ),
        ObjectStatus::CompleteUncertain => (
            ItemPhase::RetryPending,
            "Completion outcome is uncertain. This is not a failed or unapplied write; retry checks HEAD first."
                .to_owned(),
        ),
        ObjectStatus::Verified => (
            ItemPhase::Verified,
            "Verified by durable state and HEAD evidence.".to_owned(),
        ),
        ObjectStatus::TransitionPending => (
            ItemPhase::ArchivePending,
            "Archive copy is pending; waiting for HEAD reconciliation.".to_owned(),
        ),
        ObjectStatus::TransitionUncertain => (
            ItemPhase::ArchivePending,
            "Archive outcome is uncertain; retry reconciles with HEAD and does not replay the copy blindly."
                .to_owned(),
        ),
        ObjectStatus::Archived => (
            ItemPhase::Archived,
            format!(
                "Archived in {}.",
                snapshot
                    .transition_class
                    .or(snapshot.storage_class)
                    .map(|class| class.as_str())
                    .unwrap_or("the archive class")
            ),
        ),
        ObjectStatus::TransitionNotEligible => (
            ItemPhase::ArchiveSkipped,
            format!(
                "Kept in Standard: {}.",
                snapshot
                    .transition_reason
                    .map(reason_label)
                    .unwrap_or("the transition is not eligible")
            ),
        ),
        ObjectStatus::Failed => {
            let detail = snapshot
                .last_error
                .clone()
                .unwrap_or_else(|| "no detail".to_owned());
            if is_conflict_message(&detail) {
                (
                    ItemPhase::Conflict,
                    format!("{detail}. Nothing was overwritten."),
                )
            } else {
                (ItemPhase::Failed, detail)
            }
        }
        ObjectStatus::Aborted => (
            ItemPhase::Skipped,
            "Aborted; no object was completed.".to_owned(),
        ),
        ObjectStatus::SkippedRemoteExisting => (
            ItemPhase::Skipped,
            snapshot
                .last_error
                .clone()
                .unwrap_or_else(|| "Remote key already exists; nothing was overwritten.".to_owned()),
        ),
    };
    let bytes_done = if snapshot.status == ObjectStatus::Verified
        || snapshot.status == ObjectStatus::Archived
        || snapshot.status == ObjectStatus::TransitionNotEligible
        || (snapshot.parts_total > 0 && snapshot.parts_uploaded >= snapshot.parts_total)
    {
        total
    } else {
        (snapshot.parts_uploaded as u64)
            .saturating_mul(part_size)
            .min(total)
    };
    ItemStatus {
        id: ItemId::new(snapshot.key.as_str()),
        phase,
        bytes_done,
        bytes_total: total,
        attempts: 0,
        message,
        archive: None,
    }
}

fn status_from_report(
    report: &UploadReport,
    total: u64,
    previous: Option<&ItemStatus>,
) -> ItemStatus {
    let (phase, message) = if let Some(transition) = &report.transition {
        match transition.outcome {
            TransitionOutcome::Archived | TransitionOutcome::AlreadyArchived => (
                ItemPhase::Archived,
                format!(
                    "Uploaded, verified and archived in {}; HEAD reconciled.",
                    transition.class
                ),
            ),
            TransitionOutcome::NotEligible(reason) => (
                ItemPhase::ArchiveSkipped,
                format!(
                    "Uploaded and verified; kept in Standard: {}.",
                    reason_label(reason)
                ),
            ),
        }
    } else {
        match report.status {
            ObjectStatus::Verified => (
                ItemPhase::Verified,
                "Upload verified by HEAD against owned size, metadata and checksum.".to_owned(),
            ),
            ObjectStatus::Archived => (
                ItemPhase::Archived,
                "Archived; durable state and HEAD agree.".to_owned(),
            ),
            ObjectStatus::TransitionNotEligible => (
                ItemPhase::ArchiveSkipped,
                "Uploaded and verified; kept in Standard.".to_owned(),
            ),
            ObjectStatus::Paused => (
                ItemPhase::Paused,
                "Paused; resume continues from durable records.".to_owned(),
            ),
            ObjectStatus::CompleteUncertain => (
                ItemPhase::RetryPending,
                "Completion outcome is uncertain; retry checks HEAD first.".to_owned(),
            ),
            ObjectStatus::TransitionPending | ObjectStatus::TransitionUncertain => (
                ItemPhase::ArchivePending,
                "Archive is pending or uncertain; HEAD reconciliation is required.".to_owned(),
            ),
            ObjectStatus::Failed => (
                ItemPhase::Failed,
                "The engine reported a terminal failure.".to_owned(),
            ),
            ObjectStatus::Aborted => (ItemPhase::Skipped, "Aborted.".to_owned()),
            _ => (
                ItemPhase::Uploading,
                "The upload is still in progress.".to_owned(),
            ),
        }
    };
    ItemStatus {
        id: ItemId::new(report.key.as_str()),
        phase,
        bytes_done: if matches!(
            phase,
            ItemPhase::Verified | ItemPhase::Archived | ItemPhase::ArchiveSkipped
        ) {
            total
        } else {
            previous.map(|status| status.bytes_done).unwrap_or(0)
        },
        bytes_total: total,
        attempts: previous.map(|status| status.attempts).unwrap_or(0),
        message,
        archive: None,
    }
}

pub(crate) fn status_from_error(key: &ObjectKey, error: &CoreError, total: u64) -> ItemStatus {
    match error {
        CoreError::Ambiguous(message) => ItemStatus {
            id: ItemId::new(key.as_str()),
            phase: ItemPhase::RetryPending,
            bytes_done: 0,
            bytes_total: total,
            attempts: 0,
            message: format!(
                "Outcome uncertain: {message}. This is not a failed or unapplied write; retry checks HEAD first and nothing is replayed automatically."
            ),
            archive: None,
        },
        CoreError::Storage(StorageError::AlreadyExists { .. } | StorageError::Conflict { .. })
        | CoreError::Manifest(_)
            if is_conflict_message(&error.to_string()) =>
        {
            ItemStatus {
                id: ItemId::new(key.as_str()),
                phase: ItemPhase::Conflict,
                bytes_done: 0,
                bytes_total: total,
                attempts: 0,
                message: format!("{error}. Nothing was overwritten."),
                archive: None,
            }
        }
        CoreError::SkippedRemoteExisting { .. } => ItemStatus {
            id: ItemId::new(key.as_str()),
            phase: ItemPhase::Skipped,
            bytes_done: 0,
            bytes_total: total,
            attempts: 0,
            message: format!("{error}. The remote object was left untouched."),
            archive: None,
        },
        CoreError::Storage(StorageError::Transient { .. }) => ItemStatus {
            id: ItemId::new(key.as_str()),
            phase: ItemPhase::RetryPending,
            bytes_done: 0,
            bytes_total: total,
            attempts: 0,
            message: format!(
                "Temporary transfer failure: {error}. The write may still be in progress or completed; retry checks durable and remote state before continuing."
            ),
            archive: None,
        },
        _ => ItemStatus {
            id: ItemId::new(key.as_str()),
            phase: ItemPhase::Failed,
            bytes_done: 0,
            bytes_total: total,
            attempts: 0,
            message: error.to_string(),
            archive: None,
        },
    }
}

fn set_uncertain_from_error(
    shared: &Arc<Mutex<SharedState>>,
    sink: &EventSink,
    key: &ObjectKey,
    error: &CoreError,
    _total: u64,
) {
    let message = match error {
        CoreError::Ambiguous(message) => format!(
            "Reconciliation is still uncertain: {message}. Nothing is replayed; inspect with a later HEAD check."
        ),
        CoreError::Storage(StorageError::Transient { .. }) => format!(
            "Temporary failure while reconciling: {error}. The remote write may still be in progress; do not assume it failed."
        ),
        _ => format!("Retry could not complete safely: {error}. No success is claimed."),
    };
    set_message(shared, sink, key.as_str(), ItemPhase::RetryPending, message);
}

fn set_phase(
    shared: &Arc<Mutex<SharedState>>,
    sink: &EventSink,
    key: &str,
    phase: ItemPhase,
    message: String,
) {
    let status = phase_status(shared, key, phase, message);
    publish_status(shared, sink, status);
}

fn set_message(
    shared: &Arc<Mutex<SharedState>>,
    sink: &EventSink,
    key: &str,
    phase: ItemPhase,
    message: String,
) {
    let status = phase_status(shared, key, phase, message);
    publish_status(shared, sink, status);
}

fn set_verified(shared: &Arc<Mutex<SharedState>>, sink: &EventSink, key: &str, message: String) {
    let mut status = phase_status(shared, key, ItemPhase::Verified, message);
    status.bytes_done = status.bytes_total;
    publish_status(shared, sink, status);
}

fn phase_status(
    shared: &Arc<Mutex<SharedState>>,
    key: &str,
    phase: ItemPhase,
    message: String,
) -> ItemStatus {
    let state = lock(shared);
    let total = total_for(&state, key);
    let previous = state.items.get(key);
    let done = if matches!(
        phase,
        ItemPhase::Verified | ItemPhase::Archived | ItemPhase::ArchiveSkipped
    ) {
        total
    } else {
        previous.map(|status| status.bytes_done).unwrap_or(0)
    };
    ItemStatus {
        id: ItemId::new(key),
        phase,
        bytes_done: done.min(total),
        bytes_total: total,
        attempts: previous.map(|status| status.attempts).unwrap_or(0),
        message,
        archive: None,
    }
}

fn publish_status(shared: &Arc<Mutex<SharedState>>, sink: &EventSink, status: ItemStatus) {
    {
        let mut state = lock(shared);
        if !sink.matches_generation(state.generation)
            || !state.batch_sources.contains_key(&status.id.0)
        {
            return;
        }
        if status.phase == ItemPhase::Paused {
            state.paused.insert(status.id.0.clone());
        } else {
            state.paused.remove(status.id.0.as_str());
        }
        state.items.insert(status.id.0.clone(), status.clone());
    }
    sink.emit(BridgeEvent::ItemStatus(status));
}

fn total_for(state: &SharedState, key: &str) -> u64 {
    state
        .items
        .get(key)
        .map(|status| status.bytes_total)
        .or_else(|| state.sizes.get(key).copied())
        .unwrap_or(0)
}

fn summarize(shared: &Arc<Mutex<SharedState>>, keys: &[ObjectKey]) -> Summary {
    let state = lock(shared);
    let mut summary = Summary::default();
    for key in keys {
        match state.items.get(key.as_str()).map(|status| status.phase) {
            Some(ItemPhase::Verified)
            | Some(ItemPhase::Archived)
            | Some(ItemPhase::ArchiveSkipped) => summary.succeeded += 1,
            Some(ItemPhase::Failed) | Some(ItemPhase::Conflict) => summary.failed += 1,
            Some(ItemPhase::Skipped) | Some(ItemPhase::Paused) => summary.skipped += 1,
            Some(ItemPhase::RetryPending)
            | Some(ItemPhase::ArchivePending)
            | Some(ItemPhase::Uploading)
            | Some(ItemPhase::Verifying)
            | Some(ItemPhase::Pending)
            | None => summary.uncertain += 1,
        }
    }
    summary
}

#[derive(Default)]
struct Summary {
    succeeded: usize,
    failed: usize,
    skipped: usize,
    uncertain: usize,
}

fn is_conflict_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("already exists and is not owned")
        || lower.contains("foreign identity")
        || lower.contains("already exists") && lower.contains("not owned")
        || lower.contains("filealreadyexists")
}

pub(crate) fn reason_label(reason: TransitionReason) -> &'static str {
    match reason {
        TransitionReason::Oversize => "it exceeds the same-key copy size limit",
        TransitionReason::UnsupportedClass => "the adapter does not support that archive class",
        TransitionReason::SameKeyUnsupported => {
            "the adapter cannot perform a guarded same-key copy"
        }
        TransitionReason::MissingCapability => {
            "the adapter did not supply a usable transition capability"
        }
    }
}

fn short(value: &str) -> String {
    if value.len() > 16 {
        format!("{}...", &value[..16])
    } else {
        value.to_owned()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn uuid_like_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    format!("batch-{millis}")
}

/// Path of the durable manifest for a given settings path. Kept public so an
/// integrator can place both files deliberately.
pub fn manifest_path_for(_settings_path: &Path) -> PathBuf {
    default_manifest_path()
}

/// Test-only access to the translation functions. They are private on purpose:
/// production callers must go through the bridge so every status is published
/// exactly once. Tests may call them directly to prove the mapping without
/// fabricating a broadcaster lag.
#[cfg(test)]
pub(crate) mod tests_support {
    pub(crate) use super::{reason_label, status_from_error, status_from_snapshot};

    /// Count phases the same way [`super::summarize`] does, but from an explicit
    /// list so tests need no `SharedState`.
    pub(crate) fn summarize_phases(phases: &[super::ItemPhase]) -> (usize, usize, usize, usize) {
        let mut summary = (0, 0, 0, 0);
        for phase in phases {
            match phase {
                super::ItemPhase::Verified
                | super::ItemPhase::Archived
                | super::ItemPhase::ArchiveSkipped => summary.0 += 1,
                super::ItemPhase::Failed | super::ItemPhase::Conflict => summary.1 += 1,
                super::ItemPhase::Skipped | super::ItemPhase::Paused => summary.2 += 1,
                super::ItemPhase::RetryPending
                | super::ItemPhase::ArchivePending
                | super::ItemPhase::Uploading
                | super::ItemPhase::Verifying
                | super::ItemPhase::Pending => summary.3 += 1,
            }
        }
        summary
    }
}
