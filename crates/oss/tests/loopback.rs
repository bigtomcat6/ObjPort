// SPDX-License-Identifier: Apache-2.0
//! Adapter-level integration tests over a synthetic loopback HTTP server.
//!
//! These tests assert what the adapter actually puts on the wire and how it
//! classifies responses. They use synthetic credentials, bind only to
//! `127.0.0.1`, and never contact Alibaba Cloud.

use std::sync::{Arc, Mutex};

use objport_core::{
    AbortRequest, CompleteRequest, HeadRequest, InitiateRequest, ListPartsRequest, ManualCopyCheck,
    ManualCopyCheckRequest, ManualCopyRequest, ObjectIdentity, ObjectKey, PartInfo,
    PortableMetadata, PrepareRequest, Storage as _, StorageClass, StorageError, TransitionRequest,
    UploadPartRequest,
};
use objport_oss::{Credentials, OssConfig, OssStorage};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const BUCKET: &str = "objport-loopback-bucket";
const REGION: &str = "cn-hangzhou";
const SHA256: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ATTEMPT: &str = "synthetic-attempt-token";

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

struct Mock {
    endpoint: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

fn recorded(mock: &Mock) -> Vec<Recorded> {
    mock.requests.lock().unwrap().clone()
}

async fn mock(responses: Vec<String>) -> Mock {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);

