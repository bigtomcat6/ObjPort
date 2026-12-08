// SPDX-License-Identifier: Apache-2.0
//! Transfer queue contracts and shared state.
//!
//! The queue is deliberately a small, testable state machine. Every public
//! mutation goes through the worker thread; the UI reads immutable snapshots.
//! Running uploads delegate pause to `objport_core::Engine` (which stops at
//! durable part/Complete checkpoints), while downloads stop at a ranged-body
//! chunk boundary through a watch signal and keep their identity-bound `.part`
//! and `.part.meta` staging pair. Neither path deletes durable progress on
//! pause.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use objport_core::{Engine, ObjectKey, StorageClass, Target};

use crate::jobs::browse::{BrowseCapabilities, BrowseStorageHandle};
use crate::jobs::error::{JobError, QueueError, SubmitError};
use crate::jobs::log::{JobLog, LogStore};
use crate::jobs::plan::{
    ActionPlanner, ChangeClassPlan, ChangeClassRequest, CreateFolderPlan, CreateFolderRequest,
    DeletePlan, DeleteRequest, DownloadPlan, DownloadRequest, FragmentCleanupPlan,
    FragmentCleanupRequest, RestorePlan, RestoreRequest,
};
use crate::jobs::scope::JobScope;
use crate::jobs::scope::{ScopeAuthority, ScopeStamp};

/// Stable queue-local row identifier. It is not an object key and contains no
/// secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub u64);

impl std::fmt::Display for JobId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "job-{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Upload,
    Download,
    Delete,
    Restore,
    ChangeClass,
    CreateFolder,
    CleanupFragments,
}

