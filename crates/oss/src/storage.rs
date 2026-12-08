// SPDX-License-Identifier: Apache-2.0
//! The `objport_core::Storage` implementation over `oss-native-sdk`.

use async_trait::async_trait;
use objport_core::{
    AbortRequest, ChecksumSupport, CompleteRequest, CompletedMultipart, CreateEligibility,
    ExistingObject, HeadObject, HeadRequest, InitiateRequest, InitiateResult, ListPartsPage,
    ListPartsRequest, ManualCopyCheck, ManualCopyCheckRequest, ManualCopyRequest, ManualCopyResult,
    ObjectKey, PartInfo, PortableMetadata, PrepareRequest, PreparedCreate, Storage,
    StorageCapabilities, StorageClass, StorageError, Target, TransitionCapability,
    TransitionRequest, TransitionResult, UploadPartRequest, UploadedPart,
};
use oss_native_sdk::{
    Client, CompletedPart, CopyObjectMetadata, Credentials, ETag, Error as SdkError,
    HeadObjectResponse, ObjectAcl, ServerSideEncryption, VersioningStatus,
};

use crate::config::{
    OssConfig, OssConfigError, UploadPartTimeoutPolicy, COPY_TRANSITION_MAX_BYTES, PROVIDER,
};
use crate::error::{
    map_error, map_head_error, map_initiate_error, map_manual_acl_error, upload_part_http_timeout,
};
use crate::mapping::{
    attempt_token_from_head_metadata, copy_encryption, copy_encryption_preserved, crc64_checksum,
    manual_copy_encryption_preserved, object_identity, portable_metadata_headers,
    sha256_from_head_metadata, storage_class_from_oss, storage_class_to_oss,
};

/// Alibaba Cloud OSS storage adapter bound to one bucket and region.
pub struct OssStorage {
    target: Target,
    bucket: String,
    client: Client,
    /// Dedicated client for `UploadPart`. Its per-read timeout is raised above
    /// every exact per-part deadline so the SDK default cannot preempt the
    /// adapter's elapsed deadline. Every other request keeps `client`.
    upload_part_client: Client,
    /// Exact size-based `UploadPart` deadline policy.
    upload_part_timeouts: UploadPartTimeoutPolicy,
    /// Separate non-accelerated client for bucket-level versioning state.
    control_client: Client,
}

impl std::fmt::Debug for OssStorage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the SDK client internals or credentials.
        formatter
            .debug_struct("OssStorage")
            .field("target", &self.target)
            .field("bucket", &self.bucket)
            .field(
                "transitions",
                &"guarded by immediate source HEAD ETag; confirmation required",
            )
            .finish_non_exhaustive()
    }
}

impl OssStorage {
    /// Build the adapter and SDK clients with the production upload-part
    /// deadline policy. Client construction performs no I/O; invalid endpoint,
    /// region or credential configuration fails here.
    pub fn new(config: OssConfig, credentials: Credentials) -> Result<Self, OssConfigError> {
        Self::with_upload_part_timeout_policy(
            config,
            credentials,
            UploadPartTimeoutPolicy::default(),
        )
    }

    /// Build the adapter with an explicit upload-part deadline policy. Tests
    /// use a smaller policy to exercise the same exact elapsed deadline without
    /// waiting for production-sized transfers.
    pub fn with_upload_part_timeout_policy(
        config: OssConfig,
        credentials: Credentials,
        upload_part_timeouts: UploadPartTimeoutPolicy,
    ) -> Result<Self, OssConfigError> {
        config.validate()?;
        let target =
            Target::new(PROVIDER, config.bucket(), config.region()).map_err(OssConfigError::new)?;
        let client = Client::builder()
            .endpoint(config.endpoint_host())
            .region(config.region())
            .credentials(credentials.clone())
            .build()
            .map_err(|error| {
                OssConfigError::new(format!("could not build the OSS client: {error}"))
            })?;
        let upload_part_client = Client::builder()
            .endpoint(config.endpoint_host())
            .region(config.region())
            .credentials(credentials.clone())
            // The exact per-part deadline is enforced by the adapter around
            // each request. Raising the SDK's per-read timeout to the largest
            // derivable part deadline keeps its 60-second default from firing
            // first on a slow but authorized transfer.
            .read_timeout(upload_part_timeouts.client_read_timeout())
            .build()
            .map_err(|error| {
                OssConfigError::new(format!(
                    "could not build the OSS upload-part client: {error}"
                ))
            })?;
        let control_client = Client::builder()
            .endpoint(config.control_endpoint_host())
            .region(config.region())
            .credentials(credentials)
            .build()
            .map_err(|error| {
                OssConfigError::new(format!("could not build the OSS control client: {error}"))
            })?;

        Ok(Self {
            target,
            bucket: config.bucket().to_owned(),
            client,
            upload_part_client,
            upload_part_timeouts,
            control_client,
        })
    }

