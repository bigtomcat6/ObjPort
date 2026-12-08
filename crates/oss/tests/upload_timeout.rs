// SPDX-License-Identifier: Apache-2.0
//! Loopback HTTP integration tests for multipart `UploadPart` deadlines.
//!
//! The real `oss-native-sdk` client and `OssStorage` adapter talk to a
//! synthetic loopback server. No test uses real credentials or contacts OSS.
//! The policies here are deliberately much smaller than the production
//! 60 s + 32 KiB/s rule; the deadline arithmetic is the same code path.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objport_core::{
    Checksum, Engine, EngineConfig, Event, ObjectKey, ObjectStatus, ScanPlanner, Storage as _,
    StorageClass, StorageError, StorageHandle, UploadPartRequest,
};
use objport_oss::{Credentials, OssConfig, OssStorage, UploadPartTimeoutPolicy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Barrier, Semaphore};

const BUCKET: &str = "objport-timeout-bucket";
const REGION: &str = "cn-hangzhou";

#[derive(Clone, Debug)]
struct RecordedHead {
    request_line: String,
    headers: Vec<(String, String)>,
    content_length: usize,
}

impl RecordedHead {
    fn method(&self) -> &str {
        self.request_line.split(' ').next().unwrap_or_default()
    }

    fn path(&self) -> &str {
        self.request_line.split(' ').nth(1).unwrap_or_default()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn response(status: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    let has_length = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    for (name, value) in headers {
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    if !has_length {
        out.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    out.push_str("connection: close\r\n\r\n");
    out.push_str(body);
    out
}

fn ok(headers: &[(&str, &str)], body: &str) -> String {
    response("200 OK", headers, body)
}

/// Read only the request head. Any body bytes that arrived in the same socket
/// read are returned so the caller decides whether to consume them.
async fn read_head(socket: &mut TcpStream) -> (RecordedHead, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.expect("read request headers");
        if read == 0 {
            panic!("connection closed before the request headers completed");
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
    };

    let head = String::from_utf8(buffer[..header_end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').expect("header line");
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().unwrap();
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    (
        RecordedHead {
            request_line,
            headers,
            content_length,
        },
        buffer[header_end..].to_vec(),
    )
}

async fn read_body(socket: &mut TcpStream, prefix: Vec<u8>, content_length: usize) -> Vec<u8> {
    let mut body = Vec::with_capacity(content_length);
    body.extend_from_slice(&prefix[..prefix.len().min(content_length)]);
    let mut chunk = [0u8; 4096];
    while body.len() < content_length {
        let read = socket.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        let take = read.min(content_length - body.len());
        body.extend_from_slice(&chunk[..take]);
    }
    body
}

/// Consume the body in small reads separated by a pause so the request takes
/// real wall-clock time above the policy base but below its derived deadline.
async fn read_body_slowly(
    socket: &mut TcpStream,
    prefix: Vec<u8>,
    content_length: usize,
    chunk: usize,
    pause: Duration,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(content_length);
    body.extend_from_slice(&prefix[..prefix.len().min(content_length)]);
    let mut scratch = vec![0u8; chunk.max(1)];
    while body.len() < content_length {
        let want = (content_length - body.len()).min(scratch.len());
        let read = socket.read(&mut scratch[..want]).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        body.extend_from_slice(&scratch[..read]);
        tokio::time::sleep(pause).await;
    }
    body
}

/// Slow body transfer capped by this attempt's own elapsed deadline.
///
/// A real client that times out at the deadline abandons its connection; the
/// provider stops receiving bytes for that part at that point, even if bytes
/// are still queued in the kernel. The fixture models that by stopping the
/// read at the deadline and releasing the single transfer lane, rather than
/// draining an already-cancelled body and delaying the retry behind it.
async fn read_body_slowly_until(
    socket: &mut TcpStream,
    prefix: Vec<u8>,
    content_length: usize,
    chunk: usize,
    pause: Duration,
    deadline: Instant,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(content_length);
    body.extend_from_slice(&prefix[..prefix.len().min(content_length)]);
    let mut scratch = vec![0u8; chunk.max(1)];
    while body.len() < content_length {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let want = (content_length - body.len()).min(scratch.len());
        let read =
            match tokio::time::timeout(deadline - now, socket.read(&mut scratch[..want])).await {
                Ok(Ok(read)) => read,
                Ok(Err(_)) | Err(_) => break,
            };
        if read == 0 {
            break;
        }
        body.extend_from_slice(&scratch[..read]);
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep(pause.min(deadline - now)).await;
    }
    body
}

fn crc64_text(bytes: &[u8]) -> String {
    u64::from_str_radix(Checksum::crc64_xz(bytes).value(), 16)
        .unwrap()
        .to_string()
}

fn sha256_text(bytes: &[u8]) -> String {
    Checksum::sha256(bytes).value().to_owned()
}

fn test_storage(endpoint: &str, policy: UploadPartTimeoutPolicy) -> OssStorage {
    OssStorage::with_upload_part_timeout_policy(
        OssConfig::new(BUCKET, REGION).with_endpoint(endpoint),
        Credentials::new("synthetic-access-key-id", "synthetic-secret"),
        policy,
    )
    .unwrap()
}

#[tokio::test]
async fn slow_upload_part_over_base_but_under_derived_deadline_succeeds() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (head, prefix) = read_head(&mut socket).await;
        assert_eq!(head.method(), "PUT");
        assert!(head.path().contains("partNumber=1"));
        assert!(head.path().contains("uploadId=upload-slow"));
        // 64 KiB in 4 KiB chunks with a 20 ms pause per chunk: about 320 ms of
        // real transfer time, above the 200 ms base allowance and far below
        // the 2.2 s derived deadline.
        let body = read_body_slowly(
            &mut socket,
            prefix,
            head.content_length,
            4 * 1024,
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(body.len(), head.content_length);
        let crc = crc64_text(&body);
        let reply = ok(
            &[
                ("etag", "\"SLOW-PART-1\""),
                ("x-oss-hash-crc64ecma", crc.as_str()),
            ],
            "",
        );
        socket.write_all(reply.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
        body
    });

    let policy = UploadPartTimeoutPolicy::new(Duration::from_millis(200), 32 * 1024).unwrap();
    let storage = test_storage(&format!("http://127.0.0.1:{port}"), policy);
    let data = vec![7u8; 64 * 1024];
    let deadline = storage.upload_part_deadline(data.len() as u64);
    assert_eq!(
        deadline,
        Duration::from_millis(2200),
        "64 KiB at 32 KiB/s adds 2 s to the 200 ms base"
    );

    let started = Instant::now();
    let uploaded = storage
        .upload_part(UploadPartRequest {
            key: &ObjectKey::new("library/raw/slow.NEF").unwrap(),
            upload_id: "upload-slow",
            number: 1,
            data: &data,
        })
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(uploaded.number, 1);
    assert_eq!(uploaded.size, data.len() as u64);
    assert_eq!(uploaded.opaque.as_deref(), Some("\"SLOW-PART-1\""));
    assert!(
        elapsed > Duration::from_millis(200),
        "the synthetic server must keep the send above the base allowance: {elapsed:?}"
    );
    assert!(
        elapsed < deadline,
        "a transfer over the base but under the size-based deadline must succeed: {elapsed:?}"
    );
    assert_eq!(server.await.unwrap(), data);
}

#[tokio::test]
async fn stalled_upload_part_with_no_body_reads_returns_typed_ambiguous_timeout() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let saw_request = Arc::new(AtomicUsize::new(0));
    let server_saw_request = Arc::clone(&saw_request);

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (head, _prefix) = read_head(&mut socket).await;
        assert_eq!(head.method(), "PUT");
        server_saw_request.fetch_add(1, Ordering::SeqCst);
        // Deliberately read no body bytes and send no response. The exact
        // adapter deadline must end the request; the client-side socket send
        // buffer may already hold part of the body, which is exactly why the
        // typed outcome is ambiguous.
        tokio::time::sleep(Duration::from_secs(30)).await;
        let _ = socket.shutdown().await;
    });

    let policy = UploadPartTimeoutPolicy::new(Duration::from_millis(200), 32 * 1024).unwrap();
    let storage = test_storage(&format!("http://127.0.0.1:{port}"), policy);
    let data = vec![9u8; 8 * 1024];
    let deadline = storage.upload_part_deadline(data.len() as u64);
    assert_eq!(deadline, Duration::from_millis(1200));

    let started = Instant::now();
    let error = storage
        .upload_part(UploadPartRequest {
            key: &ObjectKey::new("library/raw/stall.NEF").unwrap(),
            upload_id: "upload-stall",
            number: 4,
            data: &data,
        })
        .await
        .unwrap_err();
    let elapsed = started.elapsed();

    assert_eq!(saw_request.load(Ordering::SeqCst), 1);
    match error {
        StorageError::UploadPartTimeout {
            number,
            size,
            deadline: observed_deadline,
            http_status,
            may_have_applied,
        } => {
            assert_eq!(number, 4);
            assert_eq!(size, data.len() as u64);
            assert_eq!(observed_deadline, deadline);
            assert_eq!(
                http_status, None,
                "a local elapsed expiry has no HTTP status"
            );
            assert!(
                may_have_applied,
                "dropping a partially written part is not evidence that OSS ignored it"
            );
        }
        other => panic!("expected a typed upload-part timeout, got {other:?}"),
    }
    assert!(
        elapsed >= deadline,
        "the typed timeout must not fire before the derived deadline: {elapsed:?}"
    );
    assert!(
        elapsed < deadline + Duration::from_secs(5),
        "the deadline must end the stalled request promptly: {elapsed:?}"
    );
    server.abort();
}

// --- Real Engine over concurrent loopback part transfers -------------------

#[derive(Default)]
struct MockState {
    objects: BTreeMap<String, StoredObject>,
    uploads: BTreeMap<String, PendingUpload>,
    parts: BTreeMap<String, BTreeMap<u32, StoredPart>>,
    next_upload: u64,
    part_attempts: Vec<(String, u32)>,
    part_attempt_counts: BTreeMap<(String, u32), u32>,
    active_parts: usize,
    max_active_parts: usize,
    active_readers: usize,
    max_active_readers: usize,
    initial_active: usize,
    max_initial_active: usize,
    retry_active: usize,
    max_retry_active: usize,
}

struct StoredObject {
    data: Vec<u8>,
    etag: String,
    sha256: String,
    attempt_token: String,
    crc64: u64,
}

struct PendingUpload {
    key: String,
    sha256: String,
    attempt_token: String,
}

struct StoredPart {
    data: Vec<u8>,
    etag: String,
    crc64: u64,
}

struct EngineMock {
    endpoint: String,
    state: Arc<Mutex<MockState>>,
}

impl EngineMock {
    fn object(&self, key: &str) -> Option<(Vec<u8>, String)> {
        self.state
            .lock()
            .unwrap()
            .objects
            .get(key)
            .map(|object| (object.data.clone(), object.etag.clone()))
    }

    fn max_active_parts(&self) -> usize {
        self.state.lock().unwrap().max_active_parts
    }

    fn max_active_readers(&self) -> usize {
        self.state.lock().unwrap().max_active_readers
    }

    fn part_attempts(&self) -> Vec<(String, u32)> {
        self.state.lock().unwrap().part_attempts.clone()
    }

    fn max_initial_active(&self) -> usize {
        self.state.lock().unwrap().max_initial_active
    }

    fn max_retry_active(&self) -> usize {
        self.state.lock().unwrap().max_retry_active
    }

    fn object_keys(&self) -> Vec<String> {
        self.state.lock().unwrap().objects.keys().cloned().collect()
    }
}

fn normalize_key(path: &str) -> String {
    let path_only = path.split('?').next().unwrap_or(path);
    path_only
        .strip_prefix(&format!("/{BUCKET}/"))
        .unwrap_or_default()
        .replace("%2F", "/")
        .replace("%2f", "/")
}

fn encode_key(key: &str) -> String {
    key.replace('/', "%2F")
}

fn query_value(path: &str, name: &str) -> Option<String> {
    path.split_once('?')
        .map(|(_, query)| query)
        .into_iter()
        .flat_map(|query| query.split('&'))
        .find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| value.to_owned())
        })
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[derive(Clone, Copy)]
enum PartFixture {
    /// One shared transfer lane. Two concurrent sends cannot both finish
    /// before the common deadline; the loser's retry runs alone.
    OneLane { attempt_deadline: Duration },
    /// Four initial sends are held past their deadline, then every part is
    /// retried. The fixture records how many ordinary retry sends the engine
    /// admits at once after the timeout.
    Adaptive {
        initial_hold: Duration,
        retry_duration: Duration,
    },
}

