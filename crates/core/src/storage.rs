use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::checksum::{Checksum, ChecksumSupport};

/// Provider-neutral storage class. Concrete names are intentionally the OSS
/// names because ObjPort's first adapter is OSS; adapters map them as needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageClass {
    Standard,
    #[serde(rename = "IA")]
    Ia,
    Archive,
    ColdArchive,
    DeepColdArchive,
}

impl StorageClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Ia => "IA",
            Self::Archive => "Archive",
            Self::ColdArchive => "ColdArchive",
            Self::DeepColdArchive => "DeepColdArchive",
        }
    }
}

impl fmt::Display for StorageClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated object key. Keys are relative and always use `/` separators.
///
/// Ordinary object keys never end with `/`. A provider folder marker is a real
/// zero-byte object whose key is a safe prefix ending in `/`; it is represented
/// here only through [`ObjectKey::folder_marker`] so callers cannot silently
/// treat marker keys as ordinary objects.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ObjectKey(String);

impl ObjectKey {
    pub fn new(key: impl Into<String>) -> Result<Self, String> {
        let key = key.into();
        if key.is_empty() {
            return Err("object key is empty".into());
        }
        if key.starts_with('/') || key.ends_with('/') {
            return Err(format!(
                "object key must be relative and not end with '/': {key:?}"
            ));
        }
        if key.contains('\\') {
            return Err(format!("object key must use '/' separators: {key:?}"));
        }
        if key.chars().any(|c| c == '\0' || c.is_control()) {
            return Err("object key contains a control character".into());
        }
        for segment in key.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(format!("object key has an unsafe segment: {key:?}"));
            }
        }
        Ok(Self(key))
    }

    /// Build the exact key of a real provider folder marker, such as `foo/`.
    ///
    /// The marker must end in exactly one `/`; the prefix before it is checked
    /// with the same rules as [`ObjectKey::new`]. This is the only constructor
    /// that accepts a trailing slash, and it must not be used to invent a
    /// marker that the provider listing did not return.
    pub fn folder_marker(marker: impl Into<String>) -> Result<Self, String> {
        let marker = marker.into();
        let base = marker
            .strip_suffix('/')
            .ok_or_else(|| format!("folder marker key must end with '/': {marker:?}"))?;
        if base.ends_with('/') {
            return Err(format!(
                "folder marker key must end with exactly one '/': {marker:?}"
            ));
        }
        Self::new(base)?;
        Ok(Self(marker))
    }

    /// Whether this key is the exact key of a provider folder marker.
    pub fn is_folder_marker(&self) -> bool {
        self.0.ends_with('/')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn join(prefix: &str, relative: &str) -> Result<Self, String> {
        let joined = if prefix.is_empty() {
            relative.to_owned()
        } else {
            format!("{prefix}/{relative}")
        };
        Self::new(joined)
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ObjectKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        if value.ends_with('/') {
            ObjectKey::folder_marker(value).map_err(serde::de::Error::custom)
        } else {
            ObjectKey::new(value).map_err(serde::de::Error::custom)
        }
    }
}

/// The bucket/region a [`Storage`] is bound to. An explicit stable id wins
/// over provider/bucket/region when one is available.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    provider: String,
    bucket: String,
    region: String,
    stable_id: Option<String>,
}

impl Target {
    pub fn new(
        provider: impl Into<String>,
        bucket: impl Into<String>,
        region: impl Into<String>,
    ) -> Result<Self, String> {
        let target = Self {
            provider: provider.into(),
            bucket: bucket.into(),
            region: region.into(),
            stable_id: None,
        };
        target.validate()?;
        Ok(target)
    }

    pub fn with_id(
        stable_id: impl Into<String>,
        provider: impl Into<String>,
        bucket: impl Into<String>,
        region: impl Into<String>,
    ) -> Result<Self, String> {
        let target = Self {
            provider: provider.into(),
            bucket: bucket.into(),
            region: region.into(),
            stable_id: Some(stable_id.into()),
        };
        target.validate()?;
        Ok(target)
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(id) = &self.stable_id {
            if id.trim().is_empty() {
                return Err("target stable id is empty".into());
            }
            return Ok(());
        }
        if self.provider.trim().is_empty()
            || self.bucket.trim().is_empty()
            || self.region.trim().is_empty()
        {
            return Err("target provider, bucket and region are required".into());
        }
        Ok(())
    }