    tokio::spawn(async move {
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            recorded.lock().unwrap().push(request);
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
        }
    });

    Mock {
        endpoint: format!("http://127.0.0.1:{port}"),
        requests,
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Recorded {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.unwrap();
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

fn never_versioned() -> String {
    ok(
        &[("x-oss-request-id", "versioning-1")],
        "<VersioningConfiguration></VersioningConfiguration>",
    )
}

fn adapter(mock: &Mock) -> OssStorage {
    OssStorage::new(
        OssConfig::new(BUCKET, REGION)
            .with_endpoint(mock.endpoint.clone())
            .with_exclusive_prefix("library"),
        Credentials::new("synthetic-access-key-id", "synthetic-secret"),
    )
    .unwrap()
}

fn key() -> ObjectKey {
    ObjectKey::new("library/raw/a.NEF").unwrap()
}

fn portable() -> PortableMetadata {
    PortableMetadata {
        sha256: objport_core::Checksum::new(objport_core::ChecksumAlgorithm::Sha256, SHA256),
        attempt_token: ATTEMPT.into(),
    }
}

fn head_response(extra: &[(&str, &str)]) -> String {
    let mut headers = vec![
        ("content-length", "42"),
        ("etag", "\"SRCETAG\""),
        ("x-oss-storage-class", "Standard"),
        ("x-oss-object-type", "Normal"),
        ("x-oss-meta-sha256", SHA256),
        ("x-oss-meta-attempt-token", ATTEMPT),
        ("x-oss-hash-crc64ecma", "123456789"),
    ];
    headers.extend_from_slice(extra);
    ok(&headers, "")
}

/// A HEAD response without CRC64, optionally app-owned and in a chosen class.
fn head_response_custom(class: &str, owned: bool, extra: &[(&str, &str)]) -> String {
    let mut headers = vec![
        ("content-length", "42"),
        ("etag", "\"SRCETAG\""),
        ("x-oss-storage-class", class),
        ("x-oss-object-type", "Normal"),
    ];
    if owned {
        headers.push(("x-oss-meta-sha256", SHA256));
        headers.push(("x-oss-meta-attempt-token", ATTEMPT));
    }
    headers.extend_from_slice(extra);
    ok(&headers, "")
}

/// The post-copy HEAD of the destination object.
fn destination_head(class: &str, extra: &[(&str, &str)]) -> String {
    let mut headers = vec![
        ("content-length", "42"),
        ("etag", "\"NEW-ETAG\""),
        ("x-oss-storage-class", class),
        ("x-oss-object-type", "Normal"),
        ("x-oss-meta-sha256", SHA256),
        ("x-oss-meta-attempt-token", ATTEMPT),
    ];
    headers.extend_from_slice(extra);
    ok(&headers, "")
}

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(TABLE[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
        if chunk.len() > 2 {
            out.push(TABLE[(b[2] & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[tokio::test]
async fn prepare_create_requires_positive_never_versioned_and_maps_capabilities() {
    let server = mock(vec![
        // HEAD: explicit NoSuchKey with no body (as OSS does for HEAD).
        response(
            "404 Not Found",
            &[
                (
                    "x-oss-err",
                    &base64(b"<Error><Code>NoSuchKey</Code></Error>"),
                ),
                ("x-oss-request-id", "head-404"),
            ],
            "",
        ),
        never_versioned(),
    ])
    .await;
    let storage = adapter(&server);

    let prepared = storage
        .prepare_create(PrepareRequest {
            key: &key(),
            size: 42,
            class: StorageClass::Standard,
        })
        .await
        .unwrap();

    assert!(matches!(
        prepared.existing,
        objport_core::ExistingObject::Missing
    ));
    assert!(prepared.capabilities.create_only);
    assert!(prepared.capabilities.checksums.sha256_metadata);
    assert!(prepared.capabilities.checksums.crc64_xz);
    assert_eq!(
        prepared.capabilities.direct_classes,
        vec![
            StorageClass::Standard,
            StorageClass::Ia,
            StorageClass::Archive,
            StorageClass::ColdArchive,
            StorageClass::DeepColdArchive,
        ]
    );
    let transition = prepared.capabilities.transition.unwrap();
    assert!(transition.same_key);
    assert_eq!(transition.max_bytes, Some(1_000_000_000));
    assert!(matches!(
        prepared.eligibility,
        objport_core::CreateEligibility::Eligible
    ));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method(), "HEAD");
    assert_eq!(requests[0].path(), format!("/{BUCKET}/library/raw/a.NEF"));
    assert_eq!(requests[1].method(), "GET");
    assert_eq!(requests[1].path(), format!("/{BUCKET}/?versioning"));
}

#[tokio::test]
async fn prepare_create_is_ineligible_for_any_non_never_versioning() {
    let server = mock(vec![
        response(
            "404 Not Found",
            &[(
                "x-oss-err",
                &base64(b"<Error><Code>NoSuchKey</Code></Error>"),
            )],
            "",
        ),
        ok(
            &[],
            "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
        ),
    ])
    .await;
    let storage = adapter(&server);

    let prepared = storage
        .prepare_create(PrepareRequest {
            key: &key(),
            size: 42,
            class: StorageClass::Standard,
        })
        .await
        .unwrap();
    assert!(matches!(
        prepared.eligibility,
        objport_core::CreateEligibility::Ineligible { .. }
    ));
    // Only HEAD + GET versioning: no mutation is attempted.
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests
        .iter()
        .all(|request| matches!(request.method(), "HEAD" | "GET")));
}

#[tokio::test]
async fn prepare_create_refuses_an_unrecognized_versioning_shape() {
    let server = mock(vec![
        response(
            "404 Not Found",
            &[(
                "x-oss-err",
                &base64(b"<Error><Code>NoSuchKey</Code></Error>"),
            )],
            "",
        ),
        ok(
            &[],
            "<VersioningConfiguration><Status>Unexpected</Status></VersioningConfiguration>",
        ),
    ])
    .await;
    let storage = adapter(&server);

    let prepared = storage
        .prepare_create(PrepareRequest {
            key: &key(),
            size: 42,
            class: StorageClass::Standard,
        })
        .await
        .unwrap();
    let reason = match prepared.eligibility {
        objport_core::CreateEligibility::Ineligible { reason } => reason,
        other => panic!("expected ineligible, got {other:?}"),
    };
    assert!(reason.contains("Unknown"));
    assert!(!reason.contains("NeverEnabled;"));
}

#[tokio::test]
async fn prepare_create_skips_versioning_when_an_object_is_present() {
    let server = mock(vec![head_response(&[])]).await;
    let storage = adapter(&server);

    let prepared = storage
        .prepare_create(PrepareRequest {
            key: &key(),
            size: 42,
            class: StorageClass::Standard,
        })
        .await
        .unwrap();
    assert!(matches!(
        prepared.existing,
        objport_core::ExistingObject::Present(_)
    ));
    assert!(matches!(
        prepared.eligibility,
        objport_core::CreateEligibility::Eligible
    ));
    assert!(
        prepared.capabilities.transition.is_some(),
        "transition capability remains available independently of create"
    );
    // An existing object is not a create, so no extra control-plane read was
    // needed. The server saw exactly the HEAD.
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn prepare_create_does_not_treat_403_as_missing() {
    let server = mock(vec![response(
        "403 Forbidden",
        &[
            (
                "x-oss-err",
                &base64(b"<Error><Code>AccessDenied</Code></Error>"),
            ),
            ("x-oss-request-id", "head-403"),
        ],
        "",
    )])
    .await;
    let storage = adapter(&server);

    let error = storage
        .prepare_create(PrepareRequest {
            key: &key(),
            size: 42,
            class: StorageClass::Standard,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Permanent { .. }));
    // The 403 must not fall through to a versioning request.
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn prepare_create_maps_bare_head_404_to_missing_object() {
    // OSS cannot return an error body for HEAD. The documented `NoSuchKey`
    // result can therefore arrive as a bare 404, which is still an explicit
    // "this object does not exist" answer for HeadObject.
    let server = mock(vec![response("404 Not Found", &[], ""), never_versioned()]).await;
    let storage = adapter(&server);

    let prepared = storage
        .prepare_create(PrepareRequest {
            key: &key(),
            size: 42,
            class: StorageClass::Standard,
        })
        .await
        .unwrap();
    assert!(matches!(
        prepared.existing,
        objport_core::ExistingObject::Missing
    ));
}

#[tokio::test]
async fn prepare_create_does_not_treat_a_missing_bucket_as_a_missing_object() {
    let server = mock(vec![response(
        "404 Not Found",
        &[(
            "x-oss-err",
            &base64(b"<Error><Code>NoSuchBucket</Code></Error>"),
        )],
        "",
    )])
    .await;
    let storage = adapter(&server);

    let error = storage
        .prepare_create(PrepareRequest {
            key: &key(),
            size: 42,
            class: StorageClass::Standard,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Permanent { .. }));
    assert!(!error.is_missing_object());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn initiate_and_upload_part_send_metadata_and_map_crc64_with_quoted_etag() {
    let initiate = r#"<InitiateMultipartUploadResult>
  <Bucket>objport-loopback-bucket</Bucket>
  <Key>library%2Fraw%2Fa.NEF</Key>
  <UploadId>upload-1</UploadId>
  <EncodingType>url</EncodingType>
</InitiateMultipartUploadResult>"#;
    let server = mock(vec![
        ok(&[("x-oss-request-id", "init-1")], initiate),
        ok(
            &[
                ("etag", "\"PART-1-ETAG\""),
                ("x-oss-hash-crc64ecma", "123456789"),
            ],
            "",
        ),
    ])
    .await;
    let storage = adapter(&server);

    let initiated = storage
        .initiate_multipart(InitiateRequest {
            key: &key(),
            class: StorageClass::Standard,
            metadata: &portable(),
        })
        .await
        .unwrap();
    assert_eq!(initiated.upload_id, "upload-1");

    let uploaded = storage
        .upload_part(UploadPartRequest {
            key: &key(),
            upload_id: "upload-1",
            number: 1,
            data: b"part-one",
        })
        .await
        .unwrap();
    assert_eq!(uploaded.number, 1);
    assert_eq!(uploaded.size, 8);
    assert_eq!(
        uploaded.checksum.unwrap().value(),
        "00000000075bcd15",
        "decimal x-oss-hash-crc64ecma must be canonical lower-case hex"
    );
    assert_eq!(uploaded.opaque.as_deref(), Some("\"PART-1-ETAG\""));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "POST");
    assert!(requests[0].path().contains("uploads"));
    assert_eq!(requests[0].header("x-oss-storage-class"), Some("Standard"));
    assert_eq!(requests[0].header("x-oss-meta-sha256"), Some(SHA256));
    assert_eq!(
        requests[0].header("x-oss-meta-attempt-token"),
        Some(ATTEMPT)
    );
    assert_eq!(requests[1].method(), "PUT");
    assert!(requests[1].path().contains("partNumber=1"));
    assert!(requests[1].path().contains("uploadId=upload-1"));
    assert_eq!(requests[1].body, b"part-one");
}

#[tokio::test]
async fn initiate_direct_deep_cold_sends_the_requested_class_without_fallback() {
    let initiate = r#"<InitiateMultipartUploadResult>
  <Bucket>objport-loopback-bucket</Bucket>
  <Key>library%2Fraw%2Fa.NEF</Key>
  <UploadId>upload-1</UploadId>
  <EncodingType>url</EncodingType>
</InitiateMultipartUploadResult>"#;
    let server = mock(vec![ok(&[("x-oss-request-id", "init-1")], initiate)]).await;
    let storage = adapter(&server);

    let initiated = storage
        .initiate_multipart(InitiateRequest {
            key: &key(),
            class: StorageClass::DeepColdArchive,
            metadata: &portable(),
        })
        .await
        .unwrap();
    assert_eq!(initiated.upload_id, "upload-1");

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method(), "POST");
    assert_eq!(
        requests[0].header("x-oss-storage-class"),
        Some("DeepColdArchive")
    );
    assert_eq!(requests[0].header("x-oss-meta-sha256"), Some(SHA256));
}

#[tokio::test]
async fn copy_transition_surfaces_a_definitive_storage_class_rejection() {
    let server = mock(vec![
        head_response(&[("x-oss-server-side-encryption", "AES256")]),
        response(
            "400 Bad Request",
            &[("x-oss-request-id", "copy-reject")],
            "<Error><Code>InvalidStorageClass</Code></Error>",
        ),
    ])
    .await;
    let storage = adapter(&server);

    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::DeepColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].method(), "PUT");
}

#[tokio::test]
async fn upload_part_without_crc64_is_an_integrity_failure() {
    let server = mock(vec![ok(&[("etag", "\"PART-1-ETAG\"")], "")]).await;
    let storage = adapter(&server);

    let error = storage
        .upload_part(UploadPartRequest {
            key: &key(),
            upload_id: "upload-1",
            number: 1,
            data: b"part-one",
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
}

#[tokio::test]
async fn list_parts_preserves_opaque_quote_and_advances_marker() {
    let body = r#"<ListPartsResult>
  <Bucket>objport-loopback-bucket</Bucket>
  <Key>library%2Fraw%2Fa.NEF</Key>
  <UploadId>upload-1</UploadId>
  <EncodingType>url</EncodingType>
  <PartNumberMarker>0</PartNumberMarker>
  <NextPartNumberMarker>2</NextPartNumberMarker>
  <MaxParts>2</MaxParts>
  <IsTruncated>true</IsTruncated>
  <Part>
    <PartNumber>1</PartNumber>
    <ETag>"PART-1-ETAG"</ETag>
    <Size>8</Size>
    <HashCrc64ecma>123456789</HashCrc64ecma>
  </Part>
  <Part>
    <PartNumber>2</PartNumber>
    <ETag>"PART-2-ETAG"</ETag>
    <Size>8</Size>
    <HashCrc64ecma>987654321</HashCrc64ecma>
  </Part>
</ListPartsResult>"#;
    let server = mock(vec![ok(&[], body)]).await;
    let storage = adapter(&server);

    let page = storage
        .list_parts(ListPartsRequest {
            key: &key(),
            upload_id: "upload-1",
            marker: None,
        })
        .await
        .unwrap();
    assert_eq!(page.next_marker, Some(2));
    assert_eq!(page.parts.len(), 2);
    assert_eq!(page.parts[0].opaque.as_deref(), Some("\"PART-1-ETAG\""));
    assert_eq!(
        page.parts[1].checksum.as_ref().unwrap().value(),
        "000000003ade68b1"
    );

    let requests = server.requests.lock().unwrap();
    assert!(requests[0].path().contains("max-parts=1000"));
    assert!(requests[0].path().contains("uploadId=upload-1"));
}

#[tokio::test]
async fn list_parts_missing_upload_is_not_missing_object() {
    let server = mock(vec![response(
        "404 Not Found",
        &[
            (
                "x-oss-err",
                &base64(b"<Error><Code>NoSuchUpload</Code></Error>"),
            ),
            ("x-oss-request-id", "list-404"),
        ],
        "",
    )])
    .await;
    let storage = adapter(&server);

    let error = storage
        .list_parts(ListPartsRequest {
            key: &key(),
            upload_id: "upload-gone",
            marker: Some(2),
        })
        .await
        .unwrap_err();
    assert!(!error.is_missing_object());
    assert!(matches!(
        error,
        StorageError::MissingUpload { upload_id } if upload_id == "upload-gone"
    ));
}

#[tokio::test]
async fn complete_checks_versioning_then_sends_forbid_overwrite_and_quoted_etags() {
    let body = r#"<CompleteMultipartUploadResult>
  <Location>https://objport-loopback-bucket.oss-cn-hangzhou.aliyuncs.com/library%2Fraw%2Fa.NEF</Location>
  <Bucket>objport-loopback-bucket</Bucket>
  <Key>library%2Fraw%2Fa.NEF</Key>
  <EncodingType>url</EncodingType>
  <ETag>"FINAL-ETAG"</ETag>
</CompleteMultipartUploadResult>"#;
    let server = mock(vec![
        never_versioned(),
        ok(&[("x-oss-hash-crc64ecma", "123456789")], body),
    ])
    .await;
    let storage = adapter(&server);

    let completed = storage
        .complete_multipart(CompleteRequest {
            key: &key(),
            upload_id: "upload-1",
            parts: &[
                PartInfo {
                    number: 1,
                    size: 8,
                    checksum: None,
                    opaque: Some("\"PART-1-ETAG\"".into()),
                },
                PartInfo {
                    number: 2,
                    size: 8,
                    checksum: None,
                    opaque: Some("\"PART-2-ETAG\"".into()),
                },
            ],
            create_only: true,
        })
        .await
        .unwrap();
    assert_eq!(completed.identity.etag.as_deref(), Some("\"FINAL-ETAG\""));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "GET");
    assert_eq!(requests[1].method(), "POST");
    assert_eq!(requests[1].header("x-oss-forbid-overwrite"), Some("true"));
    let body = String::from_utf8(requests[1].body.clone()).unwrap();
    assert!(body.contains("<PartNumber>1</PartNumber><ETag>\"PART-1-ETAG\"</ETag>"));
    assert!(body.contains("<PartNumber>2</PartNumber><ETag>\"PART-2-ETAG\"</ETag>"));
}

#[tokio::test]
async fn complete_conflict_is_a_definite_already_exists_and_not_success() {
    let server = mock(vec![
        never_versioned(),
        response(
            "409 Conflict",
            &[],
            "<Error><Code>FileAlreadyExists</Code><Message>exists</Message></Error>",
        ),
    ])
    .await;
    let storage = adapter(&server);

    let error = storage
        .complete_multipart(CompleteRequest {
            key: &key(),
            upload_id: "upload-1",
            parts: &[PartInfo {
                number: 1,
                size: 8,
                checksum: None,
                opaque: Some("\"PART-1-ETAG\"".into()),
            }],
            create_only: true,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::AlreadyExists { .. }));
    assert!(error.is_conflict());
}

#[tokio::test]
async fn complete_200_error_document_is_an_uncertain_write_not_success() {
    // OSS can return HTTP 200 with an <Error> body while still committing the
    // completion. The adapter must not report success; it surfaces a transient
    // error so the engine reconciles with HEAD. Keep the known code, not raw
    // response text or identifiers that could contain reflected secrets.
    let server = mock(vec![
        never_versioned(),
        ok(
            &[("x-oss-request-id", "complete-200-error")],
            "<Error><Code>InternalError</Code><Message>still committing from https://proxy.example/callback?Signature=sig; Cookie: session=sess</Message></Error>",
        ),
    ])
    .await;
    let storage = adapter(&server);

    let error = storage
        .complete_multipart(CompleteRequest {
            key: &key(),
            upload_id: "upload-1",
            parts: &[PartInfo {
                number: 1,
                size: 8,
                checksum: None,
                opaque: Some("\"PART-1-ETAG\"".into()),
            }],
            create_only: true,
        })
        .await
        .unwrap_err();
    assert!(error.is_transient());
    let text = error.to_string();
    assert!(text.contains("HTTP 200"));
    assert!(text.contains("InternalError"));
    for secret in [
        "complete-200-error",
        "still committing",
        "https://proxy.example",
        "Signature",
        "sig",
        "Cookie",
        "session",
    ] {
        assert!(!text.contains(secret), "error leaked {secret}: {text}");
    }
}

#[tokio::test]
async fn complete_refuses_non_create_only_without_a_request() {
    let server = mock(vec![]).await;
    let storage = adapter(&server);

    let error = storage
        .complete_multipart(CompleteRequest {
            key: &key(),
            upload_id: "upload-1",
            parts: &[PartInfo {
                number: 1,
                size: 8,
                checksum: None,
                opaque: Some("\"PART-1-ETAG\"".into()),
            }],
            create_only: false,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn complete_refuses_when_versioning_could_have_been_enabled() {
    let server = mock(vec![ok(
        &[],
        "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>",
    )])
    .await;
    let storage = adapter(&server);

    let error = storage
        .complete_multipart(CompleteRequest {
            key: &key(),
            upload_id: "upload-1",
            parts: &[PartInfo {
                number: 1,
                size: 8,
                checksum: None,
                opaque: Some("\"PART-1-ETAG\"".into()),
            }],
            create_only: true,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    // Only the versioning preflight was sent; no Complete was attempted.
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method(), "GET");
}

#[tokio::test]
async fn head_maps_portable_metadata_crc64_and_identity() {
    let server = mock(vec![head_response(&[("x-oss-version-id", "v1")])]).await;
    let storage = adapter(&server);

    let head = storage
        .head_object(HeadRequest { key: &key() })
        .await
        .unwrap();
    assert_eq!(head.size, 42);
    assert_eq!(head.class, StorageClass::Standard);
    assert_eq!(head.identity.etag.as_deref(), Some("\"SRCETAG\""));
    assert_eq!(head.identity.version_id.as_deref(), Some("v1"));
    assert_eq!(head.sha256.as_ref().unwrap().value(), SHA256);
    assert_eq!(head.attempt_token.as_deref(), Some(ATTEMPT));
    assert_eq!(head.crc64_xz.as_ref().unwrap().value(), "00000000075bcd15");
}

#[tokio::test]
async fn head_rejects_malformed_owned_metadata() {
    let server = mock(vec![head_response(&[(
        "x-oss-meta-sha256",
        "still-not-a-sha256-digest",
    )])])
    .await;
    let storage = adapter(&server);

    let error = storage
        .head_object(HeadRequest { key: &key() })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
}

#[tokio::test]
async fn abort_maps_missing_upload_and_does_not_delete_the_object() {
    let server = mock(vec![response(
        "404 Not Found",
        &[
            (
                "x-oss-err",
                &base64(b"<Error><Code>NoSuchUpload</Code></Error>"),
            ),
            ("x-oss-request-id", "abort-404"),
        ],
        "",
    )])
    .await;
    let storage = adapter(&server);

    let error = storage
        .abort_multipart(AbortRequest {
            key: &key(),
            upload_id: "upload-gone",
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::MissingUpload { .. }));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "DELETE");
    assert!(requests[0].path().contains("uploadId=upload-gone"));
}

#[tokio::test]
async fn copy_transition_sends_source_etag_metadata_class_and_preserved_encryption() {
    let copy_body = r#"<CopyObjectResult>
  <ETag>"NEW-ETAG"</ETag>
  <LastModified>2018-12-28T09:41:56.000Z</LastModified>
</CopyObjectResult>"#;
    let server = mock(vec![
        head_response(&[("x-oss-server-side-encryption", "AES256")]),
        ok(
            &[
                ("x-oss-server-side-encryption", "AES256"),
                ("x-oss-version-id", "copy-v1"),
            ],
            copy_body,
        ),
    ])
    .await;
    let storage = adapter(&server);

    let result = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap();
    assert_eq!(result.identity.etag.as_deref(), Some("\"NEW-ETAG\""));
    assert_eq!(result.identity.version_id.as_deref(), Some("copy-v1"));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "HEAD");
    assert_eq!(requests[1].method(), "PUT");
    let copy = &requests[1];
    assert_eq!(
        copy.header("x-oss-copy-source"),
        Some("/objport-loopback-bucket/library/raw/a.NEF")
    );
    assert_eq!(
        copy.header("x-oss-copy-source-if-match"),
        Some("\"SRCETAG\"")
    );
    assert_eq!(copy.header("x-oss-metadata-directive"), Some("REPLACE"));
    assert_eq!(copy.header("x-oss-meta-sha256"), Some(SHA256));
    assert_eq!(copy.header("x-oss-meta-attempt-token"), Some(ATTEMPT));
    assert_eq!(copy.header("x-oss-storage-class"), Some("ColdArchive"));
    assert_eq!(copy.header("x-oss-server-side-encryption"), Some("AES256"));
    // A same-key transition must not turn its own destination guard on.
    assert!(copy.header("x-oss-forbid-overwrite").is_none());
}

#[tokio::test]
async fn copy_transition_accepts_an_app_owned_key_outside_the_legacy_prefix() {
    let copy_body = r#"<CopyObjectResult>
  <ETag>"NEW-ETAG"</ETag>
  <LastModified>2018-12-28T09:41:56.000Z</LastModified>
</CopyObjectResult>"#;
    let server = mock(vec![
        head_response(&[("x-oss-server-side-encryption", "AES256")]),
        ok(&[("x-oss-server-side-encryption", "AES256")], copy_body),
    ])
    .await;
    let storage = adapter(&server);

    let outside = ObjectKey::new("elsewhere/a.NEF").unwrap();
    storage
        .copy_transition(TransitionRequest {
            key: &outside,
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap();

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].method(), "PUT");
}

#[tokio::test]
async fn copy_transition_fails_closed_when_encryption_cannot_be_preserved() {
    let server = mock(vec![head_response(&[(
        "x-oss-server-side-encryption",
        "SM4",
    )])])
    .await;
    let storage = adapter(&server);

    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    // The source HEAD is diagnostic; no CopyObject was sent.
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method(), "HEAD");
}

#[tokio::test]
async fn copy_transition_requires_expected_etag_and_owned_metadata() {
    let server = mock(vec![head_response(&[])]).await;
    let storage = adapter(&server);

    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: None,
                version_id: Some("v1".into()),
            },
            metadata: &portable(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(server.requests.lock().unwrap().is_empty());

    let mut foreign = portable();
    foreign.attempt_token = "foreign-attempt".into();
    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &foreign,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Conflict { .. }));
    // Only the source HEAD was sent.
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn copy_transition_refuses_oversize_before_copy() {
    let headers = vec![
        ("content-length", "1000000001"),
        ("etag", "\"SRCETAG\""),
        ("x-oss-storage-class", "Standard"),
        ("x-oss-object-type", "Multipart"),
        ("x-oss-meta-sha256", SHA256),
        ("x-oss-meta-attempt-token", ATTEMPT),
        ("x-oss-hash-crc64ecma", "123456789"),
    ];
    let server = mock(vec![ok(&headers, "")]).await;
    let storage = adapter(&server);

    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::DeepColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method(), "HEAD");
}

fn acl_response(grant: &str) -> String {
    ok(
        &[],
        &format!(
            "<AccessControlPolicy><Owner><ID>owner-id</ID><DisplayName>owner</DisplayName></Owner><AccessControlList><Grant>{grant}</Grant></AccessControlList></AccessControlPolicy>"
        ),
    )
}

fn versioning_enabled() -> String {
    ok(
        &[],
        "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
    )
}

fn manual_source_head(extra: &[(&str, &str)]) -> String {
    let mut headers = vec![
        ("content-length", "42"),
        ("etag", "\"SRCETAG\""),
        ("last-modified", "Fri, 24 Feb 2012 06:07:48 GMT"),
        ("x-oss-storage-class", "Standard"),
        ("x-oss-object-type", "Normal"),
        ("x-oss-hash-crc64ecma", "123456789"),
        ("content-type", "image/x-nikon-nef"),
        ("cache-control", "max-age=60"),
        ("content-disposition", "attachment; filename=\"a.NEF\""),
        ("content-encoding", "identity"),
        ("content-language", "en-US"),
        ("expires", "Wed, 21 Oct 2026 07:28:00 GMT"),
        ("x-oss-meta-sha256", SHA256),
        ("x-oss-meta-attempt-token", ATTEMPT),
        ("x-oss-meta-photographer", "Alice"),
    ];
    for (name, value) in extra {
        if let Some(existing) = headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            existing.1 = value;
        } else {
            headers.push((name, value));
        }
    }
    ok(&headers, "")
}

fn manual_destination_head(class: &str, extra: &[(&str, &str)]) -> String {
    let mut headers = vec![
        ("content-length", "42"),
        ("etag", "\"NEW-ETAG\""),
        ("last-modified", "Fri, 24 Feb 2012 06:07:48 GMT"),
        ("x-oss-storage-class", class),
        ("x-oss-object-type", "Normal"),
        ("x-oss-hash-crc64ecma", "123456789"),
        ("content-type", "image/x-nikon-nef"),
        ("cache-control", "max-age=60"),
        ("content-disposition", "attachment; filename=\"a.NEF\""),
        ("content-encoding", "identity"),
        ("content-language", "en-US"),
        ("expires", "Wed, 21 Oct 2026 07:28:00 GMT"),
        ("x-oss-meta-sha256", SHA256),
        ("x-oss-meta-attempt-token", ATTEMPT),
        ("x-oss-meta-photographer", "Alice"),
    ];
    headers.extend_from_slice(extra);
    ok(&headers, "")
}

fn copy_result() -> &'static str {
    r#"<CopyObjectResult>
  <ETag>"NEW-ETAG"</ETag>
  <LastModified>2018-12-28T09:41:56.000Z</LastModified>
</CopyObjectResult>"#
}

fn manual_request<'a>(
    key: &'a ObjectKey,
    source_class: StorageClass,
    class: StorageClass,
    expected: &'a ObjectIdentity,
) -> ManualCopyRequest<'a> {
    ManualCopyRequest {
        key,
        class,
        expected_source_class: source_class,
        expected,
        max_bytes: 1_000_000_000,
    }
}

#[tokio::test]
async fn manual_copy_preserves_exact_standard_and_user_metadata_with_acl_and_no_tags() {
    let server = mock(vec![
        never_versioned(),
        acl_response("public-read"),
        manual_source_head(&[]),
        ok(&[], copy_result()),
        manual_destination_head("DeepColdArchive", &[]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };

    let result = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap();
    assert_eq!(result.identity.etag.as_deref(), Some("\"NEW-ETAG\""));

    let requests = recorded(&server);
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[0].method(), "GET");
    assert_eq!(requests[0].path(), format!("/{BUCKET}/?versioning"));
    assert_eq!(requests[1].method(), "GET");
    assert_eq!(
        requests[1].path(),
        format!("/{BUCKET}/library/raw/a.NEF?acl")
    );
    assert_eq!(requests[2].method(), "HEAD");
    assert_eq!(requests[3].method(), "PUT");
    assert_eq!(requests[4].method(), "HEAD");

    let copy = &requests[3];
    assert_eq!(
        copy.header("x-oss-copy-source"),
        Some("/objport-loopback-bucket/library/raw/a.NEF")
    );
    assert_eq!(
        copy.header("x-oss-copy-source-if-match"),
        Some("\"SRCETAG\"")
    );
    assert_eq!(copy.header("x-oss-metadata-directive"), Some("REPLACE"));
    assert_eq!(copy.header("content-type"), Some("image/x-nikon-nef"));
    assert_eq!(copy.header("cache-control"), Some("max-age=60"));
    assert_eq!(
        copy.header("content-disposition"),
        Some("attachment; filename=\"a.NEF\"")
    );
    assert_eq!(copy.header("content-encoding"), Some("identity"));
    assert_eq!(copy.header("content-language"), Some("en-US"));
    assert_eq!(
        copy.header("expires"),
        Some("Wed, 21 Oct 2026 07:28:00 GMT")
    );
    assert_eq!(copy.header("x-oss-meta-sha256"), Some(SHA256));
    assert_eq!(copy.header("x-oss-meta-attempt-token"), Some(ATTEMPT));
    assert_eq!(copy.header("x-oss-meta-photographer"), Some("Alice"));
    assert_eq!(copy.header("x-oss-object-acl"), Some("public-read"));
    assert_eq!(copy.header("x-oss-storage-class"), Some("DeepColdArchive"));
    // Tags use the provider's Copy default; no tagging operation is added.
    assert!(copy.header("x-oss-tagging").is_none());
    assert!(copy.header("x-oss-tagging-directive").is_none());
    // A truly plaintext source must not cause a fabricated SSE header.
    assert!(copy.header("x-oss-server-side-encryption").is_none());
    // Same-key copy must not turn on its own overwrite protection.
    assert!(copy.header("x-oss-forbid-overwrite").is_none());
}

#[tokio::test]
async fn manual_copy_accepts_an_external_object_without_a_local_crc_receipt() {
    let head_without_crc =
        manual_source_head(&[]).replace("x-oss-hash-crc64ecma: 123456789\r\n", "");
    let post_without_crc =
        manual_destination_head("Archive", &[]).replace("x-oss-hash-crc64ecma: 123456789\r\n", "");
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        head_without_crc,
        ok(&[], copy_result()),
        post_without_crc,
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let result = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::Archive,
            &expected,
        ))
        .await
        .unwrap();
    assert_eq!(result.identity.etag.as_deref(), Some("\"NEW-ETAG\""));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[3].method(), "PUT");
}