#[derive(Clone)]
struct PartRig {
    state: Arc<Mutex<MockState>>,
    barrier: Arc<Barrier>,
    lanes: Arc<Semaphore>,
    arrivals: Arc<AtomicUsize>,
}

async fn engine_mock(fixture: PartFixture) -> EngineMock {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(MockState::default()));
    let shared = Arc::clone(&state);
    let (barrier_size, lane_count) = match fixture {
        PartFixture::OneLane { .. } => (2, 1),
        PartFixture::Adaptive { .. } => (4, 2),
    };
    let rig = PartRig {
        state: shared,
        barrier: Arc::new(Barrier::new(barrier_size)),
        lanes: Arc::new(Semaphore::new(lane_count)),
        arrivals: Arc::new(AtomicUsize::new(0)),
    };

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let rig = rig.clone();
            tokio::spawn(async move {
                let (head, prefix) = read_head(&mut socket).await;
                let is_part = head.method() == "PUT" && head.path().contains("partNumber=");
                if is_part {
                    match fixture {
                        PartFixture::OneLane { attempt_deadline } => {
                            handle_one_lane_part(socket, head, prefix, rig, attempt_deadline).await;
                        }
                        PartFixture::Adaptive {
                            initial_hold,
                            retry_duration,
                        } => {
                            handle_adaptive_part(
                                socket,
                                head,
                                prefix,
                                rig,
                                initial_hold,
                                retry_duration,
                            )
                            .await;
                        }
                    }
                } else {
                    let body = read_body(&mut socket, prefix, head.content_length).await;
                    let reply = handle_other(&head, &body, &rig.state);
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.flush().await;
                }
            });
        }
    });

    EngineMock {
        endpoint: format!("http://127.0.0.1:{port}"),
        state,
    }
}

