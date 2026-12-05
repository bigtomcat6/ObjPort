//! Vendor-neutral multipart upload engine and object browser for ObjPort.
//!
//! The crate deliberately knows nothing about a concrete cloud. Storage
//! providers implement [`storage::Storage`] for uploads and
//! [`browser::BrowseStorage`]/[`browser::Discovery`] for browsing. The engine
//! drives scan, multipart upload, verification, conditional transitions and a
//! durable SQLite manifest; the browse workflows drive listing, ranged
//! downloads with CRC64 verification, quiet recursive deletion and restores.

pub mod browser;
pub mod checksum;
pub mod download;
pub mod engine;
pub mod error;
pub mod manifest;
pub mod object_actions;
pub mod scan;
pub mod storage;

#[cfg(test)]
extern crate self as objport_core;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub use browser::{
    collect_buckets, collect_directory, collect_fragments, BrowseError, BrowseErrorKind,
    BrowseStorage, BrowseStorageHandle, Bucket, BucketPage, DeleteBatchResult, DeleteFailure,
    DirectoryPage, Discovery, DiscoveryHandle, DownloadResponse, DownloadStream, FragmentEntry,
    FragmentPage, ObjectDetails, ObjectEntry, RegionMismatchDetails, RestoreOutcome,
    RestorePriority, RestoreState,
};
pub use checksum::{Checksum, ChecksumAlgorithm, ChecksumSupport};
pub use download::{download_object, DownloadError, DownloadReport, DownloadRequest};
pub use engine::{
    AmbiguousStage, Engine, EngineConfig, Event, ScanReport, TransitionOutcome, TransitionReport,
    UploadReport,
};
pub use error::{Error, ErrorKind, Result};
pub use manifest::{
    AttemptStatus, Manifest, ObjectRecord, ObjectSnapshot, ObjectStatus, PartRecord, PartStatus,
    ScanPersist, TransitionReason, UploadAttempt,
};
pub use object_actions::{
    delete_keys, delete_prefix, early_storage_days, plan_recursive_delete, request_restore,
    DeleteBatchInterruption, DeletePlan, DeleteReport, RecursiveDeleteOutcome, RestorePolicy,
    DELETE_BATCH_LIMIT,
};
pub use scan::{FileFingerprint, ScanEntry, ScanPlan, ScanPlanner, SelectedFile};
pub use storage::{
    AbortRequest, CompleteRequest, CompletedMultipart, CreateEligibility, ExistingObject,
    HeadObject, HeadRequest, InitiateRequest, InitiateResult, ListPartsPage, ListPartsRequest,
    ManualCopyCheck, ManualCopyCheckRequest, ManualCopyRequest, ManualCopyResult, ObjectIdentity,
    ObjectKey, PartInfo, PortableMetadata, PrepareRequest, PreparedCreate, RemoteHeadDetails,
    Storage, StorageCapabilities, StorageClass, StorageError, StorageHandle, Target,
    TransitionCapability, TransitionRequest, TransitionResult, UploadPartRequest, UploadedPart,
};
