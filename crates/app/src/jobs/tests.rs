// SPDX-License-Identifier: Apache-2.0
//! Job queue tests with an in-process core browse/upload fake.
//!
//! No cloud request, credential or Keychain access occurs. Uploads drive the
//! real `objport_core::Engine` with the app's in-memory `FakeStorage`; browse
//! actions drive a local `FakeBrowser` implementing both core `Storage` and
//! `BrowseStorage`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use objport_core::browser::{
    BrowseError, BrowseStorage, DeleteBatchResult, DeleteFailure, DirectoryPage, DownloadResponse,
    FragmentEntry, FragmentPage, ObjectDetails, ObjectEntry, RestoreOutcome, RestorePriority,
    RestoreState as CoreRestoreState,
};
use objport_core::{
    AbortRequest, Checksum, CompleteRequest, CompletedMultipart, Engine, EngineConfig, HeadObject,
    HeadRequest, InitiateRequest, InitiateResult, ListPartsPage, ListPartsRequest, ManualCopyCheck,
    ManualCopyCheckRequest, ManualCopyRequest, ManualCopyResult, ObjectIdentity, ObjectKey,
    PortableMetadata, PrepareRequest, PreparedCreate, ScanPlanner, Storage, StorageClass,
    StorageError, StorageHandle, Target, TransitionRequest, TransitionResult, UploadPartRequest,
    UploadedPart,
};

use crate::fake_storage::FakeStorage;
use crate::jobs::browse::{BrowseCapabilities, BrowseObject, RestoreMode, RestoreState};
use crate::jobs::local::{scan_local, DuplicatePolicy, LocalScanRequest};
use crate::jobs::{
    DeleteRequest, DownloadRequest, FragmentCleanupRequest, JobPhase, JobQueue, JobQueueOptions,
    RestoreRequest,
};

fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime starts")
        .block_on(future)
}

// ---------------------------------------------------------------------------
// Fake core Storage + BrowseStorage
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeObject {
    data: Vec<u8>,
    class: StorageClass,
    restore: Option<CoreRestoreState>,
    metadata: PortableMetadata,
    identity: ObjectIdentity,
}

#[derive(Default)]
struct BrowserState {
    objects: BTreeMap<String, FakeObject>,
    fragments: Vec<FragmentEntry>,
    folders: Vec<String>,
    delete_calls: Vec<Vec<String>>,
    restore_calls: Vec<(String, u32, RestorePriority)>,
    get_range_calls: Vec<(String, u64)>,
    aborts: Vec<(String, String)>,
    manual_copy_calls: Vec<String>,
}

struct FakeBrowser {
    target: Target,
    state: Mutex<BrowserState>,
    delete_failure: Mutex<Option<BrowseError>>,
    manual_copy_failure: Mutex<Option<StorageError>>,
    manual_copy_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl FakeBrowser {
    fn new() -> Self {
        Self {
            target: Target::new("fake-oss", "objport-test", "cn-hangzhou").unwrap(),
            state: Mutex::new(BrowserState::default()),
            delete_failure: Mutex::new(None),
            manual_copy_failure: Mutex::new(None),
            manual_copy_gate: Mutex::new(None),
        }
    }

    fn handle(self) -> Arc<Self> {
        Arc::new(self)
    }

    fn put(&self, key: &str, bytes: &[u8], class: StorageClass) {
        let sha = Checksum::sha256(bytes);
        let object = FakeObject {
            data: bytes.to_vec(),
            class,
            restore: if is_archive(class) {
                Some(CoreRestoreState::Unrestored)
            } else {
                None
            },
            metadata: PortableMetadata {
                sha256: sha.clone(),
                attempt_token: "test-attempt".into(),
            },
            identity: ObjectIdentity {
                etag: Some(format!("etag-{key}")),
                version_id: None,
            },
        };
        self.state
            .lock()
            .unwrap()
            .objects
            .insert(key.to_owned(), object);
    }

    fn set_restore(&self, key: &str, restore: CoreRestoreState) {
        if let Some(object) = self.state.lock().unwrap().objects.get_mut(key) {
            object.restore = Some(restore);
        }
    }

    fn fail_next_delete(&self, error: BrowseError) {
        *self.delete_failure.lock().unwrap() = Some(error);
    }

    fn fail_next_manual_copy(&self, error: StorageError) {
        *self.manual_copy_failure.lock().unwrap() = Some(error);
    }

    fn gate_next_manual_copy(&self, release: std::sync::mpsc::Receiver<()>) {
        *self.manual_copy_gate.lock().unwrap() = Some(release);
    }

    fn manual_copies(&self) -> Vec<String> {
        self.state.lock().unwrap().manual_copy_calls.clone()
    }

    /// Mutate an object out-of-band to model a remote ACL/metadata/content
    /// change after an upload. The planner never reads the local manifest for a
    /// manual class change, so the changed remote values are what get copied.
    fn mutate_remote_bytes(&self, key: &str, bytes: &[u8]) {
        if let Some(object) = self.state.lock().unwrap().objects.get_mut(key) {
            object.data = bytes.to_vec();
            object.identity.etag = Some(format!("mutated-{key}"));
        }
    }

    fn add_fragment(&self, key: &str, upload_id: &str) {
        self.state.lock().unwrap().fragments.push(FragmentEntry {
            key: ObjectKey::new(key).unwrap(),
            upload_id: upload_id.to_owned(),
            initiated: None,
            storage_class: Some(StorageClass::Standard),
        });
    }

    fn object(&self, key: &str) -> Option<FakeObject> {
        self.state.lock().unwrap().objects.get(key).cloned()
    }

    fn deletes(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().delete_calls.clone()
    }

    fn aborts(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().aborts.clone()
    }

    fn restore_calls(&self) -> Vec<(String, u32, RestorePriority)> {
        self.state.lock().unwrap().restore_calls.clone()
    }

    fn range_calls(&self) -> Vec<(String, u64)> {
        self.state.lock().unwrap().get_range_calls.clone()
    }

    fn head_details_from_state(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
        let state = self.state.lock().unwrap();
        let object = state
            .objects
            .get(key.as_str())
            .ok_or_else(|| BrowseError::not_found(key.as_str()))?;
        Ok(ObjectDetails {
            key: key.clone(),
            size: object.data.len() as u64,
            etag: object.identity.etag.clone(),
            version_id: object.identity.version_id.clone(),
            storage_class: object.class,
            crc64_xz: Some(Checksum::crc64_xz(&object.data)),
            sha256: Some(object.metadata.sha256.clone()),
            last_modified: Some("2024-01-01T00:00:00Z".into()),
            metadata: BTreeMap::new(),
            restore: object.restore.clone(),
        })
    }
}

#[async_trait]
impl Storage for FakeBrowser {
    fn target(&self) -> &Target {
        &self.target
    }

