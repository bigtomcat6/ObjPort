// SPDX-License-Identifier: Apache-2.0
//! In-memory [`objport_core::Storage`] used only by app tests.
//!
//! The production bridge must be exercised against the real
//! `objport_core::Engine`; only the cloud adapter is replaced. This fake keeps
//! every byte in process, never opens a socket, never reads the Keychain and
//! never needs credentials. It implements the same contract the OSS adapter
//! does: create-only completion, CRC64/XZ part checksums, conditional same-key
//! copy and HEAD as the only source of remote truth.
//!
//! Deliberate behaviours the tests rely on:
//!
//! * `complete_commits_then_fails` commits the object and *then* returns a
//!   transient error. The engine must report the outcome as uncertain, never as
//!   a failed or unapplied write.
//! * `inject_foreign` seeds an object whose ownership token does not belong to
//!   the app, which must surface as a conflict and never be overwritten.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use objport_core::{
    AbortRequest, Checksum, ChecksumSupport, CompleteRequest, CompletedMultipart,
    CreateEligibility, ExistingObject, HeadObject, HeadRequest, InitiateRequest, InitiateResult,
    ListPartsPage, ListPartsRequest, ObjectIdentity, ObjectKey, PartInfo, PortableMetadata,
    PrepareRequest, PreparedCreate, Storage, StorageCapabilities, StorageClass, StorageError,
    Target, TransitionCapability, TransitionRequest, TransitionResult, UploadPartRequest,
    UploadedPart,
};

#[derive(Clone, Debug, Default)]
pub struct Behavior {
    /// Commit the completed object, then return a transient error. Simulates a
    /// response that was lost after the provider applied the write.
    pub complete_commits_then_fails: bool,
    pub collide_at_complete: bool,
    pub deny_abort: bool,
    /// Fail the copy before mutating remote state.
    pub copy_fails_before_commit: bool,
}

#[derive(Clone, Debug)]
struct FakeObject {
    data: Vec<u8>,
    class: StorageClass,
    metadata: PortableMetadata,
    identity: ObjectIdentity,
    crc64_xz: Option<Checksum>,
    last_modified: Option<String>,
}

struct FakeUpload {
    key: ObjectKey,
    class: StorageClass,
    metadata: PortableMetadata,
    parts: BTreeMap<u32, FakePart>,
}

struct FakePart {
    data: Vec<u8>,
    opaque: String,
}

#[derive(Default)]
struct State {
    objects: BTreeMap<String, FakeObject>,
    uploads: BTreeMap<String, FakeUpload>,
    next_upload: usize,
    next_version: usize,
    copies: usize,
    completes: usize,
    heads: usize,
    aborts: usize,
}

pub struct FakeStorage {
    target: Target,
    state: Mutex<State>,
    behavior: Mutex<Behavior>,
    copy_gate: Mutex<Option<CopyGate>>,
    preflight_gate: Mutex<Option<CopyGate>>,
}

type CopyGate = (async_channel::Sender<()>, async_channel::Receiver<()>);

impl Default for FakeStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeStorage {
    pub fn new() -> Self {
        Self {
            // Same provider/bucket/region shape the OSS adapter would report.
            target: Target::new("fake-oss", "objport-test", "cn-hangzhou")
                .expect("static fake target is valid"),
            state: Mutex::new(State::default()),
            behavior: Mutex::new(Behavior::default()),
            copy_gate: Mutex::new(None),
            preflight_gate: Mutex::new(None),
        }
    }

    pub fn handle(self) -> Arc<Self> {
        Arc::new(self)
    }

    pub fn configure(&self, update: impl FnOnce(&mut Behavior)) {
        update(&mut self.behavior.lock().unwrap());
    }

    pub fn copy_count(&self) -> usize {
        self.state.lock().unwrap().copies
    }

    pub fn gate_next_copy(
        &self,
        entered: async_channel::Sender<()>,
        release: async_channel::Receiver<()>,
    ) {
        *self.copy_gate.lock().unwrap() = Some((entered, release));
    }

    pub fn gate_next_archive_preflight(
        &self,
        entered: async_channel::Sender<()>,
        release: async_channel::Receiver<()>,
    ) {
        *self.preflight_gate.lock().unwrap() = Some((entered, release));
    }

    pub fn head_count(&self) -> usize {
        self.state.lock().unwrap().heads
    }

    pub fn complete_count(&self) -> usize {
        self.state.lock().unwrap().completes
    }

    pub fn abort_count(&self) -> usize {
        self.state.lock().unwrap().aborts
    }