    pub fn stable_id(&self) -> Option<&str> {
        self.stable_id.as_deref()
    }

    /// Durable scope string used as the manifest partition key.
    pub fn scope(&self) -> String {
        match &self.stable_id {
            Some(id) => format!("id={id}"),
            None => format!(
                "provider={}\u{1f}bucket={}\u{1f}region={}",
                self.provider, self.bucket, self.region
            ),
        }
    }
}

/// A persisted identity for an object, used to condition transitions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectIdentity {
    pub etag: Option<String>,
    pub version_id: Option<String>,
}

impl ObjectIdentity {
    pub fn usable(&self) -> bool {
        self.etag.as_deref().is_some_and(|v| !v.is_empty())
            || self.version_id.as_deref().is_some_and(|v| !v.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadObject {
    pub key: ObjectKey,
    pub size: u64,
    pub class: StorageClass,
    pub identity: ObjectIdentity,
    pub sha256: Option<Checksum>,
    pub crc64_xz: Option<Checksum>,
    pub attempt_token: Option<String>,
    /// Read-only HEAD metadata for diagnostics and the remote-existing review.
    /// It never participates in ownership or integrity verification.
    #[serde(default)]
    pub last_modified: Option<String>,
}

/// The read-only HEAD fields carried with a remote-existing collision outcome.
/// Every field is optional: an adapter that cannot report one leaves it
/// unknown, and no value is guessed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHeadDetails {
    pub size: Option<u64>,
    pub storage_class: Option<StorageClass>,
    pub last_modified: Option<String>,
}

impl RemoteHeadDetails {
    pub fn from_head(head: &HeadObject) -> Self {
        Self {
            size: Some(head.size),
            storage_class: Some(head.class),
            last_modified: head.last_modified.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartInfo {
    pub number: u32,
    pub size: u64,
    pub checksum: Option<Checksum>,
    /// Provider handle (for example an ETag) needed to complete. Never treated
    /// as an integrity checksum.
    pub opaque: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedPart {
    pub number: u32,
    pub size: u64,
    /// Provider checksum. ObjPort requires a present, matching CRC64/XZ value;
    /// a missing checksum is an engine-level failure.
    pub checksum: Option<Checksum>,
    /// Provider part handle (for example an ETag) required by Complete. The
    /// engine records it durably and never adopts a remote value in its place.
    pub opaque: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListPartsPage {
    pub parts: Vec<PartInfo>,
    pub next_marker: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletedMultipart {
    /// Identity returned by the provider; the engine still verifies with HEAD.
    pub identity: ObjectIdentity,
}

/// Typed capability and eligibility response from an adapter's read-only
/// preflight. Missing objects are reported explicitly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageCapabilities {
    pub create_only: bool,
    pub checksums: ChecksumSupport,
    pub direct_classes: Vec<StorageClass>,
    pub transition: Option<TransitionCapability>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionCapability {
    /// Whether the adapter can perform an atomic same-key conditional copy.
    pub same_key: bool,
    pub classes: Vec<StorageClass>,
    /// Adapter-supplied conservative maximum for a same-key transition.
    /// `None` means the adapter cannot prove eligibility and the engine fails
    /// closed instead of attempting a copy.
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExistingObject {
    Missing,
    Present(HeadObject),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrepareRequest<'a> {
    pub key: &'a ObjectKey,
    pub size: u64,
    pub class: StorageClass,
}

/// A typed adapter preflight answer. `Ineligible` is distinct from a storage
/// failure: it is a definitive, read-only refusal (for example an object-lock
/// or bucket-policy restriction), and the engine must not initiate the upload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CreateEligibility {
    Eligible,
    Ineligible { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedCreate {
    pub existing: ExistingObject,
    pub capabilities: StorageCapabilities,
    pub eligibility: CreateEligibility,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableMetadata {
    pub sha256: Checksum,
    pub attempt_token: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitiateRequest<'a> {
    pub key: &'a ObjectKey,
    pub class: StorageClass,
    pub metadata: &'a PortableMetadata,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiateResult {
    pub upload_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadPartRequest<'a> {
    pub key: &'a ObjectKey,
    pub upload_id: &'a str,
    pub number: u32,
    pub data: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListPartsRequest<'a> {
    pub key: &'a ObjectKey,
    pub upload_id: &'a str,
    pub marker: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompleteRequest<'a> {
    pub key: &'a ObjectKey,
    pub upload_id: &'a str,
    pub parts: &'a [PartInfo],
    /// Adapters must map this to an atomic create-only condition. A provider
    /// that cannot guarantee create-only must fail instead of completing.
    pub create_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbortRequest<'a> {
    pub key: &'a ObjectKey,
    pub upload_id: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRequest<'a> {
    pub key: &'a ObjectKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionRequest<'a> {
    pub key: &'a ObjectKey,
    pub class: StorageClass,
    pub expected: &'a ObjectIdentity,
    pub metadata: &'a PortableMetadata,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionResult {
    /// Identity of the copied object; the engine still verifies with HEAD.
    pub identity: ObjectIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManualCopyCheckRequest<'a> {
    pub key: &'a ObjectKey,
    pub class: StorageClass,
}

/// Read-only answer for a manual same-key copy. `Ineligible` is a definitive
/// refusal before any mutation, with a safe user-visible reason. Adapters use
/// it when the source ACL, metadata or encryption cannot be reproduced exactly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ManualCopyCheck {
    Eligible,
    Ineligible { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManualCopyRequest<'a> {
    pub key: &'a ObjectKey,
    pub class: StorageClass,
    /// Source storage class observed by the caller's preflight. The adapter
    /// must compare this with its fresh source HEAD immediately before the
    /// copy: a different class is a conflict and no copy is sent, even when
    /// the ETag is unchanged (for example a lifecycle class change).
    ///
    /// Archive-class sources are not eligible for this operation. The adapter
    /// must refuse them before mutating even if the caller supplies one.
    pub expected_source_class: StorageClass,
    /// Identity observed by the caller's preflight. The adapter must still
    /// read a fresh source HEAD immediately before the copy and use that
    /// fresh ETag in the provider condition.
    pub expected: &'a ObjectIdentity,
    /// Conservative same-key copy bound. The adapter must refuse an oversize
    /// source before sending a mutation.
    pub max_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualCopyResult {
    /// Identity of the copied object after the adapter's post-copy HEAD.
    pub identity: ObjectIdentity,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("object missing: {key}")]
    MissingObject { key: String },
    #[error("upload missing")]
    MissingUpload { upload_id: String },
    #[error("object already exists: {key}")]
    AlreadyExists { key: String },
    #[error("storage conflict: {message}")]
    Conflict { message: String },
    #[error("transient storage failure: {message}")]
    Transient { message: String },
    /// An `UploadPart` send did not finish within its deadline.
    ///
    /// This is transient: the same planned part (number, content and upload id)
    /// may be retried. `may_have_applied` preserves whether the provider could
    /// have accepted the bytes before the timeout, so a timed-out send is never
    /// treated as a clean no-op.
    #[error(
        "upload part {number} (size {size}) timed out after {deadline:?} (http status {http_status:?}, may have applied: {may_have_applied})"
    )]
    UploadPartTimeout {
        number: u32,
        size: u64,
        deadline: std::time::Duration,
        http_status: Option<u16>,
        may_have_applied: bool,
    },
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("storage operation unsupported: {message}")]
    Unsupported { message: String },
    #[error("storage integrity failure: {message}")]
    Integrity { message: String },
    #[error("storage failure: {message}")]
    Permanent { message: String },
}

impl StorageError {
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Transient { .. } | Self::UploadPartTimeout { .. }
        )
    }

    pub fn is_missing_object(&self) -> bool {
        matches!(self, Self::MissingObject { .. })
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::AlreadyExists { .. } | Self::Conflict { .. })
    }
}

/// Adapter boundary. All methods are bucket/target scoped through
/// [`Storage::target`]; every call takes an object key explicitly.
#[async_trait]
pub trait Storage: Send + Sync {
    fn target(&self) -> &Target;

    /// Read-only preflight. The engine calls this before initiating an upload
    /// and again before a transition to read capabilities and the current
    /// object state. Adapters must return [`ExistingObject::Missing`] only when
    /// the provider explicitly says the object does not exist, and must never
    /// mutate provider state here. `class` is the create class or transition
    /// target class, depending on the caller.
    async fn prepare_create(
        &self,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError>;

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError>;

    async fn upload_part(
        &self,
        request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError>;

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError>;

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError>;

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError>;

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError>;

    /// Conditional same-key transition. The adapter must HEAD the source itself
    /// immediately before the copy, use that HEAD's ETag as the SDK source
    /// `If-Match`, preserve the supplied portable metadata and supported
    /// encryption, and keep any known inherited bucket-default ACL unchanged.
    ///
    /// `expected` is the engine's verified snapshot; an adapter that cannot
    /// prove it matches the fresh HEAD must refuse. Any uncertainty about
    /// whether the copy applied must be raised as an error so the engine can
    /// reconcile with HEAD. `StorageError::Unsupported` is reserved for a
    /// definitive refusal before any mutation was applied.
    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError>;

    /// Read-only preflight for a manual same-key copy of a selected object
    /// that may not have local upload records. The adapter must read the exact
    /// source object ACL, standard HTTP metadata and user metadata, and refuse
    /// anything it cannot reapply exactly. It must not mutate provider state.
    ///
    /// The default is an explicit refusal, so an adapter that has not
    /// implemented preserved copies is skipped rather than assumed safe.
    async fn check_manual_copy(
        &self,
        request: ManualCopyCheckRequest<'_>,
    ) -> Result<ManualCopyCheck, StorageError> {
        let _ = request;
        Err(StorageError::Unsupported {
            message: "this adapter does not implement preserved manual copies".into(),
        })
    }

    /// Manual same-key storage-class copy for an explicitly confirmed object.
    /// Unlike [`Storage::copy_transition`], this path is not tied to an upload
    /// manifest row. The adapter must:
    ///
    /// - verify the bucket has never enabled versioning;
    /// - read the current source ACL and refuse (before writing) on denial,
    ///   an unknown grant, or a missing/unparseable response;
    /// - read the exact standard HTTP metadata and user metadata and reapply
    ///   them with an explicit REPLACE directive;
    /// - reapply a HEAD-observed AES256/KMS(+key id) protection explicitly and
    ///   omit SSE only when the source is truly unencrypted;
    /// - compare the caller's `expected_source_class` with the fresh source
    ///   HEAD and refuse a changed source class before writing, even when the
    ///   ETag is unchanged; also refuse an archive-class source as
    ///   ineligible rather than widening the planner's gate;
    /// - read a fresh source HEAD immediately before the copy and use its ETag
    ///   in the provider source condition; never reuse `expected` as the wire
    ///   condition without that fresh read;
    /// - leave tags to the provider's documented Copy default;
    /// - verify the destination with a post-copy HEAD and compare source and
    ///   destination encryption exactly (plaintext stays plaintext, AES256
    ///   stays AES256, KMS keeps the exact key id, and data encryption is
    ///   rejected in either observation). Never reuse the automatic
    ///   transition's tolerance for a manual preserved copy.
    ///
    /// A definitive refusal before any mutation must be `Unsupported` (with a
    /// safe reason). A 412 source-condition failure and any post-copy
    /// uncertainty are not success; the caller must not retry or roll back.
    async fn copy_manual(
        &self,
        request: ManualCopyRequest<'_>,
    ) -> Result<ManualCopyResult, StorageError> {
        let _ = request;
        Err(StorageError::Unsupported {
            message: "this adapter does not implement preserved manual copies".into(),
        })
    }
}

/// Object-safe storage handle used by the engine and the GUI layer.
pub type StorageHandle = Arc<dyn Storage>;