    /// Exact elapsed deadline used for a part of `size` bytes.
    pub fn upload_part_deadline(&self, size: u64) -> std::time::Duration {
        self.upload_part_timeouts.deadline_for(size)
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    fn capabilities(&self) -> StorageCapabilities {
        StorageCapabilities {
            // Static adapter capability. The bucket-specific versioning guard
            // is reported separately through `CreateEligibility`.
            create_only: true,
            checksums: ChecksumSupport {
                sha256_metadata: true,
                crc64_xz: true,
            },
            // Official InitiateMultipartUpload accepts `x-oss-storage-class`
            // for these classes. Region/account policy may still reject a
            // direct class; that is surfaced, never silently downgraded.
            direct_classes: vec![
                StorageClass::Standard,
                StorageClass::Ia,
                StorageClass::Archive,
                StorageClass::ColdArchive,
                StorageClass::DeepColdArchive,
            ],
            transition: Some(TransitionCapability {
                same_key: true,
                classes: vec![
                    StorageClass::Ia,
                    StorageClass::Archive,
                    StorageClass::ColdArchive,
                    StorageClass::DeepColdArchive,
                ],
                max_bytes: Some(COPY_TRANSITION_MAX_BYTES),
            }),
        }
    }

    async fn versioning_status(&self) -> Result<VersioningStatus, StorageError> {
        self.control_client
            .get_bucket_versioning(&self.bucket)
            .await
            .map(|response| response.status)
            .map_err(|error| map_error(None, None, error))
    }

    /// Positive create-only guard. Only the documented
    /// `VersioningConfiguration` shape with no `Status` is accepted.
    async fn require_never_versioned(&self) -> Result<(), StorageError> {
        match self.versioning_status().await? {
            VersioningStatus::NeverEnabled => Ok(()),
            status => Err(StorageError::Unsupported {
                message: format!(
                    "create-only completion requires bucket versioning to be NeverEnabled; OSS reported {}",
                    versioning_label(status)
                ),
            }),
        }
    }

    fn map_head(
        &self,
        key: &ObjectKey,
        response: &HeadObjectResponse,
    ) -> Result<HeadObject, StorageError> {
        let size = response
            .content_length
            .ok_or_else(|| StorageError::Integrity {
                message: "HEAD response did not include Content-Length".into(),
            })?;
        let class = response
            .storage_class
            .ok_or_else(|| StorageError::Integrity {
                message: "HEAD response did not include a storage class".into(),
            })
            .and_then(|class| {
                storage_class_from_oss(class).map_err(|message| StorageError::Integrity {
                    message: format!("HEAD {message}"),
                })
            })?;
        let etag = response
            .etag
            .as_ref()
            .ok_or_else(|| StorageError::Integrity {
                message: "HEAD response did not include an ETag identity".into(),
            })?;
        let sha256 = sha256_from_head_metadata(&response.metadata).map_err(|message| {
            StorageError::Integrity {
                message: format!("HEAD {message}"),
            }
        })?;
        let attempt_token =
            attempt_token_from_head_metadata(&response.metadata).map_err(|message| {
                StorageError::Integrity {
                    message: format!("HEAD {message}"),
                }
            })?;
        let crc64_xz = response.crc64.map(crc64_checksum);

        // An app-owned Standard upload is identified by portable metadata and is
        // only "Verified" when the engine can compare a usable CRC64/XZ against
        // the planned whole-object checksum. Rejecting an owned Standard HEAD
        // that lacks CRC64 keeps that verification fail-closed. The documented
        // CopyObject post-archive omission is preserved because copied archive
        // objects are not app-owned Standard uploads. Non-owned present results
        // also remain usable for foreign-object conflict detection.
        let app_owned_standard =
            class == StorageClass::Standard && sha256.is_some() && attempt_token.is_some();
        if app_owned_standard && crc64_xz.is_none() {
            return Err(StorageError::Integrity {
                message: "HEAD for an app-owned Standard object did not include a usable CRC64"
                    .into(),
            });
        }

        Ok(HeadObject {
            key: key.clone(),
            size,
            class,
            identity: object_identity(Some(etag), response.version_id.clone()),
            sha256,
            crc64_xz,
            attempt_token,
            last_modified: response.last_modified.clone(),
        })
    }

    /// Read the exact current object ACL. A denial, an unrecognized grant or
    /// an unparseable response is a definitive refusal before any mutation;
    /// this method never substitutes the bucket-default ACL.
    async fn read_exact_object_acl(&self, key: &ObjectKey) -> Result<ObjectAcl, StorageError> {
        let response = self
            .client
            .get_object_acl(&self.bucket, key.as_str())
            .send()
            .await
            .map_err(map_manual_acl_error)?;
        match response.acl {
            ObjectAcl::Unknown => Err(StorageError::Unsupported {
                message: "the object ACL is not one of the documented values; refusing to guess and no copy was sent".into(),
            }),
            acl => Ok(acl),
        }
    }

    /// Validate the source properties that must be reproducible before a
    /// manual same-key copy. `metadata` is the opt-in HEAD-only copy metadata;
    /// `None` means at least one observed header cannot be replayed exactly.
    /// The checks are read-only and complete before the copy request is built.
    fn manual_copy_source_refusal(
        source: &HeadObjectResponse,
        metadata: Option<&CopyObjectMetadata>,
    ) -> Option<String> {
        if source.version_id.is_some() {
            return Some(
                "source has a version id; a version-addressed manual copy is not supported".into(),
            );
        }
        match source.object_type.as_deref() {
            Some("Normal") | Some("Multipart") => {}
            _ => {
                return Some(
                    "source object type is not a normal or multipart object; no copy was sent"
                        .into(),
                )
            }
        }
        if let Err(message) = copy_encryption(source) {
            return Some(format!("cannot preserve source encryption: {message}"));
        }
        if metadata.is_none() {
            return Some(
                "source metadata contains headers that cannot be preserved exactly; no copy was sent"
                    .into(),
            );
        }
        None
    }

    /// Storage classes the manual class-change planner accepts as a source.
    /// This intentionally mirrors the planner's archive-class exclusion and
    /// nothing broader: a manual copy may start from Standard or IA only.
    fn manual_copy_source_class_eligible(class: StorageClass) -> bool {
        !matches!(
            class,
            StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive
        )
    }

    /// Verify the post-copy HEAD evidence that is observable. ACL equality is
    /// not exposed by HEAD; the pre-copy GET ACL is what is reapplied, and the
    /// human acceptance step must inspect the resulting ACL.
    fn verify_manual_destination(
        source: &HeadObjectResponse,
        source_metadata: &CopyObjectMetadata,
        expected_size: u64,
        expected_class: StorageClass,
        receipt_identity: &objport_core::ObjectIdentity,
        post: &HeadObjectResponse,
        post_metadata: Option<&CopyObjectMetadata>,
    ) -> Result<objport_core::ObjectIdentity, StorageError> {
        if post_metadata != Some(source_metadata) {
            return Err(StorageError::Integrity {
                message: "post-copy HEAD metadata did not match the exact source metadata; the copy is not reported as success and is not retried".into(),
            });
        }
        // Manual preserved copies compare protection exactly. The automatic
        // transition's bucket-default tolerance does not apply here.
        if !manual_copy_encryption_preserved(source, post) {
            return Err(StorageError::Integrity {
                message: "post-copy HEAD did not report the exact source encryption (plaintext/AES256/KMS key id must match and data encryption is never replayed); the copy is not reported as success and is not retried".into(),
            });
        }
        let class = post
            .storage_class
            .ok_or_else(|| StorageError::Integrity {
                message: "post-copy HEAD omitted the destination storage class".into(),
            })
            .and_then(|class| {
                storage_class_from_oss(class).map_err(|message| StorageError::Integrity {
                    message: format!("post-copy HEAD {message}"),
                })
            })?;
        if class != expected_class {
            return Err(StorageError::Integrity {
                message: "post-copy HEAD reported the wrong storage class; the copy is not reported as success".into(),
            });
        }
        if post.content_length != Some(expected_size) {
            return Err(StorageError::Integrity {
                message: "post-copy HEAD reported a different object size; the copy is not reported as success".into(),
            });
        }
        match post.object_type.as_deref() {
            Some("Normal") | Some("Multipart") => {}
            _ => {
                return Err(StorageError::Integrity {
                    message: "post-copy HEAD reported an unexpected object type; the copy is not reported as success".into(),
                })
            }
        }
        let identity = object_identity(post.etag.as_ref(), post.version_id.clone());
        if !identity.usable() || identity != *receipt_identity {
            return Err(StorageError::Integrity {
                message: "post-copy HEAD identity did not match the CopyObject receipt; the copy is not reported as success and is not retried".into(),
            });
        }
        Ok(identity)
    }

    fn complete_parts(parts: &[PartInfo]) -> Result<Vec<CompletedPart>, StorageError> {
        if parts.is_empty() {
            return Err(StorageError::Conflict {
                message: "completion requires at least one durable part".into(),
            });
        }
        let mut completed = Vec::with_capacity(parts.len());
        let mut previous = 0_u32;
        for part in parts {
            if part.number == 0 || part.number > 10_000 || part.number <= previous {
                return Err(StorageError::Conflict {
                    message: format!(
                        "completion part numbers must be strictly ascending within 1..=10000; got {} after {previous}",
                        part.number
                    ),
                });
            }
            previous = part.number;
            let opaque = part
                .opaque
                .as_deref()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| StorageError::Unsupported {
                    message: format!("completion part {} has no durable opaque ETag", part.number),
                })?;
            let etag = ETag::parse(opaque).map_err(|message| StorageError::Conflict {
                message: format!(
                    "completion part {} has an invalid ETag: {message}",
                    part.number
                ),
            })?;
            completed.push(CompletedPart::new(part.number, etag.as_str()));
        }
        Ok(completed)
    }
}