fn register_part_attempt(state: &Arc<Mutex<MockState>>, key: &str, number: u32) -> u32 {
    let mut state = state.lock().unwrap();
    state.part_attempts.push((key.to_owned(), number));
    let counter = state
        .part_attempt_counts
        .entry((key.to_owned(), number))
        .or_insert(0);
    *counter += 1;
    *counter
}

fn store_part(
    state: &Arc<Mutex<MockState>>,
    upload_id: &str,
    key: &str,
    number: u32,
    body: &[u8],
) -> Option<String> {
    let crc = crc64_text(body);
    let etag = format!("\"PART-{upload_id}-{number}-{}\"", &sha256_text(body)[..16]);
    let mut state = state.lock().unwrap();
    if state.uploads.get(upload_id)?.key != key {
        return None;
    }
    state.parts.entry(upload_id.to_owned()).or_default().insert(
        number,
        StoredPart {
            data: body.to_vec(),
            etag: etag.clone(),
            crc64: crc.parse::<u64>().unwrap(),
        },
    );
    Some(ok(
        &[
            ("etag", etag.as_str()),
            ("x-oss-hash-crc64ecma", crc.as_str()),
        ],
        "",
    ))
}

async fn handle_one_lane_part(
    mut socket: TcpStream,
    head: RecordedHead,
    prefix: Vec<u8>,
    rig: PartRig,
    attempt_deadline: Duration,
) {
    let arrival = Instant::now();
    let key = normalize_key(head.path());
    let upload_id = query_value(head.path(), "uploadId").unwrap_or_default();
    let number: u32 = query_value(head.path(), "partNumber")
        .unwrap_or_default()
        .parse()
        .unwrap_or(0);
    register_part_attempt(&rig.state, &key, number);

    let index = rig.arrivals.fetch_add(1, Ordering::SeqCst);
    {
        let mut state = rig.state.lock().unwrap();
        state.active_parts += 1;
        state.max_active_parts = state.max_active_parts.max(state.active_parts);
    }

    // The first two part sends must overlap. If the engine serialized them,
    // this waits until the request deadline instead of hiding the regression.
    if index < 2 {
        let _ = tokio::time::timeout(Duration::from_secs(2), rig.barrier.wait()).await;
    }

    // One shared transfer lane: two sends from different files are both
    // admitted and in flight, but only one can read body bytes at a time. The
    // queued send misses its common deadline. Bytes already queued in the
    // kernel do not keep the lane busy after that attempt's client deadline:
    // the read stops at the deadline, matching a real aborted connection, so
    // the standalone retry is not delayed behind a cancelled transfer.
    let permit = rig.lanes.acquire().await.unwrap();
    {
        let mut state = rig.state.lock().unwrap();
        state.active_readers += 1;
        state.max_active_readers = state.max_active_readers.max(state.active_readers);
    }
    let body = read_body_slowly_until(
        &mut socket,
        prefix,
        head.content_length,
        4 * 1024,
        Duration::from_millis(80),
        arrival + attempt_deadline,
    )
    .await;
    {
        let mut state = rig.state.lock().unwrap();
        state.active_readers = state.active_readers.saturating_sub(1);
    }

    let response_body = if body.len() == head.content_length {
        store_part(&rig.state, &upload_id, &key, number, &body)
    } else {
        None
    }
    .unwrap_or_else(|| {
        response(
            "500 Internal Server Error",
            &[],
            "<Error><Code>InternalError</Code></Error>",
        )
    });
    let _ = socket.write_all(response_body.as_bytes()).await;
    let _ = socket.flush().await;
    drop(permit);

    let mut state = rig.state.lock().unwrap();
    state.active_parts = state.active_parts.saturating_sub(1);
}