impl JobKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Upload => "Upload",
            Self::Download => "Download",
            Self::Delete => "Delete",
            Self::Restore => "Restore",
            Self::ChangeClass => "Change storage class",
            Self::CreateFolder => "Create folder",
            Self::CleanupFragments => "Clean up fragments",
        }
    }

    pub fn max_parallel(self) -> usize {
        match self {
            Self::Upload => 4,
            Self::Download => 4,
            _ => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobPhase {
    Queued,
    Preparing,
    Uploading,
    Verifying,
    Converting,
    Downloading,
    Writing,
    Finalizing,
    Paused,
    Completed,
    Skipped,
    SkippedRemoteExisting,
    Failed,
    Conflict,
    NeedsAttention,
}

impl JobPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Skipped
                | Self::SkippedRemoteExisting
                | Self::Failed
                | Self::Conflict
                | Self::NeedsAttention
        )
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preparing
                | Self::Uploading
                | Self::Verifying
                | Self::Converting
                | Self::Downloading
                | Self::Writing
                | Self::Finalizing
        )
    }

    /// A skip is a terminal outcome that wrote nothing. It is not a success
    /// with bytes transferred and it is never retried by Retry Failed.
    pub fn is_success(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Skipped | Self::SkippedRemoteExisting
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Preparing => "Preparing",
            Self::Uploading => "Uploading",
            Self::Verifying => "Verifying CRC/SHA-256",
            Self::Converting => "Converting storage class",
            Self::Downloading => "Downloading",
            Self::Writing => "Writing file",
            Self::Finalizing => "Finalizing",
            Self::Paused => "Paused",
            Self::Completed => "Completed",
            Self::Skipped => "Skipped",
            Self::SkippedRemoteExisting => "Skipped: remote key exists",
            Self::Failed => "Failed",
            Self::Conflict => "Conflict",
            Self::NeedsAttention => "Needs attention",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadEntry {
    pub key: ObjectKey,
    pub size_bytes: u64,
    /// Actual native-picker source file for a direct selection. The upload
    /// worker registers this exact file (any extension or dotfile) before
    /// dispatch; `None` means the key must already be registered by a scan.
    pub source_path: Option<PathBuf>,
}

impl UploadEntry {
    pub fn new(key: ObjectKey, size_bytes: u64) -> Self {
        Self {
            key,
            size_bytes,
            source_path: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadLifecycle {
    /// Upload to Standard only.
    Standard,
    /// Upload to Standard, verify, then conditionally transition.
    StandardThenConvert { class: StorageClass },
    /// Write the selected class directly.
    Direct { class: StorageClass },
    /// Upload to Standard and let a bucket lifecycle rule convert later.
    BucketLifecycle { class: StorageClass },
}

impl UploadLifecycle {
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard only",
            Self::StandardThenConvert { class } => match class {
                StorageClass::DeepColdArchive => {
                    "Standard, verify, then convert to DeepColdArchive"
                }
                _ => "Standard, verify, then convert",
            },
            Self::Direct { class } => match class {
                StorageClass::DeepColdArchive => "Direct to DeepColdArchive",
                _ => "Direct to the selected class",
            },
            Self::BucketLifecycle { .. } => "Standard, bucket lifecycle later",
        }
    }

    pub fn target_class(self) -> Option<StorageClass> {
        match self {
            Self::Standard | Self::BucketLifecycle { .. } => None,
            Self::StandardThenConvert { class } | Self::Direct { class } => Some(class),
        }
    }

    /// True when this lifecycle requires an automatic post-upload transition.
    pub fn requires_transition(self) -> Option<StorageClass> {
        match self {
            Self::StandardThenConvert { class } => Some(class),
            _ => None,
        }
    }

    pub fn is_direct(self) -> bool {
        matches!(self, Self::Direct { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadRejection {
    pub key: ObjectKey,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadSubmission {
    pub job_ids: Vec<JobId>,
    pub rejected: Vec<UploadRejection>,
}

#[derive(Debug)]
pub struct UploadBatch {
    pub scope: ScopeStamp,
    pub lifecycle: UploadLifecycle,
    pub entries: Vec<UploadEntry>,
}

/// Read-only HEAD fields carried by the core skip outcome. Every field is
/// optional; an adapter that cannot report one leaves it unknown.
pub type RemoteExistingDetails = objport_core::RemoteHeadDetails;

/// One transient transfer-panel review row for a key skipped because it
/// already exists remotely. It is never persisted; a re-upload may add it
/// again. The only action is acknowledging the skip: nothing is overwritten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteExistingReview {
    pub job: JobId,
    pub key: String,
    pub local_path: Option<String>,
    pub local_size: u64,
    pub remote: RemoteExistingDetails,
}

/// Short, stable category for a terminal upload failure.
///
/// The transfer row localizes this into one short reason; the full key and the
/// original safe engine diagnostic are written through the job-failure log
/// path. The row never repeats the key because the name column already shows
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadFailureReason {
    Timeout,
    /// The part deadline expired after a send may have reached the provider;
    /// the row must not present the remote part as definitely failed,
    /// rejected or absent.
    TimeoutUncertain,
    Network,
    Permission,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSnapshot {
    pub id: JobId,
    pub kind: JobKind,
    pub phase: JobPhase,
    pub label: String,
    pub object_key: Option<String>,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Lifetime average for this job. The queue also publishes a recent
    /// aggregate rate in [`QueueSnapshot::speed_bps`].
    pub speed_bps: u64,
    pub started_at_unix_millis: Option<u128>,
    pub finished_at_unix_millis: Option<u128>,
    pub attempts: u32,
    pub message: String,
    /// Set only for a terminal upload failure; the UI localizes this instead
    /// of presenting the full diagnostic in the narrow status column.
    pub failure_reason: Option<UploadFailureReason>,
    pub request_id: Option<String>,
}

impl JobSnapshot {
    pub fn fraction(&self) -> f32 {
        if self.bytes_total == 0 {
            0.0
        } else {
            (self.bytes_done as f64 / self.bytes_total as f64).clamp(0.0, 1.0) as f32
        }
    }

    pub fn eta_seconds(&self) -> Option<u64> {
        if self.bytes_total == 0 || self.speed_bps == 0 || self.bytes_done >= self.bytes_total {
            return None;
        }
        Some((self.bytes_total - self.bytes_done).div_ceil(self.speed_bps))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub total: usize,
    pub queued: usize,
    pub active: usize,
    pub paused: usize,
    pub completed: usize,
    pub skipped: usize,
    pub skipped_remote_existing: usize,
    pub failed: usize,
    pub conflicts: usize,
    pub needs_attention: usize,
    pub bytes_total: u64,
    pub bytes_done: u64,
    /// Aggregate recent speed over the last two seconds of sampled counters.
    pub speed_bps: u64,
    pub eta_seconds: Option<u64>,
    pub is_paused: bool,
}

#[derive(Clone, Debug)]
pub enum JobEvent {
    JobAdded(JobSnapshot),
    JobUpdated(JobSnapshot),
    JobFinished(JobSnapshot),
    /// A terminal skip because the remote key already exists. The shell adds a
    /// transient review row; the queue statistics stay separate.
    RemoteExistingReview(RemoteExistingReview),
    JobRemoved(JobId),
    QueueChanged(QueueSnapshot),
    Log(JobLog),
    PausedChanged(bool),
    Message(String),
}

#[derive(Clone)]
pub struct JobQueueOptions {
    pub storage: BrowseStorageHandle,
    pub engine: Option<Arc<Engine>>,
    pub scope: JobScope,
    /// Adapter capability set for dialogs/plans. `conservative()` is the safe
    /// default; the shell passes the provider's advertised set.
    pub capabilities: BrowseCapabilities,
    /// Upper bound for concurrent transfer jobs. Action jobs are serialized.
    pub max_parallel: usize,
    pub log_capacity: usize,
    pub log_path: Option<PathBuf>,
}

impl JobQueueOptions {
    pub fn new(storage: BrowseStorageHandle, scope: JobScope) -> Self {
        Self {
            storage,
            engine: None,
            scope,
            capabilities: BrowseCapabilities::conservative(),
            max_parallel: 2,
            log_capacity: 500,
            log_path: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum JobSpec {
    Upload(UploadSpec),
    Download(DownloadSpec),
    Delete(DeletePlan),
    Restore(RestorePlan),
    ChangeClass(ChangeClassPlan),
    CreateFolder(CreateFolderPlan),
    CleanupFragments(FragmentCleanupPlan),
}

impl JobSpec {
    pub(crate) fn kind(&self) -> JobKind {
        match self {
            Self::Upload(_) => JobKind::Upload,
            Self::Download(_) => JobKind::Download,
            Self::Delete(_) => JobKind::Delete,
            Self::Restore(_) => JobKind::Restore,
            Self::ChangeClass(_) => JobKind::ChangeClass,
            Self::CreateFolder(_) => JobKind::CreateFolder,
            Self::CleanupFragments(_) => JobKind::CleanupFragments,
        }
    }

    pub(crate) fn bytes_total(&self) -> u64 {
        match self {
            Self::Upload(spec) => spec.entry.size_bytes,
            Self::Download(spec) => spec.entry.size_bytes,
            _ => 0,
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::Upload(spec) => spec.entry.key.to_string(),
            Self::Download(spec) => spec.entry.key.clone(),
            Self::Delete(plan) => format!("Delete {} object(s)", plan.objects().len()),
            Self::Restore(plan) => format!("Restore {} object(s)", plan.restorable().len()),
            Self::ChangeClass(plan) => {
                format!("Change class for {} object(s)", plan.moves().len())
            }
            Self::CreateFolder(plan) => format!("Create folder {}", plan.key()),
            Self::CleanupFragments(plan) => {
                format!("Clean up {} fragment(s)", plan.fragments().len())
            }
        }
    }

    pub(crate) fn object_key(&self) -> Option<String> {
        match self {
            Self::Upload(spec) => Some(spec.entry.key.to_string()),
            Self::Download(spec) => Some(spec.entry.key.clone()),
            Self::CreateFolder(plan) => Some(plan.key().to_owned()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct UploadSpec {
    pub(crate) entry: UploadEntry,
    pub(crate) lifecycle: UploadLifecycle,
    pub(crate) scope: ScopeStamp,
}

#[derive(Clone, Debug)]
pub(crate) struct DownloadSpec {
    pub(crate) entry: DownloadSpecEntry,
    pub(crate) relative_path: String,
    pub(crate) destination_root: PathBuf,
    pub(crate) scope: ScopeStamp,
}

#[derive(Clone, Debug)]
pub(crate) struct DownloadSpecEntry {
    pub(crate) key: String,
    pub(crate) size_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RunningTransfer {
    pub(crate) kind: JobKind,
    pub(crate) bytes_done: u64,
}

pub(crate) struct SharedState {
    pub(crate) next_id: AtomicU64,
    pub(crate) jobs: Mutex<BTreeMap<JobId, JobSnapshot>>,
    pub(crate) queue: Mutex<VecDeque<JobId>>,
    pub(crate) running: Mutex<BTreeMap<JobId, RunningTransfer>>,
    pub(crate) paused: AtomicBool,
    /// Waitable mirror of `paused` for a running download's chunk-boundary
    /// pause check. `send_replace` keeps the latest value even with no
    /// receiver, so a download that starts after a pause still observes it.
    pub(crate) pause_signal: tokio::sync::watch::Sender<bool>,
    pub(crate) scope: ScopeAuthority,
    pub(crate) logs: LogStore,
    pub(crate) events: Sender<JobEvent>,
    pub(crate) speed_samples: Mutex<VecDeque<(Instant, u64)>>,
    pub(crate) target: Target,
}

impl SharedState {
    pub(crate) fn new(
        scope: JobScope,
        log_capacity: usize,
        log_path: Option<PathBuf>,
        events: Sender<JobEvent>,
    ) -> Self {
        let (pause_signal, _) = tokio::sync::watch::channel(false);
        Self {
            next_id: AtomicU64::new(1),
            jobs: Mutex::new(BTreeMap::new()),
            queue: Mutex::new(VecDeque::new()),
            running: Mutex::new(BTreeMap::new()),
            paused: AtomicBool::new(false),
            pause_signal,
            scope: ScopeAuthority::new(&scope),
            logs: LogStore::new(log_capacity, log_path),
            events,
            speed_samples: Mutex::new(VecDeque::new()),
            target: scope.target().clone(),
        }
    }

    pub(crate) fn stamp(&self) -> ScopeStamp {
        self.scope.stamp()
    }

    pub(crate) fn pause_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.pause_signal.subscribe()
    }

    /// Update both the authoritative flag and the waitable signal. The flag is
    /// still what dispatch and the snapshot read; the signal wakes a running
    /// download so it can stop at the next ranged-body chunk boundary.
    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        self.pause_signal.send_replace(paused);
    }

    pub(crate) fn new_job(&self, spec: &JobSpec) -> JobSnapshot {
        let id = JobId(self.next_id.fetch_add(1, Ordering::SeqCst));
        JobSnapshot {
            id,
            kind: spec.kind(),
            phase: JobPhase::Queued,
            label: spec.label(),
            object_key: spec.object_key(),
            bytes_done: 0,
            bytes_total: spec.bytes_total(),
            speed_bps: 0,
            started_at_unix_millis: None,
            finished_at_unix_millis: None,
            attempts: 0,
            message: String::new(),
            failure_reason: None,
            request_id: None,
        }
    }

    pub(crate) fn add_job(&self, snapshot: JobSnapshot) {
        let mut jobs = self.lock_jobs();
        jobs.insert(snapshot.id, snapshot.clone());
        drop(jobs);
        self.emit(JobEvent::JobAdded(snapshot));
        self.emit(JobEvent::QueueChanged(self.snapshot()));
    }

    pub(crate) fn enqueue(&self, id: JobId) {
        let mut queue = self.lock_queue();
        if !queue.contains(&id) {
            queue.push_back(id);
        }
    }

    pub(crate) fn take_next(&self) -> Option<JobId> {
        self.lock_queue().pop_front()
    }

    pub(crate) fn requeue_front(&self, id: JobId) {
        self.lock_queue().push_front(id);
    }

    pub(crate) fn update(
        &self,
        id: JobId,
        update: impl FnOnce(&mut JobSnapshot),
    ) -> Option<JobSnapshot> {
        let mut jobs = self.lock_jobs();
        let job = jobs.get_mut(&id)?;
        update(job);
        let snapshot = job.clone();
        drop(jobs);
        self.emit(JobEvent::JobUpdated(snapshot.clone()));
        self.emit(JobEvent::QueueChanged(self.snapshot()));
        Some(snapshot)
    }

    pub(crate) fn finish(&self, id: JobId, phase: JobPhase, message: impl Into<String>) {
        self.finish_with_reason(id, phase, message, None);
    }

    pub(crate) fn finish_with_reason(
        &self,
        id: JobId,
        phase: JobPhase,
        message: impl Into<String>,
        failure_reason: Option<UploadFailureReason>,
    ) {
        let now = unix_millis();
        let snapshot = self.update(id, |job| {
            job.phase = phase;
            job.message = message.into();
            job.failure_reason = failure_reason;
            job.finished_at_unix_millis = Some(now);
            if job.bytes_done > job.bytes_total {
                job.bytes_total = job.bytes_done;
            }
        });
        self.lock_running().remove(&id);
        self.prune_speed_samples();
        if let Some(snapshot) = snapshot {
            if phase.is_terminal() {
                self.emit(JobEvent::JobFinished(snapshot));
            }
        }
        self.emit(JobEvent::QueueChanged(self.snapshot()));
    }

    pub(crate) fn log(&self, mut entry: JobLog) {
        entry.message = crate::jobs::log::sanitize_log_text(&entry.message);
        self.logs.push(entry.clone());
        self.emit(JobEvent::Log(entry));
    }

    pub(crate) fn emit(&self, event: JobEvent) {
        let _ = self.events.try_send(event);
    }

    pub(crate) fn snapshot(&self) -> QueueSnapshot {
        let jobs = self.lock_jobs();
        let mut snapshot = QueueSnapshot {
            total: jobs.len(),
            is_paused: self.paused.load(Ordering::SeqCst),
            ..QueueSnapshot::default()
        };
        for job in jobs.values() {
            snapshot.bytes_total = snapshot.bytes_total.saturating_add(job.bytes_total);
            snapshot.bytes_done = snapshot.bytes_done.saturating_add(job.bytes_done);
            match job.phase {
                JobPhase::Queued => snapshot.queued += 1,
                phase if phase.is_active() => snapshot.active += 1,
                JobPhase::Paused => snapshot.paused += 1,
                JobPhase::Completed => snapshot.completed += 1,
                JobPhase::Skipped => snapshot.skipped += 1,
                JobPhase::SkippedRemoteExisting => snapshot.skipped_remote_existing += 1,
                JobPhase::Failed => snapshot.failed += 1,
                JobPhase::Conflict => snapshot.conflicts += 1,
                JobPhase::NeedsAttention => snapshot.needs_attention += 1,
                _ => {}
            }
        }
        snapshot.speed_bps = self.recent_speed(snapshot.bytes_done);
        if snapshot.speed_bps > 0 && snapshot.bytes_done < snapshot.bytes_total {
            snapshot.eta_seconds =
                Some((snapshot.bytes_total - snapshot.bytes_done).div_ceil(snapshot.speed_bps));
        }
        snapshot
    }

    fn recent_speed(&self, bytes_done: u64) -> u64 {
        let now = Instant::now();
        let mut samples = self
            .speed_samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        samples.push_back((now, bytes_done));
        while samples
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_secs(3))
        {
            samples.pop_front();
        }
        match (samples.front(), samples.back()) {
            (Some((start, start_bytes)), Some((end, end_bytes)))
                if end_bytes > start_bytes && end > start =>
            {
                let seconds = end.duration_since(*start).as_secs_f64().max(0.001);
                ((end_bytes - start_bytes) as f64 / seconds) as u64
            }
            _ => 0,
        }
    }

    fn prune_speed_samples(&self) {
        let now = Instant::now();
        let mut samples = self
            .speed_samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while samples
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_secs(10))
        {
            samples.pop_front();
        }
    }

    pub(crate) fn job(&self, id: JobId) -> Option<JobSnapshot> {
        self.lock_jobs().get(&id).cloned()
    }

    pub(crate) fn lock_jobs(&self) -> std::sync::MutexGuard<'_, BTreeMap<JobId, JobSnapshot>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lock_queue(&self) -> std::sync::MutexGuard<'_, VecDeque<JobId>> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lock_running(
        &self,
    ) -> std::sync::MutexGuard<'_, BTreeMap<JobId, RunningTransfer>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub(crate) enum Command {
    Enqueue(JobId, Box<JobSpec>),
    PauseAll,
    ResumeAll,
    RetryFailed,
    ClearCompleted,
    Shutdown,
}

/// Handle to one running queue. Cloning is cheap and safe.
#[derive(Clone)]
pub struct JobQueue {
    commands: Sender<Command>,
    events: Receiver<JobEvent>,
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    capabilities: BrowseCapabilities,
    engine: Option<Arc<Engine>>,
    worker: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    closed: Arc<AtomicBool>,
    accepting: Arc<Mutex<bool>>,
}

impl std::fmt::Debug for JobQueue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JobQueue")
            .field("target", &self.state.target)
            .field("jobs", &self.state.snapshot().total)
            .finish()
    }
}

impl JobQueue {
    pub fn start(options: JobQueueOptions) -> Result<Self, JobError> {
        let storage_target = options.storage.target().clone();
        if &storage_target != options.scope.target() {
            return Err(JobError::InvalidInput(
                "the browse storage target does not match the confirmed scope".into(),
            ));
        }
        if let Some(engine) = &options.engine {
            if engine.target() != &storage_target {
                return Err(JobError::TargetMismatch);
            }
        }
        let (events_tx, events_rx) = async_channel::unbounded();
        let (command_tx, command_rx) = async_channel::unbounded();
        let state = Arc::new(SharedState::new(
            options.scope.clone(),
            options.log_capacity,
            options.log_path.clone(),
            events_tx,
        ));
        let worker_state = state.clone();
        let worker_storage = options.storage.clone();
        let worker_engine = options.engine.clone();
        let max_parallel = options.max_parallel.max(1);
        let worker = std::thread::Builder::new()
            .name("objport-job-queue".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        worker_state.emit(JobEvent::Message(format!(
                            "The job worker runtime could not start: {error}"
                        )));
                        return;
                    }
                };
                runtime.block_on(crate::jobs::queue::run_worker(
                    worker_state,
                    worker_storage,
                    worker_engine,
                    command_rx,
                    max_parallel,
                ));
            })
            .map_err(|error| JobError::Worker(error.to_string()))?;
        Ok(Self {
            commands: command_tx,
            events: events_rx,
            state,
            storage: options.storage,
            capabilities: options.capabilities,
            engine: options.engine,
            worker: Arc::new(Mutex::new(Some(worker))),
            closed: Arc::new(AtomicBool::new(false)),
            accepting: Arc::new(Mutex::new(true)),
        })
    }

    pub fn events(&self) -> Receiver<JobEvent> {
        self.events.clone()
    }

    pub fn scope_stamp(&self) -> ScopeStamp {
        self.state.stamp()
    }

    pub fn change_scope_prefix(&self, prefix: &str) -> Result<ScopeStamp, JobError> {
        self.state.scope.change_prefix(prefix)
    }

    pub fn target(&self) -> &Target {
        &self.state.target
    }

    pub fn snapshot(&self) -> QueueSnapshot {
        self.state.snapshot()
    }

    pub fn jobs(&self) -> Vec<JobSnapshot> {
        self.state.lock_jobs().values().cloned().collect()
    }

    pub fn job(&self, id: JobId) -> Option<JobSnapshot> {
        self.state.lock_jobs().get(&id).cloned()
    }

    pub fn logs(&self) -> Vec<JobLog> {
        self.state.logs.entries()
    }

    pub fn planner(&self) -> ActionPlanner {
        ActionPlanner::new(
            self.storage.clone(),
            self.capabilities.clone(),
            self.state.stamp(),
        )
    }

    pub fn enqueue_upload(&self, batch: UploadBatch) -> Result<UploadSubmission, SubmitError> {
        let Some(engine) = &self.engine else {
            return Err(SubmitError::Queue(QueueError::Job(
                JobError::NoUploadEngine,
            )));
        };
        validate_scope(&self.state, &batch.scope)?;
        validate_lifecycle(batch.lifecycle)?;
        let mut job_ids = Vec::new();
        let mut rejected = Vec::new();
        for entry in batch.entries {
            if entry.key.as_str().is_empty() {
                rejected.push(UploadRejection {
                    key: entry.key,
                    reason: "empty object key".to_owned(),
                });
                continue;
            }
            match engine.snapshot_key(&entry.key) {
                Ok(Some(_)) => {}
                Ok(None) if entry.source_path.is_some() => {
                    // The upload worker registers the explicitly selected file
                    // immediately before dispatch, so an extensionless or
                    // dotfile selection never needs a sibling folder scan.
                }
                Ok(None) => {
                    rejected.push(UploadRejection {
                        key: entry.key,
                        reason: "not registered in the durable manifest; scan it first".to_owned(),
                    });
                    continue;
                }
                Err(error) => {
                    rejected.push(UploadRejection {
                        key: entry.key,
                        reason: error.to_string(),
                    });
                    continue;
                }
            }
            let spec = JobSpec::Upload(UploadSpec {
                entry,
                lifecycle: batch.lifecycle,
                scope: batch.scope.clone(),
            });
            let id = self.submit_internal(spec)?;
            job_ids.push(id);
        }
        Ok(UploadSubmission { job_ids, rejected })
    }

    pub fn enqueue_download(&self, plan: DownloadPlan) -> Result<Vec<JobId>, SubmitError> {
        validate_scope(&self.state, &plan.scope)?;
        let entries = plan.entries().to_vec();
        if entries.is_empty() {
            return Err(SubmitError::EmptyPlan);
        }
        let mut ids = Vec::new();
        for entry in entries {
            let relative_path = entry
                .destination
                .strip_prefix(&plan.destination_root)
                .map_err(|_| SubmitError::EmptyPlan)?
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            let spec = JobSpec::Download(DownloadSpec {
                entry: DownloadSpecEntry {
                    key: entry.key.clone(),
                    size_bytes: entry.size,
                },
                relative_path,
                destination_root: plan.destination_root.clone(),
                scope: plan.scope().clone(),
            });
            ids.push(self.submit_internal(spec)?);
        }
        Ok(ids)
    }

    pub fn submit_delete(&self, plan: DeletePlan) -> Result<JobId, SubmitError> {
        plan.validate_for_submit(&self.state)?;
        self.submit_internal(JobSpec::Delete(plan))
    }

    pub fn submit_restore(&self, plan: RestorePlan) -> Result<JobId, SubmitError> {
        plan.validate_for_submit(&self.state)?;
        self.submit_internal(JobSpec::Restore(plan))
    }

    pub fn submit_change_class(&self, plan: ChangeClassPlan) -> Result<JobId, SubmitError> {
        plan.validate_for_submit(&self.state)?;
        self.submit_internal(JobSpec::ChangeClass(plan))
    }

    pub fn submit_create_folder(&self, plan: CreateFolderPlan) -> Result<JobId, SubmitError> {
        plan.validate_for_submit(&self.state)?;
        self.submit_internal(JobSpec::CreateFolder(plan))
    }

    pub fn submit_fragment_cleanup(&self, plan: FragmentCleanupPlan) -> Result<JobId, SubmitError> {
        plan.validate_for_submit(&self.state)?;
        self.submit_internal(JobSpec::CleanupFragments(plan))
    }

    pub fn pause_all(&self) {
        // The atomic flag is authoritative and is read by dispatch and by
        // running downloads; the engine's cooperative pause is read at every
        // durable upload checkpoint. The command only updates rows.
        self.state.set_paused(true);
        if let Some(engine) = &self.engine {
            engine.pause_uploads();
        }
        let _ = self.commands.try_send(Command::PauseAll);
        self.state.emit(JobEvent::PausedChanged(true));
    }

    pub fn resume_all(&self) {
        self.state.set_paused(false);
        if let Some(engine) = &self.engine {
            engine.resume_uploads();
        }
        let _ = self.commands.try_send(Command::ResumeAll);
        self.state.emit(JobEvent::PausedChanged(false));
    }

    pub fn retry_failed(&self) {
        if *self.accepting.lock().unwrap_or_else(|err| err.into_inner()) {
            let _ = self.commands.try_send(Command::RetryFailed);
        }
    }

    pub fn clear_completed(&self) {
        let _ = self.commands.try_send(Command::ClearCompleted);
    }

    pub fn shutdown(&self) {
        self.retire();
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.commands.try_send(Command::Shutdown);
        if let Some(engine) = &self.engine {
            engine.pause_uploads();
        }
        if let Ok(mut worker) = self.worker.lock() {
            let _ = worker.take();
        }
    }

    /// Reject new work but keep accepted jobs, their original session and receipts.
    pub(crate) fn retire(&self) {
        *self.accepting.lock().unwrap_or_else(|err| err.into_inner()) = false;
    }

    pub(crate) fn accepts_work(&self) -> bool {
        *self.accepting.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn submit_internal(&self, spec: JobSpec) -> Result<JobId, SubmitError> {
        let accepting = self.accepting.lock().unwrap_or_else(|err| err.into_inner());
        if !*accepting {
            return Err(SubmitError::Queue(QueueError::Closed));
        }
        let job = self.state.new_job(&spec);
        let id = job.id;
        self.state.add_job(job);
        self.state.enqueue(id);
        self.commands
            .try_send(Command::Enqueue(id, Box::new(spec)))
            .map_err(|_| SubmitError::Queue(QueueError::Closed))?;
        Ok(id)
    }
}

pub(crate) async fn run_worker(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    engine: Option<Arc<Engine>>,
    commands: Receiver<Command>,
    max_parallel: usize,
) {
    state.emit(JobEvent::QueueChanged(state.snapshot()));
    let mut specs: BTreeMap<JobId, JobSpec> = BTreeMap::new();
    let mut paused_specs: BTreeMap<JobId, JobSpec> = BTreeMap::new();
    let mut retryable: BTreeMap<JobId, JobSpec> = BTreeMap::new();
    let mut in_flight: BTreeSet<JobId> = BTreeSet::new();
    let mut active: tokio::task::JoinSet<(JobId, JobSpec, bool)> = tokio::task::JoinSet::new();
    let mut active_count = 0_usize;

    loop {
        // Collect completions first so capacity and retry state are current.
        while let Some(result) = active.try_join_next() {
            active_count = active_count.saturating_sub(1);
            match result {
                Ok((id, spec, succeeded)) => {
                    in_flight.remove(&id);
                    let phase = state.job(id).map(|job| job.phase);
                    if matches!(phase, Some(JobPhase::Paused)) {
                        paused_specs.insert(id, spec);
                        if !state.paused.load(Ordering::SeqCst) {
                            // Resume already arrived while the task was
                            // stopping; make the same durable work runnable.
                            if let Some(spec) = paused_specs.remove(&id) {
                                state.update(id, |job| {
                                    job.phase = JobPhase::Queued;
                                    job.message = "Queued to resume after pause".to_owned();
                                });
                                specs.insert(id, spec);
                                state.enqueue(id);
                            }
                        }
                    } else if !succeeded && spec.kind() != JobKind::ChangeClass {
                        // A started class change is never replayed from a
                        // stored spec: a same-key copy may already have
                        // applied, so it needs a fresh inspect/preflight.
                        retryable.insert(id, spec);
                    } else {
                        specs.remove(&id);
                    }
                }
                Err(error) => {
                    state.log(JobLog::new(
                        crate::jobs::log::LogLevel::Error,
                        None,
                        format!("A job task ended unexpectedly: {error}"),
                    ));
                }
            }
        }

        if active_count < max_parallel && !state.paused.load(Ordering::SeqCst) {
            let mut queued_but_in_flight = false;
            while let Some(id) = state.take_next() {
                if in_flight.contains(&id) {
                    // It is already running; leave it and try the next row.
                    state.enqueue(id);
                    queued_but_in_flight = true;
                    break;
                }
                let Some(spec) = specs.get(&id).cloned() else {
                    // This can only happen if the spec command has not been
                    // processed yet. Put the row back and wait for the command.
                    state.requeue_front(id);
                    break;
                };
                in_flight.insert(id);
                let job_state = state.clone();
                let job_storage = storage.clone();
                let job_engine = engine.clone();
                active.spawn(async move {
                    let (spec, succeeded) =
                        crate::jobs::queue::run_one(job_state, job_storage, job_engine, id, spec)
                            .await;
                    (id, spec, succeeded)
                });
                active_count += 1;
                if active_count >= max_parallel {
                    break;
                }
            }
            if queued_but_in_flight {
                // Nothing else can be dispatched until the running task
                // reaches a checkpoint. Yield instead of spinning.
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        }

        let command: Result<Command, ()> = if active_count > 0 {
            // tokio::select! is unavailable because the app's tokio feature
            // set intentionally excludes macros. Poll the command channel
            // while transfers run; a 10 ms latency is invisible to the UI and
            // avoids blocking completion collection.
            match commands.try_recv() {
                Ok(command) => Ok(command),
                Err(async_channel::TryRecvError::Empty) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
                Err(async_channel::TryRecvError::Closed) => Err(()),
            }
        } else {
            commands.recv().await.map_err(|_| ())
        };

        match command {
            Ok(Command::Enqueue(id, spec)) => {
                specs.insert(id, *spec);
                // The row is already in the shared queue, but make ordering
                // independent of the state enqueue/spec-send race.
                state.enqueue(id);
            }
            Ok(Command::PauseAll) => {
                state.set_paused(true);
                if let Some(engine) = &engine {
                    engine.pause_uploads();
                }
                for id in specs.keys() {
                    if state
                        .job(*id)
                        .is_some_and(|job| job.started_at_unix_millis.is_none())
                    {
                        state.update(*id, |job| {
                            job.phase = JobPhase::Paused;
                            job.message = "Paused before start".to_owned();
                        });
                    }
                }
                state.emit(JobEvent::QueueChanged(state.snapshot()));
            }
            Ok(Command::ResumeAll) => {
                state.set_paused(false);
                if let Some(engine) = &engine {
                    engine.resume_uploads();
                }
                let paused: Vec<JobId> = state
                    .lock_jobs()
                    .iter()
                    .filter(|(_, job)| {
                        job.phase == JobPhase::Paused && !in_flight.contains(&job.id)
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in paused {
                    if let Some(spec) = paused_specs.remove(&id).or_else(|| specs.get(&id).cloned())
                    {
                        state.update(id, |job| {
                            job.phase = JobPhase::Queued;
                            job.message = "Queued after resume".to_owned();
                        });
                        specs.insert(id, spec);
                        state.enqueue(id);
                    }
                }
                state.emit(JobEvent::QueueChanged(state.snapshot()));
            }
            Ok(Command::RetryFailed) => {
                let (retry_ids, blocked_class_changes): (Vec<JobId>, usize) = {
                    let jobs = state.lock_jobs();
                    let retry_ids = jobs
                        .iter()
                        .filter(|(_, job)| {
                            job.phase == JobPhase::Failed && job.kind != JobKind::ChangeClass
                        })
                        .map(|(id, _)| *id)
                        .collect();
                    let blocked = jobs
                        .values()
                        .filter(|job| {
                            job.phase == JobPhase::Failed && job.kind == JobKind::ChangeClass
                        })
                        .count();
                    (retry_ids, blocked)
                };
                if blocked_class_changes > 0 {
                    state.log(JobLog::new(
                        crate::jobs::log::LogLevel::Warning,
                        None,
                        format!(
                            "{blocked_class_changes} storage-class change job(s) were not replayed; a fresh inspect, preflight and confirmation is required."
                        ),
                    ));
                }
                for id in retry_ids {
                    if in_flight.contains(&id) {
                        continue;
                    }
                    if let Some(spec) = retryable
                        .get(&id)
                        .cloned()
                        .or_else(|| specs.get(&id).cloned())
                    {
                        state.update(id, |job| {
                            job.phase = JobPhase::Queued;
                            job.message = "Queued for retry".to_owned();
                            job.failure_reason = None;
                            job.speed_bps = 0;
                        });
                        specs.insert(id, spec);
                        state.enqueue(id);
                    }
                }
                state.emit(JobEvent::QueueChanged(state.snapshot()));
            }
            Ok(Command::ClearCompleted) => {
                let removable: Vec<JobId> = state
                    .lock_jobs()
                    .iter()
                    .filter(|(_, job)| job.phase.is_success())
                    .map(|(id, _)| *id)
                    .collect();
                {
                    let mut jobs = state.lock_jobs();
                    for id in &removable {
                        jobs.remove(id);
                    }
                }
                {
                    let mut queue = state.lock_queue();
                    queue.retain(|id| !removable.contains(id));
                }
                for id in &removable {
                    specs.remove(id);
                    paused_specs.remove(id);
                    retryable.remove(id);
                    state.emit(JobEvent::JobRemoved(*id));
                }
                state.emit(JobEvent::QueueChanged(state.snapshot()));
            }
            Ok(Command::Shutdown) => {
                if let Some(engine) = &engine {
                    engine.pause_uploads();
                }
                break;
            }
            Err(_) => break,
        }
    }
    // Never abandon a running upload abruptly: the engine checkpoint is the
    // only safe stop. Wait for tasks already dispatched so their durable state
    // and logs are finalized before the worker exits.
    while active.join_next().await.is_some() {}
}

async fn run_one(
    state: Arc<SharedState>,
    storage: BrowseStorageHandle,
    engine: Option<Arc<Engine>>,
    id: JobId,
    spec: JobSpec,
) -> (JobSpec, bool) {
    let retry_spec = spec.clone();
    state.lock_running().insert(
        id,
        RunningTransfer {
            kind: spec.kind(),
            bytes_done: 0,
        },
    );
    state.update(id, |job| {
        job.phase = JobPhase::Preparing;
        job.started_at_unix_millis = Some(unix_millis());
        job.attempts += 1;
        job.message = "Preparing".to_owned();
        job.failure_reason = None;
    });
    let result = match spec {
        JobSpec::Upload(spec) => {
            crate::jobs::upload::run_upload(state.clone(), engine, id, spec).await
        }
        JobSpec::Download(spec) => {
            crate::jobs::download::run_download(state.clone(), storage.clone(), id, spec).await
        }
        JobSpec::Delete(plan) => {
            crate::jobs::actions::run_delete(state.clone(), storage.clone(), id, plan).await
        }
        JobSpec::Restore(plan) => {
            crate::jobs::actions::run_restore(state.clone(), storage.clone(), id, plan).await
        }
        JobSpec::ChangeClass(plan) => {
            crate::jobs::actions::run_change_class(state.clone(), storage.clone(), id, plan).await
        }
        JobSpec::CreateFolder(plan) => {
            crate::jobs::actions::run_create_folder(state.clone(), storage.clone(), id, plan).await
        }
        JobSpec::CleanupFragments(plan) => {
            crate::jobs::actions::run_cleanup(state.clone(), storage.clone(), id, plan).await
        }
    };
    state.lock_running().remove(&id);
    match result {
        Ok(()) => (retry_spec, true),
        Err(failure) => {
            let phase = failure.phase;
            let mut log = JobLog::new(
                crate::jobs::log::LogLevel::Error,
                Some(id),
                failure.log_message().to_owned(),
            );
            if let Some(diagnostics) = &failure.diagnostics {
                log = log.with_diagnostics(diagnostics);
            }
            state.log(log);
            state.finish_with_reason(id, phase, failure.message, failure.failure_reason);
            (retry_spec, false)
        }
    }
}

pub(crate) struct JobFailure {
    pub(crate) phase: JobPhase,
    /// Short text shown in the row. For an upload failure this is only the
    /// stable reason; the key and provider diagnostic stay in `log_detail`.
    pub(crate) message: String,
    /// Full safe diagnostic written through the existing job-log event path.
    /// When unset, `message` is used (non-upload failures).
    pub(crate) log_detail: Option<String>,
    pub(crate) failure_reason: Option<UploadFailureReason>,
    /// Boxed so the `Result<(), JobFailure>` error variant stays cheap to copy
    /// on the success path and below clippy's large-error threshold.
    pub(crate) diagnostics: Option<Box<crate::jobs::browse::Diagnostics>>,
}

impl JobFailure {
    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self {
            phase: JobPhase::Failed,
            message: message.into(),
            log_detail: None,
            failure_reason: None,
            diagnostics: None,
        }
    }

    pub(crate) fn attention(message: impl Into<String>) -> Self {
        Self {
            phase: JobPhase::NeedsAttention,
            message: message.into(),
            log_detail: None,
            failure_reason: None,
            diagnostics: None,
        }
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self {
            phase: JobPhase::Conflict,
            message: message.into(),
            log_detail: None,
            failure_reason: None,
            diagnostics: None,
        }
    }

    pub(crate) fn log_message(&self) -> &str {
        self.log_detail.as_deref().unwrap_or(&self.message)
    }
}

fn validate_scope(state: &SharedState, stamp: &ScopeStamp) -> Result<(), SubmitError> {
    if state.scope.matches(stamp) {
        Ok(())
    } else {
        Err(SubmitError::StaleScope)
    }
}

fn validate_lifecycle(lifecycle: UploadLifecycle) -> Result<(), SubmitError> {
    let valid = match lifecycle {
        UploadLifecycle::Standard | UploadLifecycle::BucketLifecycle { .. } => true,
        UploadLifecycle::Direct { class } | UploadLifecycle::StandardThenConvert { class } => {
            class != StorageClass::Standard
        }
    };
    if valid {
        Ok(())
    } else {
        Err(SubmitError::Queue(QueueError::Job(JobError::InvalidInput(
            "Standard is not a conversion or direct-target class; use UploadLifecycle::Standard"
                .into(),
        ))))
    }
}

pub(crate) fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

pub(crate) fn update_bytes(state: &SharedState, id: JobId, bytes_done: u64) {
    let now = unix_millis();
    state.update(id, |job| {
        job.bytes_done = bytes_done.min(job.bytes_total.max(bytes_done));
        if let Some(started) = job.started_at_unix_millis {
            let elapsed = now.saturating_sub(started);
            if elapsed > 0 {
                job.speed_bps = (job.bytes_done as u128 * 1000 / elapsed) as u64;
            }
        }
    });
    state.lock_running().insert(
        id,
        RunningTransfer {
            kind: state
                .lock_jobs()
                .get(&id)
                .map(|job| job.kind)
                .unwrap_or(JobKind::Upload),
            bytes_done,
        },
    );
}

// Keep the public constructors close to their use sites.
impl DownloadRequest {
    pub fn new(prefix: impl Into<String>, destination_root: PathBuf) -> Self {
        Self {
            prefix: prefix.into(),
            destination_root,
            duplicate_policy: crate::jobs::local::DuplicatePolicy::Skip,
            max_objects: 100_000,
        }
    }
}

impl DeleteRequest {
    pub fn new(keys: Vec<String>) -> Self {
        Self {
            keys,
            recursive_folders: true,
        }
    }
}

impl RestoreRequest {
    pub fn new(keys: Vec<String>, mode: crate::jobs::browse::RestoreMode, days: u32) -> Self {
        Self {
            keys,
            recursive_folders: true,
            mode,
            days,
        }
    }
}

impl ChangeClassRequest {
    pub fn new(keys: Vec<String>, target_class: StorageClass) -> Self {
        Self {
            keys,
            recursive_folders: true,
            target_class,
        }
    }
}

impl CreateFolderRequest {
    pub fn new(key: impl Into<String>) -> Self {
        Self { key: key.into() }
    }
}

impl FragmentCleanupRequest {
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            max_fragments: 10_000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_and_lifecycle_labels_are_honest() {
        assert!(JobPhase::Completed.is_success());
        assert!(!JobPhase::Conflict.is_success());
        assert!(UploadLifecycle::StandardThenConvert {
            class: StorageClass::DeepColdArchive
        }
        .requires_transition()
        .is_some());
        assert!(UploadLifecycle::Direct {
            class: StorageClass::DeepColdArchive
        }
        .target_class()
        .is_some());
    }

    #[test]
    fn job_fraction_is_bounded() {
        let job = JobSnapshot {
            id: JobId(1),
            kind: JobKind::Upload,
            phase: JobPhase::Uploading,
            label: "x".into(),
            object_key: None,
            bytes_done: 150,
            bytes_total: 100,
            speed_bps: 10,
            started_at_unix_millis: None,
            finished_at_unix_millis: None,
            attempts: 1,
            message: String::new(),
            failure_reason: None,
            request_id: None,
        };
        assert_eq!(job.fraction(), 1.0);
    }
}