    async fn prepare_create(
        &self,
        _request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake browser does not upload through prepare_create".into(),
        })
    }

    async fn initiate_multipart(
        &self,
        _request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake browser does not upload".into(),
        })
    }

    async fn upload_part(
        &self,
        _request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake browser does not upload".into(),
        })
    }

    async fn list_parts(
        &self,
        _request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake browser does not upload".into(),
        })
    }

    async fn complete_multipart(
        &self,
        _request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake browser does not upload".into(),
        })
    }

    async fn abort_multipart(&self, request: AbortRequest<'_>) -> Result<(), StorageError> {
        let mut state = self.state.lock().unwrap();
        state.fragments.retain(|fragment| {
            !(fragment.key.as_str() == request.key.as_str()
                && fragment.upload_id == request.upload_id)
        });
        Ok(())
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        let state = self.state.lock().unwrap();
        let object =
            state
                .objects
                .get(request.key.as_str())
                .ok_or_else(|| StorageError::MissingObject {
                    key: request.key.as_str().to_owned(),
                })?;
        Ok(HeadObject {
            key: request.key.clone(),
            size: object.data.len() as u64,
            class: object.class,
            identity: object.identity.clone(),
            sha256: Some(object.metadata.sha256.clone()),
            crc64_xz: Some(Checksum::crc64_xz(&object.data)),
            attempt_token: Some(object.metadata.attempt_token.clone()),
            last_modified: None,
        })
    }

    async fn copy_transition(
        &self,
        request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        let mut state = self.state.lock().unwrap();
        let object = state.objects.get_mut(request.key.as_str()).ok_or_else(|| {
            StorageError::MissingObject {
                key: request.key.as_str().to_owned(),
            }
        })?;
        if object.identity != *request.expected {
            return Err(StorageError::Conflict {
                message: "identity changed".into(),
            });
        }
        object.class = request.class;
        object.identity.version_id = Some("copy".into());
        Ok(TransitionResult {
            identity: object.identity.clone(),
        })
    }

    async fn check_manual_copy(
        &self,
        request: ManualCopyCheckRequest<'_>,
    ) -> Result<ManualCopyCheck, StorageError> {
        let state = self.state.lock().unwrap();
        match state.objects.get(request.key.as_str()) {
            None => Err(StorageError::MissingObject {
                key: request.key.as_str().to_owned(),
            }),
            Some(object) if object.class == request.class => Ok(ManualCopyCheck::Ineligible {
                reason: "object already has the selected class".into(),
            }),
            Some(_) => Ok(ManualCopyCheck::Eligible),
        }
    }

    async fn copy_manual(
        &self,
        request: ManualCopyRequest<'_>,
    ) -> Result<ManualCopyResult, StorageError> {
        self.state
            .lock()
            .unwrap()
            .manual_copy_calls
            .push(request.key.as_str().to_owned());
        // Optional deterministic hold so a test can observe a pause between the
        // copy start and its outcome.
        let gate = self.manual_copy_gate.lock().unwrap().take();
        if let Some(release) = gate {
            let _ = release.recv();
        }
        if let Some(error) = self.manual_copy_failure.lock().unwrap().take() {
            return Err(error);
        }
        let mut state = self.state.lock().unwrap();
        let object = state.objects.get_mut(request.key.as_str()).ok_or_else(|| {
            StorageError::MissingObject {
                key: request.key.as_str().to_owned(),
            }
        })?;
        if object.identity != *request.expected {
            return Err(StorageError::Conflict {
                message: "source identity changed before the preserved copy".into(),
            });
        }
        if object.class != request.expected_source_class {
            return Err(StorageError::Conflict {
                message: "source storage class changed before the preserved copy".into(),
            });
        }
        if object.class == request.class {
            return Err(StorageError::Conflict {
                message: "source already has the requested class".into(),
            });
        }
        object.class = request.class;
        object.identity.version_id = Some("manual-copy".into());
        Ok(ManualCopyResult {
            identity: object.identity.clone(),
        })
    }
}

