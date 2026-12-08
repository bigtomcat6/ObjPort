//! Provider-neutral browsing contract for ObjPort.
//!
//! This module owns the read/browse side of the adapter boundary. It is
//! deliberately separate from the upload engine: a concrete provider may
//! implement [`Storage`] and [`BrowseStorage`] on one type, or split upload and
//! browse concerns. Bucket discovery is a separate, account-scoped concern.
//!
//! Nothing here reads credentials, signs requests, or knows a provider header.
//! Adapters translate provider errors into [`BrowseError`] and must never put
//! secrets (AccessKey secrets, STS tokens, signatures, signed URL query strings
//! or cookies) into an error, [`ObjectDetails`] metadata, or a cursor.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::pin::Pin;

use async_trait::async_trait;
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};

use crate::checksum::Checksum;
use crate::storage::{HeadObject, ObjectIdentity, ObjectKey, Storage, StorageClass, StorageError};

/// A provider bucket discovered at the account level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bucket {
    pub name: String,
    pub region: String,
}

impl Bucket {
    pub fn new(name: impl Into<String>, region: impl Into<String>) -> Result<Self, BrowseError> {
        let bucket = Self {
            name: name.into(),
            region: region.into(),
        };
        if bucket.name.trim().is_empty() || bucket.region.trim().is_empty() {
            return Err(BrowseError::permanent(
                "bucket discovery returned an empty name or region",
            ));
        }
        Ok(bucket)
    }
}

/// One opaque-cursor page of bucket discovery results.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketPage {
    pub buckets: Vec<Bucket>,
    pub next: Option<String>,
}

/// One listing page. `prefixes` mirrors a delimiter-grouped listing
/// (`CommonPrefixes`); `next` is an opaque provider continuation cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryPage {
    pub objects: Vec<ObjectEntry>,
    pub prefixes: Vec<String>,
    pub next: Option<String>,
}

/// A browse-listing row. The key is always relative and uses `/` separators.
/// A real provider folder marker is represented with
/// [`ObjectKey::folder_marker`](crate::storage::ObjectKey::folder_marker), so
/// its exact trailing `/` survives listing and round-tripping; a marker must
/// never be synthesized for a key the provider did not return.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectEntry {
    pub key: ObjectKey,
    pub size: u64,
    pub last_modified: Option<String>,
    pub etag: Option<String>,
    pub storage_class: StorageClass,
    /// Present when the provider reports a restore state, including the
    /// explicit "not restored" state; `None` means the provider did not report
    /// one for this object/class.
    pub restore: Option<RestoreState>,
}

/// UI-facing restore state. The boolean details of a provider response are
/// reduced to these three meanings so the interface never invents progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreState {
    /// A restore request is still running.
    Pending,
    /// A temporary readable copy exists until `expiry` (provider date string).
    Ready { expiry: String },
    /// No restore request exists or the temporary copy is gone.
    Unrestored,
}

impl RestoreState {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// HEAD-compatible object details for the detail pane and download preflight.
/// Provider-specific headers stay in `metadata`; portable values are mapped to
/// the same checksum types the upload engine already uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectDetails {
    pub key: ObjectKey,
    pub size: u64,
    pub etag: Option<String>,
    pub version_id: Option<String>,
    pub storage_class: StorageClass,
    pub crc64_xz: Option<Checksum>,
    pub sha256: Option<Checksum>,
    pub last_modified: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub restore: Option<RestoreState>,
}

impl ObjectDetails {
    /// Whether the object can be read without a restore.
    pub fn readable(&self) -> bool {
        match self.storage_class {
            StorageClass::Standard | StorageClass::Ia => true,
            StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive => {
                self.restore.as_ref().is_some_and(RestoreState::is_ready)
            }
        }
    }

    pub fn identity(&self) -> ObjectIdentity {
        ObjectIdentity {
            etag: self.etag.clone(),
            version_id: self.version_id.clone(),
        }
    }

    /// Compatibility bridge for code that already consumes [`HeadObject`].
    /// Browsing never discovers an upload attempt token, so it stays `None`.
    pub fn to_head_object(&self) -> HeadObject {
        HeadObject {
            key: self.key.clone(),
            size: self.size,
            class: self.storage_class,
            identity: self.identity(),
            sha256: self.sha256.clone(),
            crc64_xz: self.crc64_xz.clone(),
            attempt_token: None,
            last_modified: self.last_modified.clone(),
        }
    }
}

/// One range read. `data` is the object bytes from the requested offset through
/// the end of the object. Adapters must return the provider ETag actually
/// observed; the download workflow rejects a changed identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadResponse {
    pub data: Vec<u8>,
    pub etag: String,
    pub crc64_xz: Option<Checksum>,
    pub content_length: u64,
    /// Raw provider `Content-Range`, preserved for exact validation.
    pub content_range: Option<String>,
    /// Total object size when the provider exposes it in the range response.
    pub object_size: Option<u64>,
}

/// Streaming body of one range read, chunked as the provider delivers it.
/// Chunks are object bytes only; a byte-count shortfall or excess fails the
/// stream instead of silently truncating.
pub type DownloadBody = Pin<Box<dyn Stream<Item = Result<Vec<u8>, BrowseError>> + Send>>;

/// Header metadata plus a streaming body for one range read. Adapters that can
/// stream must override [`BrowseStorage::get_range_stream`]; the default method
/// wraps [`BrowseStorage::get_range`] as a single-chunk stream.
pub struct DownloadStream {
    /// HTTP status of the response: `206` is required for `offset > 0` and a
    /// full `200` is the only accepted status at offset zero.
    pub http_status: u16,
    pub etag: String,
    pub crc64_xz: Option<Checksum>,
    /// Declared response-body length (not the whole object unless offset is 0).
    pub content_length: u64,
    /// Raw provider `Content-Range`, preserved for exact validation.
    pub content_range: Option<String>,
    /// Total object size when the provider exposes it.
    pub object_size: Option<u64>,
    pub body: DownloadBody,
}

impl fmt::Debug for DownloadStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DownloadStream")
            .field("http_status", &self.http_status)
            .field("etag", &self.etag)
            .field("crc64_xz", &self.crc64_xz)
            .field("content_length", &self.content_length)
            .field("content_range", &self.content_range)
            .field("object_size", &self.object_size)
            .finish_non_exhaustive()
    }
}

/// Explicit quiet-delete accounting. A "quiet" provider response omits the
/// list of successful keys, so the adapter must classify every requested key
/// exactly once into one of these buckets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteBatchResult {
    pub confirmed: Vec<ObjectKey>,
    pub failed: Vec<DeleteFailure>,
    pub unconfirmed: Vec<ObjectKey>,
}

impl DeleteBatchResult {
    pub fn confirmed_count(&self) -> usize {
        self.confirmed.len()
    }

    pub fn failed_count(&self) -> usize {
        self.failed.len()
    }

    pub fn unconfirmed_count(&self) -> usize {
        self.unconfirmed.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteFailure {
    pub key: ObjectKey,
    pub error: BrowseError,
}

/// Restore tier requested by the interface. `Archive` has no tier and accepts
/// only [`RestorePriority::Standard`]; cold classes accept `Standard` or `High`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestorePriority {
    #[default]
    Standard,
    High,
    Bulk,
}

impl RestorePriority {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::High => "High",
            Self::Bulk => "Bulk",
        }
    }
}