    pub fn remove_object(&self, key: &str) {
        self.state.lock().unwrap().objects.remove(key);
    }

    pub fn omit_last_modified(&self, key: &str) {
        self.state
            .lock()
            .unwrap()
            .objects
            .get_mut(key)
            .unwrap()
            .last_modified = None;
    }

    pub fn object_class(&self, key: &str) -> Option<StorageClass> {
        self.state
            .lock()
            .unwrap()
            .objects
            .get(key)
            .map(|object| object.class)
    }

    pub fn object_exists(&self, key: &str) -> bool {
        self.state.lock().unwrap().objects.contains_key(key)
    }

    /// Seed an object that the app does not own: a different SHA-256 and a
    /// foreign attempt token. The engine must refuse to overwrite it.
    pub fn inject_foreign(&self, key: &str, data: &[u8]) {
        let metadata = PortableMetadata {
            sha256: Checksum::sha256(data),
            attempt_token: "foreign-attempt".to_owned(),
        };
        let identity = ObjectIdentity {
            etag: Some(Checksum::sha256(data).value().to_owned()),
            version_id: Some("foreign-v1".to_owned()),
        };
        self.state.lock().unwrap().objects.insert(
            key.to_owned(),
            FakeObject {
                data: data.to_vec(),
                class: StorageClass::Standard,
                metadata,
                identity,
                crc64_xz: Some(Checksum::crc64_xz(data)),
                last_modified: Some("2024-01-01T00:00:00Z".to_owned()),
            },
        );
    }

    fn capabilities(&self) -> StorageCapabilities {
        StorageCapabilities {
            create_only: true,
            checksums: ChecksumSupport {
                sha256_metadata: true,
                crc64_xz: true,
            },
            direct_classes: vec![StorageClass::Standard],
            transition: Some(TransitionCapability {
                same_key: true,
                classes: vec![StorageClass::Archive, StorageClass::DeepColdArchive],
                // Mirrors the adapter's conservative same-key copy ceiling.
                max_bytes: Some(crate::settings::ARCHIVE_COPY_MAX_BYTES),
            }),
        }
    }

    fn head_from_state(&self, key: &ObjectKey) -> Result<HeadObject, StorageError> {
        let state = self.state.lock().unwrap();
        match state.objects.get(key.as_str()) {
            None => Err(StorageError::MissingObject {
                key: key.as_str().to_owned(),
            }),
            Some(object) => Ok(HeadObject {
                key: key.clone(),
                size: object.data.len() as u64,
                class: object.class,
                identity: object.identity.clone(),
                sha256: Some(object.metadata.sha256.clone()),
                crc64_xz: object.crc64_xz.clone(),
                attempt_token: Some(object.metadata.attempt_token.clone()),
                last_modified: object.last_modified.clone(),
            }),
        }
    }
}

#[async_trait]
impl Storage for FakeStorage {
    fn target(&self) -> &Target {
        &self.target
    }