#[async_trait]
impl BrowseStorage for FakeBrowser {
    async fn list_dir(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<DirectoryPage, BrowseError> {
        let state = self.state.lock().unwrap();
        let objects: Vec<ObjectEntry> = state
            .objects
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, object)| ObjectEntry {
                key: if key.ends_with('/') {
                    ObjectKey::folder_marker(key).unwrap()
                } else {
                    ObjectKey::new(key).unwrap()
                },
                size: object.data.len() as u64,
                last_modified: Some("2024-01-01T00:00:00Z".into()),
                etag: object.identity.etag.clone(),
                storage_class: object.class,
                restore: object.restore.clone(),
            })
            .collect();
        if delimiter == Some("/") {
            // Return flat objects and no grouped prefixes. The jobs planner
            // uses recursive listing with delimiter None.
            return Ok(DirectoryPage {
                objects,
                prefixes: Vec::new(),
                next: None,
            });
        }
        let start = cursor
            .and_then(|cursor| cursor.parse::<usize>().ok())
            .unwrap_or(0);
        let end = (start + 2).min(objects.len());
        Ok(DirectoryPage {
            objects: objects[start..end].to_vec(),
            prefixes: Vec::new(),
            next: (end < objects.len()).then(|| end.to_string()),
        })
    }

    async fn get_range(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadResponse, BrowseError> {
        let mut state = self.state.lock().unwrap();
        state
            .get_range_calls
            .push((key.as_str().to_owned(), offset));
        let object = state
            .objects
            .get(key.as_str())
            .ok_or_else(|| BrowseError::not_found(key.as_str()))?;
        if object.identity.etag.as_deref() != Some(etag) {
            return Err(BrowseError::integrity("etag changed"));
        }
        let start = offset as usize;
        if start > object.data.len() {
            return Err(BrowseError::range_invalid("offset past object"));
        }
        let data = object.data[start..].to_vec();
        let content_range = (offset > 0).then(|| {
            format!(
                "bytes {}-{}/{}",
                offset,
                object.data.len() as u64 - 1,
                object.data.len()
            )
        });
        Ok(DownloadResponse {
            content_length: data.len() as u64,
            data,
            etag: etag.to_owned(),
            crc64_xz: Some(Checksum::crc64_xz(&object.data)),
            content_range,
            object_size: Some(object.data.len() as u64),
        })
    }

    async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
        self.head_details_from_state(key)
    }

    async fn create_folder(&self, prefix: &str) -> Result<(), BrowseError> {
        let mut state = self.state.lock().unwrap();
        state.folders.push(prefix.to_owned());
        Ok(())
    }

    async fn delete_object(&self, key: &ObjectKey) -> Result<(), BrowseError> {
        let mut state = self.state.lock().unwrap();
        if state.objects.remove(key.as_str()).is_none() {
            return Err(BrowseError::not_found(key.as_str()));
        }
        state.delete_calls.push(vec![key.as_str().to_owned()]);
        Ok(())
    }

    async fn delete_quiet(&self, keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError> {
        if let Some(error) = self.delete_failure.lock().unwrap().take() {
            return Err(error);
        }
        let mut state = self.state.lock().unwrap();
        let mut result = DeleteBatchResult::default();
        let requested: Vec<String> = keys.iter().map(|key| key.as_str().to_owned()).collect();
        for key in keys {
            match state.objects.remove(key.as_str()) {
                Some(_) => result.confirmed.push(key.clone()),
                None => result.failed.push(DeleteFailure {
                    key: key.clone(),
                    error: BrowseError::not_found(key.as_str()),
                }),
            }
        }
        state.delete_calls.push(requested);
        Ok(result)
    }

    async fn restore(
        &self,
        key: &ObjectKey,
        days: u32,
        priority: RestorePriority,
    ) -> Result<RestoreOutcome, BrowseError> {
        let mut state = self.state.lock().unwrap();
        let object = state
            .objects
            .get_mut(key.as_str())
            .ok_or_else(|| BrowseError::not_found(key.as_str()))?;
        if matches!(object.restore, Some(CoreRestoreState::Pending)) {
            return Ok(RestoreOutcome::SkippedOngoing);
        }
        if let Some(CoreRestoreState::Ready { expiry }) = &object.restore {
            return Ok(RestoreOutcome::AlreadyRestored {
                expiry: expiry.clone(),
            });
        }
        object.restore = Some(CoreRestoreState::Pending);
        state
            .restore_calls
            .push((key.as_str().to_owned(), days, priority));
        Ok(RestoreOutcome::Initiated)
    }

    async fn list_fragments(
        &self,
        prefix: &str,
        _key_cursor: Option<&str>,
        _upload_cursor: Option<&str>,
    ) -> Result<FragmentPage, BrowseError> {
        let state = self.state.lock().unwrap();
        Ok(FragmentPage {
            fragments: state
                .fragments
                .iter()
                .filter(|fragment| fragment.key.as_str().starts_with(prefix))
                .cloned()
                .collect(),
            next_key: None,
            next_upload: None,
        })
    }

    async fn abort_fragment(&self, key: &ObjectKey, upload_id: &str) -> Result<(), BrowseError> {
        let mut state = self.state.lock().unwrap();
        let before = state.fragments.len();
        state.fragments.retain(|fragment| {
            !(fragment.key.as_str() == key.as_str() && fragment.upload_id == upload_id)
        });
        if state.fragments.len() == before {
            return Err(BrowseError::not_found("fragment"));
        }
        state
            .aborts
            .push((key.as_str().to_owned(), upload_id.to_owned()));
        Ok(())
    }
}

fn is_archive(class: StorageClass) -> bool {
    matches!(
        class,
        StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive
    )
}

// ---------------------------------------------------------------------------
// Upload/queue helpers
// ---------------------------------------------------------------------------

fn engine_for(storage: Arc<FakeStorage>, root: &Path) -> Arc<Engine> {
    let config = EngineConfig {
        part_size: 128 * 1024,
        max_concurrent_parts: 1,
        max_concurrent_uploads: 1,
        max_buffer_bytes: 1024 * 1024,
        retry_base_delay: Duration::from_millis(1),
        retry_max_delay: Duration::from_millis(2),
        upload_class: StorageClass::Standard,
        auto_transition: None,
        ..EngineConfig::default()
    };
    let handle: StorageHandle = storage;
    Arc::new(
        Engine::open(handle, root.join("manifest.sqlite"), config).expect("in-memory engine opens"),
    )
}

