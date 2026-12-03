// SPDX-License-Identifier: Apache-2.0
//! The `objport_core::Storage` implementation over `oss-native-sdk`.

use async_trait::async_trait;
use objport_core::{
    AbortRequest, ChecksumSupport, CompleteRequest, CompletedMultipart, CreateEligibility,
    ExistingObject, HeadObject, HeadRequest, InitiateRequest, InitiateResult, ListPartsPage,
    ListPartsRequest, ObjectKey, PartInfo, PortableMetadata, PrepareRequest, PreparedCreate,
    Storage, StorageCapabilities, StorageClass, StorageError, Target, TransitionCapability,
    TransitionRequest, TransitionResult, UploadPartRequest, UploadedPart,
};
use oss_native_sdk::{
    Client, CompletedPart, Credentials, ETag, Error as SdkError, HeadObjectResponse,
    ServerSideEncryption, VersioningStatus,
};

use crate::config::{OssConfig, OssConfigError, COPY_TRANSITION_MAX_BYTES, PROVIDER};
use crate::error::{map_error, map_head_error, map_initiate_error};
use crate::mapping::{
    attempt_token_from_head_metadata, copy_encryption, copy_encryption_preserved, crc64_checksum,
    object_identity, portable_metadata_headers, sha256_from_head_metadata, storage_class_from_oss,
    storage_class_to_oss,
};

/// Alibaba Cloud OSS storage adapter bound to one bucket and region.
pub struct OssStorage {
    target: Target,
    bucket: String,
    client: Client,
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
    /// Build the adapter and SDK clients. Client construction performs no I/O;
    /// invalid endpoint, region or credential configuration fails here.
    pub fn new(config: OssConfig, credentials: Credentials) -> Result<Self, OssConfigError> {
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
            control_client,
        })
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
        })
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
        let response = self
            .client
            .upload_part(
                &self.bucket,
                request.key.as_str(),
                request.upload_id,
                request.number,
                request.data.to_vec(),
            )
            .send()
            .await
            .map_err(|error| map_error(Some(request.key), Some(request.upload_id), error))?;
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
        let size = request.data.len() as u64;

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
