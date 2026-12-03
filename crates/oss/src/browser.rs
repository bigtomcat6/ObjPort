// SPDX-License-Identifier: Apache-2.0
//! Alibaba Cloud OSS browsing and object-data adapter.
//!
//! This module implements the provider-neutral
//! [`objport_core::browser::BrowseStorage`] and
//! [`objport_core::browser::Discovery`] contracts over `oss-native-sdk`.
//! It deliberately has no credential storage: the SDK client owns the
//! credentials, and every public error carries only safe diagnostic values
//! (`RequestId` and `EC`) instead of provider messages, signed URLs or secrets.
//!
//! Endpoint selection belongs to the caller (the app provider builds a
//! bucket-specific regional endpoint, a custom endpoint or the transfer
//! acceleration host). This adapter never derives a new endpoint from a
//! response or error; wrong-region answers stay typed errors.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use async_trait::async_trait;
use futures_util::StreamExt;
use objport_core::browser::{
    BrowseError, BrowseErrorKind, BrowseStorage, Bucket, BucketPage, DeleteBatchResult,
    DeleteFailure, DirectoryPage, Discovery, DownloadResponse, DownloadStream, FragmentEntry,
    FragmentPage, ObjectDetails, ObjectEntry, RestoreOutcome, RestorePriority, RestoreState,
};
use objport_core::{
    AbortRequest, CompleteRequest, CompletedMultipart, HeadObject, HeadRequest, InitiateRequest,
    InitiateResult, ListPartsPage, ListPartsRequest, ManualCopyCheck, ManualCopyCheckRequest,
    ManualCopyRequest, ManualCopyResult, ObjectKey, PrepareRequest, PreparedCreate, Storage,
    StorageClass, StorageError, Target, TransitionRequest, TransitionResult, UploadPartRequest,
    UploadedPart,
};
use oss_native_sdk::{Client, Credentials, ETag, ObjectSummary, RestoreInfo, RestoreTier};

use crate::config::{OssConfig, OssConfigError, COPY_TRANSITION_MAX_BYTES, PROVIDER};
use crate::error::{map_browse_error, map_browse_head_error};
use crate::mapping::{crc64_checksum, sha256_from_head_metadata, storage_class_from_oss};
use crate::storage::OssStorage;

/// Provider-neutral storage classes OSS can represent.
pub const OSS_SUPPORTED_STORAGE_CLASSES: [StorageClass; 5] = [
    StorageClass::Standard,
    StorageClass::Ia,
    StorageClass::Archive,
    StorageClass::ColdArchive,
    StorageClass::DeepColdArchive,
];

/// Classes with a restore operation (Archive, Cold Archive, Deep Cold Archive).
pub const OSS_RESTORE_CLASSES: [StorageClass; 3] = [
    StorageClass::Archive,
    StorageClass::ColdArchive,
    StorageClass::DeepColdArchive,
];

/// Classes this adapter advertises for direct multipart upload. The official
/// InitiateMultipartUpload accepts all of them; the upload engine and the
/// bucket/region policy still apply their own eligibility checks.
pub const OSS_DIRECT_UPLOAD_CLASSES: [StorageClass; 5] = OSS_SUPPORTED_STORAGE_CLASSES;

/// Static browse capabilities for an OSS bucket adapter. `None` for a cap
/// means the operation is not implemented by this adapter, not that the bucket
/// specifically denies it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OssBrowseCapabilities {
    pub list_objects: bool,
    pub delete_objects: bool,
    pub batch_delete: bool,
    pub create_folder: bool,
    pub restore: bool,
    pub fragments: bool,
    pub ranged_download: bool,
    pub supported_storage_classes: &'static [StorageClass],
    pub restore_classes: &'static [StorageClass],
    pub direct_upload_classes: &'static [StorageClass],
    /// Documented/implemented same-key transition ceiling. It is a conservative
    /// app policy value; the provider protocol does not report one.
    pub max_transition_bytes: Option<u64>,
}

/// Conservative capabilities for the OSS browsing adapter.
pub const OSS_BROWSE_CAPABILITIES: OssBrowseCapabilities = OssBrowseCapabilities::conservative();

impl OssBrowseCapabilities {
    pub const fn conservative() -> Self {
        Self {
            list_objects: true,
            delete_objects: true,
            batch_delete: true,
            create_folder: true,
            restore: true,
            fragments: true,
            ranged_download: true,
            supported_storage_classes: &OSS_SUPPORTED_STORAGE_CLASSES,
            restore_classes: &OSS_RESTORE_CLASSES,
            direct_upload_classes: &OSS_DIRECT_UPLOAD_CLASSES,
            max_transition_bytes: Some(COPY_TRANSITION_MAX_BYTES),
        }
    }

