use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{broadcast, Mutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::checksum::{Checksum, ChecksumAlgorithm};
use crate::error::{Error, Result};
use crate::manifest::{
    AttemptStatus, Manifest, ObjectRecord, ObjectSnapshot, ObjectStatus, PartPlan, PartRecord,
    PartStatus, ScanPersist, TransitionReason, UploadAttempt,
};
use crate::scan::{FileFingerprint, ScanPlan, ScanPlanner, SelectedFile};
use crate::storage::{
    AbortRequest, CompleteRequest, CreateEligibility, ExistingObject, HeadObject, HeadRequest,
    InitiateRequest, ListPartsRequest, ObjectKey, PartInfo, PortableMetadata, PrepareRequest,
    RemoteHeadDetails, StorageClass, StorageError, StorageHandle, Target, TransitionRequest,
};

#[cfg(test)]
mod tests;

const MIN_PART_SIZE: u64 = 100 * 1024;
const MAX_PART_SIZE: u64 = 5 * 1024 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;
const EVENT_CHANNEL_CAPACITY: usize = 1024;
const COLLISION_HEAD_TIMEOUT: Duration = Duration::from_secs(2);
const REMOTE_EXISTS: &str = "target object already exists and is not owned by this attempt";

/// Exact durable `last_error` markers written by older builds for a remote-key
/// collision. These are the only Failed rows that may be reopened with a fresh
/// HEAD; generic failures (checksum, source, transition, permission) keep their
/// existing behavior.
pub fn is_legacy_collision_failure(key: &ObjectKey, message: &str) -> bool {
    message == REMOTE_EXISTS
        || message == "target object exists with a foreign identity before Complete"
        || message.strip_prefix("storage error: object already exists: ") == Some(key.as_str())
        || message.strip_prefix("Complete rejected: object already exists: ") == Some(key.as_str())
}

fn remote_existing_error(message: &str, head: Option<&HeadObject>) -> Error {
    Error::SkippedRemoteExisting {
        message: message.into(),
        details: head.map(RemoteHeadDetails::from_head).unwrap_or_default(),
    }
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// Part size in bytes. Memory is bounded by
    /// `part_size * max_concurrent_parts * max_concurrent_uploads <=
    /// max_buffer_bytes`.
    pub part_size: u64,
    pub max_concurrent_parts: usize,
    /// How many different keys may upload at the same time.
    pub max_concurrent_uploads: usize,
    pub max_buffer_bytes: u64,
    pub max_retries: u32,
    pub retry_base_delay: Duration,
    pub retry_max_delay: Duration,
    /// Default upload class used by [`Engine::scan`] and by the legacy
    /// [`Engine::upload_key`] entry point. A non-Standard value selects a
    /// direct upload; explicit callers should prefer [`UploadMode`].
    pub upload_class: StorageClass,
    /// Default automatic transition target for [`UploadMode::StandardVerify`]
    /// after a verified Standard upload. Manual transitions use
    /// [`Engine::transition_key_confirmed`].
    pub auto_transition: Option<StorageClass>,
    /// Legacy optional key prefix retained for source compatibility.
    ///
    /// Transitions no longer require or consult this value. New callers must
    /// rely on the adapter's guarded copy and explicit app confirmation instead.
    pub exclusive_prefix: Option<String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            part_size: 8 * 1024 * 1024,
            max_concurrent_parts: 2,
            max_concurrent_uploads: 2,
            max_buffer_bytes: 128 * 1024 * 1024,
            max_retries: 3,
            retry_base_delay: Duration::from_millis(200),
            retry_max_delay: Duration::from_secs(5),
            upload_class: StorageClass::Standard,
            auto_transition: None,
            exclusive_prefix: None,
        }
    }
}

/// How an upload reaches its durable storage class.
///
/// All modes use the same multipart, create-only, per-part CRC64/XZ and
/// whole-object verification pipeline. The mode only selects the create class
/// and whether a verified Standard upload may be converted to a target class.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UploadMode {
    /// Upload to Standard, verify integrity, then optionally convert to the
    /// configured automatic transition target.
    #[default]
    StandardVerify,
    /// Upload directly to the chosen class and verify integrity in that class.
    /// The class must be advertised by the adapter's `direct_classes`.
    DirectTarget(StorageClass),
    /// Upload to Standard and never convert. Use for hot/tiered or external
    /// data that must not be archived automatically.
    StandardLifecycle,
}

/// Options for the extensible upload entry point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadOptions {
    pub mode: UploadMode,
    /// Optional automatic transition target for [`UploadMode::StandardVerify`].
    /// `None` falls back to [`EngineConfig::auto_transition`].
    pub auto_transition: Option<StorageClass>,
}

impl UploadOptions {
    pub const fn new(mode: UploadMode) -> Self {
        Self {
            mode,
            auto_transition: None,
        }
    }
}

/// What the application knows about the source object's ACL.
///
/// OSS `CopyObject` resets the destination object ACL to the bucket default.
/// The adapter does not expose object ACL reads. An object this application
/// uploaded itself never set an ACL, so its inherited bucket-default ACL is
/// preserved by that reset. An object with any other or unknown ACL provenance
/// cannot be copied without risking a silent exposure change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionAclKnowledge {
    KnownInheritedBucketDefault,
    Unknown,
}

/// What the application knows about metadata preservation for a copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionMetadataKnowledge {
    /// The source is an app-owned upload whose portable SHA-256 and attempt
    /// token are compatible with the adapter's explicit REPLACE metadata.
    PortableMetadataPreserved,
    Unknown,
}

/// Explicit app confirmation required before a manual class transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManualTransitionConfirmation {
    /// The user explicitly selected and confirmed this key/class action.
    pub user_confirmed: bool,
    pub acl: TransitionAclKnowledge,
    pub metadata: TransitionMetadataKnowledge,
}

impl ManualTransitionConfirmation {
    /// Confirmation for an object this application uploaded and never assigned
    /// a custom ACL. Such an object inherits the bucket-default ACL, which is
    /// also the ACL a same-key copy will produce.
    pub const fn app_owned_confirmed() -> Self {
        Self {
            user_confirmed: true,
            acl: TransitionAclKnowledge::KnownInheritedBucketDefault,
            metadata: TransitionMetadataKnowledge::PortableMetadataPreserved,
        }
    }

    pub const fn new(
        user_confirmed: bool,
        acl: TransitionAclKnowledge,
        metadata: TransitionMetadataKnowledge,
    ) -> Self {
        Self {
            user_confirmed,
            acl,
            metadata,
        }
    }

    fn validate(&self) -> Result<()> {
        if !self.user_confirmed {
            return Err(Error::Capability(
                "manual transitions require explicit user confirmation".into(),
            ));
        }
        if self.acl != TransitionAclKnowledge::KnownInheritedBucketDefault {
            return Err(Error::Capability(
                "source ACL is not known to be inherited from the bucket default; a same-key copy would reset it and could broaden exposure".into(),
            ));
        }
        if self.metadata != TransitionMetadataKnowledge::PortableMetadataPreserved {
            return Err(Error::Capability(
                "source metadata cannot be preserved by the guarded copy".into(),
            ));
        }
        Ok(())
    }
}

impl EngineConfig {
    fn default_upload_options(&self) -> UploadOptions {
        if self.upload_class == StorageClass::Standard {
            UploadOptions {
                mode: UploadMode::StandardVerify,
                auto_transition: self.auto_transition,
            }
        } else {
            // Preserve the legacy direct-class meaning of `upload_class`.
            UploadOptions {
                mode: UploadMode::DirectTarget(self.upload_class),
                auto_transition: None,
            }
        }
    }