async fn handle_adaptive_part(
    mut socket: TcpStream,
    head: RecordedHead,
    prefix: Vec<u8>,
    rig: PartRig,
    initial_hold: Duration,
    retry_duration: Duration,
) {
    let key = normalize_key(head.path());
    let upload_id = query_value(head.path(), "uploadId").unwrap_or_default();
    let number: u32 = query_value(head.path(), "partNumber")
        .unwrap_or_default()
        .parse()
        .unwrap_or(0);
    let attempt = register_part_attempt(&rig.state, &key, number);

    if attempt == 1 {
        let index = rig.arrivals.fetch_add(1, Ordering::SeqCst);
        {
            let mut state = rig.state.lock().unwrap();
            state.active_parts += 1;
            state.max_active_parts = state.max_active_parts.max(state.active_parts);
            state.initial_active += 1;
            state.max_initial_active = state.max_initial_active.max(state.initial_active);
        }
        // All four initial sends must be in flight before any is answered.
        if index < 4 {
            let _ = tokio::time::timeout(Duration::from_secs(2), rig.barrier.wait()).await;
        }
        // Hold the send past the adapter deadline without reading the body or
        // sending a response. The client observes a local expiry.
        tokio::time::sleep(initial_hold).await;
        let mut state = rig.state.lock().unwrap();
        state.initial_active = state.initial_active.saturating_sub(1);
        state.active_parts = state.active_parts.saturating_sub(1);
        return;
    }

    // Ordinary retry after the timeout. Recorded before any per-transfer
    // throttling so the observation is admission by the engine, not the
    // fixture's two lanes.
    {
        let mut state = rig.state.lock().unwrap();
        state.active_parts += 1;
        state.max_active_parts = state.max_active_parts.max(state.active_parts);
        state.retry_active += 1;
        state.max_retry_active = state.max_retry_active.max(state.retry_active);
    }
    let permit = rig.lanes.acquire().await.unwrap();
    let body = read_body(&mut socket, prefix, head.content_length).await;
    tokio::time::sleep(retry_duration).await;
    let response_body = if body.len() == head.content_length {
        store_part(&rig.state, &upload_id, &key, number, &body)
    } else {
        None
    }
    .unwrap_or_else(|| {
        response(
            "500 Internal Server Error",
            &[],
            "<Error><Code>InternalError</Code></Error>",
        )
    });
    let _ = socket.write_all(response_body.as_bytes()).await;
    let _ = socket.flush().await;
    drop(permit);

    let mut state = rig.state.lock().unwrap();
    state.retry_active = state.retry_active.saturating_sub(1);
    state.active_parts = state.active_parts.saturating_sub(1);
}

