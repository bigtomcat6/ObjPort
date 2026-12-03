// SPDX-License-Identifier: Apache-2.0
//! Layered engine integration: the real `objport_core::Engine` driving this
//! adapter against a synthetic loopback OSS.
//!
//! The mock implements just enough OSS behavior to execute a complete multipart
//! create and a guarded same-key transition. It uses synthetic credentials and
//! never contacts a real endpoint.

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use objport_core::{Engine, EngineConfig, ObjectStatus, StorageClass, StorageHandle};
use objport_oss::{Credentials, OssConfig, OssStorage};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const BUCKET: &str = "objport-engine-bucket";
const REGION: &str = "cn-hangzhou";
const AK: &str = "synthetic-access-key-id";
const SK: &str = "synthetic-secret";

#[derive(Clone, Debug)]
struct Recorded {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Recorded {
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

#[derive(Default)]
struct MockState {
    requests: Vec<Recorded>,
    object: Option<StoredObject>,
    parts: BTreeMap<u32, StoredPart>,
    pending: BTreeMap<String, (String, String, String)>,
    next_upload: usize,
}

#[derive(Clone)]
struct StoredObject {
    data: Vec<u8>,
    class: &'static str,
    etag: String,
    sha256: String,
    attempt_token: String,
    crc64: Option<u64>,
    version_id: Option<String>,
}

#[derive(Clone)]
struct StoredPart {
    data: Vec<u8>,
    etag: String,
    crc64: u64,
}

struct Mock {
    endpoint: String,
    state: Arc<Mutex<MockState>>,
}

impl Mock {
    fn object(&self) -> Option<StoredObject> {
        self.state.lock().unwrap().object.clone()
    }

    fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    fn objects_deleted(&self) -> bool {
        // The adapter has no delete operation; this is a tripwire for a future
        // accidental DELETE. Multipart abort is internal and independent.
        self.requests().iter().any(|request| {
            request.method() == "DELETE"
                && request.header("x-oss-copy-source").is_none()
                && !request.path().contains("uploadId=")
        })
    }
}

async fn mock() -> Mock {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(MockState::default()));
    let shared = Arc::clone(&state);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let request = read_request(&mut socket).await;
            let response = handle(&request, &shared);
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
        }
    });

    Mock {
        endpoint: format!("http://127.0.0.1:{port}"),
        state,
    }
}