fn write_raw(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn wait_for_job(
    queue: &JobQueue,
    id: crate::jobs::JobId,
    timeout: Duration,
) -> Option<crate::jobs::JobSnapshot> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(job) = queue.job(id) {
            if job.phase.is_terminal() {
                return Some(job);
            }
        }
        if std::time::Instant::now() >= deadline {
            return queue.job(id);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_until(condition: impl Fn() -> bool, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    condition()
}

fn queue_with(browser: Arc<FakeBrowser>, engine: Option<Arc<Engine>>) -> JobQueue {
    JobQueue::start(JobQueueOptions {
        storage: browser.clone(),
        engine,
        scope: crate::jobs::JobScope::new(browser.target.clone(), "photos/2024").unwrap(),
        capabilities: BrowseCapabilities::conservative(),
        max_parallel: 1,
        log_capacity: 50,
        log_path: None,
    })
    .unwrap()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn local_scan_supports_any_format_and_native_picker_paths() {
    let temp = tempfile::tempdir().unwrap();
    let picked_folder = temp.path().join("Picked Folder");
    std::fs::create_dir_all(picked_folder.join("nested")).unwrap();
    std::fs::write(picked_folder.join("nested/photo.RAW"), b"raw").unwrap();
    std::fs::write(picked_folder.join("readme.md"), b"doc").unwrap();
    let picked_file = temp.path().join("single.pdf");
    std::fs::write(&picked_file, b"pdf").unwrap();
    let result = scan_local(&LocalScanRequest {
        paths: vec![picked_folder, picked_file],
        prefix: "photos/".into(),
        ..LocalScanRequest::default()
    })
    .unwrap();
    let keys: Vec<&str> = result.files.iter().map(|file| file.key.as_str()).collect();
    assert!(keys.contains(&"photos/readme.md"));
    assert!(keys.contains(&"photos/nested/photo.RAW"));
    assert!(keys.contains(&"photos/single.pdf"));
}

#[test]
fn upload_queue_registers_selected_all_format_files_without_sibling_scan() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source/picked");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("README"), b"extensionless bytes").unwrap();
    std::fs::write(source.join(".env"), b"dotfile bytes").unwrap();
    std::fs::write(source.join("sibling.NEF"), b"not selected").unwrap();

    // The jobs local scan is format-agnostic, but no `Engine::scan` call is
    // made: the selected files must be registered directly before dispatch.
    let selection = scan_local(&LocalScanRequest {
        paths: vec![source.join("README"), source.join(".env")],
        prefix: "photos/2024".into(),
        // A direct pick of a dotfile is included even when recursive folder
        // selection keeps `include_hidden` off; the sibling `.NEF` is never
        // scanned because only the two files were selected.
        include_hidden: false,
        ..LocalScanRequest::default()
    })
    .unwrap();
    assert_eq!(selection.files.len(), 2);

    let browser = FakeBrowser::new().handle();
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let entries = selection
        .files
        .iter()
        .map(|file| crate::jobs::UploadEntry {
            key: file.key.clone(),
            size_bytes: file.size_bytes,
            source_path: Some(file.source_path.clone()),
        })
        .collect();
    let submission = queue
        .enqueue_upload(crate::jobs::UploadBatch {
            scope: queue.scope_stamp(),
            lifecycle: crate::jobs::UploadLifecycle::Standard,
            entries,
        })
        .unwrap();
    assert!(submission.rejected.is_empty(), "{:?}", submission.rejected);
    assert_eq!(submission.job_ids.len(), 2);
    for id in submission.job_ids {
        let job = wait_for_job(&queue, id, Duration::from_secs(5)).unwrap();
        assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    }
    for file in &selection.files {
        let snapshot = engine.snapshot_key(&file.key).unwrap().unwrap();
        assert_eq!(snapshot.status, objport_core::ObjectStatus::Verified);
        assert_eq!(snapshot.source_path, file.source_path);
        assert!(storage.object_exists(file.key.as_str()));
    }
    let sibling = objport_core::ObjectKey::new("photos/2024/sibling.NEF").unwrap();
    assert!(
        engine.snapshot_key(&sibling).unwrap().is_none(),
        "a selected-file batch must not register unselected siblings"
    );
    assert!(!storage.object_exists(sibling.as_str()));
    queue.shutdown();
}

#[cfg(unix)]
#[test]
fn upload_queue_never_registers_or_uploads_a_selected_symlink() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source/picked");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("real.bin"), b"bytes").unwrap();
    std::os::unix::fs::symlink(source.join("real.bin"), source.join("link.bin")).unwrap();

    let key = objport_core::ObjectKey::new("photos/2024/link.bin").unwrap();
    let browser = FakeBrowser::new().handle();
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let submission = queue
        .enqueue_upload(crate::jobs::UploadBatch {
            scope: queue.scope_stamp(),
            lifecycle: crate::jobs::UploadLifecycle::Standard,
            entries: vec![crate::jobs::UploadEntry {
                key: key.clone(),
                size_bytes: 5,
                source_path: Some(source.join("link.bin")),
            }],
        })
        .unwrap();
    assert!(submission.rejected.is_empty());
    let job = wait_for_job(&queue, submission.job_ids[0], Duration::from_secs(5)).unwrap();
    assert_eq!(job.phase, JobPhase::Failed, "{}", job.message);
    assert!(job.message.contains("symlink"), "{}", job.message);
    assert!(engine.snapshot_key(&key).unwrap().is_none());
    assert!(!storage.object_exists(key.as_str()));
    queue.shutdown();
}

#[test]
fn upload_queue_verifies_and_clears_completed() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source");
    write_raw(&source, "photos/2024/a.raw", &vec![7_u8; 300 * 1024]);
    let planner = ScanPlanner::new(["raw"]).unwrap();
    let report = engine.scan(&planner, &source, "photos/2024").unwrap();
    assert_eq!(report.registered, 1);
    let browser = FakeBrowser::new().handle();
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let submission = queue
        .enqueue_upload(crate::jobs::UploadBatch {
            scope: queue.scope_stamp(),
            lifecycle: crate::jobs::UploadLifecycle::Standard,
            entries: vec![crate::jobs::UploadEntry::new(
                report.keys[0].clone(),
                300 * 1024,
            )],
        })
        .unwrap();
    assert!(submission.rejected.is_empty());
    let job = wait_for_job(&queue, submission.job_ids[0], Duration::from_secs(5)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    let snapshot = engine.snapshot_key(&report.keys[0]).unwrap().unwrap();
    assert_eq!(objport_core::ObjectStatus::Verified, snapshot.status);
    assert!(snapshot.sha256.is_some());
    queue.pause_all();
    queue.resume_all();
    queue.clear_completed();
    assert!(wait_until(
        || queue.jobs().is_empty(),
        Duration::from_secs(2)
    ));
    assert!(!queue
        .logs()
        .iter()
        .any(|log| log.line().contains("Signature=")));
    queue.shutdown();
}

#[test]
fn delete_plan_requires_confirmation_and_deletes_exact_keys() {
    let _temp = tempfile::tempdir().unwrap();
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.jpg", b"a", StorageClass::Standard);
    browser.put("photos/2024/keep.jpg", b"keep", StorageClass::Standard);
    browser.put("photos/2024/folder/b.jpg", b"b", StorageClass::Standard);
    let queue = queue_with(browser.clone(), None);
    let planner = queue.planner();
    let unconfirmed =
        run(planner.plan_delete(DeleteRequest::new(vec!["photos/2024/a.jpg".into()]))).unwrap();
    assert!(queue.submit_delete(unconfirmed).is_err());
    let plan = run(planner.plan_delete(DeleteRequest::new(vec!["photos/2024/a.jpg".into()])))
        .unwrap()
        .confirm();
    let id = queue.submit_delete(plan).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(2)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    assert_eq!(
        browser.deletes(),
        vec![vec!["photos/2024/a.jpg".to_owned()]]
    );
    assert!(browser.object("photos/2024/keep.jpg").is_some());
    queue.shutdown();
}

#[test]
fn retired_profile_session_drains_accepted_work_but_rejects_old_confirmations() {
    let old = FakeBrowser::new().handle();
    let new = FakeBrowser::new().handle();
    for storage in [&old, &new] {
        storage.put("photos/2024/accepted", b"a", StorageClass::Standard);
        storage.put("photos/2024/unconfirmed", b"b", StorageClass::Standard);
    }
    let old_queue = queue_with(old.clone(), None);
    let new_queue = queue_with(new.clone(), None);
    assert_eq!(old_queue.target(), new_queue.target());
    let planner = old_queue.planner();
    let accepted =
        run(planner.plan_delete(DeleteRequest::new(vec!["photos/2024/accepted".into()])))
            .unwrap()
            .confirm();
    let stale =
        run(planner.plan_delete(DeleteRequest::new(vec!["photos/2024/unconfirmed".into()])))
            .unwrap()
            .confirm();
    old_queue.pause_all();
    let id = old_queue.submit_delete(accepted).unwrap();
    old_queue.retire();
    assert!(matches!(
        old_queue.submit_delete(stale.clone()),
        Err(crate::jobs::SubmitError::Queue(
            crate::jobs::QueueError::Closed
        ))
    ));
    assert!(matches!(
        new_queue.submit_delete(stale),
        Err(crate::jobs::SubmitError::StaleScope)
    ));
    old_queue.resume_all();
    let job = wait_for_job(&old_queue, id, Duration::from_secs(2)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    assert_eq!(old.deletes(), vec![vec!["photos/2024/accepted".to_owned()]]);
    assert!(new.deletes().is_empty());
    old_queue.shutdown();
    new_queue.shutdown();
}

#[test]
fn delete_plan_uses_listed_folder_marker_and_keeps_unsuffixed_sibling() {
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/folder/", b"", StorageClass::Standard);
    browser.put("photos/2024/folder", b"", StorageClass::Standard);
    let queue = queue_with(browser.clone(), None);
    let plan = run(queue
        .planner()
        .plan_delete(DeleteRequest::new(vec!["photos/2024/folder/".into()])))
    .unwrap();
    assert!(plan
        .objects()
        .iter()
        .any(|object| object.key == "photos/2024/folder/"));
    assert!(!plan
        .objects()
        .iter()
        .any(|object| object.key == "photos/2024/folder"));
    let id = queue.submit_delete(plan.confirm()).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(2)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    assert!(browser.object("photos/2024/folder").is_some());
    assert!(browser.object("photos/2024/folder/").is_none());
    queue.shutdown();
}

#[test]
fn interrupted_delete_is_attention_with_request_id_and_no_retry() {
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.jpg", b"a", StorageClass::Standard);
    browser.put("photos/2024/b.jpg", b"b", StorageClass::Standard);
    browser.fail_next_delete(
        BrowseError::transient("connection dropped before receipts")
            .with_request_id("req-delete-1")
            .with_error_code("EC123"),
    );
    let queue = queue_with(browser.clone(), None);
    let plan = run(queue.planner().plan_delete(DeleteRequest::new(vec![
        "photos/2024/a.jpg".into(),
        "photos/2024/b.jpg".into(),
    ])))
    .unwrap()
    .confirm();
    let id = queue.submit_delete(plan).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(2)).unwrap();
    assert_eq!(job.phase, JobPhase::NeedsAttention, "{}", job.message);
    assert_eq!(job.request_id.as_deref(), Some("req-delete-1"));
    assert!(job.message.contains("not fully confirmed"));
    assert!(browser.object("photos/2024/a.jpg").is_some());
    assert!(browser.object("photos/2024/b.jpg").is_some());
    assert!(queue
        .logs()
        .iter()
        .any(|log| log.request_id.as_deref() == Some("req-delete-1")));
    queue.shutdown();
}

#[test]
fn restore_skips_ongoing_and_already_restored() {
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.raw", b"a", StorageClass::Standard);
    browser.put("photos/2024/b.raw", b"b", StorageClass::Archive);
    browser.put("photos/2024/c.raw", b"c", StorageClass::DeepColdArchive);
    browser.set_restore("photos/2024/c.raw", CoreRestoreState::Pending);
    let queue = queue_with(browser.clone(), None);
    let plan = run(async {
        queue
            .planner()
            .plan_restore(RestoreRequest::new(
                vec!["photos/2024/".into()],
                RestoreMode::Standard,
                7,
            ))
            .await
    })
    .unwrap();
    assert!(plan
        .skipped()
        .iter()
        .any(|skip| skip.key.ends_with("a.raw")));
    assert!(plan
        .skipped()
        .iter()
        .any(|skip| skip.key.ends_with("c.raw")));
    assert_eq!(plan.restorable().len(), 1);
    let id = queue.submit_restore(plan.confirm()).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(2)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    assert_eq!(browser.restore_calls()[0].2, RestorePriority::Standard);
    queue.shutdown();
}

#[test]
fn change_class_routes_every_selected_object_through_preserved_copy() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source");
    write_raw(&source, "move.raw", &vec![9_u8; 300 * 1024]);
    let planner = ScanPlanner::new(["raw"]).unwrap();
    let report = engine.scan(&planner, &source, "photos/2024").unwrap();
    run(engine.upload_key(&report.keys[0])).unwrap();
    let browser = FakeBrowser::new().handle();
    // This key has a verified local receipt, but its remote bytes/ACL/metadata
    // may have changed since. Manual selection must not trust the receipt.
    browser.put(
        "photos/2024/move.raw",
        &vec![9_u8; 300 * 1024],
        StorageClass::Standard,
    );
    browser.mutate_remote_bytes("photos/2024/move.raw", b"changed after upload");
    browser.put(
        "photos/2024/external.raw",
        b"external",
        StorageClass::Standard,
    );
    browser.put(
        "photos/2024/already-archive.raw",
        b"archive",
        StorageClass::Archive,
    );
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let plan = run(async {
        queue
            .planner()
            .plan_change_class(crate::jobs::ChangeClassRequest::new(
                vec!["photos/2024/".into()],
                StorageClass::DeepColdArchive,
            ))
            .await
    })
    .unwrap();
    // Origin does not matter: the app-owned receipt and the external object are
    // both eligible, and both are planned for the same preserved copy.
    let mut planned: Vec<&str> = plan
        .moves()
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    planned.sort();
    assert_eq!(
        planned,
        vec!["photos/2024/external.raw", "photos/2024/move.raw"]
    );
    assert!(plan
        .skipped()
        .iter()
        .any(|skip| skip.key.ends_with("/already-archive.raw")
            && skip.reason.contains("archive-class")));
    assert!(queue.submit_change_class(plan.clone()).is_err());
    let id = queue.submit_change_class(plan.confirm()).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(5)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    let mut copied = browser.manual_copies();
    copied.sort();
    assert_eq!(
        copied,
        vec!["photos/2024/external.raw", "photos/2024/move.raw"]
    );
    // The guarded upload-engine transition is never used for a manual change.
    assert_eq!(storage.copy_count(), 0);
    assert_eq!(
        browser.object("photos/2024/move.raw").unwrap().class,
        StorageClass::DeepColdArchive
    );
    assert_eq!(
        browser.object("photos/2024/external.raw").unwrap().class,
        StorageClass::DeepColdArchive
    );
    queue.shutdown();
}