fn handle_other(head: &RecordedHead, body: &[u8], state: &Arc<Mutex<MockState>>) -> String {
    let path = head.path();
    let key = normalize_key(path);

    if head.method() == "GET" && path.contains("versioning") {
        return ok(&[], "<VersioningConfiguration></VersioningConfiguration>");
    }

    if head.method() == "HEAD" {
        let state = state.lock().unwrap();
        return match state.objects.get(&key) {
            None => response("404 Not Found", &[], ""),
            Some(object) => {
                let headers = vec![
                    ("content-length".to_owned(), object.data.len().to_string()),
                    ("etag".to_owned(), object.etag.clone()),
                    ("x-oss-storage-class".to_owned(), "Standard".to_owned()),
                    ("x-oss-object-type".to_owned(), "Multipart".to_owned()),
                    ("x-oss-meta-sha256".to_owned(), object.sha256.clone()),
                    (
                        "x-oss-meta-attempt-token".to_owned(),
                        object.attempt_token.clone(),
                    ),
                    ("x-oss-hash-crc64ecma".to_owned(), object.crc64.to_string()),
                ];
                headers_response(&headers, "")
            }
        };
    }

    if head.method() == "POST" && path.contains("uploads") && !path.contains("uploadId=") {
        let mut state = state.lock().unwrap();
        state.next_upload += 1;
        let upload_id = format!("upload-{}", state.next_upload);
        let sha256 = head
            .header("x-oss-meta-sha256")
            .unwrap_or_default()
            .to_owned();
        let attempt_token = head
            .header("x-oss-meta-attempt-token")
            .unwrap_or_default()
            .to_owned();
        state.uploads.insert(
            upload_id.clone(),
            PendingUpload {
                key: key.clone(),
                sha256,
                attempt_token,
            },
        );
        let response_body = format!(
            "<InitiateMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>{}</Key><UploadId>{upload_id}</UploadId><EncodingType>url</EncodingType></InitiateMultipartUploadResult>",
            xml_escape(&encode_key(&key))
        );
        return ok(&[], &response_body);
    }

    if head.method() == "GET" && path.contains("uploadId=") {
        let upload_id = query_value(path, "uploadId").unwrap_or_default();
        let state = state.lock().unwrap();
        if !state.uploads.contains_key(&upload_id) {
            return response(
                "404 Not Found",
                &[],
                "<Error><Code>NoSuchUpload</Code></Error>",
            );
        }
        let key = state
            .uploads
            .get(&upload_id)
            .map(|upload| upload.key.clone())
            .unwrap_or_default();
        let mut body = format!(
            "<ListPartsResult><Bucket>{BUCKET}</Bucket><Key>{}</Key><UploadId>{upload_id}</UploadId><EncodingType>url</EncodingType><PartNumberMarker>0</PartNumberMarker><MaxParts>1000</MaxParts><IsTruncated>false</IsTruncated>",
            xml_escape(&encode_key(&key))
        );
        if let Some(parts) = state.parts.get(&upload_id) {
            for (number, part) in parts {
                body.push_str(&format!(
                    "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag><Size>{}</Size><HashCrc64ecma>{}</HashCrc64ecma></Part>",
                    xml_escape(&part.etag),
                    part.data.len(),
                    part.crc64
                ));
            }
        }
        body.push_str("</ListPartsResult>");
        return ok(&[], &body);
    }

    if head.method() == "POST" && path.contains("uploadId=") {
        let upload_id = query_value(path, "uploadId").unwrap_or_default();
        let mut state = state.lock().unwrap();
        let Some(upload) = state.uploads.get(&upload_id) else {
            return response(
                "404 Not Found",
                &[],
                "<Error><Code>NoSuchUpload</Code></Error>",
            );
        };
        let upload_key = upload.key.clone();
        let upload_sha256 = upload.sha256.clone();
        let upload_attempt_token = upload.attempt_token.clone();
        if upload_key != key {
            return response(
                "400 Bad Request",
                &[],
                "<Error><Code>InvalidArgument</Code></Error>",
            );
        }
        let request_text = String::from_utf8_lossy(body);
        let etags: Vec<&str> = request_text
            .split("<ETag>")
            .skip(1)
            .filter_map(|piece| piece.split("</ETag>").next())
            .collect();
        let Some(parts) = state.parts.get(&upload_id) else {
            return response(
                "400 Bad Request",
                &[],
                "<Error><Code>InvalidArgument</Code></Error>",
            );
        };
        if etags.is_empty() || etags.len() != parts.len() {
            return response(
                "400 Bad Request",
                &[],
                "<Error><Code>InvalidArgument</Code><Message>part list mismatch</Message></Error>",
            );
        }
        let mut data = Vec::new();
        for part in parts.values() {
            if !etags.iter().any(|etag| *etag == part.etag) {
                return response(
                    "400 Bad Request",
                    &[],
                    "<Error><Code>InvalidArgument</Code><Message>ETag mismatch</Message></Error>",
                );
            }
            data.extend_from_slice(&part.data);
        }
        let sha256 = sha256_text(&data);
        if sha256 != upload_sha256 {
            return response(
                "400 Bad Request",
                &[],
                "<Error><Code>InvalidDigest</Code><Message>whole-object SHA-256 mismatch</Message></Error>",
            );
        }
        let crc64 = u64::from_str_radix(Checksum::crc64_xz(&data).value(), 16).unwrap();
        let etag = format!("\"OBJECT-{}\"", &sha256[..16]);
        state.objects.insert(
            upload_key.clone(),
            StoredObject {
                data,
                etag: etag.clone(),
                sha256,
                attempt_token: upload_attempt_token,
                crc64,
            },
        );
        state.parts.remove(&upload_id);
        state.uploads.remove(&upload_id);
        let response_body = format!(
            "<CompleteMultipartUploadResult><Location>http://127.0.0.1/{BUCKET}/{}</Location><Bucket>{BUCKET}</Bucket><Key>{}</Key><EncodingType>url</EncodingType><ETag>{}</ETag></CompleteMultipartUploadResult>",
            xml_escape(&upload_key),
            xml_escape(&encode_key(&upload_key)),
            xml_escape(&etag)
        );
        return ok(&[], &response_body);
    }

    response(
        "501 Not Implemented",
        &[],
        "<Error><Code>NotImplemented</Code></Error>",
    )
}