#[tokio::test]
async fn manual_copy_reapplies_aes256_and_kms_key_id_explicitly() {
    let aes_server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("x-oss-server-side-encryption", "AES256")]),
        ok(&[("x-oss-server-side-encryption", "AES256")], copy_result()),
        manual_destination_head("Archive", &[("x-oss-server-side-encryption", "AES256")]),
    ])
    .await;
    let aes_storage = adapter(&aes_server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    aes_storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::Archive,
            &expected,
        ))
        .await
        .unwrap();
    let requests = recorded(&aes_server);
    assert_eq!(
        requests[3].header("x-oss-server-side-encryption"),
        Some("AES256")
    );

    let kms_server = mock(vec![
        never_versioned(),
        acl_response("default"),
        manual_source_head(&[
            ("x-oss-server-side-encryption", "KMS"),
            ("x-oss-server-side-encryption-key-id", "key-1"),
        ]),
        ok(
            &[
                ("x-oss-server-side-encryption", "KMS"),
                ("x-oss-server-side-encryption-key-id", "key-1"),
            ],
            copy_result(),
        ),
        manual_destination_head(
            "ColdArchive",
            &[
                ("x-oss-server-side-encryption", "KMS"),
                ("x-oss-server-side-encryption-key-id", "key-1"),
            ],
        ),
    ])
    .await;
    let kms_storage = adapter(&kms_server);
    kms_storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::ColdArchive,
            &expected,
        ))
        .await
        .unwrap();
    let requests = recorded(&kms_server);
    assert_eq!(
        requests[3].header("x-oss-server-side-encryption"),
        Some("KMS")
    );
    assert_eq!(
        requests[3].header("x-oss-server-side-encryption-key-id"),
        Some("key-1")
    );
    assert_eq!(requests[3].header("x-oss-object-acl"), Some("default"));
}