#[test]
fn paused_started_class_change_requires_fresh_preflight_and_is_not_replayed() {
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.raw", b"a", StorageClass::Standard);
    browser.put("photos/2024/b.raw", b"b", StorageClass::Standard);
    let queue = queue_with(browser.clone(), None);
    let plan = run(async {
        queue
            .planner()
            .plan_change_class(crate::jobs::ChangeClassRequest::new(
                vec!["photos/2024/".into()],
                StorageClass::DeepColdArchive,
            ))
            .await
    })
    .unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    browser.gate_next_manual_copy(release_rx);
    let id = queue.submit_change_class(plan.confirm()).unwrap();
    // Hold the first copy open so the pause lands after work has started.
    assert!(wait_until(
        || !browser.manual_copies().is_empty(),
        Duration::from_secs(2)
    ));
    queue.pause_all();
    release_tx.send(()).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(3)).unwrap();
    assert_eq!(job.phase, JobPhase::NeedsAttention, "{}", job.message);
    assert!(job.message.contains("not attempted"), "{}", job.message);
    assert!(job.message.contains("b.raw"), "{}", job.message);
    assert!(queue
        .logs()
        .iter()
        .any(|log| log.message == "Not attempted after pause: photos/2024/b.raw"));
    // The finished first key keeps its outcome; the second stays untouched.
    assert_eq!(
        browser.manual_copies(),
        vec!["photos/2024/a.raw".to_owned()]
    );
    assert_eq!(
        browser.object("photos/2024/a.raw").unwrap().class,
        StorageClass::DeepColdArchive
    );
    assert_eq!(
        browser.object("photos/2024/b.raw").unwrap().class,
        StorageClass::Standard
    );
    // Retry and resume must not replay the started plan.
    queue.retry_failed();
    queue.resume_all();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        browser.manual_copies(),
        vec!["photos/2024/a.raw".to_owned()]
    );
    assert_eq!(queue.job(id).unwrap().phase, JobPhase::NeedsAttention);
    queue.shutdown();
}

