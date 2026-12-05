// SPDX-License-Identifier: Apache-2.0
//! Focused pause/resume test for the app download worker.
//!
//! The fake stream yields one chunk and then stalls on a gate. Pausing must
//! stop that active download promptly at the chunk boundary, keep the
//! identity-bound `.part` pair, and resume with a ranged request from the
//! staged length. No OSS request, credential or real keychain is involved.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::stream;
use objport_core::browser::{
    BrowseError, BrowseStorage, DeleteBatchResult, DirectoryPage, DownloadResponse, DownloadStream,
    FragmentPage, ObjectDetails, ObjectEntry, RestoreOutcome, RestorePriority,
};
use objport_core::{
    AbortRequest, Checksum, CompleteRequest, CompletedMultipart, HeadObject, HeadRequest,
    InitiateRequest, InitiateResult, ListPartsPage, ListPartsRequest, ObjectKey, PrepareRequest,
    PreparedCreate, Storage, StorageClass, StorageError, Target, TransitionRequest,
    TransitionResult, UploadPartRequest, UploadedPart,
};

use crate::jobs::{
    BrowseCapabilities, DownloadRequest, JobPhase, JobQueue, JobQueueOptions, JobScope,
};

const KEY: &str = "photos/2024/a.bin";
const RELATIVE: &str = "a.bin";
const CHUNK: usize = 8;

fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime starts")
        .block_on(future)
}

fn wait_until(condition: impl Fn() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    condition()
}

fn wait_for_phase(
    queue: &JobQueue,
    id: crate::jobs::JobId,
    phase: JobPhase,
    timeout: Duration,
) -> bool {
    wait_until(
        || queue.job(id).is_some_and(|job| job.phase == phase),
        timeout,
    )
}

fn wait_for_terminal(queue: &JobQueue, id: crate::jobs::JobId, timeout: Duration) -> bool {
    wait_until(
        || queue.job(id).is_some_and(|job| job.phase.is_terminal()),
        timeout,
    )
}

struct FakeState {
    data: Arc<Vec<u8>>,
    etag: String,
    crc64_xz: Checksum,
    /// The first ranged request yields one chunk and then waits on `gate`.
    stall_once: bool,
    gate: Arc<tokio::sync::Notify>,
    get_offsets: Vec<u64>,
}

struct StallingBrowser {
    target: Target,
    state: Mutex<FakeState>,
}

impl StallingBrowser {
    fn new(data: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            target: Target::new("fake", "objport-test", "test-region").expect("valid target"),
            state: Mutex::new(FakeState {
                data: Arc::new(data.to_vec()),
                etag: "etag-photos/2024/a.bin".into(),
                crc64_xz: Checksum::crc64_xz(data),
                stall_once: true,
                gate: Arc::new(tokio::sync::Notify::new()),
                get_offsets: Vec::new(),
            }),
        })
    }

    fn target(&self) -> Target {
        self.target.clone()
    }

    fn get_offsets(&self) -> Vec<u64> {
        self.state.lock().unwrap().get_offsets.clone()
    }

    /// Let the stalled body continue. Used only when a test needs to prove
    /// that a quick pause/resume does not wedge the original stream.
    fn release(&self) {
        self.state.lock().unwrap().gate.notify_waiters();
    }
}

fn fake_details(state: &FakeState, key: &ObjectKey) -> ObjectDetails {
    ObjectDetails {
        key: key.clone(),
        size: state.data.len() as u64,
        etag: Some(state.etag.clone()),
        version_id: None,
        storage_class: StorageClass::Standard,
        crc64_xz: Some(state.crc64_xz.clone()),
        sha256: Some(Checksum::sha256(state.data.as_ref())),
        last_modified: Some("2026-12-03T00:00:00Z".into()),
        metadata: BTreeMap::new(),
        restore: None,
    }
}

