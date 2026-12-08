#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use objport_core::{
    AbortRequest, Checksum, ChecksumSupport, CompleteRequest, CompletedMultipart, Engine,
    EngineConfig, ExistingObject, HeadObject, HeadRequest, InitiateRequest, InitiateResult,
    ListPartsPage, ListPartsRequest, ObjectIdentity, ObjectKey, PartInfo, PartRecord,
    PortableMetadata, PrepareRequest, PreparedCreate, Storage, StorageCapabilities, StorageClass,
    StorageError, StorageHandle, Target, TransitionCapability, TransitionRequest, TransitionResult,
    UploadPartRequest, UploadedPart,
};
use tempfile::TempDir;

pub fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| ((index * 31 + 7) % 251) as u8)
        .collect()
}

pub fn write(root: &std::path::Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

#[derive(Clone, Debug)]
pub struct FakeObject {
    pub data: Vec<u8>,
    pub class: StorageClass,
    pub metadata: PortableMetadata,
    pub identity: ObjectIdentity,
    pub crc64_xz: Option<Checksum>,
    pub last_modified: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Counts {
    pub prepare: usize,
    pub initiate: usize,
    pub complete: usize,
    pub copy: usize,
    pub abort: usize,
    pub head: usize,
    pub list: usize,
    pub part_uploads: HashMap<u32, usize>,
}

#[derive(Clone, Debug)]
pub struct FakeConfig {
    pub create_only: bool,
    pub crc_supported: bool,
    pub sha256_metadata_supported: bool,
    pub head_sha256_on_upload: bool,
    pub prepare_failures: usize,
    pub ineligible: Option<String>,
    pub direct_classes: Vec<StorageClass>,
    pub transition_enabled: bool,
    pub transition_classes: Vec<StorageClass>,
    pub transition_max_bytes: Option<u64>,
    pub transition_same_key: bool,
    pub head_crc_on_upload: bool,
    pub crc_absent_after_copy: bool,
    pub omit_part_checksum_for: Option<u32>,
    pub fail_part: HashMap<u32, usize>,
    pub complete_fail_before_commit: usize,
    pub complete_commit_then_fail: bool,
    pub copy_fail_before_commit: usize,
    pub copy_unsupported: bool,
    pub copy_commit_then_fail: bool,
    pub head_failures: usize,
    pub head_crc_mismatch: bool,
    pub abort_permanent_failure: bool,
    pub head_delay_when_missing: Option<std::time::Duration>,
    pub list_page_size: usize,
    pub list_delay_when_parts_present: Option<std::time::Duration>,
    pub part_delay: std::time::Duration,
    /// Simulated per-request deadline. A send whose transfer time
    /// (`part_delay * concurrent sends`) exceeds it times out instead of
    /// completing, modelling several sends sharing one finite bandwidth lane.
    pub part_deadline: Option<std::time::Duration>,
    /// When non-zero, an upload part waits until this many sends are active
    /// (or `part_lane_barrier_timeout` passes) before deciding whether the
    /// simulated lane is congested. Gives concurrency tests a positive
    /// synchronization point instead of racing a fixed sleep.
    pub part_lane_barrier: usize,
    pub part_lane_barrier_timeout: std::time::Duration,
    /// Inject a fixed number of `UploadPartTimeout` responses per part number
    /// before any bytes are stored.
    pub timeout_part: HashMap<u32, usize>,
    /// Ordered per-attempt faults for a part number, consumed before the
    /// timeout/failure counters above. Lets a test cover mixed sequences such
    /// as timeout then transient errors without wall-clock races.
    pub part_faults: HashMap<u32, VecDeque<FakePartFault>>,
    pub initiate_permanent_failure: bool,
    pub permanent_part_failure: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakePartFault {
    Timeout,
    Transient,
}

impl Default for FakeConfig {
    fn default() -> Self {
        Self {
            create_only: true,
            crc_supported: true,
            sha256_metadata_supported: true,
            head_sha256_on_upload: true,
            prepare_failures: 0,
            ineligible: None,
            direct_classes: vec![
                StorageClass::Standard,
                StorageClass::Ia,
                StorageClass::Archive,
                StorageClass::ColdArchive,
                StorageClass::DeepColdArchive,
            ],
            transition_enabled: true,
            transition_classes: vec![
                StorageClass::Ia,
                StorageClass::Archive,
                StorageClass::ColdArchive,
                StorageClass::DeepColdArchive,
            ],
            transition_max_bytes: Some(5 * 1024 * 1024 * 1024),
            transition_same_key: true,
            head_crc_on_upload: true,
            crc_absent_after_copy: false,
            omit_part_checksum_for: None,
            fail_part: HashMap::new(),
            complete_fail_before_commit: 0,
            complete_commit_then_fail: false,
            copy_fail_before_commit: 0,
            copy_unsupported: false,
            copy_commit_then_fail: false,
            head_failures: 0,
            head_crc_mismatch: false,
            abort_permanent_failure: false,
            head_delay_when_missing: None,
            list_page_size: 2,
            list_delay_when_parts_present: None,
            part_delay: std::time::Duration::ZERO,
            part_deadline: None,
            part_lane_barrier: 0,
            part_lane_barrier_timeout: std::time::Duration::from_millis(50),
            timeout_part: HashMap::new(),
            part_faults: HashMap::new(),
            initiate_permanent_failure: false,
            permanent_part_failure: None,
        }
    }
}

#[derive(Default)]
struct State {
    objects: BTreeMap<String, FakeObject>,
    uploads: BTreeMap<String, FakeUpload>,
    next_upload: usize,
    next_version: usize,
    counts: Counts,
    active_parts: usize,
    max_active_parts: usize,
    part_activity: Vec<(u32, usize)>,
    part_timeouts: usize,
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

pub struct FakeStorage {
    target: Target,
    state: Mutex<State>,
    config: Mutex<FakeConfig>,
    part_active_changed: tokio::sync::Notify,
    pub on_missing_head: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub stall_present_head: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Default for FakeStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeStorage {
    pub fn new() -> Self {
        Self::with_target(Target::new("fake", "bucket", "region-1").unwrap())
    }

    pub fn with_target(target: Target) -> Self {
        Self {
            target,
            state: Mutex::new(State::default()),
            config: Mutex::new(FakeConfig::default()),
            part_active_changed: tokio::sync::Notify::new(),
            on_missing_head: Mutex::new(None),
            stall_present_head: Mutex::new(None),
        }
    }

    pub fn configure(&self, update: impl FnOnce(&mut FakeConfig)) {
        update(&mut self.config.lock().unwrap());
    }

    pub fn counts(&self) -> Counts {
        self.state.lock().unwrap().counts.clone()
    }

    pub fn max_active_parts(&self) -> usize {
        self.state.lock().unwrap().max_active_parts
    }

    pub fn part_activity(&self) -> Vec<(u32, usize)> {
        self.state.lock().unwrap().part_activity.clone()
    }

    pub fn part_timeout_count(&self) -> usize {
        self.state.lock().unwrap().part_timeouts
    }

    /// Clear only pressure instrumentation; real counters and stored parts are
    /// untouched so a later upload in the same test measures its own peak.
    pub fn reset_part_pressure(&self) {
        let mut state = self.state.lock().unwrap();
        state.max_active_parts = 0;
        state.part_activity.clear();
        state.part_timeouts = 0;
    }

    pub fn part_upload_count(&self, number: u32) -> usize {
        *self
            .state
            .lock()
            .unwrap()
            .counts
            .part_uploads
            .get(&number)
            .unwrap_or(&0)
    }

    pub fn object(&self, key: &str) -> Option<FakeObject> {
        self.state.lock().unwrap().objects.get(key).cloned()
    }

    pub fn object_exists(&self, key: &str) -> bool {
        self.state.lock().unwrap().objects.contains_key(key)
    }

    pub fn latest_upload_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .uploads
            .keys()
            .next_back()
            .cloned()
    }

    pub fn upload_id_for_key(&self, key: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .uploads
            .iter()
            .find(|(_, upload)| upload.key.as_str() == key)
            .map(|(id, _)| id.clone())
    }

    pub fn force_metadata(&self, key: &str, metadata: PortableMetadata) {
        self.state
            .lock()
            .unwrap()
            .objects
            .get_mut(key)
            .unwrap()
            .metadata = metadata;
    }

    pub fn force_class(&self, key: &str, class: StorageClass) {
        self.state
            .lock()
            .unwrap()
            .objects
            .get_mut(key)
            .unwrap()
            .class = class;
    }

    pub fn force_crc(&self, key: &str, crc: Option<Checksum>) {
        self.state
            .lock()
            .unwrap()
            .objects
            .get_mut(key)
            .unwrap()
            .crc64_xz = crc;
    }

    pub fn force_identity(&self, key: &str, identity: ObjectIdentity) {
        self.state
            .lock()
            .unwrap()
            .objects
            .get_mut(key)
            .unwrap()
            .identity = identity;
    }

    pub fn remove_object(&self, key: &str) {
        self.state.lock().unwrap().objects.remove(key);
    }

    pub fn inject_completed_object(
        &self,
        key: &ObjectKey,
        attempt_token: &str,
        data: &[u8],
        class: StorageClass,
    ) {
        let metadata = PortableMetadata {
            sha256: Checksum::sha256(data),
            attempt_token: attempt_token.to_owned(),
        };
        let identity = ObjectIdentity {
            etag: Some(Checksum::sha256(data).value().to_owned()),
            version_id: Some("injected-v1".into()),
        };
        let mut state = self.state.lock().unwrap();
        state.objects.insert(
            key.as_str().to_owned(),
            FakeObject {
                data: data.to_vec(),
                class,
                metadata,
                identity,
                crc64_xz: Some(Checksum::crc64_xz(data)),
                last_modified: Some("2024-01-01T00:00:00Z".into()),
            },
        );
    }

    pub fn inject_extra_part(&self, upload_id: &str, number: u32, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let upload = state.uploads.get_mut(upload_id).unwrap();
        upload.parts.insert(
            number,
            FakePart {
                data: data.to_vec(),
                opaque: format!("injected-{number}"),
            },
        );
    }

    pub fn remove_part(&self, upload_id: &str, number: u32) {
        self.state
            .lock()
            .unwrap()
            .uploads
            .get_mut(upload_id)
            .unwrap()
            .parts
            .remove(&number);
    }

    pub fn set_upload_part_data(&self, upload_id: &str, number: u32, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let upload = state.uploads.get_mut(upload_id).unwrap();
        let part = upload.parts.get_mut(&number).unwrap();
        part.data = data.to_vec();
        part.opaque = format!("tampered-{number}");
    }

    /// Wait until `target` part sends are active or `limit` passes. The
    /// notification future is enabled before the state check, so a send that
    /// starts concurrently cannot be missed.
    async fn wait_for_part_lane(&self, target: usize, limit: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let notified = self.part_active_changed.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().unwrap().active_parts >= target {
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return;
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }
    }

    fn capabilities(&self) -> StorageCapabilities {
        let config = self.config.lock().unwrap();
        StorageCapabilities {
            create_only: config.create_only,
            checksums: ChecksumSupport {
                sha256_metadata: config.sha256_metadata_supported,
                crc64_xz: config.crc_supported,
            },
            direct_classes: config.direct_classes.clone(),
            transition: config.transition_enabled.then(|| TransitionCapability {
                same_key: config.transition_same_key,
                classes: config.transition_classes.clone(),
                max_bytes: config.transition_max_bytes,
            }),
        }
    }

    fn head_from_state(&self, key: &ObjectKey) -> Result<HeadObject, StorageError> {
        let state = self.state.lock().unwrap();
        match state.objects.get(key.as_str()) {
            None => Err(StorageError::MissingObject {
                key: key.to_string(),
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
        self.state.lock().unwrap().counts.prepare += 1;
        {
            let mut config = self.config.lock().unwrap();
            if config.prepare_failures > 0 {
                config.prepare_failures -= 1;
                return Err(StorageError::Transient {
                    message: "injected prepare failure".into(),
                });
            }
        }
        let existing = match self.head_from_state(request.key) {
            Ok(head) => ExistingObject::Present(head),
            Err(StorageError::MissingObject { .. }) => ExistingObject::Missing,
            Err(error) => return Err(error),
        };
        let eligibility = match self.config.lock().unwrap().ineligible.clone() {
            Some(reason) => objport_core::storage::CreateEligibility::Ineligible { reason },
            None => objport_core::storage::CreateEligibility::Eligible,
        };
        Ok(PreparedCreate {
            existing,
            capabilities: self.capabilities(),
            eligibility,
        })
    }

    async fn initiate_multipart(
        &self,
        request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        let mut state = self.state.lock().unwrap();
        state.counts.initiate += 1;
        if self.config.lock().unwrap().initiate_permanent_failure {
            return Err(StorageError::Permanent {
                message: "injected permanent initiate failure".into(),
            });
        }
        state.next_upload += 1;
        let upload_id = format!("upload-{}", state.next_upload);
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
        let (
            part_delay,
            part_deadline,
            lane_barrier,
            lane_barrier_timeout,
            injected_timeout,
            permanent_failure,
            injected_transient,
            omit_checksum,
        ) = {
            let mut config = self.config.lock().unwrap();
            let ordered_fault = config
                .part_faults
                .get_mut(&request.number)
                .and_then(|faults| faults.pop_front());
            let injected_timeout = match ordered_fault {
                Some(FakePartFault::Timeout) => true,
                Some(FakePartFault::Transient) => false,
                None => match config.timeout_part.get_mut(&request.number) {
                    Some(remaining) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                },
            };
            let injected_transient = match ordered_fault {
                Some(FakePartFault::Transient) => true,
                Some(FakePartFault::Timeout) => false,
                None => match config.fail_part.get_mut(&request.number) {
                    Some(remaining) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                },
            };
            (
                config.part_delay,
                config.part_deadline,
                config.part_lane_barrier,
                config.part_lane_barrier_timeout,
                injected_timeout,
                config.permanent_part_failure == Some(request.number),
                injected_transient,
                config.omit_part_checksum_for == Some(request.number),
            )
        };
        {
            let mut state = self.state.lock().unwrap();
            state.active_parts += 1;
            state.max_active_parts = state.max_active_parts.max(state.active_parts);
            let active = state.active_parts;
            state.part_activity.push((request.number, active));
        }
        self.part_active_changed.notify_waiters();
        if lane_barrier > 0 {
            self.wait_for_part_lane(lane_barrier, lane_barrier_timeout)
                .await;
        }
        // Injected outcomes are decided after the barrier so a test can make
        // their concurrency deterministic, but they do not pay the simulated
        // transfer delay.
        if injected_timeout || injected_transient || permanent_failure {
            let mut state = self.state.lock().unwrap();
            state.active_parts -= 1;
            *state.counts.part_uploads.entry(request.number).or_insert(0) += 1;
            if injected_timeout {
                state.part_timeouts += 1;
            }
            drop(state);
            self.part_active_changed.notify_waiters();
            if injected_timeout {
                return Err(StorageError::UploadPartTimeout {
                    number: request.number,
                    size: request.data.len() as u64,
                    deadline: part_deadline.unwrap_or_else(|| std::time::Duration::from_secs(30)),
                    http_status: Some(504),
                    may_have_applied: true,
                });
            }
            if permanent_failure {
                return Err(StorageError::Permanent {
                    message: format!("injected permanent part {} failure", request.number),
                });
            }
            return Err(StorageError::Transient {
                message: format!("injected part {} failure", request.number),
            });
        }
        let active_now = self.state.lock().unwrap().active_parts;
        let lane_congested = matches!(
            part_deadline,
            Some(deadline) if part_delay.saturating_mul(active_now as u32) > deadline
        );
        let delay = if lane_congested {
            part_deadline.unwrap_or_default()
        } else {
            part_delay
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.state.lock().unwrap();
        state.active_parts -= 1;
        *state.counts.part_uploads.entry(request.number).or_insert(0) += 1;
        if lane_congested {
            state.part_timeouts += 1;
            drop(state);
            self.part_active_changed.notify_waiters();
            return Err(StorageError::UploadPartTimeout {
                number: request.number,
                size: request.data.len() as u64,
                deadline: part_deadline.unwrap_or_else(|| std::time::Duration::from_secs(30)),
                http_status: Some(504),
                may_have_applied: true,
            });
        }
        self.part_active_changed.notify_waiters();
        let upload = state.uploads.get_mut(request.upload_id).ok_or_else(|| {
            StorageError::MissingUpload {
                upload_id: request.upload_id.to_owned(),
            }
        })?;
        if upload.key != *request.key {
            return Err(StorageError::Conflict {
                message: "upload belongs to a different key".into(),
            });
        }
        let checksum = (!omit_checksum).then(|| Checksum::crc64_xz(request.data));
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
            checksum,
            opaque: Some(opaque),
        })
    }

    async fn list_parts(
        &self,
        request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        let (page, delay) = {
            let config = self.config.lock().unwrap();
            let mut state = self.state.lock().unwrap();
            state.counts.list += 1;
            let upload = state.uploads.get(request.upload_id).ok_or_else(|| {
                StorageError::MissingUpload {
                    upload_id: request.upload_id.to_owned(),
                }
            })?;
            if upload.key != *request.key {
                return Err(StorageError::Conflict {
                    message: "list key does not match the upload".into(),
                });
            }
            let start = request.marker.unwrap_or(0);
            let mut parts = Vec::new();
            let mut next = None;
            for (number, part) in upload.parts.range((start + 1)..) {
                parts.push(PartInfo {
                    number: *number,
                    size: part.data.len() as u64,
                    checksum: None,
                    opaque: Some(part.opaque.clone()),
                });
                if parts.len() == config.list_page_size {
                    next = Some(*number);
                    break;
                }
            }
            if next.is_some() && upload.parts.range((next.unwrap() + 1)..).next().is_none() {
                next = None;
            }
            let delay = if upload.parts.is_empty() {
                None
            } else {
                config.list_delay_when_parts_present
            };
            (
                ListPartsPage {
                    parts,
                    next_marker: next,
                },
                delay,
            )
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(page)
    }

    async fn complete_multipart(
        &self,
        request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        let mut state = self.state.lock().unwrap();
        state.counts.complete += 1;
        if !request.create_only {
            return Err(StorageError::Unsupported {
                message: "create-only is required".into(),
            });
        }
        if state.objects.contains_key(request.key.as_str()) {
            return Err(StorageError::AlreadyExists {
                key: request.key.to_string(),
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
                message: "part count mismatch".into(),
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
        {
            let mut config = self.config.lock().unwrap();
            if config.complete_fail_before_commit > 0 {
                config.complete_fail_before_commit -= 1;
                return Err(StorageError::Transient {
                    message: "injected complete failure before commit".into(),
                });
            }
        }
        let data = upload
            .parts
            .values()
            .flat_map(|part| part.data.iter().copied())
            .collect::<Vec<u8>>();
        let metadata = upload.metadata.clone();
        let class = upload.class;
        let key = upload.key.clone();
        let crc = {
            let config = self.config.lock().unwrap();
            config.head_crc_on_upload.then(|| Checksum::crc64_xz(&data))
        };
        state.next_version += 1;
        let version = state.next_version;
        let identity = ObjectIdentity {
            etag: Some(Checksum::sha256(&data).value().to_owned()),
            version_id: Some(format!("v{version}")),
        };
        state.objects.insert(
            key.as_str().to_owned(),
            FakeObject {
                data,
                class,
                metadata,
                identity: identity.clone(),
                crc64_xz: crc,
                last_modified: Some("2024-01-01T00:00:00Z".into()),
            },
        );
        state.uploads.remove(request.upload_id);
        if self.config.lock().unwrap().complete_commit_then_fail {
            return Err(StorageError::Transient {
                message: "injected complete failure after commit".into(),
            });
        }
        Ok(CompletedMultipart { identity })
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        if self.config.lock().unwrap().abort_permanent_failure {
            return Err(StorageError::Permanent {
                message: "injected abort denial".into(),
            });
        }
        let mut state = self.state.lock().unwrap();
        let upload =
            state
                .uploads
                .get(request.upload_id)
                .ok_or_else(|| StorageError::MissingUpload {
                    upload_id: request.upload_id.to_owned(),
                })?;
        if upload.key != *request.key {
            return Err(StorageError::Conflict {
                message: "abort key does not match the upload".into(),
            });
        }
        state.uploads.remove(request.upload_id);
        state.counts.abort += 1;
        Ok(())
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        let (omit_sha, crc_mismatch, delay_if_missing) = {
            let mut config = self.config.lock().unwrap();
            self.state.lock().unwrap().counts.head += 1;
            if config.head_failures > 0 {
                config.head_failures -= 1;
                return Err(StorageError::Transient {
                    message: "injected head failure".into(),
                });
            }
            let omit_sha = !config.head_sha256_on_upload;
            let crc_mismatch = config.head_crc_mismatch;
            let missing = !self
                .state
                .lock()
                .unwrap()
                .objects
                .contains_key(request.key.as_str());
            let delay = if missing {
                config.head_delay_when_missing
            } else {
                None
            };
            (omit_sha, crc_mismatch, delay)
        };
        if let Some(delay) = delay_if_missing {
            tokio::time::sleep(delay).await;
        }
        let head = self.head_from_state(request.key);
        if matches!(&head, Err(StorageError::MissingObject { .. })) {
            let hook = self.on_missing_head.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let mut head = head?;
        let stalled = self.stall_present_head.lock().unwrap().take();
        if let Some(entered) = stalled {
            let _ = entered.send(());
            std::future::pending::<()>().await;
        }
        if omit_sha {
            head.sha256 = None;
        }
        if crc_mismatch {
            head.crc64_xz = Some(Checksum::crc64_xz(b"injected-head-crc-mismatch"));
        }
        Ok(head)
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        let mut state = self.state.lock().unwrap();
        state.counts.copy += 1;
        if self.config.lock().unwrap().copy_unsupported {
            return Err(StorageError::Unsupported {
                message: "injected unsupported class/redundancy combination".into(),
            });
        }
        {
            let mut config = self.config.lock().unwrap();
            if config.copy_fail_before_commit > 0 {
                config.copy_fail_before_commit -= 1;
                return Err(StorageError::Transient {
                    message: "injected copy failure before commit".into(),
                });
            }
        }
        let next_version = state.next_version + 1;
        state.next_version = next_version;
        let absent_crc = self.config.lock().unwrap().crc_absent_after_copy;
        let object = state.objects.get_mut(request.key.as_str()).ok_or_else(|| {
            StorageError::MissingObject {
                key: request.key.to_string(),
            }
        })?;
        if object.identity != *request.expected {
            return Err(StorageError::Conflict {
                message: "copy source identity changed".into(),
            });
        }
        if object.metadata != *request.metadata {
            return Err(StorageError::Conflict {
                message: "copy metadata mismatch".into(),
            });
        }
        let identity = ObjectIdentity {
            etag: object.identity.etag.clone(),
            version_id: Some(format!("copy-{next_version}")),
        };
        object.class = request.class;
        object.identity = identity.clone();
        object.crc64_xz = if absent_crc {
            None
        } else {
            Some(Checksum::crc64_xz(&object.data))
        };
        if self.config.lock().unwrap().copy_commit_then_fail {
            return Err(StorageError::Transient {
                message: "injected copy failure after commit".into(),
            });
        }
        Ok(TransitionResult { identity })
    }
}

pub struct Harness {
    pub temp: TempDir,
    pub engine: Engine,
    pub fake: Arc<FakeStorage>,
    pub root: PathBuf,
}

impl Harness {
    pub fn new(files: &[(&str, &[u8])]) -> Self {
        Self::with(files, |_, _| {})
    }

    pub fn with(
        files: &[(&str, &[u8])],
        configure: impl FnOnce(&mut EngineConfig, &mut FakeConfig),
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        fs::create_dir_all(&root).unwrap();
        for (relative, bytes) in files {
            write(&root, relative, bytes);
        }
        let fake = Arc::new(FakeStorage::new());
        let mut config = EngineConfig {
            exclusive_prefix: Some("library".into()),
            ..EngineConfig::default()
        };
        fake.configure(|fake_config| configure(&mut config, fake_config));
        let storage: StorageHandle = fake.clone();
        let engine = Engine::open(storage, temp.path().join("manifest.sqlite"), config).unwrap();
        Self {
            temp,
            engine,
            fake,
            root,
        }
    }

    pub fn scan(&self, extensions: &[&str], prefix: &str) -> Vec<ObjectKey> {
        let planner = objport_core::ScanPlanner::new(extensions.iter().copied()).unwrap();
        let report = self.engine.scan(&planner, &self.root, prefix).unwrap();
        report.keys
    }

    pub fn key(&self, relative: &str) -> ObjectKey {
        ObjectKey::join("library/raw", relative).unwrap()
    }
}

pub fn parts(records: &[PartRecord]) -> usize {
    records.len()
}
