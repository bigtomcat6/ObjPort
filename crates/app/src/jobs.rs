// SPDX-License-Identifier: Apache-2.0
//! Production transfer and browse-action queue.
//!
//! This module is the app-side seam between the GPUI shell and the provider
//! neutral storage/engine layer. It owns:
//!
//! * a single ordered queue of uploads, downloads and confirmed browse actions;
//! * cooperative pause/resume (queued work stops immediately, running uploads
//!   stop at engine checkpoints and running downloads stop between ranged
//!   reads, so the engine manifest and `.objport-part` files stay resumable);
//! * live per-job and aggregate counts, bytes and speed;
//! * bounded, sanitized logs that retain `RequestId` and never credentials;
//! * typed preflight plans for destructive and billable actions.
//!
//! The queue takes `objport_core::browser::BrowseStorage` and an optional
//! `objport_core::Engine` for the upload path. It never constructs an OSS
//! client, reads a credential or opens the Keychain. The UI only enqueues
//! work; all remote calls happen on the queue's worker runtime.
//!
//! The module is already registered by the app shell. The call shapes are in
//! the session's `jobs.md` handoff.

mod actions;
pub mod browse;
mod download;
mod error;
mod local;
mod log;
mod plan;
mod queue;
mod scope;
mod upload;

#[cfg(test)]
mod tests;

pub use browse::{
    BrowseCapabilities, BrowseObject, BrowseStorage, BrowseStorageHandle, Diagnostics, ErrorClass,
    RestoreMode, RestoreState,
};
pub use error::{JobError, PlanError, QueueError, SubmitError};
pub use local::{
    scan_local, DuplicatePolicy, LocalDuplicate, LocalFile, LocalScanRequest, LocalScanResult,
    LocalScanSkip,
};
pub use log::{sanitize_log_text, JobLog, LogLevel};
pub use plan::{
    ActionPlanner, ChangeClassPlan, ChangeClassRequest, CreateFolderPlan, CreateFolderRequest,
    DeletePlan, DeleteRequest, DownloadEntry, DownloadPlan, DownloadRequest, FeeEstimate,
    FragmentCleanupPlan, FragmentCleanupRequest, FragmentInfo, PlanSkip, RestorePlan,
    RestoreRequest,
};
pub use queue::{
    JobEvent, JobId, JobKind, JobPhase, JobQueue, JobQueueOptions, JobSnapshot, QueueSnapshot,
    RemoteExistingDetails, RemoteExistingReview, UploadBatch, UploadEntry, UploadFailureReason,
    UploadLifecycle, UploadRejection, UploadSubmission,
};
pub use scope::{JobScope, ScopeStamp};