    pub fn supports_storage_class(&self, class: StorageClass) -> bool {
        self.supported_storage_classes.contains(&class)
    }

    pub fn can_restore_class(&self, class: StorageClass) -> bool {
        self.restore && self.restore_classes.contains(&class)
    }
}

/// OSS bucket/region-scoped browsing adapter. It also implements
/// [`objport_core::Storage`] by delegating to the existing upload adapter, so a
/// job queue can use the same handle for browse and upload work.
pub struct OssBrowseStorage {
    target: Target,
    bucket: String,
    region: String,
    client: Client,
    upload: OssStorage,
}

impl fmt::Debug for OssBrowseStorage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OssBrowseStorage")
            .field("target", &self.target)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl OssBrowseStorage {
    /// Build the adapter and its SDK clients. Construction performs no I/O.
    /// `config` must describe the bucket and its own region; the endpoint can
    /// be the regional host, a custom host or an acceleration host.
    pub fn new(config: OssConfig, credentials: Credentials) -> Result<Self, OssConfigError> {
        config.validate()?;
        let target =
            Target::new(PROVIDER, config.bucket(), config.region()).map_err(OssConfigError::new)?;
        let upload = OssStorage::new(config.clone(), credentials.clone())?;
        let client = Client::builder()
            .endpoint(config.endpoint_host())
            .region(config.region())
            .credentials(credentials)
            .build()
            .map_err(|_| {
                OssConfigError::new(
                    "could not build the OSS browsing client from the configuration",
                )
            })?;
        Ok(Self {
            target,
            bucket: config.bucket().to_owned(),
            region: config.region().to_owned(),
            client,
            upload,
        })
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn browse_capabilities(&self) -> OssBrowseCapabilities {
        OssBrowseCapabilities::conservative()
    }

    fn map_dir_object(&self, object: &ObjectSummary) -> Result<Option<ObjectEntry>, BrowseError> {
        // A key ending in '/' is a folder marker and must keep its exact
        // trailing '/'. OSS commonly reports these markers without a Size
        // element; that absence is not a malformed object. A non-empty key
        // ending in '/' is real content the core key model cannot represent,
        // so it must not be silently hidden. A normal object without Size is
        // malformed and fails closed.
        let size = match (object.size, object.key.ends_with('/')) {
            (Some(0), true) | (None, true) => 0,
            (Some(_), true) => {
                return Err(BrowseError::integrity(
                    "OSS listing returned a non-empty object key ending in '/'",
                ))
            }
            (Some(size), false) => size,
            (None, false) => {
                return Err(BrowseError::integrity("OSS listing omitted an object size"))
            }
        };
        let key = if object.key.ends_with('/') {
            ObjectKey::folder_marker(object.key.clone())
        } else {
            ObjectKey::new(object.key.clone())
        }
        .map_err(|error| {
            BrowseError::integrity(format!("OSS returned an unsafe object key: {error}"))
        })?;
        let storage_class = object
            .storage_class
            .ok_or_else(|| {
                BrowseError::integrity(format!("OSS listing omitted the class of {key}"))
            })
            .and_then(|class| {
                storage_class_from_oss(class)
                    .map_err(|message| BrowseError::integrity(format!("{message}: {key}")))
            })?;
        Ok(Some(ObjectEntry {
            key,
            size,
            last_modified: object.last_modified.clone(),
            etag: object.etag.as_ref().map(|etag| etag.as_str().to_owned()),
            storage_class,
            restore: object.restore_info.as_ref().and_then(list_restore_state),
        }))
    }

    fn map_fragment(
        &self,
        upload: &oss_native_sdk::MultipartUploadSummary,
    ) -> Result<FragmentEntry, BrowseError> {
        let key = if upload.key.ends_with('/') {
            ObjectKey::folder_marker(upload.key.clone())
        } else {
            ObjectKey::new(upload.key.clone())
        }
        .map_err(|error| {
            BrowseError::integrity(format!("OSS returned an unsafe fragment key: {error}"))
        })?;
        if upload.upload_id.is_empty() {
            return Err(BrowseError::integrity(
                "OSS returned a fragment without an upload id",
            ));
        }
        let storage_class = upload
            .storage_class
            .and_then(|class| storage_class_from_oss(class).ok());
        Ok(FragmentEntry {
            key,
            upload_id: upload.upload_id.clone(),
            initiated: upload.initiated.clone(),
            storage_class,
        })
    }

    fn map_range_headers(
        &self,
        offset: u64,
        response: &oss_native_sdk::GetObjectResponse,
    ) -> Result<RangeHeaders, BrowseError> {
        let content_length = response
            .content_length
            .ok_or_else(|| BrowseError::integrity("GetObject response omitted Content-Length"))?;
        let etag = response
            .etag
            .as_ref()
            .map(|etag| etag.as_str().to_owned())
            .ok_or_else(|| BrowseError::integrity("GetObject response omitted an ETag"))?;
        let object_size = match response.content_range.as_deref() {
            Some(range) => {
                let parsed = parse_content_range(range)?;
                if offset > 0 && parsed.start != offset {
                    return Err(BrowseError::range_invalid(format!(
                        "Content-Range started at {} for requested offset {offset}",
                        parsed.start
                    )));
                }
                parsed.total
            }
            None => {
                if offset > 0 {
                    return Err(BrowseError::range_invalid(
                        "OSS ignored the requested Range and returned the whole object",
                    ));
                }
                None
            }
        };
        if offset > 0 && response.http_status != 206 {
            return Err(BrowseError::range_invalid(format!(
                "OSS returned HTTP {} for a ranged read",
                response.http_status
            )));
        }
        Ok(RangeHeaders {
            etag,
            crc64_xz: response.crc64.map(crc64_checksum),
            content_length,
            object_size,
        })
    }
}

struct RangeHeaders {
    etag: String,
    crc64_xz: Option<objport_core::Checksum>,
    content_length: u64,
    object_size: Option<u64>,
}

/// Account-scoped OSS bucket discovery.
pub struct OssDiscovery {
    client: Client,
    region: String,
    endpoint: String,
}

impl fmt::Debug for OssDiscovery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OssDiscovery")
            .field("region", &self.region)
            .field("endpoint", &"<configured>")
            .finish_non_exhaustive()
    }
}

