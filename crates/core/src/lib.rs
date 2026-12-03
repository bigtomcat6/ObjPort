//! Vendor-neutral multipart upload engine for ObjPort.
//!
//! The crate deliberately knows nothing about a concrete cloud. Storage
//! providers implement [`storage::Storage`] and the engine drives scan,
//! multipart upload, verification, conditional transitions and a durable
//! SQLite manifest.

pub mod checksum;
pub mod engine;
pub mod error;
pub mod manifest;
pub mod scan;
pub mod storage;

#[cfg(test)]
extern crate self as objport_core;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub use checksum::{Checksum, ChecksumAlgorithm, ChecksumSupport};
pub use engine::{
    AmbiguousStage, Engine, EngineConfig, Event, ScanReport, TransitionOutcome, TransitionReport,
    UploadReport,
};
pub use error::{Error, ErrorKind, Result};
pub use manifest::{
    AttemptStatus, Manifest, ObjectRecord, ObjectSnapshot, ObjectStatus, PartRecord, PartStatus,
    ScanPersist, TransitionReason, UploadAttempt,
};
pub use scan::{FileFingerprint, ScanEntry, ScanPlan, ScanPlanner};
pub use storage::{
    AbortRequest, CompleteRequest, CompletedMultipart, CreateEligibility, ExistingObject,
    HeadObject, HeadRequest, InitiateRequest, InitiateResult, ListPartsPage, ListPartsRequest,
    ObjectIdentity, ObjectKey, PartInfo, PortableMetadata, PrepareRequest, PreparedCreate, Storage,
    StorageCapabilities, StorageClass, StorageError, StorageHandle, Target, TransitionCapability,
    TransitionRequest, TransitionResult, UploadPartRequest, UploadedPart,
};