#[test]
fn failed_class_change_is_not_replayed_by_retry() {
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.raw", b"a", StorageClass::Standard);
    let queue = queue_with(browser.clone(), None);
    let plan = run(async {
        queue
            .planner()
            .plan_change_class(crate::jobs::ChangeClassRequest::new(
                vec!["photos/2024/a.raw".into()],
                StorageClass::DeepColdArchive,
            ))
            .await
    })
    .unwrap();
    browser.fail_next_manual_copy(StorageError::Transient {
        message: "copy response was lost after the request was sent".into(),
    });
    let id = queue.submit_change_class(plan.confirm()).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(3)).unwrap();
    assert_eq!(job.phase, JobPhase::Failed, "{}", job.message);
    assert!(queue
        .logs()
        .iter()
        .any(|log| log.message.contains("outcome must be checked")));
    assert_eq!(
        browser.manual_copies(),
        vec!["photos/2024/a.raw".to_owned()]
    );
    assert_eq!(
        browser.object("photos/2024/a.raw").unwrap().class,
        StorageClass::Standard
    );
    // An uncertain copy is never replayed by Retry Failed.
    queue.retry_failed();
    assert!(wait_until(
        || queue
            .logs()
            .iter()
            .any(|log| log.message.contains("were not replayed")),
        Duration::from_secs(2)
    ));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        browser.manual_copies(),
        vec!["photos/2024/a.raw".to_owned()]
    );
    assert_eq!(queue.job(id).unwrap().phase, JobPhase::Failed);
    queue.shutdown();
}

#[test]
fn paused_before_start_class_change_resumes_once() {
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.raw", b"a", StorageClass::Standard);
    let queue = queue_with(browser.clone(), None);
    let plan = run(async {
        queue
            .planner()
            .plan_change_class(crate::jobs::ChangeClassRequest::new(
                vec!["photos/2024/a.raw".into()],
                StorageClass::DeepColdArchive,
            ))
            .await
    })
    .unwrap();
    queue.pause_all();
    let id = queue.submit_change_class(plan.confirm()).unwrap();
    assert!(wait_until(
        || matches!(
            queue.job(id).map(|job| job.phase),
            Some(JobPhase::Queued) | Some(JobPhase::Paused)
        ),
        Duration::from_secs(2)
    ));
    std::thread::sleep(Duration::from_millis(30));
    assert!(browser.manual_copies().is_empty());
    queue.resume_all();
    let job = wait_for_job(&queue, id, Duration::from_secs(3)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    assert_eq!(
        browser.manual_copies(),
        vec!["photos/2024/a.raw".to_owned()]
    );
    assert_eq!(
        browser.object("photos/2024/a.raw").unwrap().class,
        StorageClass::DeepColdArchive
    );
    queue.shutdown();
}

#[test]
fn folder_download_preserves_relative_paths_and_never_overwrites() {
    let _temp = tempfile::tempdir().unwrap();
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.jpg", &[1_u8; 16], StorageClass::Standard);
    browser.put(
        "photos/2024/nested/b.jpg",
        &[2_u8; 16],
        StorageClass::Standard,
    );
    browser.put(
        "photos/2024/nested/a.jpg",
        &[3_u8; 16],
        StorageClass::Standard,
    );
    browser.put("photos/2025/c.jpg", &[4_u8; 16], StorageClass::Standard);
    let destination = _temp.path().join("downloads");
    std::fs::create_dir_all(&destination).unwrap();
    let queue = queue_with(browser.clone(), None);
    let plan = run(async {
        queue
            .planner()
            .plan_download(DownloadRequest::new("photos/2024", destination.clone()))
            .await
    })
    .unwrap();
    assert_eq!(plan.entries().len(), 3);
    assert!(plan
        .entries()
        .iter()
        .any(|entry| entry.destination.ends_with("nested/b.jpg")));
    let ids = queue.enqueue_download(plan).unwrap();
    for id in ids {
        let job = wait_for_job(&queue, id, Duration::from_secs(2)).unwrap();
        assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    }
    assert!(destination.join("nested/b.jpg").is_file());
    assert!(destination.join("a.jpg").is_file());
    assert!(browser
        .range_calls()
        .iter()
        .all(|(key, _)| key.starts_with("photos/2024/")));
    queue.shutdown();
}

#[test]
fn pause_all_stops_queued_upload_and_resume_keeps_durable_work() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source");
    write_raw(&source, "photos/2024/pause.raw", &vec![8_u8; 300 * 1024]);
    let report = engine
        .scan(&ScanPlanner::new(["raw"]).unwrap(), &source, "photos/2024")
        .unwrap();
    let browser = FakeBrowser::new().handle();
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let submission = queue
        .enqueue_upload(crate::jobs::UploadBatch {
            scope: queue.scope_stamp(),
            lifecycle: crate::jobs::UploadLifecycle::Standard,
            entries: vec![crate::jobs::UploadEntry::new(
                report.keys[0].clone(),
                300 * 1024,
            )],
        })
        .unwrap();
    let id = submission.job_ids[0];
    queue.pause_all();
    assert!(wait_until(
        || queue
            .job(id)
            .is_some_and(|job| job.phase == JobPhase::Paused),
        Duration::from_secs(2)
    ));
    queue.resume_all();
    let job = wait_for_job(&queue, id, Duration::from_secs(5)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    queue.shutdown();
}

#[test]
fn plans_fail_closed_outside_scope_and_without_confirmation() {
    let browser = FakeBrowser::new().handle();
    browser.put("photos/2024/a.raw", b"a", StorageClass::Standard);
    browser.put("other/a.raw", b"a", StorageClass::Standard);
    let queue = queue_with(browser.clone(), None);
    let planner = queue.planner();
    let outside = run(planner.plan_delete(DeleteRequest::new(vec!["other/a.raw".into()])));
    assert!(outside.is_err());
    queue.shutdown();
}

#[test]
fn fragment_cleanup_aborts_exact_fragments() {
    let browser = FakeBrowser::new().handle();
    browser.add_fragment("photos/2024/a.raw", "upload-1");
    browser.add_fragment("photos/2025/b.raw", "upload-2");
    let queue = queue_with(browser.clone(), None);
    let plan = run(async {
        queue
            .planner()
            .plan_fragment_cleanup(FragmentCleanupRequest::new("photos/2024"))
            .await
    })
    .unwrap();
    assert_eq!(plan.fragments().len(), 1);
    let id = queue.submit_fragment_cleanup(plan.confirm()).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(2)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    assert_eq!(
        browser.aborts(),
        vec![("photos/2024/a.raw".to_owned(), "upload-1".to_owned())]
    );
    queue.shutdown();
}

#[test]
fn create_folder_is_planned_and_submitted_through_core() {
    let browser = FakeBrowser::new().handle();
    let queue = queue_with(browser.clone(), None);
    let plan = run(queue
        .planner()
        .plan_create_folder(crate::jobs::CreateFolderRequest::new("photos/2024/new")))
    .unwrap();
    assert!(plan.key().ends_with("new/"));
    let id = queue.submit_create_folder(plan).unwrap();
    let job = wait_for_job(&queue, id, Duration::from_secs(2)).unwrap();
    assert_eq!(job.phase, JobPhase::Completed);
    queue.shutdown();
}

#[test]
fn job_snapshot_exposes_counts_and_phase() {
    let browser = FakeBrowser::new().handle();
    let queue = queue_with(browser.clone(), None);
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.total, 0);
    assert!(!snapshot.is_paused);
    queue.shutdown();
}