fn handle(request: &Recorded, state: &Arc<Mutex<MockState>>) -> String {
    let mut state = state.lock().unwrap();
    state.requests.push(request.clone());
    let path = request.path();

    if request.method() == "GET" && path.contains("versioning") {
        // The mock bucket has never enabled versioning.
        return ok(&[], "<VersioningConfiguration></VersioningConfiguration>");
    }

    if request.method() == "HEAD" {
        return match &state.object {
            None => response("404 Not Found", &[], ""),
            Some(object) => {
                let mut headers = vec![
                    ("content-length".to_owned(), object.data.len().to_string()),
                    ("etag".to_owned(), object.etag.clone()),
                    ("x-oss-storage-class".to_owned(), object.class.to_owned()),
                    ("x-oss-object-type".to_owned(), "Multipart".to_owned()),
                    ("x-oss-meta-sha256".to_owned(), object.sha256.clone()),
                    (
                        "x-oss-meta-attempt-token".to_owned(),
                        object.attempt_token.clone(),
                    ),
                ];
                if let Some(crc) = object.crc64 {
                    headers.push(("x-oss-hash-crc64ecma".to_owned(), crc.to_string()));
                }
                if let Some(version) = &object.version_id {
                    headers.push(("x-oss-version-id".to_owned(), version.clone()));
                }
                headers_response(&headers, "")
            }
        };
    }

    if request.method() == "POST" && path.contains("uploads") {
        state.next_upload += 1;
        let upload_id = format!("upload-{}", state.next_upload);
        let sha256 = request
            .header("x-oss-meta-sha256")
            .unwrap_or_default()
            .to_owned();
        let attempt = request
            .header("x-oss-meta-attempt-token")
            .unwrap_or_default()
            .to_owned();
        // Store the request key and metadata for a realistic Complete receipt.
        // The hardcoded old fixture key caused the adapter to (correctly)
        // reject a receipt for a different object than the one it completed.
        let key = request
            .path()
            .split('?')
            .next()
            .unwrap_or_default()
            .strip_prefix(&format!("/{BUCKET}/"))
            .unwrap_or_default()
            .to_owned();
        state
            .pending
            .insert(upload_id.clone(), (sha256, attempt, key));
        let body = format!(
            "<InitiateMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>library%2Fraw%2Fa.NEF</Key><UploadId>{upload_id}</UploadId><EncodingType>url</EncodingType></InitiateMultipartUploadResult>"
        );
        return ok(&[], &body);
    }

    if request.method() == "PUT" && path.contains("partNumber=") {
        let upload_id = query_value(path, "uploadId").unwrap_or_default();
        let number: u32 = query_value(path, "partNumber")
            .unwrap_or_default()
            .parse()
            .unwrap_or(0);
        if !state.pending.contains_key(&upload_id) {
            return response(
                "404 Not Found",
                &[],
                "<Error><Code>NoSuchUpload</Code></Error>",
            );
        }
        let data = request.body.clone();
        let crc = crc64_xz(&data);
        let etag = format!("\"PART-{number}-{}\"", sha256_hex(&data));
        state.parts.insert(
            number,
            StoredPart {
                data,
                etag: etag.clone(),
                crc64: crc,
            },
        );
        let crc_text = crc.to_string();
        return ok(
            &[
                ("etag", etag.as_str()),
                ("x-oss-hash-crc64ecma", crc_text.as_str()),
            ],
            "",
        );
    }

    if request.method() == "GET" && path.contains("uploadId=") {
        let upload_id = query_value(path, "uploadId").unwrap_or_default();
        if !state.pending.contains_key(&upload_id) {
            return response(
                "404 Not Found",
                &[],
                "<Error><Code>NoSuchUpload</Code></Error>",
            );
        }
        let mut body = format!("<ListPartsResult><Bucket>{BUCKET}</Bucket><Key>library%2Fraw%2Fa.NEF</Key><UploadId>{upload_id}</UploadId><EncodingType>url</EncodingType><PartNumberMarker>0</PartNumberMarker><MaxParts>1000</MaxParts><IsTruncated>false</IsTruncated>");
        for (number, part) in &state.parts {
            body.push_str(&format!(
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag><Size>{}</Size><HashCrc64ecma>{}</HashCrc64ecma></Part>",
                xml_escape(&part.etag),
                part.data.len(),
                part.crc64
            ));
        }
        body.push_str("</ListPartsResult>");
        return ok(&[], &body);
    }

    if request.method() == "POST" && path.contains("uploadId=") {
        let upload_id = query_value(path, "uploadId").unwrap_or_default();
        let Some((sha256, attempt_token, key)) = state.pending.get(&upload_id).cloned() else {
            return response(
                "404 Not Found",
                &[],
                "<Error><Code>NoSuchUpload</Code></Error>",
            );
        };
        let body = String::from_utf8_lossy(&request.body);
        let etags: Vec<&str> = body
            .split("<ETag>")
            .skip(1)
            .filter_map(|piece| piece.split("</ETag>").next())
            .collect();
        if etags.is_empty() || etags.len() != state.parts.len() {
            return response(
                "400 Bad Request",
                &[],
                "<Error><Code>InvalidArgument</Code><Message>part list mismatch</Message></Error>",
            );
        }
        let mut data = Vec::new();
        for part in state.parts.values() {
            if !etags.iter().any(|etag| *etag == part.etag) {
                return response(
                    "400 Bad Request",
                    &[],
                    "<Error><Code>InvalidArgument</Code><Message>ETag mismatch</Message></Error>",
                );
            }
            data.extend_from_slice(&part.data);
        }
        let crc = Some(crc64_xz(&data));
        if state.object.is_some() {
            return response(
                "409 Conflict",
                &[],
                "<Error><Code>FileAlreadyExists</Code><Message>exists</Message></Error>",
            );
        }
        state.object = Some(StoredObject {
            data,
            class: "Standard",
            etag: format!("\"OBJECT-{}\"", sha256_hex(b"object")),
            sha256,
            attempt_token,
            crc64: crc,
            version_id: None,
        });
        state.parts.clear();
        state.pending.remove(&upload_id);
        let body = format!(
            "<CompleteMultipartUploadResult><Location>https://{BUCKET}.oss-cn-hangzhou.aliyuncs.com/{}</Location><Bucket>{BUCKET}</Bucket><Key>{}</Key><EncodingType>url</EncodingType><ETag>{}</ETag></CompleteMultipartUploadResult>",
            xml_escape(&key),
            xml_escape(&key),
            xml_escape(&state.object.as_ref().unwrap().etag)
        );
        return ok(&[], &body);
    }

    if request.method() == "PUT" && request.header("x-oss-copy-source").is_some() {
        let Some(current) = state.object.clone() else {
            return response(
                "404 Not Found",
                &[],
                "<Error><Code>NoSuchKey</Code></Error>",
            );
        };
        let expected = request
            .header("x-oss-copy-source-if-match")
            .unwrap_or_default();
        if expected != current.etag {
            return response(
                "412 Precondition Failed",
                &[],
                "<Error><Code>PreconditionFailed</Code></Error>",
            );
        }
        let metadata = current_metadata(request, &current);
        let class = match request.header("x-oss-storage-class").unwrap_or("Standard") {
            "IA" => "IA",
            "Archive" => "Archive",
            "ColdArchive" => "ColdArchive",
            "DeepColdArchive" => "DeepColdArchive",
            _ => "Standard",
        };
        let etag = format!("\"COPY-{}\"", sha256_hex(b"copy"));
        state.object = Some(StoredObject {
            data: current.data,
            class,
            etag: etag.clone(),
            sha256: metadata.0,
            attempt_token: metadata.1,
            crc64: None,
            version_id: None,
        });
        let body = format!(
            "<CopyObjectResult><ETag>{}</ETag><LastModified>2018-12-28T09:41:56.000Z</LastModified></CopyObjectResult>",
            xml_escape(&etag)
        );
        return ok(&[], &body);
    }

    response(
        "501 Not Implemented",
        &[],
        "<Error><Code>NotImplemented</Code></Error>",
    )
}