impl fmt::Display for RestorePriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of asking for a restore. `SkippedOngoing` is never an error: the
/// caller must not submit a second restore over a pending one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreOutcome {
    Initiated,
    AlreadyRestored { expiry: String },
    SkippedOngoing,
}

/// One incomplete multipart fragment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FragmentEntry {
    pub key: ObjectKey,
    pub upload_id: String,
    pub initiated: Option<String>,
    pub storage_class: Option<StorageClass>,
}

/// Dual-cursor fragment page. Both cursors are echoed so providers that need
/// both a key marker and an upload-id marker can page exactly.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FragmentPage {
    pub fragments: Vec<FragmentEntry>,
    pub next_key: Option<String>,
    pub next_upload: Option<String>,
}

/// Stable, localized-facing error kinds. UI code maps [`BrowseError::kind`] to
/// a message; adapters must not leak provider secrets in `detail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionMismatchDetails {
    pub expected: String,
    pub actual: String,
    pub endpoint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowseErrorKind {
    InvalidAccessKey,
    SignatureMismatch,
    PermissionDenied,
    Timeout,
    RegionMismatch(Box<RegionMismatchDetails>),
    Versioning,
    NotRestored,
    AlreadyExists,
    NotFound,
    RangeInvalid,
    Integrity,
    Unsupported,
    Transient,
    Permanent,
}

impl BrowseErrorKind {
    /// Stable code for a localization catalog.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidAccessKey => "invalid_access_key",
            Self::SignatureMismatch => "signature_mismatch",
            Self::PermissionDenied => "permission_denied",
            Self::Timeout => "timeout",
            Self::RegionMismatch(_) => "region_mismatch",
            Self::Versioning => "versioning",
            Self::NotRestored => "not_restored",
            Self::AlreadyExists => "already_exists",
            Self::NotFound => "not_found",
            Self::RangeInvalid => "range_invalid",
            Self::Integrity => "integrity",
            Self::Unsupported => "unsupported",
            Self::Transient => "transient",
            Self::Permanent => "permanent",
        }
    }
}

/// Sanitized OSS service diagnostics retained alongside `RequestId`/`EC`.
/// Boxed in [`BrowseError`] so the neutral error stays small enough for
/// `Result` boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceDiagnostics {
    pub service_code: Option<String>,
    pub host_id: Option<String>,
}

/// Provider-neutral browsing error. `request_id`/`error_code`/`service` are
/// retained for diagnosis; the provider's secret material is never retained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseError {
    pub kind: BrowseErrorKind,
    pub request_id: Option<String>,
    pub error_code: Option<String>,
    /// Sanitized service `Code`/`HostId`; `None` when neither was reported.
    #[serde(default)]
    pub service: Option<Box<ServiceDiagnostics>>,
    pub detail: Option<String>,
}

impl BrowseError {
    pub fn new(kind: BrowseErrorKind) -> Self {
        Self {
            kind,
            request_id: None,
            error_code: None,
            service: None,
            detail: None,
        }
    }

    pub fn invalid_access_key() -> Self {
        Self::new(BrowseErrorKind::InvalidAccessKey)
    }

    pub fn signature_mismatch() -> Self {
        Self::new(BrowseErrorKind::SignatureMismatch)
    }

    pub fn permission_denied() -> Self {
        Self::new(BrowseErrorKind::PermissionDenied)
    }

    pub fn timeout() -> Self {
        Self::new(BrowseErrorKind::Timeout)
    }

    pub fn versioning() -> Self {
        Self::new(BrowseErrorKind::Versioning)
    }

    pub fn not_restored() -> Self {
        Self::new(BrowseErrorKind::NotRestored)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(BrowseErrorKind::NotFound).with_detail(detail)
    }

    pub fn already_exists(detail: impl Into<String>) -> Self {
        Self::new(BrowseErrorKind::AlreadyExists).with_detail(detail)
    }

    pub fn range_invalid(detail: impl Into<String>) -> Self {
        Self::new(BrowseErrorKind::RangeInvalid).with_detail(detail)
    }

    pub fn integrity(detail: impl Into<String>) -> Self {
        Self::new(BrowseErrorKind::Integrity).with_detail(detail)
    }

    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self::new(BrowseErrorKind::Unsupported).with_detail(detail)
    }

    pub fn transient(detail: impl Into<String>) -> Self {
        Self::new(BrowseErrorKind::Transient).with_detail(detail)
    }

    pub fn permanent(detail: impl Into<String>) -> Self {
        Self::new(BrowseErrorKind::Permanent).with_detail(detail)
    }

    pub fn region_mismatch(
        expected: impl Into<String>,
        actual: impl Into<String>,
        endpoint: Option<String>,
    ) -> Self {
        Self::new(BrowseErrorKind::RegionMismatch(Box::new(
            RegionMismatchDetails {
                expected: expected.into(),
                actual: actual.into(),
                endpoint,
            },
        )))
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    pub fn with_error_code(mut self, error_code: impl Into<String>) -> Self {
        self.error_code = Some(error_code.into());
        self
    }

    pub fn with_diagnostics(
        mut self,
        request_id: Option<String>,
        error_code: Option<String>,
    ) -> Self {
        self.request_id = request_id;
        self.error_code = error_code;
        self
    }

    /// Retain sanitized service `Code` and `HostId` diagnostics alongside
    /// `RequestId`/`EC`. Callers must supply already-sanitized values; the SDK
    /// adapter passes through its redactor-cleaned service fields so no raw
    /// header text or credential material reaches the UI. Stored boxed to keep
    /// the neutral error small when neither value is reported.
    pub fn with_service_diagnostics(
        mut self,
        service_code: Option<String>,
        host_id: Option<String>,
    ) -> Self {
        self.service = if service_code.is_none() && host_id.is_none() {
            None
        } else {
            Some(Box::new(ServiceDiagnostics {
                service_code,
                host_id,
            }))
        };
        self
    }

    /// Sanitized service `Code`, if the provider reported one.
    pub fn service_code(&self) -> Option<&str> {
        self.service
            .as_deref()
            .and_then(|service| service.service_code.as_deref())
    }

    /// Sanitized service `HostId`, if the provider reported one.
    pub fn host_id(&self) -> Option<&str> {
        self.service
            .as_deref()
            .and_then(|service| service.host_id.as_deref())
    }

    pub fn kind(&self) -> &BrowseErrorKind {
        &self.kind
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    pub fn is_transient(&self) -> bool {
        matches!(
            self.kind,
            BrowseErrorKind::Timeout | BrowseErrorKind::Transient
        )
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self.kind, BrowseErrorKind::NotFound)
    }
}