impl OssDiscovery {
    /// Build a service-level discovery client. `endpoint` is the OSS regional,
    /// custom or acceleration host; no bucket is implied. Construction performs
    /// no I/O.
    pub fn new(
        endpoint: impl Into<String>,
        region: impl Into<String>,
        credentials: Credentials,
    ) -> Result<Self, OssConfigError> {
        let endpoint = endpoint.into();
        let region = region.into();
        if endpoint.trim().is_empty() {
            return Err(OssConfigError::new("discovery endpoint must not be empty"));
        }
        if !is_valid_region(&region) {
            return Err(OssConfigError::new(
                "discovery region must contain lowercase letters, digits and '-'",
            ));
        }
        let client = Client::builder()
            .endpoint(endpoint.clone())
            .region(region.clone())
            .credentials(credentials)
            .build()
            .map_err(|_| {
                OssConfigError::new(
                    "could not build the OSS discovery client from the configuration",
                )
            })?;
        Ok(Self {
            client,
            region,
            endpoint,
        })
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// The configured discovery endpoint. This is non-secret routing data.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

#[async_trait]
impl Discovery for OssDiscovery {
    async fn list_buckets(&self, cursor: Option<&str>) -> Result<BucketPage, BrowseError> {
        let mut builder = self.client.list_buckets().max_keys(1000);
        if let Some(cursor) = cursor {
            builder = builder.marker(cursor);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;

        let mut buckets = Vec::with_capacity(response.buckets.len());
        for summary in &response.buckets {
            if summary.name.trim().is_empty() {
                return Err(BrowseError::integrity(
                    "ListBuckets returned a bucket without a name",
                ));
            }
            // OSS returns `Region` as a bare `cn-hangzhou` id and `Location` as
            // `oss-cn-hangzhou`; prefer the explicit region id and normalize
            // either shape to the region used for endpoint derivation and V4.
            let reported = summary.region.as_deref().or(summary.location.as_deref());
            let region = self.bucket_region(reported)?;
            buckets.push(Bucket::new(summary.name.clone(), region)?);
        }

        let next = if response.is_truncated {
            let marker = response.next_marker.filter(|marker| !marker.is_empty());
            let marker = marker.ok_or_else(|| {
                BrowseError::integrity("ListBuckets was truncated but omitted NextMarker")
            })?;
            if cursor == Some(marker.as_str()) {
                return Err(BrowseError::integrity(
                    "ListBuckets did not advance its marker",
                ));
            }
            Some(marker)
        } else {
            None
        };
        Ok(BucketPage { buckets, next })
    }

    fn browse_target(&self, bucket: &Bucket) -> Result<Target, BrowseError> {
        let region = self.bucket_region(Some(&bucket.region))?;
        Target::new(PROVIDER, bucket.name.clone(), region)
            .map_err(|message| BrowseError::permanent(format!("invalid bucket target: {message}")))
    }
}

impl OssDiscovery {
    fn bucket_region(&self, reported: Option<&str>) -> Result<String, BrowseError> {
        let raw = reported
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(self.region.as_str());
        let normalized = normalize_region(raw);
        if !is_valid_region(&normalized) {
            return Err(BrowseError::integrity(
                "OSS reported an invalid bucket region",
            ));
        }
        Ok(normalized)
    }
}

#[async_trait]
impl BrowseStorage for OssBrowseStorage {
    async fn list_dir(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<DirectoryPage, BrowseError> {
        validate_prefix(prefix)?;
        let mut builder = self
            .client
            .list_objects_v2(&self.bucket)
            .prefix(prefix.to_owned())
            .max_keys(1000);
        if let Some(delimiter) = delimiter {
            builder = builder.delimiter(delimiter.to_owned());
        }
        if let Some(cursor) = cursor {
            builder = builder.token(cursor.to_owned());
        }
        let response = builder
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;

        let mut objects = Vec::with_capacity(response.objects.len());
        for object in &response.objects {
            if let Some(entry) = self.map_dir_object(object)? {
                objects.push(entry);
            }
        }
        let mut prefixes = Vec::with_capacity(response.common_prefixes.len());
        for prefix in &response.common_prefixes {
            if prefix.is_empty() {
                return Err(BrowseError::integrity(
                    "ListObjectsV2 returned an empty CommonPrefixes entry",
                ));
            }
            prefixes.push(prefix.clone());
        }
        if delimiter.is_some() {
            let grouped: BTreeSet<&str> = prefixes.iter().map(String::as_str).collect();
            objects.retain(|entry| {
                !(entry.key.is_folder_marker() && grouped.contains(entry.key.as_str()))
            });
        }

        let next = if response.is_truncated {
            let token = response
                .next_continuation_token
                .filter(|token| !token.is_empty());
            let token = token.ok_or_else(|| {
                BrowseError::integrity(
                    "ListObjectsV2 was truncated but omitted NextContinuationToken",
                )
            })?;
            if cursor == Some(token.as_str()) {
                return Err(BrowseError::integrity(
                    "ListObjectsV2 continuation token did not advance",
                ));
            }
            Some(token)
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
        // The streaming form is the single source of truth; this buffered
        // compatibility method only collects the same provider stream.
        let stream = self.get_range_stream(key, offset, etag).await?;
        let DownloadStream {
            etag,
            crc64_xz,
            content_length,
            content_range,
            object_size,
            body,
            ..
        } = stream;
        let mut data = Vec::with_capacity(content_length.min(64 * 1024 * 1024) as usize);
        let mut body = body;
        while let Some(chunk) = body.next().await {
            data.extend_from_slice(&chunk?);
        }
        if data.len() as u64 != content_length {
            return Err(BrowseError::integrity(format!(
                "GetObject returned {} bytes for a declared {content_length}-byte response",
                data.len()
            )));
        }
        Ok(DownloadResponse {
            data,
            etag,
            crc64_xz,
            content_length,
            content_range,
            object_size,
        })
    }

    async fn get_range_stream(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadStream, BrowseError> {
        let etag = ETag::parse(etag).map_err(|message| {
            BrowseError::permanent(format!("invalid expected ETag: {message}"))
        })?;
        let mut builder = self
            .client
            .get_object(&self.bucket, key.as_str())
            .if_match(etag);
        if offset > 0 {
            builder = builder.range(offset, None);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;
        let header = self.map_range_headers(offset, &response)?;
        let region = self.region.clone();
        let body = response.body.map(move |item| {
            item.map(|bytes| bytes.to_vec())
                .map_err(|error| map_browse_error(&region, error))
        });
        Ok(DownloadStream {
            http_status: response.http_status,
            etag: header.etag,
            crc64_xz: header.crc64_xz,
            content_length: header.content_length,
            content_range: response.content_range,
            object_size: header.object_size,
            body: Box::pin(body),
        })
    }

    async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
        let response = self
            .client
            .head_object(&self.bucket, key.as_str())
            .send()
            .await
            .map_err(|error| map_browse_head_error(&self.region, error))?;
        let size = response.content_length.ok_or_else(|| {
            BrowseError::integrity(format!("HEAD for {key} omitted Content-Length"))
        })?;
        let storage_class = response
            .storage_class
            .ok_or_else(|| BrowseError::integrity(format!("HEAD for {key} omitted its class")))
            .and_then(|class| {
                storage_class_from_oss(class)
                    .map_err(|message| BrowseError::integrity(format!("HEAD for {key}: {message}")))
            })?;
        let sha256 = sha256_from_head_metadata(&response.metadata)
            .map_err(|message| BrowseError::integrity(format!("HEAD for {key}: {message}")))?;
        let restore = head_restore_state(storage_class, response.restore_info.as_ref());
        Ok(ObjectDetails {
            key: key.clone(),
            size,
            etag: response.etag.as_ref().map(|etag| etag.as_str().to_owned()),
            version_id: response.version_id.clone(),
            storage_class,
            crc64_xz: response.crc64.map(crc64_checksum),
            sha256,
            last_modified: response.last_modified.clone(),
            metadata: response.metadata.clone(),
            restore,
        })
    }

    async fn create_folder(&self, prefix: &str) -> Result<(), BrowseError> {
        let key = folder_marker_key(prefix)?;
        self.client
            .put_object(&self.bucket, &key, Vec::<u8>::new())
            .forbid_overwrite()
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;
        Ok(())
    }

    async fn delete_object(&self, key: &ObjectKey) -> Result<(), BrowseError> {
        self.client
            .delete_object(&self.bucket, key.as_str())
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;
        Ok(())
    }

    async fn delete_quiet(&self, keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError> {
        if keys.is_empty() {
            return Ok(DeleteBatchResult::default());
        }
        if keys.len() > 1000 {
            return Err(BrowseError::permanent(
                "OSS DeleteMultipleObjects accepts 1..=1000 keys per request",
            ));
        }
        let mut requested = BTreeMap::<String, ObjectKey>::new();
        for key in keys {
            if requested
                .insert(key.as_str().to_owned(), key.clone())
                .is_some()
            {
                return Err(BrowseError::permanent(format!(
                    "delete batch contains a duplicate key: {key}"
                )));
            }
        }
        let names: Vec<String> = requested.keys().cloned().collect();
        let response = self
            .client
            .delete_multiple_objects(&self.bucket, names)
            // Verbose results are required: OSS quiet mode cannot prove any
            // per-key success. Omitted keys are reported as unconfirmed.
            .quiet(false)
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;

        if response.quiet {
            return Ok(DeleteBatchResult {
                unconfirmed: keys.to_vec(),
                ..DeleteBatchResult::default()
            });
        }

        let request_id = response.diagnostics.request_id.clone();
        let ec = response.diagnostics.ec.clone();
        let mut seen = BTreeSet::new();
        let mut result = DeleteBatchResult::default();
        for key in &response.deleted {
            let original = requested.get(key).ok_or_else(|| {
                BrowseError::integrity("delete response confirmed a key that was not requested")
            })?;
            if !seen.insert(key.clone()) {
                return Err(BrowseError::integrity(
                    "delete response confirmed the same key more than once",
                ));
            }
            result.confirmed.push(original.clone());
        }
        for error in &response.errors {
            let original = requested.get(&error.key).ok_or_else(|| {
                BrowseError::integrity("delete response reported an unrequested key")
            })?;
            if !seen.insert(error.key.clone()) {
                return Err(BrowseError::integrity(
                    "delete response classified the same key more than once",
                ));
            }
            let mut failure = BrowseError::new(BrowseErrorKind::Permanent)
                .with_detail(delete_failure_text(&error.code));
            failure.request_id = request_id.clone();
            failure.error_code = ec.clone();
            result.failed.push(DeleteFailure {
                key: original.clone(),
                error: failure,
            });
        }
        for (name, key) in requested {
            if !seen.contains(&name) {
                result.unconfirmed.push(key);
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
        let mut builder = self
            .client
            .restore_object(&self.bucket, key.as_str())
            .days(days);
        match priority {
            // OSS Archive has no tier and the cold-class default is Standard;
            // omitting the tier preserves both behaviors.
            RestorePriority::Standard => {}
            RestorePriority::High => builder = builder.tier(RestoreTier::Expedited),
            RestorePriority::Bulk => builder = builder.tier(RestoreTier::Bulk),
        }
        let response = builder
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;
        match response.outcome {
            oss_native_sdk::RestoreOutcome::Started => Ok(RestoreOutcome::Initiated),
            oss_native_sdk::RestoreOutcome::InProgress => Ok(RestoreOutcome::SkippedOngoing),
            oss_native_sdk::RestoreOutcome::AlreadyRestored => {
                // The restore response does not carry the expiry; read the
                // current HEAD state instead of inventing one.
                let details = self.head_details(key).await?;
                match details.restore {
                    Some(RestoreState::Ready { expiry }) => {
                        Ok(RestoreOutcome::AlreadyRestored { expiry })
                    }
                    Some(RestoreState::Pending) => Ok(RestoreOutcome::SkippedOngoing),
                    Some(RestoreState::Unrestored) | None => Err(BrowseError::integrity(
                        "OSS reported an already-restored object but HEAD shows no temporary copy",
                    )),
                }
            }
        }
    }

    async fn list_fragments(
        &self,
        prefix: &str,
        key_cursor: Option<&str>,
        upload_cursor: Option<&str>,
    ) -> Result<FragmentPage, BrowseError> {
        validate_prefix(prefix)?;
        let mut builder = self
            .client
            .list_multipart_uploads(&self.bucket)
            .prefix(prefix.to_owned())
            .max_uploads(1000);
        if let Some(cursor) = key_cursor {
            builder = builder.key_marker(cursor.to_owned());
        }
        if let Some(cursor) = upload_cursor {
            builder = builder.upload_id_marker(cursor.to_owned());
        }
        let response = builder
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;
        if !response.common_prefixes.is_empty() {
            return Err(BrowseError::integrity(
                "ListMultipartUploads returned common prefixes for a non-delimited request",
            ));
        }
        let mut fragments = Vec::with_capacity(response.uploads.len());
        for upload in &response.uploads {
            fragments.push(self.map_fragment(upload)?);
        }
        let (next_key, next_upload) = if response.is_truncated {
            let key = response.next_key_marker.filter(|marker| !marker.is_empty());
            let upload = response
                .next_upload_id_marker
                .filter(|marker| !marker.is_empty());
            if key.is_none() && upload.is_none() {
                return Err(BrowseError::integrity(
                    "ListMultipartUploads was truncated but returned no next cursor",
                ));
            }
            if key_cursor == key.as_deref() && upload_cursor == upload.as_deref() {
                return Err(BrowseError::integrity(
                    "ListMultipartUploads cursor did not advance",
                ));
            }
            (key, upload)
        } else {
            (None, None)
        };
        Ok(FragmentPage {
            fragments,
            next_key,
            next_upload,
        })
    }

    async fn abort_fragment(&self, key: &ObjectKey, upload_id: &str) -> Result<(), BrowseError> {
        self.client
            .abort_multipart_upload(&self.bucket, key.as_str(), upload_id)
            .send()
            .await
            .map_err(|error| map_browse_error(&self.region, error))?;
        Ok(())
    }
}

#[async_trait]
impl Storage for OssBrowseStorage {
    fn target(&self) -> &Target {
        &self.target
    }

    async fn prepare_create(
        &self,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        self.upload.prepare_create(request).await
    }

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        self.upload.initiate_multipart(request).await
    }

    async fn upload_part(
        &self,
        request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        self.upload.upload_part(request).await
    }

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        self.upload.list_parts(request).await
    }

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        self.upload.complete_multipart(request).await
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        self.upload.abort_multipart(request).await
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        self.upload.head_object(request).await
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        self.upload.copy_transition(request).await
    }

    async fn check_manual_copy(
        &self,
        request: ManualCopyCheckRequest<'_>,
    ) -> Result<ManualCopyCheck, StorageError> {
        self.upload.check_manual_copy(request).await
    }

    async fn copy_manual(
        &self,
        request: ManualCopyRequest<'_>,
    ) -> Result<ManualCopyResult, StorageError> {
        self.upload.copy_manual(request).await
    }
}

fn list_restore_state(info: &RestoreInfo) -> Option<RestoreState> {
    match info.state {
        oss_native_sdk::RestoreState::InProgress => Some(RestoreState::Pending),
        oss_native_sdk::RestoreState::Restored => info
            .expiry
            .as_ref()
            .filter(|expiry| !expiry.is_empty())
            .map(|expiry| RestoreState::Ready {
                expiry: expiry.clone(),
            }),
        // An unrecognized wire value is not promoted to a state. The UI can
        // request a detailed HEAD instead of acting on a guessed state.
        oss_native_sdk::RestoreState::Unknown => None,
    }
}

fn head_restore_state(class: StorageClass, info: Option<&RestoreInfo>) -> Option<RestoreState> {
    let archive = matches!(
        class,
        StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive
    );
    match info {
        Some(info) => match info.state {
            oss_native_sdk::RestoreState::InProgress => Some(RestoreState::Pending),
            oss_native_sdk::RestoreState::Restored => info
                .expiry
                .as_ref()
                .filter(|expiry| !expiry.is_empty())
                .map(|expiry| RestoreState::Ready {
                    expiry: expiry.clone(),
                })
                .or(Some(RestoreState::Unrestored)),
            oss_native_sdk::RestoreState::Unknown => archive.then_some(RestoreState::Unrestored),
        },
        None if archive => Some(RestoreState::Unrestored),
        None => None,
    }
}

struct ParsedContentRange {
    start: u64,
    total: Option<u64>,
}

fn parse_content_range(value: &str) -> Result<ParsedContentRange, BrowseError> {
    let rest = value.strip_prefix("bytes ").ok_or_else(|| {
        BrowseError::range_invalid("GetObject returned a malformed Content-Range")
    })?;
    let (span, total) = rest.split_once('/').ok_or_else(|| {
        BrowseError::range_invalid("GetObject returned a malformed Content-Range")
    })?;
    let (start, _end) = span.split_once('-').ok_or_else(|| {
        BrowseError::range_invalid("GetObject returned a malformed Content-Range")
    })?;
    let start = start.parse::<u64>().map_err(|_| {
        BrowseError::range_invalid("GetObject returned a malformed Content-Range start")
    })?;
    let total = if total == "*" {
        None
    } else {
        Some(total.parse::<u64>().map_err(|_| {
            BrowseError::range_invalid("GetObject returned a malformed Content-Range total")
        })?)
    };
    Ok(ParsedContentRange { start, total })
}

fn delete_failure_text(code: &str) -> String {
    // DeleteObjectError.message may be provider-controlled. Only a short,
    // known-looking code is rendered; the rest stays unclassified.
    const KNOWN: &[&str] = &[
        "AccessDenied",
        "FileImmutable",
        "InvalidArgument",
        "NoSuchKey",
        "PreconditionFailed",
    ];
    if let Some(code) = KNOWN.iter().find(|known| **known == code) {
        format!("OSS rejected this key (code={code})")
    } else {
        "OSS rejected this key (unclassified error code)".to_owned()
    }
}

fn validate_prefix(prefix: &str) -> Result<(), BrowseError> {
    if prefix.len() > 1023 {
        return Err(BrowseError::permanent("prefix must be at most 1023 bytes"));
    }
    if prefix.starts_with('/') {
        return Err(BrowseError::permanent("prefix must be relative"));
    }
    if prefix.bytes().any(|byte| byte < 0x20) {
        return Err(BrowseError::permanent(
            "prefix must not contain ASCII control characters",
        ));
    }
    Ok(())
}

fn folder_marker_key(prefix: &str) -> Result<String, BrowseError> {
    let base = prefix.trim_end_matches('/');
    if base.is_empty() {
        return Err(BrowseError::permanent("folder prefix must not be empty"));
    }
    ObjectKey::new(base)
        .map_err(|message| BrowseError::permanent(format!("invalid folder prefix: {message}")))?;
    Ok(format!("{base}/"))
}

fn normalize_region(raw: &str) -> String {
    let mut value = raw.trim().to_ascii_lowercase();
    if let Some(rest) = value.strip_suffix(".aliyuncs.com") {
        value = rest.to_owned();
    }
    if let Some(rest) = value.strip_prefix("oss-") {
        value = rest.to_owned();
    }
    if let Some(rest) = value.strip_suffix("-internal") {
        value = rest.to_owned();
    }
    value
}

fn is_valid_region(region: &str) -> bool {
    !region.is_empty()
        && region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use oss_native_sdk::RestoreState as SdkRestoreState;

    #[test]
    fn regions_are_normalized_for_targets() {
        assert_eq!(normalize_region("oss-cn-hangzhou"), "cn-hangzhou");
        assert_eq!(
            normalize_region("oss-cn-hangzhou-internal.aliyuncs.com"),
            "cn-hangzhou"
        );
        assert_eq!(normalize_region("cn-hangzhou"), "cn-hangzhou");
        assert!(!is_valid_region("CN-Hangzhou"));
        assert!(!is_valid_region(""));
    }

    #[test]
    fn restore_info_maps_to_ui_state_without_inventing_expiry() {
        let pending = RestoreInfo {
            state: SdkRestoreState::InProgress,
            expiry: None,
            raw: "ongoing-request=\"true\"".into(),
        };
        assert_eq!(list_restore_state(&pending), Some(RestoreState::Pending));
        assert_eq!(
            head_restore_state(StorageClass::Archive, Some(&pending)),
            Some(RestoreState::Pending)
        );

        let ready = RestoreInfo {
            state: SdkRestoreState::Restored,
            expiry: Some("Fri, 21 Dec 2012 00:00:00 GMT".into()),
            raw: "ongoing-request=\"false\"".into(),
        };
        assert_eq!(
            list_restore_state(&ready),
            Some(RestoreState::Ready {
                expiry: "Fri, 21 Dec 2012 00:00:00 GMT".into()
            })
        );
        assert_eq!(
            head_restore_state(StorageClass::ColdArchive, Some(&ready)),
            Some(RestoreState::Ready {
                expiry: "Fri, 21 Dec 2012 00:00:00 GMT".into()
            })
        );

        let restored_without_expiry = RestoreInfo {
            state: SdkRestoreState::Restored,
            expiry: None,
            raw: "ongoing-request=\"false\"".into(),
        };
        assert_eq!(list_restore_state(&restored_without_expiry), None);
        assert_eq!(
            head_restore_state(StorageClass::Archive, Some(&restored_without_expiry)),
            Some(RestoreState::Unrestored)
        );

        let unknown = RestoreInfo {
            state: SdkRestoreState::Unknown,
            expiry: None,
            raw: "nonsense".into(),
        };
        assert_eq!(list_restore_state(&unknown), None);
        assert_eq!(
            head_restore_state(StorageClass::Archive, Some(&unknown)),
            Some(RestoreState::Unrestored)
        );
        assert_eq!(
            head_restore_state(StorageClass::Standard, Some(&unknown)),
            None
        );
    }

    #[test]
    fn head_without_restore_header_is_unrestored_only_for_archive_classes() {
        assert_eq!(
            head_restore_state(StorageClass::Archive, None),
            Some(RestoreState::Unrestored)
        );
        assert_eq!(head_restore_state(StorageClass::Ia, None), None);
        assert_eq!(head_restore_state(StorageClass::Standard, None), None);
    }

    #[test]
    fn folder_markers_are_zero_byte_keys_ending_in_slash() {
        assert_eq!(folder_marker_key("photos/2025").unwrap(), "photos/2025/");
        assert_eq!(folder_marker_key("photos/2025/").unwrap(), "photos/2025/");
        assert!(folder_marker_key("").is_err());
        assert!(folder_marker_key("/").is_err());
        assert!(folder_marker_key("../escape").is_err());
        assert!(folder_marker_key("a//b").is_err());
    }

    #[test]
    fn content_range_total_is_parsed_and_star_is_kept_unknown() {
        let parsed = parse_content_range("bytes 5-9/10").unwrap();
        assert_eq!(parsed.start, 5);
        assert_eq!(parsed.total, Some(10));
        let parsed = parse_content_range("bytes 0-9/*").unwrap();
        assert_eq!(parsed.total, None);
        assert!(parse_content_range("bytes 9-2/10").is_ok());
        assert!(parse_content_range("items 0-1/2").is_err());
        assert!(parse_content_range("bytes nope/10").is_err());
    }

    #[test]
    fn delete_failures_do_not_echo_unknown_provider_text() {
        assert!(delete_failure_text("NoSuchKey").contains("NoSuchKey"));
        assert!(!delete_failure_text("secret-looking-code").contains("secret-looking-code"));
    }

    #[test]
    fn capabilities_advertise_all_storage_and_restore_classes() {
        let capabilities = OssBrowseCapabilities::conservative();
        for class in OSS_SUPPORTED_STORAGE_CLASSES {
            assert!(capabilities.supports_storage_class(class));
        }
        assert!(capabilities.can_restore_class(StorageClass::Archive));
        assert!(!capabilities.can_restore_class(StorageClass::Standard));
        assert_eq!(
            capabilities.max_transition_bytes,
            Some(COPY_TRANSITION_MAX_BYTES)
        );
    }
}