#[tokio::test]
async fn manual_copy_skips_acl_denial_unknown_and_unparseable_without_a_copy() {
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };

    let denied = mock(vec![
        never_versioned(),
        response(
            "403 Forbidden",
            &[
                (
                    "x-oss-err",
                    &base64(b"<Error><Code>AccessDenied</Code></Error>"),
                ),
                ("x-oss-request-id", "acl-403"),
            ],
            "",
        ),
    ])
    .await;
    let storage = adapter(&denied);
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("permission denied"));
    let requests = recorded(&denied);
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.method() == "GET"));

    let unknown = mock(vec![never_versioned(), acl_response("team-only")]).await;
    let storage = adapter(&unknown);
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("documented values"));
    assert_eq!(unknown.requests.lock().unwrap().len(), 2);

    let malformed = mock(vec![
        never_versioned(),
        ok(
            &[],
            "<AccessControlPolicy><AccessControlList></AccessControlList></AccessControlPolicy>",
        ),
    ])
    .await;
    let storage = adapter(&malformed);
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("could not be read exactly"));
    assert_eq!(malformed.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn manual_copy_skips_unrepresentable_metadata_and_unsupported_encryption() {
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };

    let persistent = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("x-oss-persistent-headers", "x-test:dmFsdWU=")]),
    ])
    .await;
    let storage = adapter(&persistent);
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("metadata"));
    let requests = recorded(&persistent);
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.method() != "PUT"));

    for encryption in [
        ("x-oss-server-side-encryption", "SM4"),
        ("x-oss-server-side-encryption", "KMS"),
        ("x-oss-server-side-data-encryption", "SM4"),
    ] {
        let server = mock(vec![
            never_versioned(),
            acl_response("private"),
            manual_source_head(&[encryption]),
        ])
        .await;
        let storage = adapter(&server);
        let error = storage
            .copy_manual(manual_request(
                &key(),
                StorageClass::Standard,
                StorageClass::DeepColdArchive,
                &expected,
            ))
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::Unsupported { .. }));
        assert!(error.to_string().contains("encryption"));
        assert!(server
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.method() != "PUT"));
    }
}