fn body_for(
    data: Arc<Vec<u8>>,
    offset: u64,
    stall: bool,
    gate: Arc<tokio::sync::Notify>,
) -> futures_util::stream::BoxStream<'static, Result<Vec<u8>, BrowseError>> {
    let remaining: Arc<Vec<u8>> = Arc::new(data[offset as usize..].to_vec());
    Box::pin(stream::unfold(
        (0usize, stall, false),
        move |(index, stall, released)| {
            let remaining = remaining.clone();
            let gate = gate.clone();
            async move {
                if index >= remaining.len() {
                    return None;
                }
                if stall && index >= CHUNK && !released {
                    gate.notified().await;
                    let end = (index + CHUNK).min(remaining.len());
                    return Some((Ok(remaining[index..end].to_vec()), (end, stall, true)));
                }
                let end = (index + CHUNK).min(remaining.len());
                Some((Ok(remaining[index..end].to_vec()), (end, stall, released)))
            }
        },
    ))
}

#[async_trait]
impl Storage for StallingBrowser {
    fn target(&self) -> &Target {
        &self.target
    }

    async fn prepare_create(
        &self,
        _request: PrepareRequest<'_>,
    ) -> Result<PreparedCreate, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake streaming browser does not upload".into(),
        })
    }

    async fn initiate_multipart(
        &self,
        _request: InitiateRequest<'_>,
    ) -> Result<InitiateResult, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake streaming browser does not upload".into(),
        })
    }

    async fn upload_part(
        &self,
        _request: UploadPartRequest<'_>,
    ) -> Result<UploadedPart, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake streaming browser does not upload".into(),
        })
    }

    async fn list_parts(
        &self,
        _request: ListPartsRequest<'_>,
    ) -> Result<ListPartsPage, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake streaming browser does not upload".into(),
        })
    }

    async fn complete_multipart(
        &self,
        _request: CompleteRequest<'_>,
    ) -> Result<CompletedMultipart, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake streaming browser does not upload".into(),
        })
    }

    async fn abort_multipart(&self, _request: AbortRequest<'_>) -> Result<(), StorageError> {
        Err(StorageError::Unsupported {
            message: "fake streaming browser does not upload".into(),
        })
    }

    async fn head_object(&self, request: HeadRequest<'_>) -> Result<HeadObject, StorageError> {
        let state = self.state.lock().unwrap();
        Ok(HeadObject {
            key: request.key.clone(),
            size: state.data.len() as u64,
            class: StorageClass::Standard,
            identity: objport_core::ObjectIdentity {
                etag: Some(state.etag.clone()),
                version_id: None,
            },
            sha256: Some(Checksum::sha256(state.data.as_ref())),
            crc64_xz: Some(state.crc64_xz.clone()),
            attempt_token: None,
            last_modified: None,
        })
    }

    async fn copy_transition(
        &self,
        _request: TransitionRequest<'_>,
    ) -> Result<TransitionResult, StorageError> {
        Err(StorageError::Unsupported {
            message: "fake streaming browser does not change class".into(),
        })
    }
}

#[async_trait]
impl BrowseStorage for StallingBrowser {
    async fn list_dir(
        &self,
        prefix: &str,
        _delimiter: Option<&str>,
        _cursor: Option<&str>,
    ) -> Result<DirectoryPage, BrowseError> {
        let state = self.state.lock().unwrap();
        if !KEY.starts_with(prefix) {
            return Ok(DirectoryPage::default());
        }
        let key = ObjectKey::new(KEY).expect("fake key");
        Ok(DirectoryPage {
            objects: vec![ObjectEntry {
                key,
                size: state.data.len() as u64,
                last_modified: Some("2026-12-03T00:00:00Z".into()),
                etag: Some(state.etag.clone()),
                storage_class: StorageClass::Standard,
                restore: None,
            }],
            prefixes: Vec::new(),
            next: None,
        })
    }