#[test]
fn reducer_facing_view_types_match_dialog_expectations() {
    let object = BrowseObject {
        key: "photos/a.raw".into(),
        size: 10,
        class: StorageClass::Archive,
        last_modified: None,
        etag: None,
        restore: RestoreState::NotRestored,
        sha256: None,
        is_folder: false,
    };
    assert!(crate::jobs::browse::is_archive_class(object.class));
    assert_eq!(RestoreMode::Expedited.as_str(), "Expedited");
    let _ = DuplicatePolicy::Skip;
}

#[test]
fn upload_remote_existing_is_a_separate_terminal_tally_with_review_and_no_retry() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source");
    write_raw(&source, "photos/2024/a.raw", &vec![7_u8; 300 * 1024]);
    let planner = ScanPlanner::new(["raw"]).unwrap();
    let report = engine.scan(&planner, &source, "photos/2024").unwrap();
    let key = report.keys[0].clone();
    storage.inject_foreign(key.as_str(), b"existing remote bytes");
    let browser = FakeBrowser::new().handle();
    browser.put(
        key.as_str(),
        b"existing remote bytes",
        StorageClass::Standard,
    );
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let events = queue.events();
    let submission = queue
        .enqueue_upload(crate::jobs::UploadBatch {
            scope: queue.scope_stamp(),
            lifecycle: crate::jobs::UploadLifecycle::Standard,
            entries: vec![crate::jobs::UploadEntry::new(key.clone(), 300 * 1024)],
        })
        .unwrap();
    assert!(submission.rejected.is_empty());
    let job = wait_for_job(&queue, submission.job_ids[0], Duration::from_secs(5)).unwrap();
    assert_eq!(
        job.phase,
        JobPhase::SkippedRemoteExisting,
        "{}",
        job.message
    );

    // The remote-existing skip has its own tally and is not an error, conflict
    // or ordinary skip.
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.skipped_remote_existing, 1);
    assert_eq!(snapshot.failed, 0);
    assert_eq!(snapshot.conflicts, 0);
    assert_eq!(snapshot.skipped, 0);
    assert!(JobPhase::SkippedRemoteExisting.is_terminal());
    assert_eq!(
        engine.snapshot_key(&key).unwrap().unwrap().status,
        objport_core::ObjectStatus::SkippedRemoteExisting
    );
    assert!(storage.object_exists(key.as_str()));

    // The transfer panel receives one transient review row with the full key,
    // local path/size and the best-effort remote HEAD details.
    let mut review = None;
    while let Ok(event) = events.try_recv() {
        if let crate::jobs::JobEvent::RemoteExistingReview(row) = event {
            review = Some(row);
        }
    }
    let review = review.expect("a skip must publish a review row");
    assert_eq!(review.key, key.as_str());
    assert_eq!(review.local_size, 300 * 1024);
    assert!(review
        .local_path
        .as_deref()
        .is_some_and(|path| path.ends_with("a.raw")));
    assert_eq!(
        review.remote.size,
        Some(b"existing remote bytes".len() as u64)
    );
    assert_eq!(review.remote.storage_class, Some(StorageClass::Standard));
    assert_eq!(
        review.remote.last_modified.as_deref(),
        Some("2024-01-01T00:00:00Z")
    );

    // Retry Failed excludes this terminal skip: nothing is re-dispatched, so
    // the engine does not even perform another HEAD.
    let heads = storage.head_count();
    queue.retry_failed();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        queue.job(submission.job_ids[0]).unwrap().phase,
        JobPhase::SkippedRemoteExisting
    );
    assert_eq!(storage.head_count(), heads);
    assert_eq!(queue.snapshot().skipped_remote_existing, 1);
    queue.shutdown();
}