#[tokio::test]
async fn manual_copy_refuses_a_versioned_bucket_before_reading_the_source() {
    let server = mock(vec![versioning_enabled()]).await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("versioning"));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method(), "GET");
    assert_eq!(requests[0].path(), format!("/{BUCKET}/?versioning"));
}

#[tokio::test]
async fn manual_copy_refuses_oversize_before_any_copy() {
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("content-length", "1000000001")]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("exceeds"));
    assert!(server
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.method() != "PUT"));
}

#[tokio::test]
async fn manual_copy_stale_expected_identity_is_a_conflict_before_any_put() {
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("etag", "\"FRESH-ETAG\"")]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Conflict { .. }));
    assert!(error.to_string().contains("identity changed"));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.method() != "PUT"));
}

#[tokio::test]
async fn manual_copy_412_is_a_conflict_not_success_and_is_not_retried() {
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[]),
        response(
            "412 Precondition Failed",
            &[
                (
                    "x-oss-err",
                    &base64(b"<Error><Code>PreconditionFailed</Code></Error>"),
                ),
                ("x-oss-request-id", "copy-412"),
            ],
            "",
        ),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Conflict { .. }));
    assert!(error.to_string().contains("412"));
    assert!(error.to_string().contains("no copy was applied"));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1
    );
}