impl fmt::Display for BrowseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            BrowseErrorKind::InvalidAccessKey => f.write_str("invalid access key")?,
            BrowseErrorKind::SignatureMismatch => f.write_str("signature mismatch")?,
            BrowseErrorKind::PermissionDenied => f.write_str("permission denied")?,
            BrowseErrorKind::Timeout => f.write_str("request timed out")?,
            BrowseErrorKind::RegionMismatch(details) => {
                write!(
                    f,
                    "region mismatch: expected {}, got {}",
                    details.expected, details.actual
                )?;
                if let Some(endpoint) = &details.endpoint {
                    write!(f, " (endpoint {endpoint})")?;
                }
            }
            BrowseErrorKind::Versioning => f.write_str("versioning conflict")?,
            BrowseErrorKind::NotRestored => f.write_str("object is not restored")?,
            BrowseErrorKind::AlreadyExists => f.write_str("object already exists")?,
            BrowseErrorKind::NotFound => f.write_str("object not found")?,
            BrowseErrorKind::RangeInvalid => f.write_str("invalid range response")?,
            BrowseErrorKind::Integrity => f.write_str("integrity check failed")?,
            BrowseErrorKind::Unsupported => f.write_str("operation unsupported")?,
            BrowseErrorKind::Transient => f.write_str("transient storage failure")?,
            BrowseErrorKind::Permanent => f.write_str("storage failure")?,
        }
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        if let Some(request_id) = &self.request_id {
            write!(f, " [request_id={request_id}]")?;
        }
        if let Some(error_code) = &self.error_code {
            write!(f, " [ec={error_code}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for BrowseError {}

impl From<StorageError> for BrowseError {
    fn from(error: StorageError) -> Self {
        let kind = match &error {
            StorageError::MissingObject { .. } | StorageError::MissingUpload { .. } => {
                BrowseErrorKind::NotFound
            }
            StorageError::AlreadyExists { .. } => BrowseErrorKind::AlreadyExists,
            StorageError::ChecksumMismatch { .. } | StorageError::Integrity { .. } => {
                BrowseErrorKind::Integrity
            }
            StorageError::Unsupported { .. } => BrowseErrorKind::Unsupported,
            StorageError::Transient { .. } | StorageError::UploadPartTimeout { .. } => {
                BrowseErrorKind::Transient
            }
            StorageError::Conflict { .. } | StorageError::Permanent { .. } => {
                BrowseErrorKind::Permanent
            }
        };
        Self::new(kind).with_detail(error.to_string())
    }
}

/// Bucket/object browsing boundary. All methods are scoped to
/// [`Storage::target`](crate::storage::Storage::target); every call names an
/// explicit key or prefix.
#[async_trait]
pub trait BrowseStorage: Storage {
    /// List one page below `prefix`. `delimiter` is the provider grouping
    /// delimiter (`Some("/")` for a folder view, `None` for a recursive list).
    async fn list_dir(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<DirectoryPage, BrowseError>;

    /// Read from `offset` through the end of the object. The adapter must send
    /// `If-Match: etag` (or the provider equivalent) and return the observed
    /// ETag, total size and CRC64 when available. `offset > 0` must produce a
    /// valid `Content-Range`.
    async fn get_range(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadResponse, BrowseError>;

    /// Streaming form of [`BrowseStorage::get_range`]. Adapters that can pass
    /// provider chunks through without buffering should override this; the
    /// default materializes [`BrowseStorage::get_range`] as one chunk so every
    /// existing implementation stays valid. The default cannot observe the
    /// real provider status, so it reports `206` for `offset > 0` and `200`
    /// otherwise; a real status check belongs in an override.
    async fn get_range_stream(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadStream, BrowseError> {
        let response = self.get_range(key, offset, etag).await?;
        if response.data.len() as u64 != response.content_length {
            return Err(BrowseError::integrity(format!(
                "range response declared {} bytes but returned {}",
                response.content_length,
                response.data.len()
            )));
        }
        Ok(DownloadStream {
            http_status: if offset > 0 { 206 } else { 200 },
            etag: response.etag,
            crc64_xz: response.crc64_xz,
            content_length: response.content_length,
            content_range: response.content_range,
            object_size: response.object_size,
            body: Box::pin(stream::iter([Ok(response.data)])),
        })
    }

    async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError>;

    /// Create a zero-byte folder marker below a safe prefix.
    async fn create_folder(&self, prefix: &str) -> Result<(), BrowseError>;

    async fn delete_object(&self, key: &ObjectKey) -> Result<(), BrowseError>;

    /// Delete up to 1000 keys in one quiet batch. Adapters map provider
    /// "quiet" responses to explicit confirmed/failed/unconfirmed keys.
    async fn delete_quiet(&self, keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError>;

    async fn restore(
        &self,
        key: &ObjectKey,
        days: u32,
        priority: RestorePriority,
    ) -> Result<RestoreOutcome, BrowseError>;

    async fn list_fragments(
        &self,
        prefix: &str,
        key_cursor: Option<&str>,
        upload_cursor: Option<&str>,
    ) -> Result<FragmentPage, BrowseError>;

    async fn abort_fragment(&self, key: &ObjectKey, upload_id: &str) -> Result<(), BrowseError>;
}

/// Account-scoped bucket discovery, separate from target-scoped browsing.
#[async_trait]
pub trait Discovery: Send + Sync {
    /// `cursor` is the opaque `next` value from a previous [`BucketPage`].
    async fn list_buckets(&self, cursor: Option<&str>) -> Result<BucketPage, BrowseError>;

    /// Resolve a discovered bucket into the target an adapter needs for
    /// subsequent [`BrowseStorage`] calls.
    fn browse_target(&self, bucket: &Bucket) -> Result<crate::storage::Target, BrowseError>;
}

pub type BrowseStorageHandle = std::sync::Arc<dyn BrowseStorage>;
pub type DiscoveryHandle = std::sync::Arc<dyn Discovery>;

/// Collect every bucket page, rejecting a cursor that fails to advance.
pub async fn collect_buckets(discovery: &dyn Discovery) -> Result<Vec<Bucket>, BrowseError> {
    let mut buckets = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = BTreeSet::new();
    loop {
        let page = discovery.list_buckets(cursor.as_deref()).await?;
        if page.buckets.is_empty() && page.next.is_some() {
            return Err(BrowseError::integrity(
                "bucket discovery returned an empty truncated page",
            ));
        }
        for bucket in page.buckets {
            if bucket.name.trim().is_empty() || bucket.region.trim().is_empty() {
                return Err(BrowseError::permanent(
                    "bucket discovery returned an empty name or region",
                ));
            }
            buckets.push(bucket);
        }
        match page.next {
            None => break,
            Some(next) => {
                if cursor.as_deref() == Some(next.as_str()) || !seen.insert(next.clone()) {
                    return Err(BrowseError::integrity(
                        "bucket discovery cursor did not advance",
                    ));
                }
                cursor = Some(next);
            }
        }
    }
    Ok(buckets)
}

/// Collect every page of a directory listing, preserving the objects and
/// grouped prefixes. Duplicate keys or a non-advancing cursor fail closed.
pub async fn collect_directory(
    storage: &dyn BrowseStorage,
    prefix: &str,
    delimiter: Option<&str>,
) -> Result<DirectoryPage, BrowseError> {
    let mut objects = BTreeMap::new();
    let mut prefixes = BTreeSet::new();
    let mut cursor: Option<String> = None;
    let mut seen = BTreeSet::new();
    loop {
        let page = storage
            .list_dir(prefix, delimiter, cursor.as_deref())
            .await?;
        if page.objects.is_empty() && page.prefixes.is_empty() && page.next.is_some() {
            return Err(BrowseError::integrity(
                "directory listing returned an empty truncated page",
            ));
        }
        for object in page.objects {
            if objects
                .insert(object.key.as_str().to_owned(), object)
                .is_some()
            {
                return Err(BrowseError::integrity(
                    "directory listing returned a duplicate object key",
                ));
            }
        }
        prefixes.extend(page.prefixes);
        match page.next {
            None => break,
            Some(next) => {
                if cursor.as_deref() == Some(next.as_str()) || !seen.insert(next.clone()) {
                    return Err(BrowseError::integrity(
                        "directory listing cursor did not advance",
                    ));
                }
                cursor = Some(next);
            }
        }
    }
    Ok(DirectoryPage {
        objects: objects.into_values().collect(),
        prefixes: prefixes.into_iter().collect(),
        next: None,
    })
}

/// Collect every incomplete multipart fragment using both provider cursors.
pub async fn collect_fragments(
    storage: &dyn BrowseStorage,
    prefix: &str,
) -> Result<Vec<FragmentEntry>, BrowseError> {
    let mut fragments = Vec::new();
    let mut key_cursor: Option<String> = None;
    let mut upload_cursor: Option<String> = None;
    let mut seen = BTreeSet::new();
    loop {
        let page = storage
            .list_fragments(prefix, key_cursor.as_deref(), upload_cursor.as_deref())
            .await?;
        if page.fragments.is_empty() && (page.next_key.is_some() || page.next_upload.is_some()) {
            return Err(BrowseError::integrity(
                "fragment listing returned an empty truncated page",
            ));
        }
        for fragment in page.fragments {
            if fragment.upload_id.trim().is_empty() {
                return Err(BrowseError::integrity(
                    "fragment listing returned an empty upload id",
                ));
            }
            fragments.push(fragment);
        }
        match (page.next_key, page.next_upload) {
            (None, None) => break,
            (next_key, next_upload) => {
                let pair = (next_key.clone(), next_upload.clone());
                let unchanged = next_key == key_cursor && next_upload == upload_cursor;
                if unchanged || !seen.insert(pair) {
                    return Err(BrowseError::integrity(
                        "fragment listing cursor did not advance",
                    ));
                }
                key_cursor = next_key;
                upload_cursor = next_upload;
            }
        }
    }
    Ok(fragments)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use futures_util::stream;

    use super::{
        BrowseError, BrowseStorage, Bucket, BucketPage, DeleteBatchResult, DeleteFailure,
        DirectoryPage, Discovery, DownloadResponse, DownloadStream, FragmentEntry, FragmentPage,
        ObjectDetails, ObjectEntry, RestoreOutcome, RestorePriority, RestoreState,
    };
    use crate::checksum::Checksum;
    use crate::storage::{
        AbortRequest, CompleteRequest, CompletedMultipart, CreateEligibility, ExistingObject,
        HeadObject, HeadRequest, InitiateRequest, InitiateResult, ListPartsPage, ListPartsRequest,
        ObjectIdentity, ObjectKey, PortableMetadata, PrepareRequest, PreparedCreate, Storage,
        StorageCapabilities, StorageClass, StorageError, Target, TransitionRequest,
        TransitionResult, UploadPartRequest, UploadedPart,
    };

    #[derive(Clone, Debug)]
    pub(crate) struct FakeConfig {
        pub page_size: usize,
        pub fragment_page_size: usize,
        pub range_fault: RangeFault,
        pub head_omit_etag: bool,
        pub head_omit_crc: bool,
        pub delete_batch_limit: usize,
        /// `0` yields the whole body as one chunk.
        pub stream_chunk: usize,
        pub stream_fault: StreamFault,
    }

    impl FakeConfig {
        fn normalized() -> Self {
            Self {
                page_size: 2,
                fragment_page_size: 2,
                range_fault: RangeFault::None,
                head_omit_etag: false,
                head_omit_crc: false,
                delete_batch_limit: 1000,
                stream_chunk: 0,
                stream_fault: StreamFault::None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) enum RangeFault {
        #[default]
        None,
        EtagMismatch,
        ContentLengthMismatch,
        WrongCrc,
        BadContentRange,
    }

    /// Faults applied to the streaming body after the header response is built.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) enum StreamFault {
        #[default]
        None,
        /// Deliver this many body bytes, then fail the stream as a transient
        /// read error. The consumer keeps the valid prefix for resume.
        DropAfter(u64),
        /// Yield one fewer byte than the declared response length.
        ShortBody,
        /// Yield one byte beyond the declared response length.
        ExcessBody,
        /// Flip one body byte while keeping the declared checksum.
        CorruptBody,
        /// Report the wrong HTTP status for the offset.
        WrongStatus,
        /// Report a Content-Range whose start is not the requested offset.
        BadRangeStart,
    }

    #[derive(Clone, Debug)]
    pub(crate) struct FakeObject {
        pub data: Vec<u8>,
        pub class: StorageClass,
        pub etag: Option<String>,
        pub crc64_xz: Option<Checksum>,
        pub sha256: Option<Checksum>,
        pub last_modified: Option<String>,
        pub metadata: BTreeMap<String, String>,
        pub restore: Option<RestoreState>,
    }

    /// Parse a fake key. Keys ending in `/` are zero-byte folder markers and
    /// are the only place the fake deliberately accepts a trailing slash.
    fn fake_object_key(key: &str) -> Result<ObjectKey, String> {
        if key.ends_with('/') {
            ObjectKey::folder_marker(key)
        } else {
            ObjectKey::new(key)
        }
    }

    #[derive(Default)]
    struct FakeState {
        objects: BTreeMap<String, FakeObject>,
        folders: BTreeSet<String>,
        fragments: Vec<FragmentEntry>,
        deleted_batches: Vec<usize>,
        delete_calls: usize,
        get_calls: usize,
        head_calls: usize,
        list_calls: usize,
        restore_calls: Vec<(String, u32, RestorePriority)>,
        abort_calls: Vec<(String, String)>,
        events: Vec<String>,
        get_offsets: Vec<(String, u64)>,
        delete_failures: BTreeSet<String>,
        delete_unconfirmed: BTreeSet<String>,
        delete_batch_failures: BTreeMap<usize, BrowseError>,
    }

    pub(crate) struct FakeBrowseStorage {
        target: Target,
        state: Mutex<FakeState>,
        config: Mutex<FakeConfig>,
    }

    impl FakeBrowseStorage {
        pub(crate) fn new() -> Self {
            Self::with_target(Target::new("fake", "bucket", "region-1").unwrap())
        }

        pub(crate) fn with_target(target: Target) -> Self {
            Self {
                target,
                state: Mutex::new(FakeState::default()),
                config: Mutex::new(FakeConfig::normalized()),
            }
        }

        pub(crate) fn configure(&self, update: impl FnOnce(&mut FakeConfig)) {
            update(&mut self.config.lock().unwrap());
        }

        pub(crate) fn insert(&self, key: &str, data: &[u8]) -> ObjectKey {
            let key = fake_object_key(key).unwrap();
            let object = FakeObject {
                data: data.to_vec(),
                class: StorageClass::Standard,
                etag: Some(format!("etag-{key}")),
                crc64_xz: Some(Checksum::crc64_xz(data)),
                sha256: Some(Checksum::sha256(data)),
                last_modified: Some("2026-12-03T00:00:00Z".into()),
                metadata: BTreeMap::new(),
                restore: None,
            };
            self.state
                .lock()
                .unwrap()
                .objects
                .insert(key.as_str().to_owned(), object);
            key
        }

        pub(crate) fn update_object(&self, key: &str, update: impl FnOnce(&mut FakeObject)) {
            let mut state = self.state.lock().unwrap();
            update(state.objects.get_mut(key).expect("fake object exists"));
        }

        pub(crate) fn object_exists(&self, key: &str) -> bool {
            self.state.lock().unwrap().objects.contains_key(key)
        }

        pub(crate) fn add_fragment(&self, key: &str, upload_id: &str) {
            let key = ObjectKey::new(key).unwrap();
            self.state.lock().unwrap().fragments.push(FragmentEntry {
                key,
                upload_id: upload_id.to_owned(),
                initiated: Some("2026-12-03T00:00:00Z".into()),
                storage_class: Some(StorageClass::Standard),
            });
        }

        pub(crate) fn fail_delete(&self, key: &str) {
            self.state
                .lock()
                .unwrap()
                .delete_failures
                .insert(key.to_owned());
        }

        pub(crate) fn leave_delete_unconfirmed(&self, key: &str) {
            self.state
                .lock()
                .unwrap()
                .delete_unconfirmed
                .insert(key.to_owned());
        }

        /// Fail the Nth one-based quiet-delete call before it classifies any
        /// key, while still recording that the batch was submitted.
        pub(crate) fn fail_delete_batch(&self, call: usize, error: BrowseError) {
            self.state
                .lock()
                .unwrap()
                .delete_batch_failures
                .insert(call, error);
        }

        pub(crate) fn deleted_batches(&self) -> Vec<usize> {
            self.state.lock().unwrap().deleted_batches.clone()
        }

        pub(crate) fn get_calls(&self) -> usize {
            self.state.lock().unwrap().get_calls
        }

        pub(crate) fn get_offsets(&self) -> Vec<(String, u64)> {
            self.state.lock().unwrap().get_offsets.clone()
        }

        pub(crate) fn head_calls(&self) -> usize {
            self.state.lock().unwrap().head_calls
        }

        pub(crate) fn list_calls(&self) -> usize {
            self.state.lock().unwrap().list_calls
        }

        pub(crate) fn delete_calls(&self) -> usize {
            self.state.lock().unwrap().delete_calls
        }

        pub(crate) fn restore_calls(&self) -> Vec<(String, u32, RestorePriority)> {
            self.state.lock().unwrap().restore_calls.clone()
        }

        pub(crate) fn abort_calls(&self) -> Vec<(String, String)> {
            self.state.lock().unwrap().abort_calls.clone()
        }

        pub(crate) fn events(&self) -> Vec<String> {
            self.state.lock().unwrap().events.clone()
        }

        fn object_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
            let config = self.config.lock().unwrap();
            let state = self.state.lock().unwrap();
            let object = state
                .objects
                .get(key.as_str())
                .ok_or_else(|| BrowseError::not_found(key.to_string()))?;
            Ok(ObjectDetails {
                key: key.clone(),
                size: object.data.len() as u64,
                etag: if config.head_omit_etag {
                    None
                } else {
                    object.etag.clone()
                },
                version_id: None,
                storage_class: object.class,
                crc64_xz: if config.head_omit_crc {
                    None
                } else {
                    object.crc64_xz.clone()
                },
                sha256: object.sha256.clone(),
                last_modified: object.last_modified.clone(),
                metadata: object.metadata.clone(),
                restore: object.restore.clone(),
            })
        }

        fn entry(key: ObjectKey, object: &FakeObject) -> ObjectEntry {
            ObjectEntry {
                key,
                size: object.data.len() as u64,
                last_modified: object.last_modified.clone(),
                etag: object.etag.clone(),
                storage_class: object.class,
                restore: object.restore.clone(),
            }
        }
    }

    impl Default for FakeBrowseStorage {
        fn default() -> Self {
            Self::new()
        }
    }

    #[async_trait]
    impl Storage for FakeBrowseStorage {
        fn target(&self) -> &Target {
            &self.target
        }

        async fn prepare_create(
            &self,
            _request: PrepareRequest<'_>,
        ) -> Result<PreparedCreate, StorageError> {
            let _ = CreateEligibility::Eligible;
            let _ = ExistingObject::Missing;
            Err(StorageError::Unsupported {
                message: "fake browse storage has no upload engine".into(),
            })
        }

        async fn initiate_multipart(
            &self,
            _request: InitiateRequest<'_>,
        ) -> Result<InitiateResult, StorageError> {
            Err(StorageError::Unsupported {
                message: "fake browse storage has no upload engine".into(),
            })
        }

        async fn upload_part(
            &self,
            _request: UploadPartRequest<'_>,
        ) -> Result<UploadedPart, StorageError> {
            Err(StorageError::Unsupported {
                message: "fake browse storage has no upload engine".into(),
            })
        }

        async fn list_parts(
            &self,
            _request: ListPartsRequest<'_>,
        ) -> Result<ListPartsPage, StorageError> {
            Err(StorageError::Unsupported {
                message: "fake browse storage has no upload engine".into(),
            })
        }

        async fn complete_multipart(
            &self,
            _request: CompleteRequest<'_>,
        ) -> Result<CompletedMultipart, StorageError> {
            Err(StorageError::Unsupported {
                message: "fake browse storage has no upload engine".into(),
            })
        }

        async fn abort_multipart(&self, _request: AbortRequest<'_>) -> Result<(), StorageError> {
            Err(StorageError::Unsupported {
                message: "fake browse storage has no upload engine".into(),
            })
        }

        async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
            self.object_details(request.key)
                .map(|details| details.to_head_object())
                .map_err(|error| StorageError::Permanent {
                    message: error.to_string(),
                })
        }

        async fn copy_transition(
            &self,
            _request: TransitionRequest<'_>,
        ) -> Result<TransitionResult, StorageError> {
            let _ = ObjectIdentity::default();
            let _ = PortableMetadata {
                sha256: Checksum::sha256(b""),
                attempt_token: String::new(),
            };
            let _ = StorageCapabilities {
                create_only: true,
                checksums: Default::default(),
                direct_classes: Vec::new(),
                transition: None,
            };
            Err(StorageError::Unsupported {
                message: "fake browse storage has no upload engine".into(),
            })
        }
    }

    #[async_trait]
    impl BrowseStorage for FakeBrowseStorage {
        async fn list_dir(
            &self,
            prefix: &str,
            delimiter: Option<&str>,
            cursor: Option<&str>,
        ) -> Result<DirectoryPage, BrowseError> {
            let page_size = self.config.lock().unwrap().page_size.max(1);
            let mut state = self.state.lock().unwrap();
            state.list_calls += 1;
            state
                .events
                .push(format!("list {prefix:?} delimiter={delimiter:?}"));

            #[derive(Clone)]
            enum Item {
                Object(ObjectEntry),
                Prefix(String),
            }

            let mut items: BTreeMap<String, Item> = BTreeMap::new();
            for (key, object) in &state.objects {
                if !key.starts_with(prefix) {
                    continue;
                }
                let rest = &key[prefix.len()..];
                if let Some(delimiter) = delimiter {
                    if !delimiter.is_empty() {
                        if let Some(index) = rest.find(delimiter) {
                            let grouped = format!("{prefix}{}{delimiter}", &rest[..index]);
                            items.insert(grouped.clone(), Item::Prefix(grouped));
                            continue;
                        }
                    }
                }
                let key = fake_object_key(key).expect("fake keys are valid");
                items.insert(
                    key.as_str().to_owned(),
                    Item::Object(Self::entry(key, object)),
                );
            }
            for folder in &state.folders {
                if !folder.starts_with(prefix) {
                    continue;
                }
                let rest = &folder[prefix.len()..];
                if let Some(delimiter) = delimiter {
                    if !delimiter.is_empty() {
                        if let Some(index) = rest.find(delimiter) {
                            let grouped = format!("{prefix}{}{delimiter}", &rest[..index]);
                            items.insert(grouped.clone(), Item::Prefix(grouped));
                            continue;
                        }
                    }
                }
                if folder != prefix {
                    items.insert(folder.clone(), Item::Prefix(folder.clone()));
                }
            }

            let all: Vec<(String, Item)> = items
                .into_iter()
                .filter(|(key, _)| cursor.is_none_or(|cursor| key.as_str() > cursor))
                .collect();
            let take = all.len().min(page_size);
            let mut objects = Vec::new();
            let mut prefixes = Vec::new();
            for (_, item) in &all[..take] {
                match item {
                    Item::Object(object) => objects.push(object.clone()),
                    Item::Prefix(prefix) => prefixes.push(prefix.clone()),
                }
            }
            let next = if all.len() > take {
                all.get(take - 1).map(|(key, _)| key.clone())
            } else {
                None
            };
            Ok(DirectoryPage {
                objects,
                prefixes,
                next,
            })
        }

        async fn get_range(
            &self,
            key: &ObjectKey,
            offset: u64,
            etag: &str,
        ) -> Result<DownloadResponse, BrowseError> {
            let fault = self.config.lock().unwrap().range_fault;
            let mut state = self.state.lock().unwrap();
            state.get_calls += 1;
            state.get_offsets.push((key.to_string(), offset));
            state.events.push(format!("get {key} offset={offset}"));
            let object = state
                .objects
                .get(key.as_str())
                .ok_or_else(|| BrowseError::not_found(key.to_string()))?;
            if offset > object.data.len() as u64 {
                return Err(BrowseError::range_invalid(format!(
                    "offset {offset} exceeds object size {}",
                    object.data.len()
                )));
            }
            let data = object.data[offset as usize..].to_vec();
            let mut response_etag = object
                .etag
                .clone()
                .unwrap_or_else(|| "missing-etag".to_owned());
            if response_etag != etag && fault != RangeFault::EtagMismatch {
                return Err(BrowseError::integrity("fake object ETag changed"));
            }
            let mut content_length = data.len() as u64;
            let mut crc64_xz = object.crc64_xz.clone();
            let mut content_range = if offset > 0 {
                Some(format!(
                    "bytes {offset}-{}/{}",
                    object.data.len().saturating_sub(1),
                    object.data.len()
                ))
            } else {
                None
            };
            match fault {
                RangeFault::None => {}
                RangeFault::EtagMismatch => response_etag = "different-etag".into(),
                RangeFault::ContentLengthMismatch => content_length += 1,
                RangeFault::WrongCrc => {
                    crc64_xz = Some(Checksum::crc64_xz(b"injected-wrong-crc"));
                }
                RangeFault::BadContentRange => {
                    content_range = Some("bytes 9-2/999".into());
                }
            }
            Ok(DownloadResponse {
                data,
                etag: response_etag,
                crc64_xz,
                content_length,
                content_range,
                object_size: Some(object.data.len() as u64),
            })
        }

        async fn get_range_stream(
            &self,
            key: &ObjectKey,
            offset: u64,
            etag: &str,
        ) -> Result<DownloadStream, BrowseError> {
            let response = self.get_range(key, offset, etag).await?;
            let config = self.config.lock().unwrap().clone();
            let declared = response.content_length;
            let mut data = response.data;
            let mut http_status = if offset > 0 { 206 } else { 200 };
            let mut content_range = response.content_range;
            match config.stream_fault {
                StreamFault::None => {}
                StreamFault::DropAfter(_) => {}
                StreamFault::ShortBody => {
                    if let Some(last) = data.len().checked_sub(1) {
                        data.truncate(last);
                    }
                }
                StreamFault::ExcessBody => data.push(b'X'),
                StreamFault::CorruptBody => {
                    if let Some(first) = data.first_mut() {
                        *first ^= 0xff;
                    }
                }
                StreamFault::WrongStatus => {
                    http_status = if offset > 0 { 200 } else { 206 };
                }
                StreamFault::BadRangeStart => {
                    let total = response.object_size.unwrap_or(0);
                    let start = offset.saturating_add(1);
                    content_range = Some(format!("bytes {start}-{total}/{total}"));
                }
            }
            let chunk = if config.stream_chunk == 0 {
                data.len().max(1)
            } else {
                config.stream_chunk
            };
            let mut items: Vec<Result<Vec<u8>, BrowseError>> = Vec::new();
            let mut budget = match config.stream_fault {
                StreamFault::DropAfter(bytes) => Some(bytes),
                _ => None,
            };
            let mut rest = data.as_slice();
            loop {
                if rest.is_empty() {
                    break;
                }
                if let Some(remaining) = budget {
                    if remaining == 0 {
                        items.push(Err(BrowseError::transient("fake stream dropped mid-body")));
                        budget = None;
                        break;
                    }
                }
                let take = if let Some(remaining) = budget {
                    rest.len().min(chunk).min(remaining as usize)
                } else {
                    rest.len().min(chunk)
                };
                if take == 0 {
                    break;
                }
                items.push(Ok(rest[..take].to_vec()));
                rest = &rest[take..];
                if let Some(remaining) = budget.as_mut() {
                    *remaining -= take as u64;
                }
            }
            if let Some(remaining) = budget {
                if remaining == 0 {
                    items.push(Err(BrowseError::transient("fake stream dropped mid-body")));
                }
            }
            Ok(DownloadStream {
                http_status,
                etag: response.etag,
                crc64_xz: response.crc64_xz,
                content_length: declared,
                content_range,
                object_size: response.object_size,
                body: Box::pin(stream::iter(items)),
            })
        }

        async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
            self.state.lock().unwrap().head_calls += 1;
            self.object_details(key)
        }

        async fn create_folder(&self, prefix: &str) -> Result<(), BrowseError> {
            let mut state = self.state.lock().unwrap();
            state.events.push(format!("create_folder {prefix}"));
            state.folders.insert(prefix.to_owned());
            Ok(())
        }

        async fn delete_object(&self, key: &ObjectKey) -> Result<(), BrowseError> {
            let mut state = self.state.lock().unwrap();
            state.delete_calls += 1;
            state.events.push(format!("delete {key}"));
            if state.objects.remove(key.as_str()).is_some() {
                Ok(())
            } else {
                Err(BrowseError::not_found(key.to_string()))
            }
        }

        async fn delete_quiet(&self, keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError> {
            let limit = self.config.lock().unwrap().delete_batch_limit;
            if keys.len() > limit {
                return Err(BrowseError::permanent(format!(
                    "fake quiet delete limit is {limit}"
                )));
            }
            let mut state = self.state.lock().unwrap();
            state.delete_calls += 1;
            let call = state.delete_calls;
            state.deleted_batches.push(keys.len());
            state.events.push(format!("delete_quiet {}", keys.len()));
            if let Some(error) = state.delete_batch_failures.get(&call).cloned() {
                return Err(error);
            }
            let mut result = DeleteBatchResult::default();
            for key in keys {
                if state.delete_failures.contains(key.as_str()) {
                    result.failed.push(DeleteFailure {
                        key: key.clone(),
                        error: BrowseError::permanent("injected delete failure"),
                    });
                } else if state.delete_unconfirmed.contains(key.as_str()) {
                    result.unconfirmed.push(key.clone());
                } else if state.objects.remove(key.as_str()).is_some() {
                    result.confirmed.push(key.clone());
                } else {
                    result.failed.push(DeleteFailure {
                        key: key.clone(),
                        error: BrowseError::not_found(key.to_string()),
                    });
                }
            }
            Ok(result)
        }

        async fn restore(
            &self,
            key: &ObjectKey,
            days: u32,
            priority: RestorePriority,
        ) -> Result<RestoreOutcome, BrowseError> {
            let mut state = self.state.lock().unwrap();
            state.restore_calls.push((key.to_string(), days, priority));
            state
                .events
                .push(format!("restore {key} {days} {priority}"));
            let object = state
                .objects
                .get_mut(key.as_str())
                .ok_or_else(|| BrowseError::not_found(key.to_string()))?;
            match &object.restore {
                Some(RestoreState::Pending) => Ok(RestoreOutcome::SkippedOngoing),
                Some(RestoreState::Ready { expiry }) => Ok(RestoreOutcome::AlreadyRestored {
                    expiry: expiry.clone(),
                }),
                Some(RestoreState::Unrestored) | None => {
                    object.restore = Some(RestoreState::Pending);
                    Ok(RestoreOutcome::Initiated)
                }
            }
        }

        async fn list_fragments(
            &self,
            prefix: &str,
            key_cursor: Option<&str>,
            upload_cursor: Option<&str>,
        ) -> Result<FragmentPage, BrowseError> {
            let page_size = self.config.lock().unwrap().fragment_page_size.max(1);
            let state = self.state.lock().unwrap();
            let mut fragments: Vec<FragmentEntry> = state
                .fragments
                .iter()
                .filter(|fragment| fragment.key.as_str().starts_with(prefix))
                .cloned()
                .collect();
            fragments.sort_by(|left, right| {
                (left.key.as_str(), left.upload_id.as_str())
                    .cmp(&(right.key.as_str(), right.upload_id.as_str()))
            });
            let start = match (key_cursor, upload_cursor) {
                (Some(key), Some(upload)) => fragments
                    .iter()
                    .position(|fragment| {
                        fragment.key.as_str() > key
                            || (fragment.key.as_str() == key
                                && fragment.upload_id.as_str() > upload)
                    })
                    .unwrap_or(fragments.len()),
                _ => 0,
            };
            let remaining = &fragments[start..];
            let take = remaining.len().min(page_size);
            let page = remaining[..take].to_vec();
            let (next_key, next_upload) = if remaining.len() > take {
                page.last()
                    .map(|last| (Some(last.key.to_string()), Some(last.upload_id.clone())))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
            Ok(FragmentPage {
                fragments: page,
                next_key,
                next_upload,
            })
        }

        async fn abort_fragment(
            &self,
            key: &ObjectKey,
            upload_id: &str,
        ) -> Result<(), BrowseError> {
            let mut state = self.state.lock().unwrap();
            state
                .abort_calls
                .push((key.to_string(), upload_id.to_owned()));
            let before = state.fragments.len();
            state
                .fragments
                .retain(|fragment| !(fragment.key == *key && fragment.upload_id == upload_id));
            if state.fragments.len() == before {
                return Err(BrowseError::not_found(format!(
                    "fragment {key} {upload_id}"
                )));
            }
            Ok(())
        }
    }

    pub(crate) struct FakeDiscovery {
        buckets: Vec<Bucket>,
        page_size: usize,
        calls: Mutex<Vec<Option<String>>>,
    }

    impl FakeDiscovery {
        pub(crate) fn new(buckets: Vec<Bucket>, page_size: usize) -> Self {
            Self {
                buckets,
                page_size: page_size.max(1),
                calls: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn calls(&self) -> Vec<Option<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Discovery for FakeDiscovery {
        async fn list_buckets(&self, cursor: Option<&str>) -> Result<BucketPage, BrowseError> {
            self.calls.lock().unwrap().push(cursor.map(str::to_owned));
            let start = match cursor {
                Some(cursor) => self
                    .buckets
                    .iter()
                    .position(|bucket| bucket.name.as_str() > cursor)
                    .unwrap_or(self.buckets.len()),
                None => 0,
            };
            let remaining = &self.buckets[start..];
            let take = remaining.len().min(self.page_size);
            let page = remaining[..take].to_vec();
            let next = if remaining.len() > take {
                page.last().map(|bucket| bucket.name.clone())
            } else {
                None
            };
            Ok(BucketPage {
                buckets: page,
                next,
            })
        }

        fn browse_target(&self, bucket: &Bucket) -> Result<Target, BrowseError> {
            Target::new("fake", bucket.name.clone(), bucket.region.clone())
                .map_err(BrowseError::permanent)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeBrowseStorage, FakeDiscovery};
    use super::{
        collect_buckets, collect_directory, collect_fragments, BrowseError, BrowseErrorKind,
        BrowseStorage, DirectoryPage, RestoreState,
    };
    use crate::checksum::Checksum;
    use crate::storage::StorageClass;

    #[test]
    fn bucket_validation_rejects_empty_values() {
        assert!(super::Bucket::new("photos", "cn-hangzhou").is_ok());
        assert!(super::Bucket::new("", "cn-hangzhou").is_err());
        assert!(super::Bucket::new("photos", "").is_err());
    }

    #[test]
    fn browse_error_codes_and_diagnostics_are_stable() {
        let error = BrowseError::region_mismatch("cn-hangzhou", "cn-shanghai", None)
            .with_request_id("req-1")
            .with_error_code("InvalidBucketName");
        assert_eq!(error.code(), "region_mismatch");
        assert!(error.to_string().contains("cn-shanghai"));
        assert!(error.to_string().contains("req-1"));
        assert_eq!(
            error.kind(),
            &BrowseErrorKind::RegionMismatch(Box::new(super::RegionMismatchDetails {
                expected: "cn-hangzhou".into(),
                actual: "cn-shanghai".into(),
                endpoint: None,
            }))
        );
        assert!(BrowseError::timeout().is_transient());
        assert!(BrowseError::not_found("x").is_not_found());
    }

    #[test]
    fn object_details_round_trip_to_head_object() {
        let details = super::ObjectDetails {
            key: super::ObjectKey::new("a/b.bin").unwrap(),
            size: 3,
            etag: Some("etag".into()),
            version_id: Some("v1".into()),
            storage_class: StorageClass::Standard,
            crc64_xz: Some(Checksum::crc64_xz(b"abc")),
            sha256: Some(Checksum::sha256(b"abc")),
            last_modified: None,
            metadata: Default::default(),
            restore: None,
        };
        let head = details.to_head_object();
        assert_eq!(head.identity.etag.as_deref(), Some("etag"));
        assert_eq!(head.identity.version_id.as_deref(), Some("v1"));
        assert_eq!(head.crc64_xz, details.crc64_xz);
        assert!(head.attempt_token.is_none());
        assert!(details.readable());
    }

    #[test]
    fn archive_readability_requires_ready_restore() {
        let mut details = super::ObjectDetails {
            key: super::ObjectKey::new("cold.bin").unwrap(),
            size: 1,
            etag: None,
            version_id: None,
            storage_class: StorageClass::Archive,
            crc64_xz: None,
            sha256: None,
            last_modified: None,
            metadata: Default::default(),
            restore: None,
        };
        assert!(!details.readable());
        details.restore = Some(RestoreState::Pending);
        assert!(!details.readable());
        details.restore = Some(RestoreState::Unrestored);
        assert!(!details.readable());
        details.restore = Some(RestoreState::Ready {
            expiry: "2026-12-10".into(),
        });
        assert!(details.readable());
    }

    #[tokio::test]
    async fn collect_directory_pages_objects_and_prefixes() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.page_size = 1);
        fake.insert("photos/a.jpg", b"a");
        fake.insert("photos/b.jpg", b"b");
        fake.insert("photos/sub/c.jpg", b"c");
        fake.insert("music/d.mp3", b"d");

        let page = collect_directory(&fake, "", Some("/")).await.unwrap();
        assert_eq!(page.objects.len(), 0);
        assert_eq!(page.prefixes, vec!["music/", "photos/"]);
        assert!(fake.list_calls() >= 2);

        let page = collect_directory(&fake, "photos/", Some("/"))
            .await
            .unwrap();
        assert_eq!(
            page.objects
                .iter()
                .map(|object| object.key.as_str())
                .collect::<Vec<_>>(),
            vec!["photos/a.jpg", "photos/b.jpg"]
        );
        assert_eq!(page.prefixes, vec!["photos/sub/"]);
    }

    #[tokio::test]
    async fn collect_directory_without_delimiter_lists_every_object() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.page_size = 2);
        fake.insert("album/a.jpg", b"a");
        fake.insert("album/b.jpg", b"b");
        fake.insert("album/nested/c.jpg", b"c");
        let page = collect_directory(&fake, "album/", None).await.unwrap();
        assert_eq!(page.objects.len(), 3);
        assert!(page.prefixes.is_empty());
    }

    #[tokio::test]
    async fn collect_directory_preserves_a_real_folder_marker_exactly() {
        let fake = FakeBrowseStorage::new();
        fake.insert("album/empty/", b"");
        fake.insert("album/filled/a.bin", b"a");

        let page = collect_directory(&fake, "album/", None).await.unwrap();
        let keys: Vec<&str> = page
            .objects
            .iter()
            .map(|object| object.key.as_str())
            .collect();
        assert_eq!(keys, vec!["album/empty/", "album/filled/a.bin"]);
        assert!(page.objects[0].key.is_folder_marker());
        assert!(!page.objects[1].key.is_folder_marker());
        assert_eq!(page.objects[0].size, 0);
    }

    #[tokio::test]
    async fn collect_buckets_pages_and_advances() {
        let discovery = FakeDiscovery::new(
            vec![
                super::Bucket::new("one", "region-1").unwrap(),
                super::Bucket::new("three", "region-3").unwrap(),
                super::Bucket::new("two", "region-2").unwrap(),
            ],
            2,
        );
        let buckets = collect_buckets(&discovery).await.unwrap();
        assert_eq!(
            buckets
                .iter()
                .map(|bucket| bucket.name.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "three", "two"]
        );
        assert_eq!(discovery.calls(), vec![None, Some("three".into())]);
    }

    #[tokio::test]
    async fn collect_fragments_uses_both_cursors() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.fragment_page_size = 1);
        fake.add_fragment("album/a.jpg", "upload-b");
        fake.add_fragment("album/a.jpg", "upload-a");
        fake.add_fragment("album/b.jpg", "upload-c");
        let fragments = collect_fragments(&fake, "album/").await.unwrap();
        assert_eq!(fragments.len(), 3);
        assert_eq!(
            fragments
                .iter()
                .map(|fragment| (fragment.key.as_str(), fragment.upload_id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("album/a.jpg", "upload-a"),
                ("album/a.jpg", "upload-b"),
                ("album/b.jpg", "upload-c")
            ]
        );
    }

    #[tokio::test]
    async fn abort_fragment_targets_the_named_fragment() {
        let fake = FakeBrowseStorage::new();
        fake.add_fragment("album/a.jpg", "upload-a");
        fake.add_fragment("album/a.jpg", "upload-b");
        let key = super::ObjectKey::new("album/a.jpg").unwrap();
        fake.abort_fragment(&key, "upload-a").await.unwrap();
        assert_eq!(
            fake.abort_calls(),
            vec![("album/a.jpg".into(), "upload-a".into())]
        );
        assert!(fake.abort_fragment(&key, "missing").await.is_err());
    }

    #[test]
    fn browse_handles_are_object_safe_and_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<super::BrowseStorageHandle>();
        assert_send_sync::<super::DiscoveryHandle>();

        let storage: super::BrowseStorageHandle = std::sync::Arc::new(FakeBrowseStorage::new());
        assert_eq!(
            storage.target().scope(),
            "provider=fake\u{1f}bucket=bucket\u{1f}region=region-1"
        );
    }

    #[tokio::test]
    async fn create_folder_appears_in_a_grouped_listing() {
        let fake = FakeBrowseStorage::new();
        BrowseStorage::create_folder(&fake, "album/new/")
            .await
            .unwrap();
        let page = collect_directory(&fake, "album/", Some("/")).await.unwrap();
        assert_eq!(page.prefixes, vec!["album/new/"]);
    }

    #[tokio::test]
    async fn empty_listing_is_not_truncated() {
        let fake = FakeBrowseStorage::new();
        fake.insert("a.bin", b"a");
        let page: DirectoryPage = super::BrowseStorage::list_dir(&fake, "missing/", None, None)
            .await
            .unwrap();
        assert!(page.objects.is_empty());
        assert!(page.next.is_none());
    }
}