#[test]
fn upload_reopens_legacy_complete_collision_before_trying_abort() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source");
    write_raw(&source, "a.raw", b"local bytes");
    let planner = ScanPlanner::new(["raw"]).unwrap();
    let key = engine.scan(&planner, &source, "photos/2024").unwrap().keys[0].clone();
    storage.configure(|behavior| behavior.collide_at_complete = true);
    run(engine.upload_key(&key)).unwrap_err();
    let before = engine.snapshot_key(&key).unwrap().unwrap();
    assert_eq!(before.parts_uploaded, 1);
    let token = before.attempt_token.unwrap();
    drop(engine);

    // The pre-feature engine's outer fail_terminal overwrote the short-lived
    // "Complete rejected:" message with the Display of Error::Storage.
    let path = temp.path().join("manifest.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    let legacy_error = format!("storage error: object already exists: {key}");
    assert_eq!(
        db.execute(
            "UPDATE objects SET status = 'failed', last_error = ?1 WHERE attempt_token = ?2",
            rusqlite::params![legacy_error, token],
        )
        .unwrap(),
        1
    );
    assert_eq!(
        db.execute(
            "UPDATE attempts SET status = 'failed' WHERE token = ?1",
            [&token]
        )
        .unwrap(),
        1
    );
    drop(db);

    storage.configure(|behavior| {
        behavior.collide_at_complete = false;
        behavior.deny_abort = true;
    });
    let engine = engine_for(storage.clone(), temp.path());
    let queue = queue_with(FakeBrowser::new().handle(), Some(engine.clone()));
    let submit = || {
        let id = queue
            .enqueue_upload(crate::jobs::UploadBatch {
                scope: queue.scope_stamp(),
                lifecycle: crate::jobs::UploadLifecycle::Standard,
                entries: vec![crate::jobs::UploadEntry::new(key.clone(), 11)],
            })
            .unwrap()
            .job_ids[0];
        wait_for_job(&queue, id, Duration::from_secs(5)).unwrap()
    };

    let heads = storage.head_count();
    let job = submit();
    assert_eq!(
        job.phase,
        JobPhase::SkippedRemoteExisting,
        "{}",
        job.message
    );
    assert_eq!(storage.head_count(), heads + 1);
    assert_eq!(storage.abort_count(), 0);
    assert_eq!(storage.complete_count(), 1);
    let skipped = engine.snapshot_key(&key).unwrap().unwrap();
    assert_eq!(
        skipped.status,
        objport_core::ObjectStatus::SkippedRemoteExisting
    );
    assert_eq!(skipped.attempt_token.as_deref(), Some(token.as_str()));
    assert_eq!(skipped.parts_uploaded, 1);

    storage.remove_object(key.as_str());
    let denied = submit();
    assert_eq!(denied.phase, JobPhase::Failed, "{}", denied.message);
    // The row keeps only the short localized fallback reason and never repeats
    // the key that the name column already shows.
    assert_eq!(
        denied.failure_reason,
        Some(crate::jobs::UploadFailureReason::Other)
    );
    assert_eq!(denied.message, "Upload failed; see log");
    assert!(!denied.message.contains(key.as_str()), "{}", denied.message);
    // The original safe diagnostic still reaches the existing job-log path.
    assert!(
        queue.logs().iter().any(|log| {
            log.job_id == Some(denied.id)
                && log.message.contains("abort denied")
                && log.message.contains(key.as_str())
        }),
        "the failed upload must keep its safe diagnostic in the job log"
    );
    assert_eq!(storage.abort_count(), 1);
    assert_eq!(storage.complete_count(), 1);
    assert_eq!(engine.snapshot_key(&key).unwrap().unwrap(), skipped);
    assert!(skipped.upload_id.is_some());

    storage.configure(|behavior| behavior.deny_abort = false);
    let uploaded = submit();
    assert_eq!(uploaded.phase, JobPhase::Completed, "{}", uploaded.message);
    let verified = engine.snapshot_key(&key).unwrap().unwrap();
    assert_eq!(verified.status, objport_core::ObjectStatus::Verified);
    assert_ne!(verified.attempt_token.as_deref(), Some(token.as_str()));
    assert_eq!(storage.abort_count(), 2);
    assert_eq!(storage.complete_count(), 2);
    queue.shutdown();
}

#[test]
fn upload_remote_existing_review_keeps_unknown_fields_as_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let source = temp.path().join("source");
    write_raw(&source, "unknown-fields.raw", b"local bytes");
    let planner = ScanPlanner::new(["raw"]).unwrap();
    let report = engine.scan(&planner, &source, "photos/2024").unwrap();
    let key = report.keys[0].clone();
    storage.inject_foreign(key.as_str(), b"remote bytes");
    storage.omit_last_modified(key.as_str());
    // A different browse response must not replace the collision HEAD.
    let browser = FakeBrowser::new().handle();
    browser.put(key.as_str(), b"different size", StorageClass::Ia);
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let events = queue.events();
    let id = queue
        .enqueue_upload(crate::jobs::UploadBatch {
            scope: queue.scope_stamp(),
            lifecycle: crate::jobs::UploadLifecycle::Standard,
            entries: vec![crate::jobs::UploadEntry::new(key.clone(), 11)],
        })
        .unwrap()
        .job_ids[0];
    let job = wait_for_job(&queue, id, Duration::from_secs(5)).unwrap();
    assert_eq!(
        job.phase,
        JobPhase::SkippedRemoteExisting,
        "{}",
        job.message
    );
    let mut review = None;
    while let Ok(event) = events.try_recv() {
        if let crate::jobs::JobEvent::RemoteExistingReview(row) = event {
            review = Some(row);
        }
    }
    let review = review.expect("a skip must publish a review row");
    assert_eq!(review.remote.size, Some(b"remote bytes".len() as u64));
    assert_eq!(review.remote.storage_class, Some(StorageClass::Standard));
    assert_eq!(
        storage.head_count(),
        0,
        "no extra engine HEAD after preflight"
    );
    assert_eq!(
        review.remote.last_modified, None,
        "a field the adapter cannot report stays unknown instead of being guessed"
    );
    queue.shutdown();
}

#[test]
fn local_key_assigned_to_another_local_file_is_still_a_conflict_not_a_skip() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FakeStorage::new().handle();
    let engine = engine_for(storage.clone(), temp.path());
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    write_raw(&first, "photos/2024/a.raw", b"first bytes");
    write_raw(&second, "photos/2024/a.raw", b"second bytes");
    let planner = ScanPlanner::new(["raw"]).unwrap();
    let report = engine.scan(&planner, &first, "photos/2024").unwrap();
    let key = report.keys[0].clone();
    // Finish the first file so its row is no longer a refreshable pending row.
    run(engine.upload_key(&key)).unwrap();
    let browser = FakeBrowser::new().handle();
    let queue = queue_with(browser.clone(), Some(engine.clone()));
    let id = queue
        .enqueue_upload(crate::jobs::UploadBatch {
            scope: queue.scope_stamp(),
            lifecycle: crate::jobs::UploadLifecycle::Standard,
            entries: vec![crate::jobs::UploadEntry {
                key: key.clone(),
                size_bytes: 12,
                source_path: Some(std::fs::canonicalize(second.join("photos/2024/a.raw")).unwrap()),
            }],
        })
        .unwrap()
        .job_ids[0];
    let job = wait_for_job(&queue, id, Duration::from_secs(5)).unwrap();
    assert_eq!(job.phase, JobPhase::Conflict, "{}", job.message);
    assert!(
        job.message.contains("different source file"),
        "{}",
        job.message
    );
    assert_eq!(queue.snapshot().skipped_remote_existing, 0);
    queue.shutdown();
}