#[tokio::test]
async fn manual_copy_post_head_metadata_mismatch_is_not_success() {
    let mut mismatched = manual_destination_head("DeepColdArchive", &[]);
    // Replace the exact Content-Type the source copy replayed.
    mismatched = mismatched.replace("image/x-nikon-nef", "text/plain");
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[]),
        ok(&[], copy_result()),
        mismatched,
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    assert!(error.to_string().contains("metadata did not match"));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 5);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1,
        "a post-copy mismatch must not be retried"
    );
}

#[tokio::test]
async fn manual_copy_refuses_an_archive_expected_source_class_before_any_request() {
    // The planner excludes archive-class sources; the adapter must not widen
    // that gate even if a caller supplies one. Extra mock responses would only
    // be consumed if the defensive gate were removed.
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[]),
        ok(&[], copy_result()),
        manual_destination_head("DeepColdArchive", &[]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Archive,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("not eligible"));
    assert!(recorded(&server).is_empty());
}

#[tokio::test]
async fn manual_copy_accepts_an_ia_source_class_without_widening_the_gate() {
    // The planner's eligible source set is Standard or IA. Keep IA working;
    // the archive classes are refused below.
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("x-oss-storage-class", "IA")]),
        ok(&[], copy_result()),
        manual_destination_head("DeepColdArchive", &[]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let result = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Ia,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap();
    assert_eq!(result.identity.etag.as_deref(), Some("\"NEW-ETAG\""));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 5);
    assert_eq!(
        requests[3].header("x-oss-storage-class"),
        Some("DeepColdArchive")
    );
}

#[tokio::test]
async fn manual_copy_lifecycle_class_change_with_same_etag_is_a_conflict_before_copy() {
    // A lifecycle transition can change the class while the ETag stays the
    // same. The fresh HEAD must be compared with the preflight class, not
    // trusted because the identity still matches.
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("x-oss-storage-class", "IA")]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Conflict { .. }));
    assert!(error.to_string().contains("storage class changed"));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.method() != "PUT"));
}

#[tokio::test]
async fn manual_copy_defensively_refuses_a_fresh_archive_class_even_with_the_same_etag() {
    // The ETag matches the preflight, but a lifecycle change made the source an
    // archive class. The adapter must still refuse rather than copy it.
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("x-oss-storage-class", "Archive")]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("archive-class"));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.method() != "PUT"));
}

/// An SSE key id without an encryption algorithm is an ambiguous raw SSE
/// observation: the SDK parses the algorithm as absent even though the key id
/// is present, so ordinary HEAD would treat the source as plaintext. Since SDK
/// pin 2be39c38d783932fc098c5d57ea85f5984c5c3c3, `replayable_copy_metadata`
/// withholds its snapshot for an orphan `x-oss-server-side-encryption-key-id`,
/// so `send_with_copy_metadata` returns `None` and the adapter refuses before
/// any copy.
#[tokio::test]
async fn manual_copy_refuses_orphan_sse_before_any_copy() {
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[("x-oss-server-side-encryption-key-id", "key-1")]),
        ok(&[], copy_result()),
        manual_destination_head("DeepColdArchive", &[]),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Unsupported { .. }));
    assert!(error.to_string().contains("metadata"));
    let requests = recorded(&server);
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.method() != "PUT"));
}