fn headers_response(headers: &[(String, String)], body: &str) -> String {
    let pairs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    response("200 OK", &pairs, body)
}

fn write_source(root: &std::path::Path, name: &str, bytes: &[u8]) {
    std::fs::create_dir_all(root.join("raw")).unwrap();
    std::fs::write(root.join("raw").join(name), bytes).unwrap();
}

#[tokio::test]
async fn engine_retries_a_shared_bandwidth_part_timeout_and_completes_both_files() {
    let policy = UploadPartTimeoutPolicy::new(Duration::from_secs(1), 64 * 1024).unwrap();
    let attempt_deadline = policy.deadline_for(100 * 1024);
    assert_eq!(attempt_deadline, Duration::from_secs(3));
    let server = engine_mock(PartFixture::OneLane { attempt_deadline }).await;
    let source = tempfile::tempdir().unwrap();
    let bytes_a: Vec<u8> = (0..100 * 1024).map(|index| (index % 251) as u8).collect();
    let bytes_b: Vec<u8> = (0..100 * 1024)
        .map(|index| ((index * 17 + 3) % 251) as u8)
        .collect();
    write_source(source.path(), "a.NEF", &bytes_a);
    write_source(source.path(), "b.NEF", &bytes_b);

    // 100 KiB at 64 KiB/s adds 2 s to the 1 s base: a 3 s exact deadline. The
    // synthetic one-lane transfer takes about 2 s; the starved part waits
    // 2 s and then needs another 2 s, so it exceeds 3 s, while the exclusive
    // retry starts alone and finishes under its own 3 s deadline.
    let storage: StorageHandle = Arc::new(test_storage(&server.endpoint, policy));
    let engine = Engine::open(
        storage,
        source.path().join("manifest.sqlite"),
        EngineConfig {
            part_size: 100 * 1024,
            max_concurrent_parts: 1,
            max_concurrent_uploads: 2,
            max_buffer_bytes: 1024 * 1024,
            max_retries: 1,
            retry_base_delay: Duration::ZERO,
            retry_max_delay: Duration::ZERO,
            exclusive_prefix: Some("library".into()),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let planner = ScanPlanner::new(["nef"]).unwrap();
    let report = engine.scan(&planner, source.path(), "library/raw").unwrap();
    assert_eq!(report.keys.len(), 2);
    let key_a = report
        .keys
        .iter()
        .find(|key| key.as_str().ends_with("a.NEF"))
        .unwrap()
        .clone();
    let key_b = report
        .keys
        .iter()
        .find(|key| key.as_str().ends_with("b.NEF"))
        .unwrap()
        .clone();

    let mut events = engine.subscribe();
    let (first, second) = tokio::join!(engine.upload_key(&key_a), engine.upload_key(&key_b));
    let first = first.expect("first file must recover from the shared-bandwidth timeout");
    let second = second.expect("second file must recover from the shared-bandwidth timeout");
    assert_eq!(first.status, ObjectStatus::Verified);
    assert_eq!(second.status, ObjectStatus::Verified);
    assert_eq!(first.storage_class, Some(StorageClass::Standard));
    assert_eq!(second.storage_class, Some(StorageClass::Standard));

    let (stored_a, _) = server
        .object(key_a.as_str())
        .unwrap_or_else(|| panic!("{} object, stored keys: {:?}", key_a, server.object_keys()));
    let (stored_b, _) = server
        .object(key_b.as_str())
        .unwrap_or_else(|| panic!("{} object, stored keys: {:?}", key_b, server.object_keys()));
    assert_eq!(stored_a, bytes_a);
    assert_eq!(stored_b, bytes_b);

    assert!(
        server.max_active_parts() >= 2,
        "the engine must initially send parts from both files concurrently; max active was {}",
        server.max_active_parts()
    );
    assert_eq!(
        server.max_active_readers(),
        1,
        "the shared fixture bandwidth must serve only one part transfer at a time"
    );
    let attempts = server.part_attempts();
    assert_eq!(
        attempts.len(),
        3,
        "two initial part sends plus exactly one retry of the timed-out part: {attempts:?}"
    );
    let retried = attempts
        .iter()
        .find(|(key, number)| {
            attempts
                .iter()
                .filter(|(candidate_key, candidate_number)| {
                    candidate_key == key && candidate_number == number
                })
                .count()
                > 1
        })
        .cloned();
    assert!(
        retried.is_some(),
        "the shared-bandwidth loser must be retried; attempts were {attempts:?}"
    );

    let mut retry_events = 0;
    while let Ok(event) = events.try_recv() {
        match event {
            Event::UploadRetry { .. } => retry_events += 1,
            Event::UploadAmbiguous { .. } | Event::UploadPaused { .. } => {
                panic!("a recovered part timeout must not become ambiguous or paused")
            }
            _ => {}
        }
    }
    assert_eq!(
        retry_events, 1,
        "the engine must report exactly one retry for the timed-out part"
    );

    for key in [&key_a, &key_b] {
        let snapshot = engine.snapshot_key(key).unwrap().unwrap();
        assert_eq!(snapshot.status, ObjectStatus::Verified);
    }
}

#[tokio::test]
async fn ordinary_retry_admission_halves_after_a_part_timeout() {
    // Four initial part sends (two files, two parts each) are held past the
    // common deadline. The first timeout halves the engine-wide admission cap
    // from four to two. All four parts then have an ordinary (not last-retry,
    // not exclusive) retry pending; only two may be admitted at once. With the
    // adaptive feedback disabled the fixture observes all four at once and the
    // structural assertion below fails.
    let policy = UploadPartTimeoutPolicy::new(Duration::from_millis(500), 64 * 1024).unwrap();
    let deadline = policy.deadline_for(100 * 1024);
    assert_eq!(deadline, Duration::from_millis(2500));
    let server = engine_mock(PartFixture::Adaptive {
        initial_hold: deadline + Duration::from_millis(250),
        retry_duration: Duration::from_millis(150),
    })
    .await;

    let source = tempfile::tempdir().unwrap();
    let bytes_a: Vec<u8> = (0..200 * 1024).map(|index| (index % 251) as u8).collect();
    let bytes_b: Vec<u8> = (0..200 * 1024)
        .map(|index| ((index * 29 + 11) % 251) as u8)
        .collect();
    write_source(source.path(), "a.NEF", &bytes_a);
    write_source(source.path(), "b.NEF", &bytes_b);

    let storage: StorageHandle = Arc::new(test_storage(&server.endpoint, policy));
    let engine = Engine::open(
        storage,
        source.path().join("manifest.sqlite"),
        EngineConfig {
            part_size: 100 * 1024,
            max_concurrent_parts: 2,
            max_concurrent_uploads: 2,
            max_buffer_bytes: 1024 * 1024,
            // Two retries per part keep the first retry ordinary. The last
            // retry's exclusive admission must not be what bounds concurrency.
            max_retries: 2,
            retry_base_delay: Duration::ZERO,
            retry_max_delay: Duration::ZERO,
            exclusive_prefix: Some("library".into()),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let planner = ScanPlanner::new(["nef"]).unwrap();
    let report = engine.scan(&planner, source.path(), "library/raw").unwrap();
    assert_eq!(report.keys.len(), 2);
    let key_a = report
        .keys
        .iter()
        .find(|key| key.as_str().ends_with("a.NEF"))
        .unwrap()
        .clone();
    let key_b = report
        .keys
        .iter()
        .find(|key| key.as_str().ends_with("b.NEF"))
        .unwrap()
        .clone();

    let mut events = engine.subscribe();
    let (first, second) = tokio::join!(engine.upload_key(&key_a), engine.upload_key(&key_b));
    let first = first.expect("first file must recover after the initial timeout");
    let second = second.expect("second file must recover after the initial timeout");
    assert_eq!(first.status, ObjectStatus::Verified);
    assert_eq!(second.status, ObjectStatus::Verified);

    let (stored_a, _) = server
        .object(key_a.as_str())
        .unwrap_or_else(|| panic!("{} object", key_a));
    let (stored_b, _) = server
        .object(key_b.as_str())
        .unwrap_or_else(|| panic!("{} object", key_b));
    assert_eq!(stored_a, bytes_a);
    assert_eq!(stored_b, bytes_b);

    assert_eq!(
        server.max_initial_active(),
        4,
        "the initial four part sends must be concurrently admitted before any timeout"
    );
    assert_eq!(
        server.max_retry_active(),
        2,
        "after the first timeout halves the engine-wide cap from 4 to 2, ordinary retries must be admitted at most two at a time; four concurrent retries mean adaptive feedback was not applied"
    );

    let attempts = server.part_attempts();
    assert_eq!(
        attempts.len(),
        8,
        "four parts with one initial send and one ordinary retry each: {attempts:?}"
    );
    for (key, number) in &attempts {
        let count = attempts
            .iter()
            .filter(|(candidate_key, candidate_number)| {
                candidate_key == key && candidate_number == number
            })
            .count();
        assert_eq!(
            count, 2,
            "part {number} of {key} must be sent once initially and once as an ordinary retry"
        );
    }

    let mut retry_events = 0;
    while let Ok(event) = events.try_recv() {
        match event {
            Event::UploadRetry { .. } => retry_events += 1,
            Event::UploadAmbiguous { .. } | Event::UploadPaused { .. } => {
                panic!("a recovered part timeout must not become ambiguous or paused")
            }
            _ => {}
        }
    }
    assert_eq!(
        retry_events, 4,
        "each of the four timed-out parts must report exactly one ordinary retry"
    );

    for key in [&key_a, &key_b] {
        let snapshot = engine.snapshot_key(key).unwrap().unwrap();
        assert_eq!(snapshot.status, ObjectStatus::Verified);
    }
}