    async fn get_range(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadResponse, BrowseError> {
        let state = self.state.lock().unwrap();
        if key.as_str() != KEY {
            return Err(BrowseError::not_found(key.as_str()));
        }
        if state.etag != etag {
            return Err(BrowseError::integrity("fake ETag changed"));
        }
        if offset > state.data.len() as u64 {
            return Err(BrowseError::range_invalid("offset past fake object"));
        }
        let data = state.data[offset as usize..].to_vec();
        let content_range = (offset > 0).then(|| {
            format!(
                "bytes {}-{}/{}",
                offset,
                state.data.len() - 1,
                state.data.len()
            )
        });
        Ok(DownloadResponse {
            content_length: data.len() as u64,
            data,
            etag: state.etag.clone(),
            crc64_xz: Some(state.crc64_xz.clone()),
            content_range,
            object_size: Some(state.data.len() as u64),
        })
    }

    async fn get_range_stream(
        &self,
        key: &ObjectKey,
        offset: u64,
        etag: &str,
    ) -> Result<DownloadStream, BrowseError> {
        let (data, stall, gate, crc64_xz, response_etag) = {
            let mut state = self.state.lock().unwrap();
            if key.as_str() != KEY {
                return Err(BrowseError::not_found(key.as_str()));
            }
            if state.etag != etag {
                return Err(BrowseError::integrity("fake ETag changed"));
            }
            if offset > state.data.len() as u64 {
                return Err(BrowseError::range_invalid("offset past fake object"));
            }
            state.get_offsets.push(offset);
            let stall = std::mem::replace(&mut state.stall_once, false);
            (
                state.data.clone(),
                stall,
                state.gate.clone(),
                state.crc64_xz.clone(),
                state.etag.clone(),
            )
        };
        let content_length = data.len() as u64 - offset;
        let content_range = if offset > 0 {
            Some(format!(
                "bytes {}-{}/{}",
                offset,
                data.len() - 1,
                data.len()
            ))
        } else {
            None
        };
        Ok(DownloadStream {
            http_status: if offset > 0 { 206 } else { 200 },
            etag: response_etag,
            crc64_xz: Some(crc64_xz),
            content_length,
            content_range,
            object_size: Some(data.len() as u64),
            body: body_for(data, offset, stall, gate),
        })
    }

    async fn head_details(&self, key: &ObjectKey) -> Result<ObjectDetails, BrowseError> {
        if key.as_str() != KEY {
            return Err(BrowseError::not_found(key.as_str()));
        }
        let state = self.state.lock().unwrap();
        Ok(fake_details(&state, key))
    }

    async fn create_folder(&self, _prefix: &str) -> Result<(), BrowseError> {
        Err(BrowseError::unsupported(
            "fake browser does not create folders",
        ))
    }

    async fn delete_object(&self, _key: &ObjectKey) -> Result<(), BrowseError> {
        Err(BrowseError::unsupported("fake browser does not delete"))
    }

    async fn delete_quiet(&self, _keys: &[ObjectKey]) -> Result<DeleteBatchResult, BrowseError> {
        Err(BrowseError::unsupported("fake browser does not delete"))
    }

    async fn restore(
        &self,
        _key: &ObjectKey,
        _days: u32,
        _priority: RestorePriority,
    ) -> Result<RestoreOutcome, BrowseError> {
        Err(BrowseError::unsupported("fake browser does not restore"))
    }

    async fn list_fragments(
        &self,
        _prefix: &str,
        _key_cursor: Option<&str>,
        _upload_cursor: Option<&str>,
    ) -> Result<FragmentPage, BrowseError> {
        Ok(FragmentPage::default())
    }

    async fn abort_fragment(&self, _key: &ObjectKey, _upload_id: &str) -> Result<(), BrowseError> {
        Err(BrowseError::unsupported(
            "fake browser does not abort fragments",
        ))
    }
}

fn queue_with(browser: Arc<StallingBrowser>) -> JobQueue {
    JobQueue::start(JobQueueOptions {
        storage: browser.clone(),
        engine: None,
        scope: JobScope::new(browser.target(), "photos/2024").expect("valid scope"),
        capabilities: BrowseCapabilities::conservative(),
        max_parallel: 1,
        log_capacity: 50,
        log_path: None,
    })
    .expect("queue starts")
}

fn start_download(queue: &JobQueue, destination: &std::path::Path) -> crate::jobs::JobId {
    let plan = run(queue.planner().plan_download(DownloadRequest::new(
        "photos/2024",
        destination.to_path_buf(),
    )))
    .expect("download plan");
    assert_eq!(plan.entries().len(), 1);
    let ids = queue.enqueue_download(plan).expect("download enqueued");
    ids[0]
}

#[test]
fn pause_stops_stalled_download_and_resume_continues_identity_bound_part() {
    let _temp = tempfile::tempdir().unwrap();
    let data = vec![b'0'; CHUNK * 4];
    let browser = StallingBrowser::new(&data);
    let queue = queue_with(browser.clone());
    let destination = _temp.path().join("downloads");
    std::fs::create_dir_all(&destination).unwrap();
    let id = start_download(&queue, &destination);

    let part = destination.join(format!("{RELATIVE}.part"));
    let meta = destination.join(format!("{RELATIVE}.part.meta"));
    let final_path = destination.join(RELATIVE);
    assert!(
        wait_until(
            || {
                browser.get_offsets().first() == Some(&0)
                    && std::fs::metadata(&part).is_ok_and(|m| m.len() >= CHUNK as u64)
                    && queue
                        .job(id)
                        .is_some_and(|job| job.phase == JobPhase::Downloading)
            },
            Duration::from_secs(3),
        ),
        "download did not reach the stalled body"
    );

    queue.pause_all();
    let paused = wait_for_phase(&queue, id, JobPhase::Paused, Duration::from_secs(3));
    if !paused {
        // Do not leave the test runtime stuck on the fake gate if the pause
        // path regressed; surface the actual job state below.
        browser.release();
    }
    let paused_job = queue.job(id).expect("job row exists");
    assert_eq!(paused_job.phase, JobPhase::Paused, "{}", paused_job.message);
    assert!(paused_job.message.contains("ranged-chunk boundary"));
    assert!(meta.is_file(), "identity metadata must survive pause");
    let staged = std::fs::read(&part).expect("staged part survives pause");
    assert!(!staged.is_empty());
    assert!(
        data.starts_with(&staged),
        "staged bytes are not a valid prefix"
    );
    assert!(
        !final_path.exists(),
        "pause must not publish the final name"
    );
    assert_eq!(browser.get_offsets(), vec![0]);

    queue.resume_all();
    assert!(
        wait_for_terminal(&queue, id, Duration::from_secs(5)),
        "resumed download did not finish"
    );
    let completed = queue.job(id).expect("job row exists");
    assert_eq!(
        completed.phase,
        JobPhase::Completed,
        "{}",
        completed.message
    );
    assert_eq!(std::fs::read(&final_path).unwrap(), data);
    assert!(!part.exists());
    assert!(!meta.exists());
    let offsets = browser.get_offsets();
    assert_eq!(
        offsets.len(),
        2,
        "expected one paused request and one resume"
    );
    assert_eq!(offsets[0], 0);
    assert_eq!(
        offsets[1],
        staged.len() as u64,
        "resume must continue from the staged prefix, not offset zero"
    );
    queue.shutdown();
}

#[test]
fn quick_pause_resume_does_not_wedge_or_corrupt_the_download() {
    let _temp = tempfile::tempdir().unwrap();
    let data = vec![b'1'; CHUNK * 4];
    let browser = StallingBrowser::new(&data);
    let queue = queue_with(browser.clone());
    let destination = _temp.path().join("downloads");
    std::fs::create_dir_all(&destination).unwrap();
    let id = start_download(&queue, &destination);
    let part = destination.join(format!("{RELATIVE}.part"));
    let final_path = destination.join(RELATIVE);

    assert!(
        wait_until(
            || {
                browser.get_offsets().first() == Some(&0)
                    && std::fs::metadata(&part).is_ok_and(|m| m.len() >= CHUNK as u64)
            },
            Duration::from_secs(3),
        ),
        "download did not reach the stalled body"
    );

    // Resume may arrive before or after the worker observes the pause. Both
    // paths must end in one completed file: the original stream continues, or
    // the paused spec is re-queued and resumes from the staged prefix.
    queue.pause_all();
    queue.resume_all();
    browser.release();

    assert!(
        wait_for_terminal(&queue, id, Duration::from_secs(5)),
        "quick pause/resume did not finish"
    );
    let job = queue.job(id).expect("job row exists");
    assert_eq!(job.phase, JobPhase::Completed, "{}", job.message);
    assert_eq!(std::fs::read(&final_path).unwrap(), data);
    assert!(!part.exists());
    assert!(!destination.join(format!("{RELATIVE}.part.meta")).exists());
    let offsets = browser.get_offsets();
    assert!(!offsets.is_empty());
    assert_eq!(offsets[0], 0);
    queue.shutdown();
}