    fn validate(&self) -> Result<()> {
        if self.part_size < MIN_PART_SIZE || self.part_size > MAX_PART_SIZE {
            return Err(Error::InvalidInput(format!(
                "part_size must be between {MIN_PART_SIZE} and {MAX_PART_SIZE} bytes"
            )));
        }
        if !(1..=8).contains(&self.max_concurrent_parts) {
            return Err(Error::InvalidInput(
                "max_concurrent_parts must be between 1 and 8".into(),
            ));
        }
        if !(1..=16).contains(&self.max_concurrent_uploads) {
            return Err(Error::InvalidInput(
                "max_concurrent_uploads must be between 1 and 16".into(),
            ));
        }
        let per_upload = self
            .part_size
            .checked_mul(self.max_concurrent_parts as u64)
            .ok_or_else(|| Error::InvalidInput("buffer limit overflow".into()))?;
        let worst_case = per_upload
            .checked_mul(self.max_concurrent_uploads as u64)
            .ok_or_else(|| Error::InvalidInput("buffer limit overflow".into()))?;
        if worst_case > self.max_buffer_bytes {
            return Err(Error::InvalidInput(format!(
                "part_size * max_concurrent_parts * max_concurrent_uploads ({worst_case}) exceeds max_buffer_bytes ({})",
                self.max_buffer_bytes
            )));
        }
        if self.retry_base_delay > self.retry_max_delay {
            return Err(Error::InvalidInput(
                "retry_base_delay must not exceed retry_max_delay".into(),
            ));
        }
        if self.auto_transition == Some(StorageClass::Standard) {
            return Err(Error::InvalidInput(
                "auto transition target must not be Standard".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct ResolvedUpload {
    class: StorageClass,
    auto_transition: Option<StorageClass>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanReport {
    /// All matching RAW files observed in this scan.
    pub discovered: usize,
    /// Rows newly registered by this scan.
    pub registered: usize,
    /// Pending rows whose source fingerprint was refreshed.
    pub refreshed: usize,
    pub known: usize,
    /// Newly registered object keys. Known/refreshed keys are available through
    /// `snapshot`; a scan never resets a non-pending row.
    pub keys: Vec<ObjectKey>,
    pub skipped_non_raw: usize,
    pub skipped_non_file: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadReport {
    pub key: ObjectKey,
    pub status: ObjectStatus,
    pub storage_class: Option<StorageClass>,
    pub sha256: Option<Checksum>,
    pub parts_uploaded: u32,
    pub parts_total: u32,
    pub transition: Option<TransitionReport>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionReport {
    pub key: ObjectKey,
    pub class: StorageClass,
    pub outcome: TransitionOutcome,
    pub crc_after_copy: Option<bool>,
    /// Optional safe diagnostic for a skipped/non-eligible transition. Never
    /// contains credentials, signed URLs or provider identifiers.
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransitionOutcome {
    Archived,
    AlreadyArchived,
    NotEligible(TransitionReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmbiguousStage {
    Complete,
    Transition,
}

#[derive(Clone, Debug)]
pub enum Event {
    ScanCompleted {
        root: PathBuf,
        prefix: String,
        discovered: usize,
        registered: usize,
        refreshed: usize,
        known: usize,
    },
    ObjectRegistered {
        key: ObjectKey,
    },
    UploadStarted {
        key: ObjectKey,
        attempt_token: String,
        class: StorageClass,
        part_size: u64,
        part_count: u32,
    },
    PartUploaded {
        key: ObjectKey,
        number: u32,
        size: u64,
        checksum: Checksum,
    },
    UploadRetry {
        key: ObjectKey,
        number: u32,
        attempt: u32,
        delay_millis: u64,
    },
    UploadPaused {
        key: ObjectKey,
        parts_uploaded: u32,
        parts_total: u32,
    },
    UploadAmbiguous {
        key: ObjectKey,
        stage: AmbiguousStage,
        message: String,
    },
    ObjectVerified {
        key: ObjectKey,
        class: StorageClass,
        sha256: Checksum,
    },
    TransitionPending {
        key: ObjectKey,
        class: StorageClass,
    },
    ObjectArchived {
        key: ObjectKey,
        class: StorageClass,
        crc_present: bool,
    },
    TransitionSkipped {
        key: ObjectKey,
        class: StorageClass,
        reason: TransitionReason,
    },
    UploadFailed {
        key: ObjectKey,
        message: String,
    },
    /// The upload wrote nothing because the remote key already exists with a
    /// different identity. This is a terminal skip, never a failure or success.
    UploadSkippedRemoteExisting {
        key: ObjectKey,
        message: String,
    },
    UploadAborted {
        key: ObjectKey,
    },
    ObjectRestarted {
        key: ObjectKey,
    },
    /// The object itself remains verified; only the optional transition failed
    /// and needs a manual retry or reconcile.
    TransitionFailed {
        key: ObjectKey,
        message: String,
    },
}

/// Consecutive clean sends in the current recovery window required before the
/// engine-wide UploadPart cap is raised by one.
const PART_RECOVERY_STREAK: u32 = 4;

/// Engine-wide admission for `Storage::upload_part` sends.
///
/// The per-upload chunk still limits one file to `max_concurrent_parts` part
/// futures. This gate is shared by every file and starts at the configured
/// worst case (`max_concurrent_parts * max_concurrent_uploads`). The first
/// timeout in a timeout epoch halves the cap (never below one); sends that were
/// already admitted drain without cancellation and only new admissions see the
/// lower cap. Four consecutive clean sends in the current recovery window
/// raise the cap by one, up to the configured ceiling.
///
/// Timeout feedback and recovery evidence use separate counters. A successful
/// cap increase starts a new recovery window so old successes cannot
/// over-recover, but it does not start a new timeout epoch: a long send that
/// was admitted before the increase must still be able to report congestion.
/// A timeout halves only if its epoch is current; older timeouts are stale and
/// cannot halve again, while successes from before any timeout or cap increase
/// cannot count toward recovery.
struct PartAdmission {
    ceiling: usize,
    state: std::sync::Mutex<PartAdmissionState>,
    notify: tokio::sync::Notify,
}

struct PartAdmissionState {
    cap: usize,
    active: usize,
    /// Advances only on a timeout; failures use it to decide whether they are
    /// allowed to halve the cap.
    timeout_epoch: u64,
    /// Advances on a timeout and on a successful cap increase; successes use it
    /// to decide whether they belong to the current recovery window.
    success_generation: u64,
    success_streak: u32,
    exclusive_waiters: usize,
    exclusive_owner: bool,
}

struct PartPermit {
    admission: Arc<PartAdmission>,
    timeout_epoch: u64,
    success_generation: u64,
    exclusive: bool,
}

impl PartPermit {
    fn timeout_epoch(&self) -> u64 {
        self.timeout_epoch
    }

    fn success_generation(&self) -> u64 {
        self.success_generation
    }
}

impl Drop for PartPermit {
    fn drop(&mut self) {
        let mut state = self
            .admission
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.exclusive {
            state.exclusive_owner = false;
        } else {
            state.active = state.active.saturating_sub(1);
        }
        drop(state);
        self.admission.notify.notify_waiters();
    }
}

/// Decrements the exclusive-waiter count if the wait future is dropped before
/// it is granted, so a cancelled final retry cannot leave ordinary admissions
/// blocked forever.
struct ExclusiveWaiter {
    admission: Arc<PartAdmission>,
    waiting: bool,
}

impl Drop for ExclusiveWaiter {
    fn drop(&mut self) {
        if !self.waiting {
            return;
        }
        let mut state = self
            .admission
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.exclusive_waiters = state.exclusive_waiters.saturating_sub(1);
        drop(state);
        self.admission.notify.notify_waiters();
    }
}

impl PartAdmission {
    fn new(ceiling: usize) -> Self {
        let ceiling = ceiling.max(1);
        Self {
            ceiling,
            state: std::sync::Mutex::new(PartAdmissionState {
                cap: ceiling,
                active: 0,
                timeout_epoch: 0,
                success_generation: 0,
                success_streak: 0,
                exclusive_waiters: 0,
                exclusive_owner: false,
            }),
            notify: tokio::sync::Notify::new(),
        }
    }

    #[cfg(test)]
    fn cap(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cap
    }

    /// Wait for an ordinary send permit under the current cap. New ordinary
    /// admissions are also blocked while an exclusive (final timeout retry)
    /// waiter drains the active sends.
    async fn acquire(self: &Arc<Self>) -> PartPermit {
        loop {
            let notified = self.notify.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.exclusive_waiters == 0
                    && !state.exclusive_owner
                    && state.active < state.cap
                {
                    state.active += 1;
                    return PartPermit {
                        admission: Arc::clone(self),
                        timeout_epoch: state.timeout_epoch,
                        success_generation: state.success_generation,
                        exclusive: false,
                    };
                }
            }
            notified.await;
        }
    }

    /// Wait until every ordinary send has drained, then take the only
    /// exclusive slot. Ordinary admissions stay blocked until the returned
    /// permit is dropped. This gives the last retry of a timed-out part a send
    /// shape that differs from the congested attempt that exhausted the cap.
    async fn acquire_exclusive(self: &Arc<Self>) -> PartPermit {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.exclusive_waiters += 1;
        }
        let mut waiter = ExclusiveWaiter {
            admission: Arc::clone(self),
            waiting: true,
        };
        loop {
            let notified = self.notify.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !state.exclusive_owner && state.active == 0 {
                    state.exclusive_waiters -= 1;
                    state.exclusive_owner = true;
                    waiter.waiting = false;
                    return PartPermit {
                        admission: Arc::clone(self),
                        timeout_epoch: state.timeout_epoch,
                        success_generation: state.success_generation,
                        exclusive: true,
                    };
                }
            }
            notified.await;
        }
    }

    /// Count a clean send whose provider receipt was durably recorded. Only
    /// successes admitted in the current recovery window count; a success from
    /// before a timeout or an earlier cap increase cannot over-recover.
    fn record_success(&self, success_generation: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if success_generation != state.success_generation {
            return;
        }
        state.success_streak = state.success_streak.saturating_add(1);
        if state.success_streak < PART_RECOVERY_STREAK {
            return;
        }
        state.success_streak = 0;
        if state.cap >= self.ceiling {
            return;
        }
        state.cap += 1;
        // Start a new recovery window so in-flight successes admitted before
        // this increase cannot count toward another increase. The timeout
        // epoch intentionally does not advance: a long in-flight send must
        // still be able to report congestion for the cap that admitted it.
        state.success_generation += 1;
        drop(state);
        self.notify.notify_waiters();
    }

    /// Record a failed send. Only the first timeout in the current timeout
    /// epoch halves the cap; stale timeouts must not lower it again. A
    /// timeout that was admitted before a successful cap increase still carries
    /// the current timeout epoch, so it is not discarded as stale. Other
    /// failures only break the recovery streak, and only within the recovery
    /// window that admitted them.
    fn record_failure(&self, timeout_epoch: u64, success_generation: u64, timed_out: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if timed_out {
            if timeout_epoch != state.timeout_epoch {
                return;
            }
            state.cap = (state.cap / 2).max(1);
            state.timeout_epoch += 1;
            state.success_generation += 1;
            state.success_streak = 0;
            drop(state);
            self.notify.notify_waiters();
            return;
        }
        if success_generation != state.success_generation {
            return;
        }
        state.success_streak = 0;
    }
}

/// The vendor-neutral upload engine. All methods are target-scoped through
/// [`Storage::target`] and durable in the SQLite manifest.
pub struct Engine {
    storage: StorageHandle,
    manifest: Manifest,
    config: EngineConfig,
    events: broadcast::Sender<Event>,
    paused: AtomicBool,
    key_locks: std::sync::Mutex<HashMap<ObjectKey, Arc<Mutex<()>>>>,
    upload_slots: tokio::sync::Semaphore,
    part_admission: Arc<PartAdmission>,
}

impl Engine {
    pub fn open(
        storage: StorageHandle,
        manifest_path: impl AsRef<Path>,
        mut config: EngineConfig,
    ) -> Result<Self> {
        config.exclusive_prefix = normalize_prefix(config.exclusive_prefix)?;
        config.validate()?;
        let manifest = Manifest::open(manifest_path)?;
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let upload_slots = tokio::sync::Semaphore::new(config.max_concurrent_uploads);
        let part_admission = Arc::new(PartAdmission::new(
            config
                .max_concurrent_parts
                .saturating_mul(config.max_concurrent_uploads),
        ));
        Ok(Self {
            storage,
            manifest,
            config,
            events,
            paused: AtomicBool::new(false),
            key_locks: std::sync::Mutex::new(HashMap::new()),
            upload_slots,
            part_admission,
        })
    }

    pub fn target(&self) -> &Target {
        self.storage.target()
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn pause_uploads(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume_uploads(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    /// Discover configured RAW files and register new keys durably. Existing
    /// keys are never overwritten, so a scan cannot silently reset a verified or
    /// in-progress object.
    pub fn scan(
        &self,
        planner: &ScanPlanner,
        root: impl AsRef<Path>,
        prefix: &str,
    ) -> Result<ScanReport> {
        // Scan only touches the local filesystem and the manifest transaction;
        // no network is involved, so it needs no async operation guard.
        let plan = planner.scan(root, prefix)?;
        planner.unique_by_key(&plan)?;
        self.persist_scan_plan(plan, true)
    }

    /// Register explicitly selected regular files without the configured RAW
    /// extension filter.
    ///
    /// The native picker may select any file, including extensionless files and
    /// dotfiles. Unlike [`Engine::scan`], this entry point never walks a
    /// directory: only the listed files are fingerprinted and registered, so a
    /// single-file selection cannot sweep in unselected siblings. The same
    /// durable rules apply: create-only registration, pending-row refresh, and
    /// no reset of a verified or in-progress row.
    pub fn scan_selected(&self, prefix: &str, files: &[SelectedFile]) -> Result<ScanReport> {
        let plan = crate::scan::selected_plan(prefix, files)?;
        // A direct selection is not a folder scan, so no ScanCompleted event
        // with a synthetic root is published; newly inserted keys still emit
        // ObjectRegistered. The report is otherwise identical to a folder scan.
        self.persist_scan_plan(plan, false)
    }

    fn persist_scan_plan(&self, plan: ScanPlan, announce_scan: bool) -> Result<ScanReport> {
        let persisted: ScanPersist =
            self.manifest
                .record_scan(&self.scope(), &plan.entries, self.config.upload_class)?;
        for key in &persisted.inserted {
            self.emit(Event::ObjectRegistered { key: key.clone() });
        }
        if announce_scan {
            self.emit(Event::ScanCompleted {
                root: plan.root.clone(),
                prefix: plan.prefix.clone(),
                discovered: plan.entries.len(),
                registered: persisted.inserted.len(),
                refreshed: persisted.refreshed,
                known: persisted.known,
            });
        }
        Ok(ScanReport {
            discovered: plan.entries.len(),
            registered: persisted.inserted.len(),
            refreshed: persisted.refreshed,
            known: persisted.known,
            keys: persisted.inserted,
            skipped_non_raw: plan.skipped_non_raw,
            skipped_non_file: plan.skipped_non_file,
        })
    }

    async fn key_guard(&self, key: &ObjectKey) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .key_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Drop entries no operation is using so a long session does not
            // accumulate one lock per key forever.
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    /// Upload one key using the engine's configured default mode. Different
    /// keys upload concurrently; the same key is serialized so it is never
    /// submitted twice.
    pub async fn upload_key(&self, key: &ObjectKey) -> Result<UploadReport> {
        self.upload_key_with_options(key, self.config.default_upload_options())
            .await
    }

    /// Upload one key with an explicit mode. `StandardVerify` still falls back
    /// to [`EngineConfig::auto_transition`].
    pub async fn upload_key_with_mode(
        &self,
        key: &ObjectKey,
        mode: UploadMode,
    ) -> Result<UploadReport> {
        self.upload_key_with_options(key, UploadOptions::new(mode))
            .await
    }

    /// Extensible upload entry point. This is the mode/class-aware API for new
    /// callers; [`Engine::upload_key`] remains the compatibility entry point.
    pub async fn upload_key_with_options(
        &self,
        key: &ObjectKey,
        options: UploadOptions,
    ) -> Result<UploadReport> {
        let upload = self.resolve_upload(options)?;
        let _slot = self
            .upload_slots
            .acquire()
            .await
            .map_err(|_| Error::Manifest("upload semaphore closed".into()))?;
        let _guard = self.key_guard(key).await;
        self.upload_locked(key, upload).await
    }

    /// Resolve a persisted ambiguous complete or transition using HEAD only.
    /// Neither operation is replayed here.
    pub async fn reconcile(&self, key: &ObjectKey) -> Result<ObjectSnapshot> {
        let _guard = self.key_guard(key).await;
        // Explicit reconciliation is HEAD-only: it never dispatches a copy.
        self.reconcile_locked(key, None, None).await
    }

    /// Reconcile an ambiguous direct-target upload when the class used for the
    /// create is not the scan-time `desired_class`. HEAD-only; never replays
    /// Complete or a copy.
    pub async fn reconcile_with_upload_class(
        &self,
        key: &ObjectKey,
        class: StorageClass,
    ) -> Result<ObjectSnapshot> {
        let _guard = self.key_guard(key).await;
        self.reconcile_locked(key, None, Some(class)).await
    }

    /// Read adapter capabilities without mutating provider state. Target-class
    /// choices for upload modes and transitions must come from this answer.
    pub async fn capabilities(
        &self,
        key: &ObjectKey,
        size: u64,
    ) -> Result<crate::storage::StorageCapabilities> {
        let prepared = self
            .storage
            .prepare_create(PrepareRequest {
                key,
                size,
                class: StorageClass::Standard,
            })
            .await?;
        Ok(prepared.capabilities)
    }

    /// Compatibility manual transition entry point. Existing app call sites
    /// are explicit user actions for an app-owned object, so they are treated
    /// as confirmed. New callers should use
    /// [`Engine::transition_key_confirmed`] to pass the confirmation context.
    pub async fn transition_key(
        &self,
        key: &ObjectKey,
        class: StorageClass,
    ) -> Result<TransitionReport> {
        self.transition_key_confirmed(
            key,
            class,
            ManualTransitionConfirmation::app_owned_confirmed(),
        )
        .await
    }

    /// Manual class transition. The key may be any app-registered, verified,
    /// app-owned object; the legacy prefix boundary is not consulted. The
    /// confirmation must affirm that the user selected this action and that the
    /// source ACL/metadata provenance is safe for a same-key copy.
    pub async fn transition_key_confirmed(
        &self,
        key: &ObjectKey,
        class: StorageClass,
        confirmation: ManualTransitionConfirmation,
    ) -> Result<TransitionReport> {
        confirmation.validate()?;
        let _guard = self.key_guard(key).await;
        self.transition_locked(key, class).await
    }

    fn resolve_upload(&self, options: UploadOptions) -> Result<ResolvedUpload> {
        match options.mode {
            UploadMode::StandardVerify => {
                let target = options.auto_transition.or(self.config.auto_transition);
                if target == Some(StorageClass::Standard) {
                    return Err(Error::InvalidInput(
                        "automatic transition target must not be Standard".into(),
                    ));
                }
                Ok(ResolvedUpload {
                    class: StorageClass::Standard,
                    auto_transition: target,
                })
            }
            UploadMode::DirectTarget(class) => {
                if class == StorageClass::Standard {
                    return Err(Error::InvalidInput(
                        "direct target mode requires a non-Standard class; use StandardVerify or StandardLifecycle"
                            .into(),
                    ));
                }
                if options.auto_transition.is_some() {
                    return Err(Error::InvalidInput(
                        "direct target mode does not perform a second class conversion".into(),
                    ));
                }
                Ok(ResolvedUpload {
                    class,
                    auto_transition: None,
                })
            }
            UploadMode::StandardLifecycle => {
                if options.auto_transition.is_some() {
                    return Err(Error::InvalidInput(
                        "standard lifecycle mode never converts to another class".into(),
                    ));
                }
                Ok(ResolvedUpload {
                    class: StorageClass::Standard,
                    auto_transition: None,
                })
            }
        }
    }

    /// Abort only a still-incomplete multipart upload. Completed, uncertain
    /// completion, and verified objects are refused; a skipped-remote-existing
    /// row may still be cleaned up because its multipart upload never completed.
    /// Nothing completed is deleted.
    pub async fn abort_key(&self, key: &ObjectKey) -> Result<bool> {
        let _guard = self.key_guard(key).await;
        self.abort_locked(key).await
    }

    /// Explicitly restart a failed, aborted, or skipped-remote-existing object
    /// with a fresh attempt. Ambiguous completion/transition states are
    /// refused; reconcile or abort those first. The current local file identity
    /// is adopted for the fresh attempt, so an edited source can be retried
    /// deliberately.
    pub async fn restart_key(&self, key: &ObjectKey) -> Result<bool> {
        let _guard = self.key_guard(key).await;
        self.restart_locked(key).await
    }

    /// Internal restart used by callers that already hold the key guard (for
    /// example the `SkippedRemoteExisting` re-decision path inside
    /// `upload_locked`). Semantics match [`Engine::restart_key`].
    async fn restart_locked(&self, key: &ObjectKey) -> Result<bool> {
        let record = self.object(key)?;
        if !matches!(
            record.status,
            ObjectStatus::Failed | ObjectStatus::Aborted | ObjectStatus::SkippedRemoteExisting
        ) {
            return Err(Error::Manifest(
                "restart is only allowed for failed, aborted or skipped-remote-existing objects"
                    .into(),
            ));
        }
        // Explicit restart may adopt the current local file identity. This is a
        // fresh attempt, never a resume of the old part plan.
        let metadata = std::fs::metadata(&record.source_path)?;
        let fingerprint = FileFingerprint::from_metadata(&metadata)?;
        let source_path = record
            .source_path
            .to_str()
            .ok_or_else(|| Error::InvalidInput("source path is not valid UTF-8".into()))?
            .to_owned();
        if let Some(token) = record.attempt_token.as_deref() {
            if let Some(attempt) = self.manifest.attempt(token)? {
                if matches!(
                    attempt.status,
                    AttemptStatus::CompleteUncertain | AttemptStatus::Completed
                ) {
                    return Err(Error::Manifest(
                        "cannot restart a completed or ambiguous completion".into(),
                    ));
                }
                if let Some(upload_id) = attempt.upload_id.as_deref() {
                    match self
                        .storage
                        .abort_multipart(AbortRequest { key, upload_id })
                        .await
                    {
                        Ok(()) | Err(StorageError::MissingUpload { .. }) => {}
                        Err(error) => return Err(Error::Storage(error)),
                    }
                }
            }
        }
        let restarted = self.manifest.restart_object(
            &self.scope(),
            key,
            &source_path,
            fingerprint.size,
            fingerprint.modified_unix_millis,
        )?;
        if restarted {
            self.emit(Event::ObjectRestarted { key: key.clone() });
        }
        Ok(restarted)
    }

    pub fn snapshot_key(&self, key: &ObjectKey) -> Result<Option<ObjectSnapshot>> {
        self.manifest.snapshot(&self.scope(), key)
    }

    pub fn snapshot(&self) -> Result<Vec<ObjectSnapshot>> {
        self.manifest.snapshots(&self.scope())
    }

    pub async fn head(&self, key: &ObjectKey) -> Result<Option<HeadObject>> {
        match self.storage.head_object(HeadRequest { key }).await {
            Ok(head) => Ok(Some(head)),
            Err(StorageError::MissingObject { .. }) => Ok(None),
            Err(error) => Err(Error::Storage(error)),
        }
    }

    fn scope(&self) -> String {
        self.storage.target().scope()
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn object(&self, key: &ObjectKey) -> Result<ObjectRecord> {
        self.manifest.object(&self.scope(), key)?.ok_or_else(|| {
            Error::Manifest(format!("object {key} is not registered; scan it first"))
        })
    }

    fn report_from_snapshot(
        &self,
        snapshot: ObjectSnapshot,
        transition: Option<TransitionReport>,
    ) -> UploadReport {
        UploadReport {
            key: snapshot.key,
            status: snapshot.status,
            storage_class: snapshot.storage_class,
            sha256: snapshot.sha256,
            parts_uploaded: snapshot.parts_uploaded,
            parts_total: snapshot.parts_total,
            transition,
        }
    }

    /// Return the durable state of an upload that was interrupted by pause.
    /// Marks the object paused and emits the `UploadPaused` event.
    fn paused_report(&self, scope: &str, key: &ObjectKey) -> Result<UploadReport> {
        self.manifest.mark_paused(scope, key)?;
        self.report_paused(scope, key)
    }

    fn report_paused(&self, scope: &str, key: &ObjectKey) -> Result<UploadReport> {
        let snapshot = self
            .manifest
            .snapshot(scope, key)?
            .ok_or_else(|| Error::Manifest("object disappeared".into()))?;
        self.emit(Event::UploadPaused {
            key: snapshot.key.clone(),
            parts_uploaded: snapshot.parts_uploaded,
            parts_total: snapshot.parts_total,
        });
        Ok(self.report_from_snapshot(snapshot, None))
    }

    async fn upload_locked(&self, key: &ObjectKey, upload: ResolvedUpload) -> Result<UploadReport> {
        let scope = self.scope();
        let mut record = self.object(key)?;
        match record.status {
            ObjectStatus::CompleteUncertain => {
                // The upload flow may continue the automatic transition it had
                // already been configured to perform after verification.
                let snapshot = self
                    .reconcile_locked(key, upload.auto_transition, Some(upload.class))
                    .await?;
                if !matches!(
                    snapshot.status,
                    ObjectStatus::Uploading | ObjectStatus::Paused
                ) {
                    return Ok(self.report_from_snapshot(snapshot, None));
                }
                record = self.object(key)?;
            }
            ObjectStatus::TransitionPending | ObjectStatus::TransitionUncertain => {
                let snapshot = self.reconcile_locked(key, None, None).await?;
                return Ok(self.report_from_snapshot(snapshot, None));
            }
            ObjectStatus::Verified
            | ObjectStatus::Archived
            | ObjectStatus::TransitionNotEligible => {
                return self.verify_existing_locked(&record).await;
            }
            ObjectStatus::Failed
                if record
                    .last_error
                    .as_deref()
                    .is_some_and(|message| is_legacy_collision_failure(key, message)) =>
            {
                record = self.reopen_remote_existing_row(key).await?;
            }
            ObjectStatus::Failed | ObjectStatus::Aborted => {
                return Err(Error::Manifest(format!(
                    "object {key} is {}: {}; call restart_key to start over",
                    record.status.as_str(),
                    record.last_error.as_deref().unwrap_or("no detail")
                )));
            }
            ObjectStatus::SkippedRemoteExisting => {
                // A skipped row is re-decided with a fresh HEAD only: present
                // still means skip (never claim it), missing means the old
                // rejected attempt may be discarded and a fresh upload started.
                record = self.reopen_remote_existing_row(key).await?;
            }
            ObjectStatus::Pending | ObjectStatus::Uploading | ObjectStatus::Paused => {}
        }

        if self.is_paused() {
            return self.paused_report(&scope, key);
        }

        self.ensure_source(&record)?;
        let prepared = self
            .storage
            .prepare_create(PrepareRequest {
                key,
                size: record.size(),
                class: upload.class,
            })
            .await?;
        self.check_capabilities(upload.class, &prepared.capabilities)?;
        check_eligibility(&prepared.eligibility)?;
        match prepared.existing {
            ExistingObject::Missing => {}
            ExistingObject::Present(head) => {
                if let Ok(true) =
                    self.head_matches_owned_signature(&record, &head, upload.class, true)
                {
                    let (snapshot, transition) = self
                        .mark_verified_maybe_auto(&record, &head, upload.auto_transition)
                        .await?;
                    return Ok(self.report_from_snapshot(snapshot, transition));
                }
                // The remote key exists with a different identity than this
                // attempt. No bytes are written; the existing remote object is
                // left untouched. Record a terminal skip (not a failure and not
                // an ownership claim) so a repeated attempt can fresh-HEAD
                // instead of replaying a rejected completion.
                self.record_remote_existing_skip(&scope, key, None, REMOTE_EXISTS)?;
                return Err(remote_existing_error(REMOTE_EXISTS, Some(&head)));
            }
        }

        let attempt = match record.attempt_token.clone() {
            Some(token) => self
                .manifest
                .attempt(&token)?
                .ok_or_else(|| Error::Manifest("durable attempt is missing".into()))?,
            None => {
                let attempt = self.begin_attempt(key, &record).await?;
                record = self.object(key)?;
                attempt
            }
        };
        // A durable attempt may have been planned under a different
        // part_size/concurrency configuration. Validate its actual allocation
        // against the current budget before reading any part bytes; never
        // rewrite the plan or silently initiate a replacement attempt.
        self.validate_attempt_budget(&attempt)?;
        let upload_id = match attempt.upload_id.clone() {
            Some(upload_id) => upload_id,
            None => {
                let metadata = PortableMetadata {
                    sha256: attempt.sha256.clone(),
                    attempt_token: attempt.token.clone(),
                };
                let initiated = match self
                    .storage
                    .initiate_multipart(InitiateRequest {
                        key,
                        class: upload.class,
                        metadata: &metadata,
                    })
                    .await
                {
                    Ok(initiated) => initiated,
                    Err(error) => {
                        let error = Error::Storage(error);
                        self.fail_terminal(&scope, key, &error)?;
                        return Err(error);
                    }
                };
                self.manifest
                    .set_upload_id(&attempt.token, &initiated.upload_id)?;
                initiated.upload_id
            }
        };

        self.emit(Event::UploadStarted {
            key: key.clone(),
            attempt_token: attempt.token.clone(),
            class: upload.class,
            part_size: attempt.part_size,
            part_count: attempt.part_count,
        });
        self.manifest
            .set_attempt_status(&attempt.token, AttemptStatus::Uploading)?;

        match self
            .upload_parts_locked(&record, &attempt, &upload_id)
            .await
        {
            Ok(stats) if stats.paused => return self.paused_report(&scope, key),
            Ok(_) => {}
            Err(error) => {
                self.fail_terminal(&scope, key, &error)?;
                return Err(error);
            }
        }

        if self.is_paused() {
            return self.paused_report(&scope, key);
        }
        match self
            .complete_locked(key, &record, &attempt, &upload_id, upload)
            .await
        {
            Ok(report) => Ok(report),
            Err(error) => {
                self.fail_terminal(&scope, key, &error)?;
                Err(error)
            }
        }
    }

    fn record_remote_existing_skip(
        &self,
        scope: &str,
        key: &ObjectKey,
        rejected_token: Option<&str>,
        message: &str,
    ) -> Result<()> {
        self.manifest
            .mark_skipped_remote_existing(scope, key, rejected_token, message)?;
        self.emit(Event::UploadSkippedRemoteExisting {
            key: key.clone(),
            message: message.into(),
        });
        Ok(())
    }

    async fn reopen_remote_existing_row(&self, key: &ObjectKey) -> Result<ObjectRecord> {
        if let Some(head) = self.head_raw(key).await? {
            self.record_remote_existing_skip(&self.scope(), key, None, REMOTE_EXISTS)?;
            return Err(remote_existing_error(REMOTE_EXISTS, Some(&head)));
        }
        // Clean up the tracked upload before adopting the current upload class.
        // If Abort fails, restart leaves the row and its receipts intact.
        self.restart_locked(key).await?;
        self.object(key)
    }

    async fn begin_attempt(&self, key: &ObjectKey, record: &ObjectRecord) -> Result<UploadAttempt> {
        let token = Uuid::new_v4().to_string();
        let path = record.source_path.clone();
        let fingerprint = record.fingerprint.clone();
        let part_size = self.config.part_size;
        // Whole-file hashing is CPU/disk work; keep it off the async workers.
        let planned = tokio::task::spawn_blocking(move || plan_file(path, fingerprint, part_size))
            .await
            .map_err(|join| {
                Error::Local(std::io::Error::other(format!(
                    "source planning task failed: {join}"
                )))
            })??;
        let attempt = self.manifest.begin_attempt(crate::manifest::BeginAttempt {
            scope: &self.scope(),
            key,
            token: &token,
            sha256: &planned.sha256,
            whole_crc64_xz: &planned.whole_crc64_xz,
            size: record.size(),
            part_size: self.config.part_size,
            parts: &planned.parts,
        })?;
        Ok(attempt)
    }

    /// Ensure a durable part plan can be resumed under the current memory and
    /// concurrency budget before any part buffer is allocated. A plan is never
    /// rewritten and no replacement attempt is initiated here; the caller sees
    /// an error and the existing attempt stays resumable once configuration is
    /// compatible again.
    fn validate_attempt_budget(&self, attempt: &UploadAttempt) -> Result<()> {
        let parts = self.manifest.parts(&attempt.token)?;
        let largest_part = parts.iter().map(|part| part.size).max().unwrap_or(0);
        // The chunk loop never runs more than this many part futures at once,
        // and an upload's queue cannot exceed its total part count.
        let part_concurrency = self.config.max_concurrent_parts.min(parts.len().max(1)) as u64;
        let per_upload = largest_part.checked_mul(part_concurrency).ok_or_else(|| {
            Error::Capability("persisted upload plan overflows memory budget".into())
        })?;
        let worst_case = per_upload
            .checked_mul(self.config.max_concurrent_uploads as u64)
            .ok_or_else(|| {
                Error::Capability("persisted upload plan overflows memory budget".into())
            })?;
        if worst_case > self.config.max_buffer_bytes {
            return Err(Error::Capability(format!(
                "persisted upload plan needs {worst_case} bytes at the current concurrency, exceeding max_buffer_bytes ({}); refusing to allocate or replan",
                self.config.max_buffer_bytes
            )));
        }
        Ok(())
    }

    async fn verify_existing_locked(&self, record: &ObjectRecord) -> Result<UploadReport> {
        let expected_class = record.storage_class.unwrap_or(record.desired_class);
        let head = match self.head_raw(&record.key).await? {
            Some(head) => head,
            None => {
                let message = "remote object is missing for a locally verified record";
                self.manifest
                    .mark_failed(&self.scope(), &record.key, message)?;
                return Err(Error::Manifest(message.into()));
            }
        };
        // Post-copy archive objects may legitimately have no CRC64. A locally
        // uploaded Verified object must still prove its planned whole CRC.
        let require_crc = record.status != ObjectStatus::Archived;
        if !self.head_matches_owned_signature(record, &head, expected_class, require_crc)? {
            let message = "remote object no longer matches the owned verified signature";
            self.manifest
                .mark_failed(&self.scope(), &record.key, message)?;
            return Err(Error::Manifest(message.into()));
        }
        let snapshot = self
            .manifest
            .snapshot(&self.scope(), &record.key)?
            .ok_or_else(|| Error::Manifest("object disappeared".into()))?;
        Ok(self.report_from_snapshot(snapshot, None))
    }

    async fn complete_locked(
        &self,
        key: &ObjectKey,
        record: &ObjectRecord,
        attempt: &UploadAttempt,
        upload_id: &str,
        upload: ResolvedUpload,
    ) -> Result<UploadReport> {
        let scope = self.scope();
        if self.is_paused() {
            // A pause that arrived after the final ListParts but before
            // Complete must stop here without dispatching Complete.
            return self.paused_report(&scope, key);
        }
        self.ensure_source(record)?;
        let parts = self.manifest.parts(&attempt.token)?;
        if parts.iter().any(|part| !part.uploaded()) {
            return Err(Error::Manifest(
                "not all planned parts are durably uploaded".into(),
            ));
        }
        let complete_parts: Vec<PartInfo> = parts
            .iter()
            .map(|part| PartInfo {
                number: part.number,
                size: part.size,
                checksum: part.crc64_xz.clone(),
                opaque: part.opaque.clone(),
            })
            .collect();

        // Before Complete, Missing may only come from an explicit provider
        // answer; anything else fails closed.
        match self.storage.head_object(HeadRequest { key }).await {
            Ok(head) => {
                if self.head_matches_owned_signature(record, &head, upload.class, true)? {
                    let (snapshot, transition) = self
                        .mark_verified_maybe_auto(record, &head, upload.auto_transition)
                        .await?;
                    return Ok(self.report_from_snapshot(snapshot, transition));
                }
                // The create-only completion would be rejected: a foreign
                // object already occupies the key. This is the same terminal
                // skip as the other collision paths, with the tracked upload id
                // and part receipts preserved for cleanup. The owned
                // predicate above is unchanged.
                let message = "target object exists with a foreign identity before Complete";
                self.record_remote_existing_skip(&scope, key, None, message)?;
                return Err(remote_existing_error(message, Some(&head)));
            }
            Err(StorageError::MissingObject { .. }) => {}
            Err(error) => return Err(Error::Storage(error)),
        }
        if self.is_paused() {
            return self.paused_report(&scope, key);
        }
        self.verify_local_whole(record, attempt).await?;
        if self.is_paused() {
            // Hashing is complete and all receipts are durable. Leave the
            // upload resumable rather than dispatching Complete after a pause.
            return self.paused_report(&scope, key);
        }

        self.manifest
            .set_attempt_status(&attempt.token, AttemptStatus::ReadyToComplete)?;
        self.manifest.mark_complete_uncertain(
            &scope,
            key,
            &attempt.token,
            "completion outcome is pending",
        )?;
        // Either manifest write can wait on a lock. Check at the dispatch
        // boundary; a pause after this decision does not cancel the send.
        if self.is_paused() {
            self.manifest
                .mark_complete_paused_before_dispatch(&scope, key, &attempt.token)?;
            return self.report_paused(&scope, key);
        }
        match self
            .storage
            .complete_multipart(CompleteRequest {
                key,
                upload_id,
                parts: &complete_parts,
                create_only: true,
            })
            .await
        {
            Ok(completed) => {
                let head = match self.storage.head_object(HeadRequest { key }).await {
                    Ok(head) => head,
                    Err(error) => {
                        let message = format!("post-complete HEAD failed: {error}");
                        self.manifest.mark_complete_uncertain(
                            &scope,
                            key,
                            &attempt.token,
                            &message,
                        )?;
                        self.emit(Event::UploadAmbiguous {
                            key: key.clone(),
                            stage: AmbiguousStage::Complete,
                            message: message.clone(),
                        });
                        return Err(Error::Ambiguous(message));
                    }
                };
                if completed.identity.usable() && completed.identity != head.identity {
                    let message = "Complete response identity disagrees with HEAD".to_string();
                    self.manifest
                        .mark_complete_uncertain(&scope, key, &attempt.token, &message)?;
                    self.emit(Event::UploadAmbiguous {
                        key: key.clone(),
                        stage: AmbiguousStage::Complete,
                        message: message.clone(),
                    });
                    return Err(Error::Ambiguous(message));
                }
                match self.head_matches_owned_signature(record, &head, upload.class, true) {
                    Ok(true) => {
                        let (snapshot, transition) = self
                            .mark_verified_maybe_auto(record, &head, upload.auto_transition)
                            .await?;
                        Ok(self.report_from_snapshot(snapshot, transition))
                    }
                    Ok(false) => {
                        let message =
                            "post-complete HEAD is not an owned verified signature".to_string();
                        self.manifest.mark_complete_uncertain(
                            &scope,
                            key,
                            &attempt.token,
                            &message,
                        )?;
                        self.emit(Event::UploadAmbiguous {
                            key: key.clone(),
                            stage: AmbiguousStage::Complete,
                            message: message.clone(),
                        });
                        Err(Error::Ambiguous(message))
                    }
                    Err(error) => {
                        // The Complete request was already dispatched, so a
                        // verification failure here is an unresolved outcome,
                        // not proof that nothing was written. Keep the durable
                        // CompleteUncertain state and ownership token so only
                        // HEAD reconciliation can resolve it.
                        let message = error.to_string();
                        self.manifest.mark_complete_uncertain(
                            &scope,
                            key,
                            &attempt.token,
                            &message,
                        )?;
                        self.emit(Event::UploadAmbiguous {
                            key: key.clone(),
                            stage: AmbiguousStage::Complete,
                            message: message.clone(),
                        });
                        Err(Error::Ambiguous(message))
                    }
                }
            }
            Err(_error @ StorageError::AlreadyExists { .. }) => {
                // The provider explicitly refused the create because the key
                // already exists. No bytes were written. Record a terminal skip
                // (not Failed, not success) and keep the multipart attempt
                // abortable: the rejected completion is reset from
                // CompleteUncertain to ReadyToComplete in the same transaction.
                self.record_remote_existing_skip(&scope, key, Some(&attempt.token), REMOTE_EXISTS)?;
                let head = tokio::time::timeout(COLLISION_HEAD_TIMEOUT, self.head_raw(key))
                    .await
                    .ok()
                    .and_then(|result| result.ok().flatten());
                Err(remote_existing_error(REMOTE_EXISTS, head.as_ref()))
            }
            Err(error @ (StorageError::Conflict { .. } | StorageError::Unsupported { .. })) => {
                self.manifest
                    .mark_failed(&scope, key, &format!("Complete rejected: {error}"))?;
                Err(Error::Storage(error))
            }
            Err(error) => {
                let message = format!("completion outcome is ambiguous: {error}");
                self.manifest
                    .mark_complete_uncertain(&scope, key, &attempt.token, &message)?;
                self.emit(Event::UploadAmbiguous {
                    key: key.clone(),
                    stage: AmbiguousStage::Complete,
                    message: message.clone(),
                });
                Err(Error::Ambiguous(message))
            }
        }
    }

    async fn reconcile_locked(
        &self,
        key: &ObjectKey,
        auto_transition: Option<StorageClass>,
        expected_upload_class: Option<StorageClass>,
    ) -> Result<ObjectSnapshot> {
        let scope = self.scope();
        let record = self.object(key)?;
        match record.status {
            ObjectStatus::CompleteUncertain => {
                let token = record.attempt_token.clone().ok_or_else(|| {
                    Error::Manifest("uncertain complete has no attempt token".into())
                })?;
                let _attempt = self.manifest.attempt(&token)?.ok_or_else(|| {
                    Error::Manifest("uncertain complete has no durable attempt".into())
                })?;
                match self.head_raw(key).await {
                    Ok(Some(head)) => {
                        let expected_class = expected_upload_class.unwrap_or(record.desired_class);
                        if self.head_matches_owned_signature(
                            &record,
                            &head,
                            expected_class,
                            true,
                        )? {
                            let (snapshot, _) = self
                                .mark_verified_maybe_auto(&record, &head, auto_transition)
                                .await?;
                            Ok(snapshot)
                        } else {
                            let message = "reconcile HEAD did not find the owned signature";
                            self.manifest
                                .mark_complete_uncertain(&scope, key, &token, message)?;
                            Err(Error::Ambiguous(message.into()))
                        }
                    }
                    Ok(None) => {
                        self.manifest
                            .mark_complete_ready_after_missing(&scope, key, &token)?;
                        self.manifest
                            .snapshot(&scope, key)?
                            .ok_or_else(|| Error::Manifest("object disappeared".into()))
                    }
                    Err(error) => Err(Error::Ambiguous(format!("reconcile HEAD failed: {error}"))),
                }
            }
            ObjectStatus::TransitionPending | ObjectStatus::TransitionUncertain => {
                let token = record
                    .attempt_token
                    .clone()
                    .ok_or_else(|| Error::Manifest("transition has no attempt token".into()))?;
                let attempt = self
                    .manifest
                    .attempt(&token)?
                    .ok_or_else(|| Error::Manifest("transition has no durable attempt".into()))?;
                let target = record
                    .transition_class
                    .ok_or_else(|| Error::Manifest("transition target is missing".into()))?;
                match self.head_raw(key).await {
                    Ok(Some(head)) => {
                        let source_class = record.storage_class.unwrap_or(record.desired_class);
                        // Post-copy archive objects may legitimately lack
                        // CRC64; require it only while HEAD still reports the
                        // pre-copy source class.
                        let source_matches = match self.head_matches_owned_signature(
                            &record,
                            &head,
                            source_class,
                            head.class != target,
                        ) {
                            Ok(matches) => matches,
                            Err(error) => {
                                let message = format!(
                                    "transition reconcile could not verify the source signature: {error}"
                                );
                                self.manifest
                                    .mark_transition_uncertain(&scope, key, target, &message)?;
                                return Err(Error::Ambiguous(message));
                            }
                        };
                        if source_matches && head.class == target {
                            // The source signature already reports the target
                            // class: this is the only source-class/HEAD shape
                            // that proves the copy applied.
                            let crc_present = head.crc64_xz.is_some();
                            if let Err(error) = self.verify_head_crc(&attempt, &head, false) {
                                self.manifest.mark_transition_uncertain(
                                    &scope,
                                    key,
                                    target,
                                    &error.to_string(),
                                )?;
                                return Err(Error::Ambiguous(error.to_string()));
                            }
                            self.manifest
                                .mark_archived(&scope, key, &head, crc_present)?;
                            self.emit(Event::ObjectArchived {
                                key: key.clone(),
                                class: target,
                                crc_present,
                            });
                            return self
                                .manifest
                                .snapshot(&scope, key)?
                                .ok_or_else(|| Error::Manifest("object disappeared".into()));
                        }
                        if source_matches {
                            // HEAD still exposes the source class. That is not
                            // proof that the copy did not apply: a timed-out
                            // copy may become visible later. Keep the durable
                            // uncertainty so it cannot be replayed or downgraded.
                            let message =
                                "copy outcome is unresolved; HEAD still shows the source class";
                            self.manifest
                                .mark_transition_uncertain(&scope, key, target, message)?;
                            return Err(Error::Ambiguous(message.into()));
                        }
                        let target_matches = if head.class == target {
                            match self.head_matches_owned_signature(&record, &head, target, false) {
                                Ok(matches) => matches,
                                Err(error) => {
                                    let message = format!(
                                        "transition reconcile could not verify the target signature: {error}"
                                    );
                                    self.manifest
                                        .mark_transition_uncertain(&scope, key, target, &message)?;
                                    return Err(Error::Ambiguous(message));
                                }
                            }
                        } else {
                            false
                        };
                        if target_matches {
                            let crc_present = head.crc64_xz.is_some();
                            if let Err(error) = self.verify_head_crc(&attempt, &head, false) {
                                self.manifest.mark_transition_uncertain(
                                    &scope,
                                    key,
                                    target,
                                    &error.to_string(),
                                )?;
                                return Err(Error::Ambiguous(error.to_string()));
                            }
                            self.manifest
                                .mark_archived(&scope, key, &head, crc_present)?;
                            self.emit(Event::ObjectArchived {
                                key: key.clone(),
                                class: target,
                                crc_present,
                            });
                            return self
                                .manifest
                                .snapshot(&scope, key)?
                                .ok_or_else(|| Error::Manifest("object disappeared".into()));
                        }
                        let message = if record.identity.as_ref() == Some(&head.identity) {
                            "copy outcome is unresolved; HEAD matches the source identity but not the target class"
                        } else {
                            "transition reconcile found an object matching neither the source nor the target signature"
                        };
                        self.manifest
                            .mark_transition_uncertain(&scope, key, target, message)?;
                        Err(Error::Ambiguous(message.into()))
                    }
                    Ok(None) => {
                        let message = "remote object is missing during transition reconcile";
                        self.manifest.mark_failed(&scope, key, message)?;
                        Err(Error::Manifest(message.into()))
                    }
                    Err(error) => Err(Error::Ambiguous(format!(
                        "transition reconcile HEAD failed: {error}"
                    ))),
                }
            }
            _ => self
                .manifest
                .snapshot(&scope, key)?
                .ok_or_else(|| Error::Manifest("object disappeared".into())),
        }
    }

    async fn transition_locked(
        &self,
        key: &ObjectKey,
        class: StorageClass,
    ) -> Result<TransitionReport> {
        let scope = self.scope();
        let record = self.object(key)?;
        if class == StorageClass::Standard {
            return Err(Error::Capability(
                "transitions must target a non-Standard storage class".into(),
            ));
        }
        if record.status == ObjectStatus::TransitionNotEligible
            && record.transition_class == Some(class)
        {
            return Ok(TransitionReport {
                key: key.clone(),
                class,
                outcome: TransitionOutcome::NotEligible(
                    record
                        .transition_reason
                        .unwrap_or(TransitionReason::MissingCapability),
                ),
                crc_after_copy: record.crc_after_copy,
                detail: None,
            });
        }
        match record.status {
            ObjectStatus::Archived => {
                if record.storage_class == Some(class) {
                    // Idempotent requests still need a remote HEAD: a locally
                    // archived row is not proof that the object still exists.
                    let head = match self.head_raw(key).await? {
                        Some(head) => head,
                        None => {
                            let message = "locally archived object is missing from remote storage";
                            self.manifest.mark_failed(&scope, key, message)?;
                            return Err(Error::Manifest(message.into()));
                        }
                    };
                    if !self.head_matches_owned_signature(&record, &head, class, false)?
                        || record.identity.as_ref() != Some(&head.identity)
                    {
                        let message =
                            "locally archived object no longer matches the remote signature";
                        self.manifest.mark_failed(&scope, key, message)?;
                        return Err(Error::Manifest(message.into()));
                    }
                    return Ok(TransitionReport {
                        key: key.clone(),
                        class,
                        outcome: TransitionOutcome::AlreadyArchived,
                        crc_after_copy: record.crc_after_copy,
                        detail: None,
                    });
                }
                return Err(Error::Capability(
                    "object is already archived in a different class".into(),
                ));
            }
            ObjectStatus::TransitionPending | ObjectStatus::TransitionUncertain => {
                return Err(Error::Ambiguous(
                    "transition is pending; call reconcile before retrying".into(),
                ));
            }
            ObjectStatus::Verified | ObjectStatus::TransitionNotEligible => {}
            _ => {
                return Err(Error::Manifest(
                    "transition requires a manifest-owned verified object".into(),
                ));
            }
        }

        // No prefix dependency: the key is app-registered and must still prove
        // its owned signature below. The adapter enforces the immediate
        // source-ETag condition on the copy itself.
        let prepared = self
            .storage
            .prepare_create(PrepareRequest {
                key,
                size: record.size(),
                class,
            })
            .await?;
        // Eligibility is a create decision. A transition targets an object that
        // already exists, so only capabilities and the remote identity matter.
        let head = match prepared.existing {
            ExistingObject::Present(head) => head,
            ExistingObject::Missing => {
                let message = "verified object is missing before transition";
                self.manifest.mark_failed(&scope, key, message)?;
                return Err(Error::Manifest(message.into()));
            }
        };
        let current_class = record.storage_class.unwrap_or(record.desired_class);
        if !self.head_matches_owned_signature(&record, &head, current_class, true)? {
            let message = "object identity/checksum changed before transition";
            self.manifest.mark_failed(&scope, key, message)?;
            return Err(Error::Manifest(message.into()));
        }
        if record.identity.as_ref() != Some(&head.identity) {
            let message = "object current identity changed before transition";
            self.manifest.mark_failed(&scope, key, message)?;
            return Err(Error::Manifest(message.into()));
        }
        if !head.identity.usable() {
            return Err(Error::Capability(
                "provider did not return a usable current identity".into(),
            ));
        }
        if head.class == class {
            let crc_present = head.crc64_xz.is_some();
            self.manifest
                .mark_archived(&scope, key, &head, crc_present)?;
            self.emit(Event::ObjectArchived {
                key: key.clone(),
                class,
                crc_present,
            });
            return Ok(TransitionReport {
                key: key.clone(),
                class,
                outcome: TransitionOutcome::AlreadyArchived,
                crc_after_copy: Some(crc_present),
                detail: None,
            });
        }

        let capability = match prepared.capabilities.transition {
            Some(capability) => capability,
            None => {
                let reason = TransitionReason::MissingCapability;
                self.manifest
                    .mark_transition_not_eligible(&scope, key, class, reason)?;
                self.emit(Event::TransitionSkipped {
                    key: key.clone(),
                    class,
                    reason,
                });
                return Ok(TransitionReport {
                    key: key.clone(),
                    class,
                    outcome: TransitionOutcome::NotEligible(reason),
                    crc_after_copy: None,
                    detail: None,
                });
            }
        };
        if !capability.same_key {
            let reason = TransitionReason::SameKeyUnsupported;
            self.manifest
                .mark_transition_not_eligible(&scope, key, class, reason)?;
            self.emit(Event::TransitionSkipped {
                key: key.clone(),
                class,
                reason,
            });
            return Ok(TransitionReport {
                key: key.clone(),
                class,
                outcome: TransitionOutcome::NotEligible(reason),
                crc_after_copy: None,
                detail: None,
            });
        }
        if !capability.classes.contains(&class) {
            let reason = TransitionReason::UnsupportedClass;
            self.manifest
                .mark_transition_not_eligible(&scope, key, class, reason)?;
            self.emit(Event::TransitionSkipped {
                key: key.clone(),
                class,
                reason,
            });
            return Ok(TransitionReport {
                key: key.clone(),
                class,
                outcome: TransitionOutcome::NotEligible(reason),
                crc_after_copy: None,
                detail: None,
            });
        }
        let Some(max_bytes) = capability.max_bytes else {
            let reason = TransitionReason::MissingCapability;
            self.manifest
                .mark_transition_not_eligible(&scope, key, class, reason)?;
            self.emit(Event::TransitionSkipped {
                key: key.clone(),
                class,
                reason,
            });
            return Ok(TransitionReport {
                key: key.clone(),
                class,
                outcome: TransitionOutcome::NotEligible(reason),
                crc_after_copy: None,
                detail: None,
            });
        };
        if record.size() > max_bytes {
            let reason = TransitionReason::Oversize;
            self.manifest
                .mark_transition_not_eligible(&scope, key, class, reason)?;
            self.emit(Event::TransitionSkipped {
                key: key.clone(),
                class,
                reason,
            });
            return Ok(TransitionReport {
                key: key.clone(),
                class,
                outcome: TransitionOutcome::NotEligible(reason),
                crc_after_copy: None,
                detail: None,
            });
        }

        let token = record
            .attempt_token
            .clone()
            .ok_or_else(|| Error::Manifest("verified object has no attempt token".into()))?;
        let metadata = PortableMetadata {
            sha256: record
                .sha256
                .clone()
                .ok_or_else(|| Error::Manifest("verified object has no SHA-256".into()))?,
            attempt_token: token.clone(),
        };
        self.manifest.mark_transition_pending(&scope, key, class)?;
        self.emit(Event::TransitionPending {
            key: key.clone(),
            class,
        });

        let copied = self
            .storage
            .copy_transition(TransitionRequest {
                key,
                class,
                expected: &head.identity,
                metadata: &metadata,
            })
            .await;
        let result = match copied {
            Ok(result) => result,
            Err(StorageError::Unsupported { message }) => {
                // The adapter only reports `Unsupported` for a capability it
                // definitively refused before applying a mutation (for example
                // a same-key ZRS -> DeepColdArchive copy). Surface it as a
                // skipped transition, never as archived or as a generic
                // ambiguity that could hide the reason.
                let reason = TransitionReason::MissingCapability;
                self.manifest
                    .mark_transition_not_eligible(&scope, key, class, reason)?;
                self.emit(Event::TransitionSkipped {
                    key: key.clone(),
                    class,
                    reason,
                });
                return Ok(TransitionReport {
                    key: key.clone(),
                    class,
                    outcome: TransitionOutcome::NotEligible(reason),
                    crc_after_copy: None,
                    detail: Some(message),
                });
            }
            Err(error) => {
                let message = format!("copy outcome is ambiguous: {error}");
                self.manifest
                    .mark_transition_uncertain(&scope, key, class, &message)?;
                self.emit(Event::UploadAmbiguous {
                    key: key.clone(),
                    stage: AmbiguousStage::Transition,
                    message: message.clone(),
                });
                return Err(Error::Ambiguous(message));
            }
        };

        let post = match self.head_raw(key).await {
            Ok(Some(head)) => head,
            Ok(None) => {
                let message = "post-copy HEAD is missing".to_string();
                self.manifest
                    .mark_transition_uncertain(&scope, key, class, &message)?;
                self.emit(Event::UploadAmbiguous {
                    key: key.clone(),
                    stage: AmbiguousStage::Transition,
                    message: message.clone(),
                });
                return Err(Error::Ambiguous(message));
            }
            Err(error) => {
                let message = format!("post-copy HEAD failed: {error}");
                self.manifest
                    .mark_transition_uncertain(&scope, key, class, &message)?;
                self.emit(Event::UploadAmbiguous {
                    key: key.clone(),
                    stage: AmbiguousStage::Transition,
                    message: message.clone(),
                });
                return Err(Error::Ambiguous(message));
            }
        };
        if result.identity.usable() && result.identity != post.identity {
            let message = "copy response identity disagrees with HEAD".to_string();
            self.manifest
                .mark_transition_uncertain(&scope, key, class, &message)?;
            self.emit(Event::UploadAmbiguous {
                key: key.clone(),
                stage: AmbiguousStage::Transition,
                message: message.clone(),
            });
            return Err(Error::Ambiguous(message));
        }
        if post.class != class {
            let message = format!(
                "post-copy HEAD reports class {}, expected {class}",
                post.class
            );
            self.manifest
                .mark_transition_uncertain(&scope, key, class, &message)?;
            self.emit(Event::UploadAmbiguous {
                key: key.clone(),
                stage: AmbiguousStage::Transition,
                message: message.clone(),
            });
            return Err(Error::Ambiguous(message));
        }
        if !self.head_matches_owned_signature(&record, &post, class, false)? {
            let message = "post-copy HEAD does not match the owned SHA-256 signature".to_string();
            self.manifest
                .mark_transition_uncertain(&scope, key, class, &message)?;
            self.emit(Event::UploadAmbiguous {
                key: key.clone(),
                stage: AmbiguousStage::Transition,
                message: message.clone(),
            });
            return Err(Error::Ambiguous(message));
        }
        let attempt = self
            .manifest
            .attempt(&token)?
            .ok_or_else(|| Error::Manifest("verified object has no durable attempt".into()))?;
        if let Err(error) = self.verify_head_crc(&attempt, &post, false) {
            self.manifest
                .mark_transition_uncertain(&scope, key, class, &error.to_string())?;
            return Err(error);
        }
        let crc_present = post.crc64_xz.is_some();
        self.manifest
            .mark_archived(&scope, key, &post, crc_present)?;
        self.emit(Event::ObjectArchived {
            key: key.clone(),
            class,
            crc_present,
        });
        Ok(TransitionReport {
            key: key.clone(),
            class,
            outcome: TransitionOutcome::Archived,
            crc_after_copy: Some(crc_present),
            detail: None,
        })
    }

    async fn abort_locked(&self, key: &ObjectKey) -> Result<bool> {
        let scope = self.scope();
        let record = self.object(key)?;
        let can_cleanup_failed = record.status == ObjectStatus::Failed;
        // A skipped-remote-existing row may still own an incomplete multipart
        // upload. Keep it abortable so the remote fragments can be cleaned up
        // and the part receipts remain recorded as history.
        let can_cleanup_skipped = record.status == ObjectStatus::SkippedRemoteExisting;
        if !record.status.is_incomplete_upload() && !can_cleanup_failed && !can_cleanup_skipped {
            return Err(Error::Manifest(
                "only an incomplete upload can be aborted".into(),
            ));
        }
        let Some(token) = record.attempt_token.clone() else {
            self.manifest.set_object_state(
                &scope,
                key,
                ObjectStatus::Aborted,
                Some("upload aborted by user"),
            )?;
            self.emit(Event::UploadAborted { key: key.clone() });
            return Ok(true);
        };
        let attempt = self
            .manifest
            .attempt(&token)?
            .ok_or_else(|| Error::Manifest("attempt is missing".into()))?;
        if matches!(
            attempt.status,
            AttemptStatus::CompleteUncertain | AttemptStatus::Completed
        ) {
            return Err(Error::Manifest(
                "only an incomplete upload can be aborted".into(),
            ));
        }
        if let Some(upload_id) = attempt.upload_id.as_deref() {
            match self
                .storage
                .abort_multipart(AbortRequest { key, upload_id })
                .await
            {
                Ok(()) | Err(StorageError::MissingUpload { .. }) => {}
                Err(error) => return Err(Error::Storage(error)),
            }
        }
        self.manifest.mark_aborted(&scope, key, &token)?;
        self.emit(Event::UploadAborted { key: key.clone() });
        Ok(true)
    }

    async fn mark_verified_maybe_auto(
        &self,
        record: &ObjectRecord,
        head: &HeadObject,
        auto_transition: Option<StorageClass>,
    ) -> Result<(ObjectSnapshot, Option<TransitionReport>)> {
        let scope = self.scope();
        let token = record
            .attempt_token
            .clone()
            .ok_or_else(|| Error::Manifest("verified object has no attempt token".into()))?;
        let sha256 = head
            .sha256
            .clone()
            .or_else(|| record.sha256.clone())
            .ok_or_else(|| Error::Manifest("verified object has no SHA-256".into()))?;
        self.manifest
            .mark_verified(&scope, &record.key, &token, head, None)?;
        self.emit(Event::ObjectVerified {
            key: record.key.clone(),
            class: head.class,
            sha256,
        });
        let mut transition = None;
        // Automatic transitions apply only to a newly uploaded local object
        // that this upload flow just verified. Explicit reconcile passes None
        // and is HEAD-only; existing Verified rows never reach this method.
        let newly_uploaded = matches!(
            record.status,
            ObjectStatus::Pending
                | ObjectStatus::Uploading
                | ObjectStatus::Paused
                | ObjectStatus::CompleteUncertain
        );
        if let Some(target) = auto_transition {
            if newly_uploaded
                && head.class == StorageClass::Standard
                && target != StorageClass::Standard
            {
                match self.transition_locked(&record.key, target).await {
                    Ok(report) => transition = Some(report),
                    Err(error) => self.emit(Event::TransitionFailed {
                        key: record.key.clone(),
                        message: error.to_string(),
                    }),
                }
            }
        }
        let snapshot = self
            .manifest
            .snapshot(&scope, &record.key)?
            .ok_or_else(|| Error::Manifest("object disappeared after verification".into()))?;
        Ok((snapshot, transition))
    }

    /// Persist a terminal failure so snapshots do not leave the UI believing a
    /// dead attempt is still resumable. Transient storage errors stay
    /// `Uploading` so the caller can resume. A row that is already in an
    /// unresolved Complete/Copy state is never downgraded: that would erase the
    /// ownership token and the only evidence needed for HEAD reconciliation.
    fn fail_terminal(&self, scope: &str, key: &ObjectKey, error: &Error) -> Result<()> {
        let terminal = match error {
            Error::Storage(error) => !error.is_transient(),
            Error::InvalidInput(_)
            | Error::Capability(_)
            | Error::Manifest(_)
            | Error::Integrity(_) => true,
            Error::Ambiguous(_) | Error::Locked(_) | Error::Local(_) | Error::Database(_) => false,
            // A skip wrote nothing and is not a failure: never mark the durable
            // row Failed for it.
            Error::SkippedRemoteExisting { .. } => false,
        };
        if !terminal {
            return Ok(());
        }
        if let Ok(record) = self.object(key) {
            if matches!(
                record.status,
                ObjectStatus::CompleteUncertain
                    | ObjectStatus::TransitionPending
                    | ObjectStatus::TransitionUncertain
            ) {
                return Ok(());
            }
        }
        self.manifest.mark_failed(scope, key, &error.to_string())?;
        self.emit(Event::UploadFailed {
            key: key.clone(),
            message: error.to_string(),
        });
        Ok(())
    }

    fn check_capabilities(
        &self,
        class: StorageClass,
        capabilities: &crate::storage::StorageCapabilities,
    ) -> Result<()> {
        if !capabilities.create_only {
            return Err(Error::Capability(
                "adapter cannot guarantee create-only completion".into(),
            ));
        }
        if capabilities.checksums.preferred_part_algorithm() != Some(ChecksumAlgorithm::Crc64Xz) {
            return Err(Error::Capability(
                "adapter does not expose a CRC64/XZ part checksum".into(),
            ));
        }
        if !capabilities.checksums.sha256_metadata {
            return Err(Error::Capability(
                "adapter cannot persist the portable SHA-256 metadata".into(),
            ));
        }
        if !capabilities.direct_classes.contains(&class) {
            return Err(Error::Capability(format!(
                "adapter does not allow direct upload class {class}"
            )));
        }
        Ok(())
    }

    fn ensure_source(&self, record: &ObjectRecord) -> Result<()> {
        let metadata = std::fs::metadata(&record.source_path)?;
        let fingerprint = FileFingerprint::from_metadata(&metadata)?;
        if fingerprint != record.fingerprint {
            return Err(Error::Manifest(format!(
                "source changed since scan: {}",
                record.source_path.display()
            )));
        }
        Ok(())
    }

    /// Re-read the whole source before Complete. Fingerprint checks catch most
    /// edits, but a same-size rewrite with a restored mtime must still fail
    /// closed before an unverifiable object is committed.
    async fn verify_local_whole(
        &self,
        record: &ObjectRecord,
        attempt: &UploadAttempt,
    ) -> Result<()> {
        let mut file = tokio::fs::File::open(&record.source_path).await?;
        let mut digest = Sha256::new();
        let crc64 = crc::Crc::<u64>::new(&crc::CRC_64_XZ);
        let mut crc = crc64.digest();
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut total = 0_u64;
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
            crc.update(&buffer[..read]);
            total += read as u64;
        }
        if total != attempt.size || total != record.size() {
            return Err(Error::Manifest(
                "source length changed before Complete".into(),
            ));
        }
        let sha256 = Checksum::new(ChecksumAlgorithm::Sha256, hex::encode(digest.finalize()));
        if sha256 != attempt.sha256 {
            return Err(Error::Manifest(
                "source content no longer matches the planned SHA-256".into(),
            ));
        }
        if let Some(expected) = &attempt.whole_crc64_xz {
            let observed = Checksum::new(
                ChecksumAlgorithm::Crc64Xz,
                format!("{:016x}", crc.finalize()),
            );
            if observed != *expected {
                return Err(Error::Manifest(
                    "source content no longer matches the planned CRC64/XZ".into(),
                ));
            }
        }
        Ok(())
    }

    async fn head_raw(&self, key: &ObjectKey) -> Result<Option<HeadObject>> {
        match self.storage.head_object(HeadRequest { key }).await {
            Ok(head) => Ok(Some(head)),
            Err(StorageError::MissingObject { .. }) => Ok(None),
            Err(error) => Err(Error::Storage(error)),
        }
    }

    /// Compare a HEAD against the durable owned signature. Without both a
    /// persisted attempt token and a persisted SHA-256 this is not our object.
    ///
    /// `require_crc` is true for the verified create class, where the planned
    /// whole CRC64/XZ must still be present and equal: a missing CRC is not a
    /// pass. Post-copy archive objects may legitimately have no CRC, so their
    /// reconciliation passes `false` and relies on SHA-256 metadata plus size.
    fn head_matches_owned_signature(
        &self,
        record: &ObjectRecord,
        head: &HeadObject,
        expected_class: StorageClass,
        require_crc: bool,
    ) -> Result<bool> {
        let (Some(attempt_token), Some(expected_sha)) =
            (record.attempt_token.as_deref(), record.sha256.as_ref())
        else {
            return Ok(false);
        };
        if head.class != expected_class
            || head.size != record.size()
            || head.attempt_token.as_deref() != Some(attempt_token)
            || head.sha256.as_ref() != Some(expected_sha)
        {
            return Ok(false);
        }
        let attempt = self
            .manifest
            .attempt(attempt_token)?
            .ok_or_else(|| Error::Manifest("owned signature has no durable attempt".into()))?;
        self.verify_head_crc(&attempt, head, require_crc)?;
        Ok(true)
    }

    /// Compare the whole-object HEAD CRC against the planned CRC.
    ///
    /// A missing whole-object HEAD CRC is not by itself evidence that no CRC
    /// validation happened: OSS may omit the header for a completed multipart
    /// object even though every `UploadPart` echoed a CRC64/XZ that the engine
    /// compared with its locally computed part checksum. When `require_present`
    /// is true, absence is accepted only if the durable attempt still holds an
    /// uploaded receipt with a present checksum for every planned part. That is
    /// the "locally computed whole CRC covered by server-echoed per-part CRC +
    /// durable complete receipt" case. Truly absent CRC evidence (a part with
    /// no checksum, a missing receipt, or no planned whole CRC) fails closed.
    fn verify_head_crc(
        &self,
        attempt: &UploadAttempt,
        head: &HeadObject,
        require_present: bool,
    ) -> Result<()> {
        let Some(expected) = attempt.whole_crc64_xz.as_ref() else {
            if require_present {
                return Err(Error::Integrity(
                    "durable attempt has no planned whole-object CRC64/XZ".into(),
                ));
            }
            return Ok(());
        };
        match &head.crc64_xz {
            Some(observed) if observed != expected => Err(Error::Integrity(format!(
                "remote CRC64/XZ {} does not match planned {}",
                observed.value(),
                expected.value()
            ))),
            Some(_) => Ok(()),
            None if !require_present => Ok(()),
            None => {
                let parts = self.manifest.parts(&attempt.token)?;
                let covered = !parts.is_empty()
                    && parts
                        .iter()
                        .all(|part| part.uploaded() && part.crc64_xz.is_some());
                if covered {
                    Ok(())
                } else {
                    Err(Error::Integrity(format!(
                        "remote HEAD has no CRC64/XZ and the durable part receipts do not cover every part; the planned {} cannot be proven",
                        expected.value()
                    )))
                }
            }
        }
    }

    async fn upload_parts_locked(
        &self,
        record: &ObjectRecord,
        attempt: &UploadAttempt,
        upload_id: &str,
    ) -> Result<UploadStats> {
        let mut parts = self.manifest.parts(&attempt.token)?;
        let remote = self
            .list_all_parts(record.key.clone(), upload_id.to_owned())
            .await?;
        let plan_numbers: std::collections::BTreeSet<u32> =
            parts.iter().map(|part| part.number).collect();
        for part in &remote {
            if !plan_numbers.contains(&part.number) {
                return Err(Error::Manifest(format!(
                    "remote multipart upload contains unplanned part {}",
                    part.number
                )));
            }
        }
        let mut remote_by_number: BTreeMap<u32, PartInfo> =
            remote.into_iter().map(|part| (part.number, part)).collect();
        let mut upload_queue = Vec::new();
        for part in &parts {
            let remote_part = remote_by_number.remove(&part.number);
            let needs_upload = match remote_part {
                None => true,
                Some(remote_part) => {
                    if remote_part.size != part.size || !part.uploaded() {
                        true
                    } else if let Some(durable) = part.opaque.as_deref() {
                        // A missing remote opaque token is not adopted as
                        // evidence; the durable receipt and size are used.
                        remote_part
                            .opaque
                            .as_deref()
                            .is_some_and(|remote| remote != durable)
                    } else {
                        // No durable opaque token exists; never treat a remote
                        // token as successful evidence.
                        remote_part.opaque.is_some()
                    }
                }
            };
            if needs_upload {
                upload_queue.push(part.clone());
            }
        }

        if !upload_queue.is_empty() {
            let concurrency = self.config.max_concurrent_parts;
            for chunk in upload_queue.chunks(concurrency) {
                if self.is_paused() {
                    return Ok(UploadStats { paused: true });
                }
                let results = join_all(
                    chunk
                        .iter()
                        .map(|part| self.upload_one_part(record, attempt, upload_id, part)),
                )
                .await;
                for result in results {
                    result?;
                }
            }
        }
        if self.is_paused() {
            return Ok(UploadStats { paused: true });
        }

        parts = self.manifest.parts(&attempt.token)?;
        self.verify_remote_parts(&record.key, upload_id, &parts)
            .await?;
        Ok(UploadStats { paused: false })
    }

    async fn upload_one_part(
        &self,
        record: &ObjectRecord,
        attempt: &UploadAttempt,
        upload_id: &str,
        part: &PartRecord,
    ) -> Result<()> {
        self.ensure_source(record)?;
        let data = read_part(&record.source_path, part.offset, part.size).await?;
        let actual_sha = Checksum::sha256(&data);
        let actual_crc = Checksum::crc64_xz(&data);
        if part.sha256.as_ref() != Some(&actual_sha) {
            return Err(Error::Manifest(format!(
                "part {} content no longer matches the durable plan",
                part.number
            )));
        }
        if part.crc64_xz.as_ref() != Some(&actual_crc) {
            return Err(Error::Manifest(format!(
                "part {} CRC64/XZ no longer matches the durable plan",
                part.number
            )));
        }

        let mut retry = 0_u32;
        let mut timed_out_ever = false;
        let mut exclusive_next = false;
        loop {
            let permit = if exclusive_next {
                self.part_admission.acquire_exclusive().await
            } else {
                self.part_admission.acquire().await
            };
            let timeout_epoch = permit.timeout_epoch();
            let success_generation = permit.success_generation();
            let result = self
                .storage
                .upload_part(crate::storage::UploadPartRequest {
                    key: &record.key,
                    upload_id,
                    number: part.number,
                    data: &data,
                })
                .await;
            match result {
                Ok(uploaded) => {
                    if uploaded.number != part.number || uploaded.size != part.size {
                        self.part_admission.record_failure(
                            timeout_epoch,
                            success_generation,
                            false,
                        );
                        drop(permit);
                        return Err(Error::Integrity(format!(
                            "provider acknowledged part {} with unexpected identity",
                            part.number
                        )));
                    }
                    let Some(checksum) = uploaded.checksum else {
                        self.part_admission.record_failure(
                            timeout_epoch,
                            success_generation,
                            false,
                        );
                        drop(permit);
                        return Err(Error::Integrity(format!(
                            "provider returned no checksum for part {}",
                            part.number
                        )));
                    };
                    if checksum.algorithm() != ChecksumAlgorithm::Crc64Xz || checksum != actual_crc
                    {
                        self.part_admission.record_failure(
                            timeout_epoch,
                            success_generation,
                            false,
                        );
                        drop(permit);
                        return Err(Error::Integrity(format!(
                            "provider checksum for part {} does not match CRC64/XZ",
                            part.number
                        )));
                    }
                    // Only a valid, durably recorded receipt counts as a clean
                    // send; a timed-out attempt never reaches this branch.
                    if let Err(error) = self.manifest.mark_part_uploaded(
                        &attempt.token,
                        &PartRecord {
                            number: part.number,
                            offset: part.offset,
                            size: part.size,
                            sha256: part.sha256.clone(),
                            crc64_xz: part.crc64_xz.clone(),
                            opaque: uploaded.opaque,
                            status: PartStatus::Uploaded,
                        },
                    ) {
                        self.part_admission.record_failure(
                            timeout_epoch,
                            success_generation,
                            false,
                        );
                        drop(permit);
                        return Err(error);
                    }
                    self.part_admission.record_success(success_generation);
                    drop(permit);
                    self.emit(Event::PartUploaded {
                        key: record.key.clone(),
                        number: part.number,
                        size: part.size,
                        checksum,
                    });
                    return Ok(());
                }
                Err(error) => {
                    let timed_out = matches!(&error, StorageError::UploadPartTimeout { .. });
                    // Any timeout seen for this planned part reserves the last
                    // allowed retry for exclusive admission, even if later
                    // attempts fail with other transient errors.
                    timed_out_ever |= timed_out;
                    // Record the outcome before releasing the permit so the
                    // next admission is ordered after this state change.
                    self.part_admission.record_failure(
                        timeout_epoch,
                        success_generation,
                        timed_out,
                    );
                    // Never hold admission across backoff. The permit is
                    // released here, before the sleep below.
                    drop(permit);
                    if !error.is_transient() || retry >= self.config.max_retries {
                        // A timed-out part is transient (and may have applied);
                        // the durable row stays Uploading so the same attempt,
                        // part content and upload id remain resumable.
                        return Err(Error::Storage(error));
                    }
                    // The last allowed retry of a part that has ever timed out
                    // runs after all ordinary sends drain, so a finite retry
                    // budget is not spent repeating the exact congested shape.
                    exclusive_next = timed_out_ever && retry + 1 >= self.config.max_retries;
                    let delay = retry_delay(
                        self.config.retry_base_delay,
                        self.config.retry_max_delay,
                        &attempt.token,
                        part.number,
                        retry,
                    );
                    self.emit(Event::UploadRetry {
                        key: record.key.clone(),
                        number: part.number,
                        attempt: retry + 1,
                        delay_millis: delay.as_millis() as u64,
                    });
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    retry += 1;
                }
            }
        }
    }

    async fn list_all_parts(&self, key: ObjectKey, upload_id: String) -> Result<Vec<PartInfo>> {
        let mut marker = None;
        let mut parts: Vec<PartInfo> = Vec::new();
        loop {
            let page = self
                .storage
                .list_parts(ListPartsRequest {
                    key: &key,
                    upload_id: &upload_id,
                    marker,
                })
                .await?;
            let next = page.next_marker;
            if page.parts.is_empty() && next.is_some() {
                return Err(Error::Manifest(
                    "provider returned an empty truncated part page".into(),
                ));
            }
            for part in page.parts {
                if let Some(previous) = parts.last() {
                    if part.number <= previous.number {
                        return Err(Error::Manifest(
                            "provider returned non-increasing part numbers".into(),
                        ));
                    }
                }
                parts.push(part);
            }
            if parts.len() > MAX_PARTS as usize {
                return Err(Error::Manifest("provider returned too many parts".into()));
            }
            match next {
                Some(next) if Some(next) == marker => {
                    return Err(Error::Manifest(
                        "provider ListParts marker did not advance".into(),
                    ));
                }
                Some(next) => marker = Some(next),
                None => break,
            }
        }
        Ok(parts)
    }

    async fn verify_remote_parts(
        &self,
        key: &ObjectKey,
        upload_id: &str,
        parts: &[PartRecord],
    ) -> Result<()> {
        let remote = self
            .list_all_parts(key.clone(), upload_id.to_owned())
            .await?;
        let mut remote_by_number: BTreeMap<u32, PartInfo> =
            remote.into_iter().map(|part| (part.number, part)).collect();
        for part in parts {
            let remote_part = remote_by_number.remove(&part.number).ok_or_else(|| {
                Error::Manifest(format!("remote part {} is missing", part.number))
            })?;
            if remote_part.size != part.size {
                return Err(Error::Manifest(format!(
                    "remote part {} size {} differs from planned {}",
                    part.number, remote_part.size, part.size
                )));
            }
            if let Some(durable) = part.opaque.as_deref() {
                if remote_part
                    .opaque
                    .as_deref()
                    .is_some_and(|remote| remote != durable)
                {
                    return Err(Error::Manifest(format!(
                        "remote part {} token differs from the durable receipt",
                        part.number
                    )));
                }
            }
            if !part.uploaded() {
                return Err(Error::Manifest(format!(
                    "part {} has no durable upload receipt",
                    part.number
                )));
            }
        }
        if let Some(extra) = remote_by_number.keys().next() {
            return Err(Error::Manifest(format!(
                "remote multipart upload contains unplanned part {extra}"
            )));
        }
        Ok(())
    }
}

struct UploadStats {
    paused: bool,
}

struct PlannedFile {
    sha256: Checksum,
    whole_crc64_xz: Checksum,
    parts: Vec<PartPlan>,
}

fn check_eligibility(eligibility: &CreateEligibility) -> Result<()> {
    match eligibility {
        CreateEligibility::Eligible => Ok(()),
        CreateEligibility::Ineligible { reason } => Err(Error::Capability(format!(
            "adapter preflight rejected the create: {reason}"
        ))),
    }
}

fn normalize_prefix(prefix: Option<String>) -> Result<Option<String>> {
    let Some(prefix) = prefix else {
        return Ok(None);
    };
    let trimmed = prefix.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    // A leading slash is a common way to write an absolute prefix; strip it
    // and validate the rest strictly so traversal still fails closed.
    let relative = trimmed.trim_start_matches('/');
    if relative.is_empty() {
        return Ok(None);
    }
    ObjectKey::new(relative).map_err(Error::InvalidInput)?;
    Ok(Some(relative.to_owned()))
}

fn plan_file(path: PathBuf, fingerprint: FileFingerprint, part_size: u64) -> Result<PlannedFile> {
    if part_size == 0 {
        return Err(Error::InvalidInput("part size must be positive".into()));
    }
    let size = fingerprint.size;
    let part_count = size.div_ceil(part_size).max(1);
    if part_count > MAX_PARTS {
        return Err(Error::InvalidInput(format!(
            "object needs {part_count} parts, exceeding the limit of {MAX_PARTS}"
        )));
    }

    let mut file = std::fs::File::open(&path)?;
    let before = FileFingerprint::from_metadata(&file.metadata()?)?;
    if before != fingerprint {
        return Err(Error::Manifest(format!(
            "source changed before hashing: {}",
            path.display()
        )));
    }
    let mut whole_sha = Sha256::new();
    let crc64 = crc::Crc::<u64>::new(&crc::CRC_64_XZ);
    let mut whole_crc = crc64.digest();
    let mut parts = Vec::with_capacity(part_count as usize);
    let mut offset = 0_u64;
    for number in 0..part_count {
        let len = (size - offset).min(part_size);
        let mut buffer = vec![0_u8; len as usize];
        use std::io::Read;
        file.read_exact(&mut buffer)?;
        whole_sha.update(&buffer);
        whole_crc.update(&buffer);
        parts.push(PartPlan {
            number: (number + 1) as u32,
            offset,
            size: len,
            sha256: Checksum::sha256(&buffer),
            crc64_xz: Checksum::crc64_xz(&buffer),
        });
        offset += len;
    }
    use std::io::Read;
    let mut extra = [0_u8; 1];
    if file.read(&mut extra)? != 0 {
        return Err(Error::Manifest(format!(
            "source grew while hashing: {}",
            path.display()
        )));
    }
    let after = FileFingerprint::from_metadata(&std::fs::metadata(&path)?)?;
    if after != fingerprint {
        return Err(Error::Manifest(format!(
            "source changed while hashing: {}",
            path.display()
        )));
    }
    Ok(PlannedFile {
        sha256: Checksum::new(ChecksumAlgorithm::Sha256, hex::encode(whole_sha.finalize())),
        whole_crc64_xz: Checksum::new(
            ChecksumAlgorithm::Crc64Xz,
            format!("{:016x}", whole_crc.finalize()),
        ),
        parts,
    })
}

async fn read_part(path: &Path, offset: u64, size: u64) -> Result<Vec<u8>> {
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let len = usize::try_from(size)
        .map_err(|_| Error::InvalidInput("part is too large for this platform".into()))?;
    let mut data = vec![0_u8; len];
    file.read_exact(&mut data).await?;
    Ok(data)
}

fn retry_delay(base: Duration, max: Duration, token: &str, number: u32, retry: u32) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let factor = 1_u32.checked_shl(retry.min(20)).unwrap_or(u32::MAX);
    let exponential = base.saturating_mul(factor);
    let bounded = exponential.min(max);
    let jitter_cap = (bounded.as_millis() / 2).max(1) as u64;
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in token
        .as_bytes()
        .iter()
        .chain(number.to_le_bytes().iter())
        .chain(retry.to_le_bytes().iter())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    let jitter = Duration::from_millis(hash % jitter_cap);
    bounded.saturating_add(jitter).min(max)
}