#[tokio::test]
async fn manual_copy_plaintext_to_encrypted_destination_is_not_success() {
    // The automatic transition accepts a plaintext source encrypted by bucket
    // defaults; a manual preserved copy promises exact preservation and must
    // reject that outcome.
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[]),
        ok(&[], copy_result()),
        manual_destination_head(
            "DeepColdArchive",
            &[("x-oss-server-side-encryption", "AES256")],
        ),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    assert!(error.to_string().contains("exact source encryption"));
    let requests = recorded(&server);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1,
        "an exact-preservation mismatch must not be retried"
    );
}

#[tokio::test]
async fn manual_copy_rejects_extra_destination_data_encryption() {
    // CopyObject cannot replay server-side data encryption. A destination that
    // reports it is not exact preservation, even when the algorithm matches.
    // The opt-in HEAD snapshot is withheld for data encryption, so the
    // post-copy exact-metadata comparison is the first check to reject it.
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[]),
        ok(&[], copy_result()),
        manual_destination_head(
            "DeepColdArchive",
            &[("x-oss-server-side-data-encryption", "SM4")],
        ),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    assert!(error.to_string().contains("metadata did not match"));
    assert_eq!(
        recorded(&server)
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1
    );
}

#[tokio::test]
async fn manual_copy_rejects_a_changed_kms_key_id() {
    let server = mock(vec![
        never_versioned(),
        acl_response("private"),
        manual_source_head(&[
            ("x-oss-server-side-encryption", "KMS"),
            ("x-oss-server-side-encryption-key-id", "key-1"),
        ]),
        ok(
            &[
                ("x-oss-server-side-encryption", "KMS"),
                ("x-oss-server-side-encryption-key-id", "key-1"),
            ],
            copy_result(),
        ),
        manual_destination_head(
            "DeepColdArchive",
            &[
                ("x-oss-server-side-encryption", "KMS"),
                ("x-oss-server-side-encryption-key-id", "key-2"),
            ],
        ),
    ])
    .await;
    let storage = adapter(&server);
    let expected = ObjectIdentity {
        etag: Some("\"SRCETAG\"".into()),
        version_id: None,
    };
    let error = storage
        .copy_manual(manual_request(
            &key(),
            StorageClass::Standard,
            StorageClass::DeepColdArchive,
            &expected,
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    assert!(error.to_string().contains("exact source encryption"));
    assert_eq!(
        recorded(&server)
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1
    );
}

#[tokio::test]
async fn manual_copy_check_is_read_only_and_reports_acl_refusals() {
    let eligible = mock(vec![manual_source_head(&[]), acl_response("public-read")]).await;
    let storage = adapter(&eligible);
    let check = storage
        .check_manual_copy(ManualCopyCheckRequest {
            key: &key(),
            class: StorageClass::DeepColdArchive,
        })
        .await
        .unwrap();
    assert_eq!(check, ManualCopyCheck::Eligible);
    let requests = recorded(&eligible);
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.method() != "PUT"));

    let unknown = mock(vec![manual_source_head(&[]), acl_response("team-only")]).await;
    let storage = adapter(&unknown);
    let check = storage
        .check_manual_copy(ManualCopyCheckRequest {
            key: &key(),
            class: StorageClass::DeepColdArchive,
        })
        .await
        .unwrap();
    match check {
        ManualCopyCheck::Ineligible { reason } => {
            assert!(reason.contains("documented values"));
        }
        ManualCopyCheck::Eligible => panic!("unknown ACL must not be eligible"),
    }
    assert!(unknown
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.method() != "PUT"));
}

async fn complete_one(
    storage: &OssStorage,
) -> Result<objport_core::CompletedMultipart, StorageError> {
    storage
        .complete_multipart(CompleteRequest {
            key: &key(),
            upload_id: "upload-1",
            parts: &[PartInfo {
                number: 1,
                size: 8,
                checksum: None,
                opaque: Some("\"PART-1-ETAG\"".into()),
            }],
            create_only: true,
        })
        .await
}

#[tokio::test]
async fn complete_success_without_etag_is_transient_not_success() {
    let body = format!(
        "<CompleteMultipartUploadResult><Bucket>{BUCKET}</Bucket><Key>library%2Fraw%2Fa.NEF</Key><EncodingType>url</EncodingType></CompleteMultipartUploadResult>"
    );
    let server = mock(vec![never_versioned(), ok(&[], &body)]).await;
    let storage = adapter(&server);

    let error = complete_one(&storage).await.unwrap_err();
    assert!(error.is_transient());
    assert!(error.to_string().contains("reconcile with HEAD"));
}

#[tokio::test]
async fn complete_success_with_mismatched_bucket_is_transient() {
    let body = r#"<CompleteMultipartUploadResult>
  <Bucket>other-bucket</Bucket>
  <Key>library%2Fraw%2Fa.NEF</Key>
  <EncodingType>url</EncodingType>
  <ETag>"FINAL-ETAG"</ETag>
</CompleteMultipartUploadResult>"#;
    let server = mock(vec![never_versioned(), ok(&[], body)]).await;
    let storage = adapter(&server);

    let error = complete_one(&storage).await.unwrap_err();
    assert!(error.is_transient());
}

#[tokio::test]
async fn complete_success_with_mismatched_key_is_transient() {
    let body = r#"<CompleteMultipartUploadResult>
  <Bucket>objport-loopback-bucket</Bucket>
  <Key>library/raw/other.NEF</Key>
  <ETag>"FINAL-ETAG"</ETag>
</CompleteMultipartUploadResult>"#;
    let server = mock(vec![never_versioned(), ok(&[], body)]).await;
    let storage = adapter(&server);

    let error = complete_one(&storage).await.unwrap_err();
    assert!(error.is_transient());
}

#[tokio::test]
async fn complete_malformed_success_body_drops_arbitrary_diagnostic_values() {
    let server = mock(vec![
        never_versioned(),
        ok(
            &[
                ("x-oss-request-id", "Cookie: session=synthetic-session"),
                (
                    "x-oss-host-id",
                    "https://proxy.example.test/?Signature=synthetic-signature",
                ),
                ("x-oss-ec", "synthetic-key-fragment"),
            ],
            "<not-a-complete-result>",
        ),
    ])
    .await;
    let storage = adapter(&server);

    let error = complete_one(&storage).await.unwrap_err();
    assert!(error.is_transient());
    let text = error.to_string();
    assert!(text.contains("CompleteMultipartUpload"));
    assert!(text.contains("200"));
    assert!(text.contains("may_have_applied=true"));
    for secret in [
        "synthetic-session",
        "synthetic-signature",
        "synthetic-key-fragment",
        "<not-a-complete-result>",
    ] {
        assert!(!text.contains(secret), "error leaked {secret}: {text}");
    }
}