fn versioning_label(status: VersioningStatus) -> &'static str {
    match status {
        VersioningStatus::NeverEnabled => "NeverEnabled",
        VersioningStatus::Enabled => "Enabled",
        VersioningStatus::Suspended => "Suspended",
        VersioningStatus::Unknown => "Unknown (unrecognized response shape)",
    }
}

#[async_trait]
impl Storage for OssStorage {
    fn target(&self) -> &Target {
        &self.target
    }

    async fn prepare_create(
        &self,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        // HEAD first so `existing` is only `Missing` when the provider gave its
        // documented missing-object answer. A HEAD 404 is that explicit answer
        // even when OSS cannot attach an error body; a different 404 code is not.
        let existing = match self.head_object(HeadRequest { key: request.key }).await {
            Ok(head) => ExistingObject::Present(head),
            Err(StorageError::MissingObject { .. }) => ExistingObject::Missing,
            Err(error) => return Err(error),
        };

        let capabilities = self.capabilities();
        let eligibility = match &existing {
            // A present object is not a create. The engine either recognizes an
            // owned signature or refuses the foreign object; no upload is
            // initiated, so versioning cannot weaken create-only protection.
            ExistingObject::Present(_) => CreateEligibility::Eligible,
            ExistingObject::Missing => match self.versioning_status().await? {
                VersioningStatus::NeverEnabled => CreateEligibility::Eligible,
                status => CreateEligibility::Ineligible {
                    reason: format!(
                        "bucket versioning is {}; x-oss-forbid-overwrite is only honored when versioning was never enabled",
                        versioning_label(status)
                    ),
                },
            },
        };

        Ok(PreparedCreate {
            existing,
            capabilities,
            eligibility,
        })
    }

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        // Direct class selection is a capability answer from `prepare_create`;
        // the engine refuses a class the adapter does not advertise. A region
        // or account policy rejection is returned as-is, with no fallback.
        let metadata = portable_metadata_headers(request.metadata).map_err(|message| {
            StorageError::Integrity {
                message: format!("initiate metadata: {message}"),
            }
        })?;
        let response = self
            .client
            .initiate_multipart_upload(&self.bucket, request.key.as_str())
            .storage_class(storage_class_to_oss(request.class))
            .metadata(metadata)
            .send()
            .await
            .map_err(|error| map_initiate_error(request.key, error))?;
        if response.upload_id.is_empty() {
            return Err(StorageError::Integrity {
                message: "InitiateMultipartUpload returned an empty upload id".into(),
            });
        }
        Ok(InitiateResult {
            upload_id: response.upload_id,
        })
    }

    async fn upload_part(
        &self,
        request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        let size = request.data.len() as u64;
        let deadline = self.upload_part_timeouts.deadline_for(size);
        let send = self
            .upload_part_client
            .upload_part(
                &self.bucket,
                request.key.as_str(),
                request.upload_id,
                request.number,
                request.data.to_vec(),
            )
            .send();
        // The SDK exposes only a per-client timeout, not a per-request one.
        // Enforce the exact size-based elapsed deadline around this request.
        let response = match tokio::time::timeout(deadline, send).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                if let Some(timeout_error) =
                    upload_part_http_timeout(request.number, size, deadline, &error)
                {
                    return Err(timeout_error);
                }
                return Err(map_error(Some(request.key), Some(request.upload_id), error));
            }
            // Locally expired. Dropping the SDK future may leave a partially
            // or fully written part on the server; no HTTP status was
            // observed, so the outcome is conservative and ambiguous.
            Err(_) => {
                return Err(StorageError::UploadPartTimeout {
                    number: request.number,
                    size,
                    deadline,
                    http_status: None,
                    may_have_applied: true,
                })
            }
        };
        if response.part_number != request.number {
            return Err(StorageError::Integrity {
                message: format!(
                    "UploadPart acknowledged part {} for requested part {}",
                    response.part_number, request.number
                ),
            });
        }
        let crc64 = response.crc64.ok_or_else(|| StorageError::Integrity {
            message: format!("UploadPart {} returned no CRC64", request.number),
        })?;
        let etag = response.etag.ok_or_else(|| StorageError::Integrity {
            message: format!("UploadPart {} returned no ETag", request.number),
        })?;

        Ok(UploadedPart {
            number: request.number,
            size,
            checksum: Some(crc64_checksum(crc64)),
            opaque: Some(etag.as_str().to_owned()),
        })
    }

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        let mut builder = self
            .client
            .list_parts(&self.bucket, request.key.as_str(), request.upload_id)
            .max_parts(1000);
        if let Some(marker) = request.marker {
            if marker > 0 {
                builder = builder.part_number_marker(marker);
            }
        }
        let response = builder
            .send()
            .await
            .map_err(|error| map_error(Some(request.key), Some(request.upload_id), error))?;

        let marker = request.marker.unwrap_or(0);
        let page_is_empty = response.parts.is_empty();
        let next_marker = if response.is_truncated {
            match response.next_part_number_marker {
                Some(next) if next > marker => Some(next),
                Some(_) => {
                    return Err(StorageError::Integrity {
                        message: "truncated ListParts page did not advance its marker".into(),
                    })
                }
                None => {
                    return Err(StorageError::Integrity {
                        message: "truncated ListParts page had no next marker".into(),
                    })
                }
            }
        } else {
            None
        };
        if next_marker.is_some() && page_is_empty {
            return Err(StorageError::Integrity {
                message: "truncated ListParts page was empty".into(),
            });
        }

        let parts = response
            .parts
            .into_iter()
            .map(|part| PartInfo {
                number: part.part_number,
                size: part.size,
                checksum: part.crc64.map(crc64_checksum),
                opaque: Some(part.etag.as_str().to_owned()),
            })
            .collect();

        Ok(ListPartsPage { parts, next_marker })
    }

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        if !request.create_only {
            return Err(StorageError::Unsupported {
                message: "OSS completion is restricted to create-only requests".into(),
            });
        }
        let parts = Self::complete_parts(request.parts)?;
        // The SDK's `x-oss-forbid-overwrite` header is only honored on a bucket
        // that never enabled versioning. Verify the state positively immediately
        // before this create, then keep the SDK's safe default header explicit.
        self.require_never_versioned().await?;
        let response = self
            .client
            .complete_multipart_upload(&self.bucket, request.key.as_str(), request.upload_id, parts)
            .forbid_overwrite()
            .send()
            .await
            .map_err(|error| map_error(Some(request.key), Some(request.upload_id), error))?;

        // A success receipt without a usable ETag is ambiguous: OSS may answer
        // with a success status plus an error document, or an incomplete result.
        // Never turn that into success; the engine must reconcile with HEAD.
        let etag = response
            .etag
            .as_ref()
            .filter(|value| value.is_wire_safe())
            .ok_or_else(|| StorageError::Transient {
                message: "CompleteMultipartUpload success had no usable ETag; reconcile with HEAD"
                    .into(),
            })?;
        let bucket_matches = response.bucket == self.bucket;
        let key_matches = response.key == request.key.as_str();
        if !bucket_matches || !key_matches {
            return Err(StorageError::Transient {
                message: "CompleteMultipartUpload success receipt did not match the requested target; reconcile with HEAD"
                    .into(),
            });
        }

        Ok(CompletedMultipart {
            identity: object_identity(Some(etag), response.version_id),
        })
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        self.client
            .abort_multipart_upload(&self.bucket, request.key.as_str(), request.upload_id)
            .send()
            .await
            .map_err(|error| map_error(Some(request.key), Some(request.upload_id), error))?;
        Ok(())
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        let response = self
            .client
            .head_object(&self.bucket, request.key.as_str())
            .send()
            .await
            .map_err(|error| map_head_error(request.key, error))?;
        self.map_head(request.key, &response)
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        if request.class == StorageClass::Standard {
            return Err(StorageError::Unsupported {
                message: "copy transitions must target a non-Standard class".into(),
            });
        }
        if request.expected.version_id.is_some() {
            return Err(StorageError::Unsupported {
                message:
                    "CopyObject in oss-native-sdk v0.1.0 cannot condition on a source version id"
                        .into(),
            });
        }
        let expected_etag = request
            .expected
            .etag
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| StorageError::Unsupported {
                message: "copy transitions require a usable source ETag".into(),
            })?;
        ETag::parse(expected_etag).map_err(|message| StorageError::Conflict {
            message: format!("expected source ETag is invalid: {message}"),
        })?;
        let metadata = portable_metadata_headers(request.metadata).map_err(|message| {
            StorageError::Integrity {
                message: format!("copy metadata: {message}"),
            }
        })?;

        // CopyObject has no destination compare-and-swap. HEAD is required to
        // discover the source encryption, verify the exact owned signature
        // before sending, and enforce the conservative size bound.
        let source = self
            .client
            .head_object(&self.bucket, request.key.as_str())
            .send()
            .await
            .map_err(|error| map_head_error(request.key, error))?;
        let current = self.map_head(request.key, &source)?;
        if current.identity != *request.expected {
            return Err(StorageError::Conflict {
                message: "source identity changed before the copy could start".into(),
            });
        }
        if current.identity.version_id.is_some() {
            return Err(StorageError::Unsupported {
                message: "source has a version id; refusing a version-addressed transition".into(),
            });
        }
        // The SDK source `If-Match` must come from this immediately preceding
        // HEAD, never from a stale persisted identity. The equality check above
        // also proves the engine's verified snapshot still holds.
        let current_etag = current
            .identity
            .etag
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| StorageError::Unsupported {
                message: "source HEAD did not return a usable ETag".into(),
            })?;
        let current_etag = ETag::parse(current_etag).map_err(|message| StorageError::Conflict {
            message: format!("source HEAD ETag is invalid: {message}"),
        })?;
        if current.class == request.class {
            return Err(StorageError::Conflict {
                message: "source is already in the requested target class".into(),
            });
        }
        if current.size > COPY_TRANSITION_MAX_BYTES {
            return Err(StorageError::Unsupported {
                message: format!(
                    "source size {} exceeds the conservative same-key copy bound {COPY_TRANSITION_MAX_BYTES}",
                    current.size
                ),
            });
        }
        if current.sha256.as_ref() != Some(&request.metadata.sha256)
            || current.attempt_token.as_deref() != Some(request.metadata.attempt_token.as_str())
        {
            return Err(StorageError::Conflict {
                message: "source portable metadata does not match this application's attempt"
                    .into(),
            });
        }
        match source.object_type.as_deref() {
            Some("Normal") | Some("Multipart") => {}
            _ => {
                return Err(StorageError::Unsupported {
                    message: "source object type is not a normal or multipart object".into(),
                })
            }
        }
        let encryption = copy_encryption(&source).map_err(|message| StorageError::Unsupported {
            message: format!("cannot preserve source encryption: {message}"),
        })?;

        let mut copy = self
            .client
            .copy_object(
                &self.bucket,
                request.key.as_str(),
                &self.bucket,
                request.key.as_str(),
            )
            .source_etag_match(current_etag)
            .replace_metadata(metadata)
            .storage_class(storage_class_to_oss(request.class));
        // Deliberately no `x-oss-forbid-overwrite` here: this is a same-key
        // transition, and that header would reject the copy itself. The fresh
        // source ETag condition is the guard. A same-key copy resets the ACL to
        // the bucket default; the engine only reaches this path for an
        // app-owned object that never set a custom ACL, so that reset preserves
        // the known inherited ACL. No Bucket ACL operation is used.
        if let Some(encryption) = encryption.as_ref() {
            copy = copy.server_side_encryption(encryption.clone());
        }

        let response = copy.send().await.map_err(|error| {
            // OSS may reject a same-key copy whose source redundancy/class
            // combination is unsupported (for example ZRS -> DeepColdArchive).
            // A 4xx with a storage-class/redundancy code is a definitive
            // rejection before the mutation; surface it instead of turning it
            // into an ambiguous retry. No fallback is attempted.
            if let SdkError::Service(service) = &error {
                let unsupported_class = !service.may_have_applied
                    && (400..500).contains(&service.http_status)
                    && service.code.as_deref().is_some_and(|code| {
                        let code = code.to_ascii_lowercase();
                        code.contains("storageclass")
                            || code.contains("redundancy")
                            || code.contains("notsupported")
                    });
                if unsupported_class {
                    return StorageError::Unsupported {
                        message: "OSS refused the same-key copy for this storage class or redundancy; no fallback was attempted"
                            .into(),
                    };
                }
            }
            map_error(Some(request.key), None, error)
        })?;
        let etag = response.etag.ok_or_else(|| StorageError::Integrity {
            message: "CopyObject response did not include an ETag".into(),
        })?;
        let identity = object_identity(Some(&etag), response.version_id.clone());

        // A KMS copy may report only the algorithm. That is a valid success
        // receipt, but it is not sufficient evidence that the exact key id was
        // preserved. In that one case, perform the single authorized defensive
        // read-only HEAD against the destination and verify identity, class,
        // size and exact protection before reporting success. A mismatch is
        // rejected after the applied mutation; the engine keeps the durable
        // uncertainty and never replays the copy.
        let encryption_verified = match (&encryption, response.server_side_encryption.as_ref()) {
            (
                Some(ServerSideEncryption::Kms {
                    key_id: Some(source_key_id),
                }),
                Some(ServerSideEncryption::Kms { key_id: None }),
            ) => {
                self.verify_copied_kms_object(
                    request.key,
                    &identity,
                    source_key_id,
                    request.class,
                    current.size,
                    request.metadata,
                )
                .await?;
                true
            }
            (source, copied) => copy_encryption_preserved(source.as_ref(), copied),
        };
        if !encryption_verified {
            return Err(StorageError::Integrity {
                message: "CopyObject did not report the preserved source encryption".into(),
            });
        }

        Ok(TransitionResult { identity })
    }

    async fn check_manual_copy(
        &self,
        request: ManualCopyCheckRequest<'_>,
    ) -> Result<ManualCopyCheck, StorageError> {
        if request.class == StorageClass::Standard {
            return Ok(ManualCopyCheck::Ineligible {
                reason: "manual copies must target a non-Standard storage class".into(),
            });
        }
        // Source metadata, encryption and type are read from one opt-in HEAD.
        // The exact ACL read is independent; either refusal keeps the object
        // unchanged.
        let (source, metadata) = self
            .client
            .head_object(&self.bucket, request.key.as_str())
            .send_with_copy_metadata()
            .await
            .map_err(|error| map_head_error(request.key, error))?;
        if let Some(reason) = Self::manual_copy_source_refusal(&source, metadata.as_ref()) {
            return Ok(ManualCopyCheck::Ineligible { reason });
        }
        match self.read_exact_object_acl(request.key).await {
            Ok(_) => Ok(ManualCopyCheck::Eligible),
            Err(StorageError::Unsupported { message }) => {
                Ok(ManualCopyCheck::Ineligible { reason: message })
            }
            Err(error) => Err(error),
        }
    }

    async fn copy_manual(
        &self,
        request: ManualCopyRequest<'_>,
    ) -> Result<ManualCopyResult, StorageError> {
        if request.class == StorageClass::Standard {
            return Err(StorageError::Unsupported {
                message: "manual copies must target a non-Standard storage class".into(),
            });
        }
        // The planner excludes archive-class sources. Refuse one defensively
        // before reading anything or writing, even if a caller supplies it.
        if !Self::manual_copy_source_class_eligible(request.expected_source_class) {
            return Err(StorageError::Unsupported {
                message: "the preflight source storage class is not eligible for a manual class change; no copy was sent".into(),
            });
        }
        let expected_etag = request
            .expected
            .etag
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| StorageError::Unsupported {
                message: "manual copies require a usable source ETag from the preflight".into(),
            })?;
        ETag::parse(expected_etag).map_err(|message| StorageError::Conflict {
            message: format!("expected source ETag is invalid: {message}"),
        })?;
        if request.expected.version_id.is_some() {
            return Err(StorageError::Unsupported {
                message: "manual copies cannot condition on a source version id".into(),
            });
        }

        // The never-versioned guard is the same hard refusal used by uploads
        // and automatic transitions. It is checked before any source read for
        // this copy so a versioned bucket cannot reach a mutation at all.
        self.require_never_versioned().await?;

        // Read the exact ACL before the fresh HEAD. This keeps the fresh HEAD
        // as the last source read before the copy request.
        let acl = self.read_exact_object_acl(request.key).await?;

        let (source, source_metadata) = self
            .client
            .head_object(&self.bucket, request.key.as_str())
            .send_with_copy_metadata()
            .await
            .map_err(|error| map_head_error(request.key, error))?;
        if let Some(reason) = Self::manual_copy_source_refusal(&source, source_metadata.as_ref()) {
            return Err(StorageError::Unsupported { message: reason });
        }
        let metadata = source_metadata.ok_or_else(|| StorageError::Unsupported {
            message: "source metadata contains headers that cannot be preserved exactly; no copy was sent".into(),
        })?;
        // Read only the fields needed for a manual copy. Do not apply the
        // app-upload CRC ownership guard here: this path intentionally serves
        // objects with no local upload record.
        let current_size = source
            .content_length
            .ok_or_else(|| StorageError::Integrity {
                message: "source HEAD omitted Content-Length".into(),
            })?;
        let current_class = source
            .storage_class
            .ok_or_else(|| StorageError::Integrity {
                message: "source HEAD omitted its storage class".into(),
            })
            .and_then(|class| {
                storage_class_from_oss(class).map_err(|message| StorageError::Integrity {
                    message: format!("source HEAD {message}"),
                })
            })?;
        let current_identity = object_identity(source.etag.as_ref(), source.version_id.clone());
        if current_identity != *request.expected {
            return Err(StorageError::Conflict {
                message: "source identity changed before the manual copy could start".into(),
            });
        }
        if current_identity.version_id.is_some() {
            return Err(StorageError::Unsupported {
                message: "source has a version id; refusing a version-addressed manual copy".into(),
            });
        }
        // A lifecycle rule can change the class without changing the ETag.
        // Compare the fresh class with the preflight snapshot before trusting
        // the identity, and keep the planner's archive-class exclusion here
        // too (never broaden it).
        if !Self::manual_copy_source_class_eligible(current_class) {
            return Err(StorageError::Unsupported {
                message: "the source has become an archive-class object and is not eligible for a manual class change; no copy was sent".into(),
            });
        }
        if current_class != request.expected_source_class {
            return Err(StorageError::Conflict {
                message: "source storage class changed before the manual copy could start".into(),
            });
        }
        let current_etag = current_identity
            .etag
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| StorageError::Unsupported {
                message: "source HEAD did not return a usable ETag".into(),
            })?;
        let current_etag = ETag::parse(current_etag).map_err(|message| StorageError::Conflict {
            message: format!("source HEAD ETag is invalid: {message}"),
        })?;
        if current_class == request.class {
            return Err(StorageError::Conflict {
                message: "source is already in the requested target class".into(),
            });
        }
        // Never let a caller-supplied bound relax the adapter's documented
        // conservative limit.
        let max_bytes = request.max_bytes.min(COPY_TRANSITION_MAX_BYTES);
        if current_size > max_bytes {
            return Err(StorageError::Unsupported {
                message: format!(
                    "source size {current_size} exceeds the conservative same-key copy bound {max_bytes}"
                ),
            });
        }
        let encryption = copy_encryption(&source).map_err(|message| StorageError::Unsupported {
            message: format!("cannot preserve source encryption: {message}"),
        })?;

        let mut copy = self
            .client
            .copy_object(
                &self.bucket,
                request.key.as_str(),
                &self.bucket,
                request.key.as_str(),
            )
            .source_etag_match(current_etag)
            .preserve_metadata(metadata.clone())
            .object_acl(acl)
            .storage_class(storage_class_to_oss(request.class));
        // Tags are intentionally left to OSS's documented Copy default. No
        // tagging request or tagging-directive header is sent.
        if let Some(encryption) = encryption.as_ref() {
            copy = copy.server_side_encryption(encryption.clone());
        }

        let response = copy.send().await.map_err(|error| {
            // A 412 means the fresh source condition failed: OSS did not copy.
            // It is surfaced as a conflict, never as ambiguous success.
            if let SdkError::Service(service) = &error {
                if service.http_status == 412 {
                    return StorageError::Conflict {
                        message:
                            "the source ETag precondition failed (HTTP 412); no copy was applied"
                                .into(),
                    };
                }
            }
            map_error(Some(request.key), None, error)
        })?;
        let etag = response.etag.ok_or_else(|| StorageError::Integrity {
            message: "CopyObject response did not include an ETag".into(),
        })?;
        let receipt_identity = object_identity(Some(&etag), response.version_id.clone());

        // A manual copy must prove that the observable destination still
        // matches the exact source metadata and protection. A mismatch is a
        // definitive non-success; it is never retried and never rolled back.
        let (post, post_metadata) = self
            .client
            .head_object(&self.bucket, request.key.as_str())
            .send_with_copy_metadata()
            .await
            .map_err(|error| StorageError::Integrity {
                message: format!(
                    "post-copy HEAD failed after the copy applied; reconcile manually: {}",
                    map_head_error(request.key, error)
                ),
            })?;
        let identity = Self::verify_manual_destination(
            &source,
            &metadata,
            current_size,
            request.class,
            &receipt_identity,
            &post,
            post_metadata.as_ref(),
        )?;
        Ok(ManualCopyResult { identity })
    }
}