fn current_metadata(request: &Recorded, object: &StoredObject) -> (String, String) {
    let sha = request
        .header("x-oss-meta-sha256")
        .map(str::to_owned)
        .unwrap_or_else(|| object.sha256.clone());
    let token = request
        .header("x-oss-meta-attempt-token")
        .map(str::to_owned)
        .unwrap_or_else(|| object.attempt_token.clone());
    (sha, token)
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Recorded {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.unwrap();
        if read == 0 {
            panic!("connection closed early");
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
    let mut content_length = 0_usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').expect("header line");
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap();
        }
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    while buffer.len() < header_end + content_length {
        let read = socket.read(&mut chunk).await.unwrap();
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Recorded {
        request_line,
        headers,
        body: buffer[header_end..header_end + content_length].to_vec(),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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

fn headers_response(headers: &[(String, String)], body: &str) -> String {
    let pairs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    response("200 OK", &pairs, body)
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn sha256_hex(bytes: &[u8]) -> String {
    objport_core::Checksum::sha256(bytes).value().to_owned()
}

fn crc64_xz(bytes: &[u8]) -> u64 {
    u64::from_str_radix(objport_core::Checksum::crc64_xz(bytes).value(), 16).unwrap()
}

fn write_source(root: &std::path::Path, bytes: &[u8]) {
    fs::create_dir_all(root.join("raw")).unwrap();
    fs::write(root.join("raw/a.NEF"), bytes).unwrap();
}

#[tokio::test]
async fn engine_uploads_standard_then_copies_to_cold_archive_with_adapter_guards() {
    let server = mock().await;
    let source = tempfile::tempdir().unwrap();
    let bytes: Vec<u8> = (0..300 * 1024)
        .map(|index| ((index * 31 + 7) % 251) as u8)
        .collect();
    write_source(source.path(), &bytes);

    let storage: StorageHandle = Arc::new(
        OssStorage::new(
            OssConfig::new(BUCKET, REGION)
                .with_endpoint(server.endpoint.clone())
                .with_exclusive_prefix("library"),
            Credentials::new(AK, SK),
        )
        .unwrap(),
    );
    let manifest = source.path().join("manifest.sqlite");
    let config = EngineConfig {
        part_size: 128 * 1024,
        max_concurrent_parts: 2,
        max_concurrent_uploads: 2,
        max_buffer_bytes: 4 * 1024 * 1024,
        max_retries: 0,
        exclusive_prefix: Some("library".into()),
        ..EngineConfig::default()
    };
    let engine = Engine::open(storage, &manifest, config).unwrap();
    let planner = objport_core::ScanPlanner::new(["nef"]).unwrap();
    let report = engine.scan(&planner, source.path(), "library/raw").unwrap();
    assert_eq!(report.keys.len(), 1);
    let key = report.keys[0].clone();

    let upload = engine.upload_key(&key).await.unwrap();
    assert_eq!(upload.status, ObjectStatus::Verified);
    assert_eq!(upload.storage_class, Some(StorageClass::Standard));
    let stored = server.object().unwrap();
    assert_eq!(stored.data, bytes);
    assert_eq!(stored.class, "Standard");

    let transition = engine
        .transition_key(&key, StorageClass::ColdArchive)
        .await
        .unwrap();
    assert_eq!(
        transition.outcome,
        objport_core::TransitionOutcome::Archived
    );
    assert_eq!(
        transition.crc_after_copy,
        Some(false),
        "CopyObject does not guarantee CRC64; absence must be recorded, not faked"
    );
    let copied = server.object().unwrap();
    assert_eq!(copied.class, "ColdArchive");
    assert_eq!(copied.sha256, stored.sha256);
    assert_eq!(copied.attempt_token, stored.attempt_token);
    assert_eq!(copied.data, bytes);
    assert!(!server.objects_deleted());

    let snapshot = engine.snapshot_key(&key).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Archived);
    assert_eq!(snapshot.crc_after_copy, Some(false));

    // The critical request shape: versioning preflight, Complete with
    // create-only header, and a guarded source-ETag CopyObject.
    let requests = server.requests();
    assert!(requests.iter().any(|request| {
        request.method() == "POST"
            && request.path().contains("uploadId=")
            && request.header("x-oss-forbid-overwrite") == Some("true")
    }));
    assert!(requests.iter().any(|request| {
        request.method() == "PUT"
            && request.header("x-oss-copy-source-if-match").is_some()
            && request.header("x-oss-metadata-directive") == Some("REPLACE")
    }));
    assert!(requests
        .iter()
        .any(|request| { request.method() == "GET" && request.path().contains("versioning") }));
}

#[tokio::test]
async fn engine_transition_refuses_when_adapter_has_no_exclusive_prefix() {
    let server = mock().await;
    let source = tempfile::tempdir().unwrap();
    write_source(source.path(), &[1, 2, 3, 4]);

    let storage: StorageHandle = Arc::new(
        OssStorage::new(
            OssConfig::new(BUCKET, REGION).with_endpoint(server.endpoint.clone()),
            Credentials::new(AK, SK),
        )
        .unwrap(),
    );
    let engine = Engine::open(
        storage,
        source.path().join("manifest.sqlite"),
        EngineConfig {
            part_size: 128 * 1024,
            max_buffer_bytes: 4 * 1024 * 1024,
            exclusive_prefix: Some("library".into()),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let planner = objport_core::ScanPlanner::new(["nef"]).unwrap();
    let key = engine
        .scan(&planner, source.path(), "library/raw")
        .unwrap()
        .keys[0]
        .clone();
    engine.upload_key(&key).await.unwrap();
    assert_eq!(server.object().unwrap().class, "Standard");

    let report = engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(
        report.outcome,
        objport_core::TransitionOutcome::NotEligible(
            objport_core::TransitionReason::MissingCapability
        )
    );
    // Upload stays verified in Standard; nothing was copied or deleted.
    assert_eq!(server.object().unwrap().class, "Standard");
    let snapshot = engine.snapshot_key(&key).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::TransitionNotEligible);
    assert!(server
        .requests()
        .iter()
        .all(|request| request.method() != "PUT" || request.header("x-oss-copy-source").is_none()));
}