#[tokio::test]
async fn complete_etag_only_receipt_is_uncertain_without_replay() {
    let server = mock(vec![
        never_versioned(),
        ok(&[], r#"<CompleteMultipartUploadResult><ETag>"FINAL-ETAG"</ETag></CompleteMultipartUploadResult>"#),
    ])
    .await;
    let storage = adapter(&server);

    let error = complete_one(&storage).await.unwrap_err();
    assert!(error.is_transient());
    assert!(error.to_string().contains("may_have_applied=true"));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2); // versioning check, then exactly one Complete
    assert_eq!(requests[1].method(), "POST");
    assert!(requests[1].path().contains("uploadId=upload-1"));
}

#[tokio::test]
async fn head_app_owned_standard_without_crc64_is_integrity_failure() {
    let server = mock(vec![head_response_custom("Standard", true, &[])]).await;
    let storage = adapter(&server);

    let error = storage
        .head_object(HeadRequest { key: &key() })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    assert!(error.to_string().contains("CRC64"));
}

#[tokio::test]
async fn head_post_copy_archive_may_omit_crc64() {
    let server = mock(vec![head_response_custom("ColdArchive", true, &[])]).await;
    let storage = adapter(&server);

    let head = storage
        .head_object(HeadRequest { key: &key() })
        .await
        .unwrap();
    assert_eq!(head.class, StorageClass::ColdArchive);
    assert_eq!(head.crc64_xz, None);
}

#[tokio::test]
async fn head_non_owned_standard_without_crc64_remains_available_for_conflict_detection() {
    let server = mock(vec![head_response_custom("Standard", false, &[])]).await;
    let storage = adapter(&server);

    let head = storage
        .head_object(HeadRequest { key: &key() })
        .await
        .unwrap();
    assert_eq!(head.class, StorageClass::Standard);
    assert_eq!(head.crc64_xz, None);
    assert!(head.sha256.is_none());
    assert!(head.attempt_token.is_none());
}

#[tokio::test]
async fn copy_transition_verifies_algorithm_only_kms_with_a_destination_head() {
    let copy_body = r#"<CopyObjectResult>
  <ETag>"NEW-ETAG"</ETag>
  <LastModified>2018-12-28T09:41:56.000Z</LastModified>
</CopyObjectResult>"#;
    let server = mock(vec![
        head_response(&[
            ("x-oss-server-side-encryption", "KMS"),
            ("x-oss-server-side-encryption-key-id", "key-1"),
        ]),
        ok(&[("x-oss-server-side-encryption", "KMS")], copy_body),
        destination_head(
            "ColdArchive",
            &[
                ("x-oss-server-side-encryption", "KMS"),
                ("x-oss-server-side-encryption-key-id", "key-1"),
            ],
        ),
    ])
    .await;
    let storage = adapter(&server);

    let result = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap();
    assert_eq!(result.identity.etag.as_deref(), Some("\"NEW-ETAG\""));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].method(), "PUT");
    assert_eq!(
        requests[1].header("x-oss-server-side-encryption-key-id"),
        Some("key-1")
    );
    assert_eq!(requests[2].method(), "HEAD");
    assert_eq!(requests[2].path(), format!("/{BUCKET}/library/raw/a.NEF"));
}

#[tokio::test]
async fn copy_transition_rejects_explicit_kms_key_mismatch_without_retry() {
    let copy_body = r#"<CopyObjectResult>
  <ETag>"NEW-ETAG"</ETag>
  <LastModified>2018-12-28T09:41:56.000Z</LastModified>
</CopyObjectResult>"#;
    let server = mock(vec![
        head_response(&[
            ("x-oss-server-side-encryption", "KMS"),
            ("x-oss-server-side-encryption-key-id", "key-1"),
        ]),
        ok(
            &[
                ("x-oss-server-side-encryption", "KMS"),
                ("x-oss-server-side-encryption-key-id", "key-2"),
            ],
            copy_body,
        ),
    ])
    .await;
    let storage = adapter(&server);

    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1
    );
}

#[tokio::test]
async fn copy_transition_rejects_algorithm_only_kms_without_head_key_proof() {
    let copy_body = r#"<CopyObjectResult>
  <ETag>"NEW-ETAG"</ETag>
  <LastModified>2018-12-28T09:41:56.000Z</LastModified>
</CopyObjectResult>"#;
    let server = mock(vec![
        head_response(&[
            ("x-oss-server-side-encryption", "KMS"),
            ("x-oss-server-side-encryption-key-id", "key-1"),
        ]),
        ok(&[("x-oss-server-side-encryption", "KMS")], copy_body),
        destination_head("ColdArchive", &[("x-oss-server-side-encryption", "KMS")]),
    ])
    .await;
    let storage = adapter(&server);

    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1
    );
}

#[tokio::test]
async fn copy_transition_rejects_algorithm_only_kms_with_a_different_head_key() {
    let copy_body = r#"<CopyObjectResult>
  <ETag>"NEW-ETAG"</ETag>
  <LastModified>2018-12-28T09:41:56.000Z</LastModified>
</CopyObjectResult>"#;
    let server = mock(vec![
        head_response(&[
            ("x-oss-server-side-encryption", "KMS"),
            ("x-oss-server-side-encryption-key-id", "key-1"),
        ]),
        ok(&[("x-oss-server-side-encryption", "KMS")], copy_body),
        destination_head(
            "ColdArchive",
            &[
                ("x-oss-server-side-encryption", "KMS"),
                ("x-oss-server-side-encryption-key-id", "key-2"),
            ],
        ),
    ])
    .await;
    let storage = adapter(&server);

    let error = storage
        .copy_transition(TransitionRequest {
            key: &key(),
            class: StorageClass::ColdArchive,
            expected: &ObjectIdentity {
                etag: Some("\"SRCETAG\"".into()),
                version_id: None,
            },
            metadata: &portable(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::Integrity { .. }));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method() == "PUT")
            .count(),
        1
    );
}

#[tokio::test]
async fn adapter_debug_never_renders_credentials() {
    let server = mock(vec![]).await;
    let storage = OssStorage::new(
        OssConfig::new(BUCKET, REGION)
            .with_endpoint(server.endpoint.clone())
            .with_exclusive_prefix("library"),
        Credentials::new("synthetic-access-key-id", "synthetic-secret"),
    )
    .unwrap();
    let rendered = format!("{storage:?}");
    assert!(!rendered.contains("synthetic-access-key-id"));
    assert!(!rendered.contains("synthetic-secret"));
    assert!(!rendered.contains("Authorization"));
    assert!(!rendered.contains("Signature"));
}

#[tokio::test]
async fn client_construction_is_offline() {
    // Client construction is configuration-only; no socket is opened.
    let storage = OssStorage::new(
        OssConfig::new(BUCKET, REGION).with_endpoint("http://127.0.0.1:1"),
        Credentials::new("synthetic-access-key-id", "synthetic-secret"),
    )
    .unwrap();
    assert_eq!(storage.bucket(), BUCKET);
}