    async fn prepare_create(
        &self,
        request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        if request.class != StorageClass::Standard {
            let gate = self.preflight_gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                entered.send(()).await.unwrap();
                let _ = release.recv().await;
            }
        }
        let existing = match self.head_from_state(request.key) {
            Ok(head) => ExistingObject::Present(head),
            Err(StorageError::MissingObject { .. }) => ExistingObject::Missing,
            Err(error) => return Err(error),
        };
        Ok(PreparedCreate {
            existing,
            capabilities: self.capabilities(),
            eligibility: CreateEligibility::Eligible,
        })
    }

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        let mut state = self.state.lock().unwrap();
        state.next_upload += 1;
        let upload_id = format!("fake-upload-{}", state.next_upload);
        state.uploads.insert(
            upload_id.clone(),
            FakeUpload {
                key: request.key.clone(),
                class: request.class,
                metadata: request.metadata.clone(),
                parts: BTreeMap::new(),
            },
        );
        Ok(InitiateResult { upload_id })
    }

    async fn upload_part(
        &self,
        request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        let mut state = self.state.lock().unwrap();
        let upload = state.uploads.get_mut(request.upload_id).ok_or_else(|| {
            StorageError::MissingUpload {
                upload_id: request.upload_id.to_owned(),
            }
        })?;
        let opaque = format!(
            "etag-{}-{}",
            request.number,
            Checksum::sha256(request.data).value()
        );
        upload.parts.insert(
            request.number,
            FakePart {
                data: request.data.to_vec(),
                opaque: opaque.clone(),
            },
        );
        Ok(UploadedPart {
            number: request.number,
            size: request.data.len() as u64,
            checksum: Some(Checksum::crc64_xz(request.data)),
            opaque: Some(opaque),
        })
    }

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        let state = self.state.lock().unwrap();
        let upload =
            state
                .uploads
                .get(request.upload_id)
                .ok_or_else(|| StorageError::MissingUpload {
                    upload_id: request.upload_id.to_owned(),
                })?;
        Ok(ListPartsPage {
            parts: upload
                .parts
                .iter()
                .map(|(number, part)| PartInfo {
                    number: *number,
                    size: part.data.len() as u64,
                    checksum: None,
                    opaque: Some(part.opaque.clone()),
                })
                .collect(),
            next_marker: None,
        })
    }

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        if self.behavior.lock().unwrap().collide_at_complete {
            self.inject_foreign(request.key.as_str(), b"foreign object");
        }
        let mut state = self.state.lock().unwrap();
        state.completes += 1;
        if !request.create_only {
            return Err(StorageError::Unsupported {
                message: "create-only completion is required".to_owned(),
            });
        }
        if state.objects.contains_key(request.key.as_str()) {
            return Err(StorageError::AlreadyExists {
                key: request.key.as_str().to_owned(),
            });
        }
        let upload =
            state
                .uploads
                .get(request.upload_id)
                .ok_or_else(|| StorageError::MissingUpload {
                    upload_id: request.upload_id.to_owned(),
                })?;
        if upload.parts.len() != request.parts.len() {
            return Err(StorageError::Conflict {
                message: "part count mismatch".to_owned(),
            });
        }
        for part in request.parts {
            let stored = upload
                .parts
                .get(&part.number)
                .ok_or_else(|| StorageError::Conflict {
                    message: format!("missing part {}", part.number),
                })?;
            if stored.data.len() as u64 != part.size
                || part.opaque.as_deref() != Some(stored.opaque.as_str())
            {
                return Err(StorageError::Conflict {
                    message: format!("part {} identity mismatch", part.number),
                });
            }
        }
        let data: Vec<u8> = upload
            .parts
            .values()
            .flat_map(|part| part.data.iter().copied())
            .collect();
        let metadata = upload.metadata.clone();
        let class = upload.class;
        let key = upload.key.clone();
        let identity = ObjectIdentity {
            etag: Some(Checksum::sha256(&data).value().to_owned()),
            version_id: Some(format!("v{}", state.next_version + 1)),
        };
        state.next_version += 1;
        state.objects.insert(
            key.as_str().to_owned(),
            FakeObject {
                data: data.clone(),
                class,
                metadata,
                identity: identity.clone(),
                crc64_xz: Some(Checksum::crc64_xz(&data)),
                last_modified: Some("2024-01-01T00:00:00Z".to_owned()),
            },
        );
        state.uploads.remove(request.upload_id);
        drop(state);
        if self.behavior.lock().unwrap().complete_commits_then_fails {
            return Err(StorageError::Transient {
                message: "completion response was lost after commit".to_owned(),
            });
        }
        Ok(CompletedMultipart { identity })
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        let mut state = self.state.lock().unwrap();
        state.aborts += 1;
        if self.behavior.lock().unwrap().deny_abort {
            return Err(StorageError::Permanent {
                message: "abort denied".into(),
            });
        }
        state.uploads.remove(request.upload_id);
        Ok(())
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        self.state.lock().unwrap().heads += 1;
        self.head_from_state(request.key)
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        let gate = self.copy_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.send(()).await.unwrap();
            let _ = release.recv().await;
        }
        if self.behavior.lock().unwrap().copy_fails_before_commit {
            return Err(StorageError::Transient {
                message: "copy failed before commit".to_owned(),
            });
        }
        let mut state = self.state.lock().unwrap();
        let next_version = state.next_version.wrapping_add(1);
        let identity = {
            let object = state.objects.get_mut(request.key.as_str()).ok_or_else(|| {
                StorageError::MissingObject {
                    key: request.key.as_str().to_owned(),
                }
            })?;
            if object.identity != *request.expected {
                return Err(StorageError::Conflict {
                    message: "copy source identity changed".to_owned(),
                });
            }
            if object.metadata != *request.metadata {
                return Err(StorageError::Conflict {
                    message: "copy metadata mismatch".to_owned(),
                });
            }
            let identity = ObjectIdentity {
                etag: object.identity.etag.clone(),
                version_id: Some(format!("copy-{next_version}")),
            };
            object.class = request.class;
            object.identity = identity.clone();
            object.crc64_xz = Some(Checksum::crc64_xz(&object.data));
            identity
        };
        state.next_version = next_version;
        state.copies += 1;
        Ok(TransitionResult { identity })
    }
}