impl OssStorage {
    /// Verify an algorithm-only KMS copy receipt with one read-only HEAD of the
    /// destination object.
    ///
    /// The caller already applied the copy. This method therefore never retries
    /// the mutation; it either proves the exact KMS key id on the expected
    /// object or returns an integrity failure that leaves reconciliation to the
    /// engine.
    async fn verify_copied_kms_object(
        &self,
        key: &ObjectKey,
        expected_identity: &objport_core::ObjectIdentity,
        expected_key_id: &str,
        expected_class: StorageClass,
        expected_size: u64,
        expected_metadata: &PortableMetadata,
    ) -> Result<(), StorageError> {
        let response = self
            .client
            .head_object(&self.bucket, key.as_str())
            .send()
            .await
            .map_err(|error| StorageError::Integrity {
                message: format!(
                    "KMS copy reported only the algorithm and the destination HEAD failed: {}",
                    map_head_error(key, error)
                ),
            })?;
        let class = response
            .storage_class
            .ok_or_else(|| StorageError::Integrity {
                message: "KMS copy verification HEAD had no storage class".into(),
            })
            .and_then(|class| {
                storage_class_from_oss(class).map_err(|message| StorageError::Integrity {
                    message: format!("KMS copy verification HEAD {message}"),
                })
            })?;
        if class != expected_class {
            return Err(StorageError::Integrity {
                message: "KMS copy verification HEAD reported the wrong storage class".into(),
            });
        }
        if response.content_length != Some(expected_size) {
            return Err(StorageError::Integrity {
                message: "KMS copy verification HEAD reported a different object size".into(),
            });
        }
        let identity = object_identity(response.etag.as_ref(), response.version_id.clone());
        if identity != *expected_identity {
            return Err(StorageError::Integrity {
                message: "KMS copy verification HEAD identity did not match the copy receipt"
                    .into(),
            });
        }
        let sha256 = sha256_from_head_metadata(&response.metadata).map_err(|message| {
            StorageError::Integrity {
                message: format!("KMS copy verification HEAD {message}"),
            }
        })?;
        let attempt_token =
            attempt_token_from_head_metadata(&response.metadata).map_err(|message| {
                StorageError::Integrity {
                    message: format!("KMS copy verification HEAD {message}"),
                }
            })?;
        if sha256.as_ref() != Some(&expected_metadata.sha256)
            || attempt_token.as_deref() != Some(expected_metadata.attempt_token.as_str())
        {
            return Err(StorageError::Integrity {
                message: "KMS copy verification HEAD did not prove the app-owned object identity"
                    .into(),
            });
        }
        if response.server_side_data_encryption.is_some() {
            return Err(StorageError::Integrity {
                message: "KMS copy verification HEAD reported unexpected data encryption".into(),
            });
        }
        match response.server_side_encryption.as_ref() {
            Some(ServerSideEncryption::Kms {
                key_id: Some(key_id),
            }) if key_id == expected_key_id => Ok(()),
            Some(ServerSideEncryption::Kms { key_id: Some(_) }) => Err(StorageError::Integrity {
                message: "KMS copy verification HEAD reported a different key id".into(),
            }),
            _ => Err(StorageError::Integrity {
                message: "KMS copy verification HEAD did not confirm the exact KMS key id".into(),
            }),
        }
    }
}
