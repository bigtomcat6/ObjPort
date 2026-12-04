// SPDX-License-Identifier: Apache-2.0
//! Offline integration tests for the OSS browsing adapter.
//!
//! Every test uses a synthetic loopback HTTP server bound to 127.0.0.1, fixed
//! synthetic credentials and no external endpoint. They assert the adapter's
//! wire behavior and its mapping into `objport_core::browser` types.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use objport_core::browser::{
    BrowseErrorKind, BrowseStorage, Discovery, RestorePriority, RestoreState,
};
use objport_core::{ObjectKey, Storage, StorageClass};
use objport_oss::browser::{OssBrowseStorage, OssDiscovery};
use objport_oss::{Credentials, OssConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const BUCKET: &str = "objport-browser-bucket";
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

struct Mock {
    endpoint: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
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

fn credentials() -> Credentials {
    Credentials::new(AK, SK)
}

fn browse(mock: &Mock) -> OssBrowseStorage {
    browse_in(BUCKET, mock)
}

fn browse_in(bucket: &str, mock: &Mock) -> OssBrowseStorage {
    OssBrowseStorage::new(
        OssConfig::new(bucket, REGION).with_endpoint(mock.endpoint.clone()),
        credentials(),
    )
    .unwrap()
}

fn discovery(mock: &Mock) -> OssDiscovery {
    OssDiscovery::new(mock.endpoint.clone(), REGION, credentials()).unwrap()
}

/// Assert the loopback request carries a well-formed OSS V4 signature for the
/// synthetic credentials. The fixture never contacts a real endpoint.
fn assert_signed_v4(request: &Recorded) {
    let authorization = request
        .header("authorization")
        .expect("the SDK signs every request");
    assert!(
        authorization.starts_with(&format!("OSS4-HMAC-SHA256 Credential={AK}/")),
        "authorization was {authorization}"
    );
    let date = request.header("x-oss-date").expect("x-oss-date header");
    assert_eq!(date.len(), 16, "x-oss-date was {date}");
    assert!(date.ends_with('Z'));
    assert!(
        authorization.contains(&format!(
            "/{}/cn-hangzhou/oss/aliyun_v4_request",
            &date[..8]
        )),
        "authorization was {authorization}"
    );
    let signature = authorization
        .rsplit_once(",Signature=")
        .map(|(_, signature)| signature)
        .expect("signature component");
    assert_eq!(signature.len(), 64, "signature was {signature}");
    assert!(signature.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!authorization.contains(SK));
}

#[tokio::test]
async fn discovery_lists_buckets_without_owner_and_normalizes_regions() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListAllMyBucketsResult>
  <Buckets>
    <Bucket>
      <Name>photos</Name>
      <Location>oss-cn-hangzhou</Location>
      <Region>cn-hangzhou</Region>
      <ExtranetEndpoint>oss-cn-hangzhou.aliyuncs.com</ExtranetEndpoint>
      <StorageClass>Standard</StorageClass>
    </Bucket>
    <Bucket>
      <Name>backup</Name>
      <Location>oss-ap-southeast-1</Location>
      <StorageClass>IA</StorageClass>
    </Bucket>
  </Buckets>
</ListAllMyBucketsResult>"#;
    let server = mock(vec![ok(&[("x-oss-request-id", "buckets-1")], body)]).await;
    let page = discovery(&server).list_buckets(None).await.unwrap();
    assert_eq!(page.buckets.len(), 2);
    assert_eq!(page.buckets[0].name, "photos");
    assert_eq!(page.buckets[0].region, "cn-hangzhou");
    assert_eq!(page.buckets[1].name, "backup");
    assert_eq!(page.buckets[1].region, "ap-southeast-1");
    assert!(page.next.is_none());

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "GET");
    assert_eq!(requests[0].path(), "/?max-keys=1000");
    assert!(requests[0].header("authorization").is_some());
}

#[tokio::test]
async fn discovery_maps_access_denied_with_request_id_and_ec_without_leaking_text() {
    let body = r#"<Error><Code>AccessDenied</Code><Message>reflected authorization: secret</Message><RequestId>request-1</RequestId><HostId>host-1</HostId><EC>ec-1</EC></Error>"#;
    let server = mock(vec![response("403 Forbidden", &[], body)]).await;
    let error = discovery(&server).list_buckets(None).await.unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::PermissionDenied));
    assert_eq!(error.request_id.as_deref(), Some("request-1"));
    assert_eq!(error.error_code.as_deref(), Some("ec-1"));
    assert_eq!(error.service_code(), Some("AccessDenied"));
    assert_eq!(error.host_id(), Some("host-1"));
    let rendered = error.to_string();
    assert!(!rendered.contains("secret"));
    assert!(!rendered.contains("host-1"));
}

#[tokio::test]
async fn list_dir_maps_objects_prefixes_restore_and_continuation() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>objport-browser-bucket</Name>
  <Prefix>photos/</Prefix>
  <Delimiter>/</Delimiter>
  <EncodingType>url</EncodingType>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>token-2</NextContinuationToken>
  <Contents>
    <Key>photos/raw%20one.nef</Key>
    <LastModified>2024-01-02T03:04:05.000Z</LastModified>
    <ETag>"ETAG1"</ETag>
    <Size>42</Size>
    <StorageClass>ColdArchive</StorageClass>
    <RestoreInfo>ongoing-request="false", expiry-date="Fri, 21 Dec 2012 00:00:00 GMT"</RestoreInfo>
  </Contents>
  <Contents>
    <Key>photos/folder/</Key>
    <StorageClass>Standard</StorageClass>
  </Contents>
  <CommonPrefixes><Prefix>photos/sub/</Prefix></CommonPrefixes>
</ListBucketResult>"#;
    let server = mock(vec![ok(&[], body)]).await;
    let page = browse(&server)
        .list_dir("photos/", Some("/"), None)
        .await
        .unwrap();
    assert_eq!(page.objects.len(), 2);
    assert_eq!(page.objects[0].key.as_str(), "photos/raw one.nef");
    assert_eq!(page.objects[0].size, 42);
    assert_eq!(page.objects[0].storage_class, StorageClass::ColdArchive);
    assert_eq!(
        page.objects[0].restore,
        Some(RestoreState::Ready {
            expiry: "Fri, 21 Dec 2012 00:00:00 GMT".into()
        })
    );
    assert_eq!(page.objects[1].key.as_str(), "photos/folder/");
    assert!(page.objects[1].key.is_folder_marker());
    assert_eq!(page.objects[1].size, 0);
    assert_eq!(page.prefixes, vec!["photos/sub/"]);
    assert_eq!(page.next.as_deref(), Some("token-2"));

    let requests = server.requests.lock().unwrap();
    let path = requests[0].path();
    assert!(path.contains("list-type=2"));
    assert!(path.contains("prefix=photos%2F"));
    assert!(path.contains("delimiter=%2F"));
}

#[tokio::test]
async fn non_marker_object_without_a_size_fails_closed() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>objport-browser-bucket</Name>
  <Contents>
    <Key>photos/raw.nef</Key>
    <StorageClass>Standard</StorageClass>
  </Contents>
</ListBucketResult>"#;
    let server = mock(vec![ok(&[], body)]).await;
    let error = browse(&server)
        .list_dir("photos/", None, None)
        .await
        .unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::Integrity));
    assert!(!error.to_string().contains("raw.nef"));
}

#[tokio::test]
async fn delimiter_listing_does_not_duplicate_a_marker_already_in_common_prefixes() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>objport-browser-bucket</Name>
  <EncodingType>url</EncodingType>
  <Contents>
    <Key>photos/folder/</Key>
    <StorageClass>Standard</StorageClass>
  </Contents>
  <CommonPrefixes><Prefix>photos/folder/</Prefix></CommonPrefixes>
</ListBucketResult>"#;
    let server = mock(vec![ok(&[], body)]).await;
    let page = browse(&server)
        .list_dir("photos/", Some("/"), None)
        .await
        .unwrap();
    assert!(page.objects.is_empty());
    assert_eq!(page.prefixes, vec!["photos/folder/"]);
}

#[tokio::test]
async fn recursive_marker_listing_feeds_a_signed_exact_trailing_slash_delete() {
    // With no delimiter, a real zero-byte `album/empty/` marker is a real key
    // that a confirmed recursive delete can select. OSS may omit Size for the
    // marker; the URL-encoded listing still decodes to the exact key.
    let listing = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>objport-browser-bucket</Name>
  <Prefix>album%2F</Prefix>
  <EncodingType>url</EncodingType>
  <IsTruncated>false</IsTruncated>
  <Contents>
    <Key>album%2Fempty%2F</Key>
    <StorageClass>Standard</StorageClass>
  </Contents>
  <Contents>
    <Key>album%2Ffilled%2Fa.bin</Key>
    <Size>3</Size>
    <StorageClass>Standard</StorageClass>
  </Contents>
</ListBucketResult>"#;
    let deletion = r#"<DeleteResult><EncodingType>url</EncodingType><Deleted><Key>album%2Fempty%2F</Key></Deleted><Deleted><Key>album%2Ffilled%2Fa.bin</Key></Deleted></DeleteResult>"#;
    let server = mock(vec![ok(&[], listing), ok(&[], deletion)]).await;

    let adapter = browse(&server);
    let page = adapter.list_dir("album/", None, None).await.unwrap();
    assert!(page.prefixes.is_empty());
    assert_eq!(page.objects.len(), 2);
    assert_eq!(page.objects[0].key.as_str(), "album/empty/");
    assert!(page.objects[0].key.is_folder_marker());
    assert_eq!(page.objects[0].size, 0);
    assert_eq!(page.objects[1].key.as_str(), "album/filled/a.bin");
    assert!(!page.objects[1].key.is_folder_marker());

    let keys = vec![
        ObjectKey::folder_marker("album/empty/").unwrap(),
        ObjectKey::new("album/filled/a.bin").unwrap(),
    ];
    let result = adapter.delete_quiet(&keys).await.unwrap();
    assert_eq!(result.confirmed, keys);
    assert!(result.failed.is_empty());
    assert!(result.unconfirmed.is_empty());

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method(), "GET");
    assert_signed_v4(&requests[0]);
    assert!(requests[0].path().contains("list-type=2"));
    assert!(requests[0].path().contains("prefix=album%2F"));
    assert!(!requests[0].path().contains("delimiter"));
    assert_eq!(requests[1].method(), "POST");
    assert_signed_v4(&requests[1]);
    assert!(requests[1].path().contains("delete"));
    assert_eq!(
        String::from_utf8(requests[1].body.clone()).unwrap(),
        "<Delete><Quiet>false</Quiet><Object><Key>album/empty/</Key></Object><Object><Key>album/filled/a.bin</Key></Object></Delete>",
        "the delete body must carry the exact trailing-slash key"
    );
    assert!(requests[1].header("content-md5").is_some());
}

#[tokio::test]
async fn delete_batch_never_accepts_an_unsuffixed_marker_as_confirmation() {
    // Requesting `album/empty/` and receiving `album/empty` must not silently
    // confirm the marker; the response key is a different object.
    let body = r#"<DeleteResult><Deleted><Key>album/empty</Key></Deleted></DeleteResult>"#;
    let server = mock(vec![ok(&[], body)]).await;
    let keys = vec![ObjectKey::folder_marker("album/empty/").unwrap()];
    let error = browse(&server).delete_quiet(&keys).await.unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::Integrity));
}

#[tokio::test]
async fn head_details_preserves_restore_crc_metadata_and_version() {
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let server = mock(vec![response(
        "200 OK",
        &[
            ("content-length", "42"),
            ("etag", "\"ETAG1\""),
            ("x-oss-storage-class", "ColdArchive"),
            ("x-oss-version-id", "version-1"),
            ("x-oss-hash-crc64ecma", "123456789"),
            ("x-oss-meta-sha256", sha),
            (
                "x-oss-restore",
                "ongoing-request=\"false\", expiry-date=\"Fri, 21 Dec 2012 00:00:00 GMT\"",
            ),
            ("x-oss-meta-camera", "raw"),
        ],
        "",
    )])
    .await;
    let key = ObjectKey::new("photos/raw.nef").unwrap();
    let details = browse(&server).head_details(&key).await.unwrap();
    assert_eq!(details.key, key);
    assert_eq!(details.size, 42);
    assert_eq!(details.storage_class, StorageClass::ColdArchive);
    assert_eq!(details.etag.as_deref(), Some("\"ETAG1\""));
    assert_eq!(details.version_id.as_deref(), Some("version-1"));
    assert_eq!(
        details.crc64_xz.as_ref().unwrap().value(),
        "00000000075bcd15"
    );
    assert_eq!(details.sha256.as_ref().unwrap().value(), sha);
    assert_eq!(
        details.metadata.get("camera").map(String::as_str),
        Some("raw")
    );
    assert_eq!(
        details.restore,
        Some(RestoreState::Ready {
            expiry: "Fri, 21 Dec 2012 00:00:00 GMT".into()
        })
    );
}

#[tokio::test]
async fn head_without_restore_header_marks_archive_unrestored_but_standard_unreported() {
    let server = mock(vec![
        response(
            "200 OK",
            &[
                ("content-length", "1"),
                ("etag", "\"A\""),
                ("x-oss-storage-class", "Archive"),
            ],
            "",
        ),
        response(
            "200 OK",
            &[
                ("content-length", "1"),
                ("etag", "\"S\""),
                ("x-oss-storage-class", "Standard"),
            ],
            "",
        ),
    ])
    .await;
    let adapter = browse(&server);
    let archive = adapter
        .head_details(&ObjectKey::new("archive.bin").unwrap())
        .await
        .unwrap();
    assert_eq!(archive.restore, Some(RestoreState::Unrestored));
    let standard = adapter
        .head_details(&ObjectKey::new("standard.bin").unwrap())
        .await
        .unwrap();
    assert_eq!(standard.restore, None);
}

#[tokio::test]
async fn get_range_streams_body_and_preserves_content_range_and_identity() {
    let body = "0123456789";
    let server = mock(vec![response(
        "206 Partial Content",
        &[
            ("content-length", "10"),
            ("content-range", "bytes 10-19/20"),
            ("etag", "\"ETAG1\""),
            ("x-oss-hash-crc64ecma", "123456789"),
        ],
        body,
    )])
    .await;
    let key = ObjectKey::new("photos/raw.bin").unwrap();
    let response = browse(&server)
        .get_range(&key, 10, "\"ETAG1\"")
        .await
        .unwrap();
    assert_eq!(response.data, body.as_bytes());
    assert_eq!(response.etag, "\"ETAG1\"");
    assert_eq!(response.content_length, 10);
    assert_eq!(response.content_range.as_deref(), Some("bytes 10-19/20"));
    assert_eq!(response.object_size, Some(20));

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "GET");
    assert_eq!(requests[0].header("range"), Some("bytes=10-"));
    assert_eq!(requests[0].header("if-match"), Some("\"ETAG1\""));
}

#[tokio::test]
async fn get_range_stream_exposes_the_provider_body_chunks() {
    let body = "0123456789";
    let server = mock(vec![response(
        "206 Partial Content",
        &[
            ("content-length", "10"),
            ("content-range", "bytes 10-19/20"),
            ("etag", "\"ETAG1\""),
        ],
        body,
    )])
    .await;
    let key = ObjectKey::new("photos/raw.bin").unwrap();
    let mut stream = browse(&server)
        .get_range_stream(&key, 10, "\"ETAG1\"")
        .await
        .unwrap();
    assert_eq!(stream.http_status, 206);
    assert_eq!(stream.content_length, 10);
    assert_eq!(stream.content_range.as_deref(), Some("bytes 10-19/20"));
    assert_eq!(stream.object_size, Some(20));
    let mut received = Vec::new();
    while let Some(chunk) = stream.body.next().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(received, body.as_bytes());

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].header("range"), Some("bytes=10-"));
    assert_eq!(requests[0].header("if-match"), Some("\"ETAG1\""));
}

#[tokio::test]
async fn get_range_rejects_ignored_range_and_bad_declared_length() {
    let ignored = mock(vec![ok(&[("etag", "\"ETAG1\"")], "whole object")]).await;
    let key = ObjectKey::new("photos/raw.bin").unwrap();
    let error = browse(&ignored)
        .get_range(&key, 10, "\"ETAG1\"")
        .await
        .unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::RangeInvalid));

    let short = mock(vec![response(
        "200 OK",
        &[("content-length", "99"), ("etag", "\"ETAG1\"")],
        "short",
    )])
    .await;
    let error = browse(&short)
        .get_range(&key, 0, "\"ETAG1\"")
        .await
        .unwrap_err();
    assert!(matches!(
        error.kind,
        BrowseErrorKind::Integrity | BrowseErrorKind::Transient
    ));
}

#[tokio::test]
async fn create_folder_puts_a_zero_byte_forbid_overwrite_marker() {
    let server = mock(vec![ok(
        &[("etag", "\"F\""), ("x-oss-request-id", "put-1")],
        "",
    )])
    .await;
    browse(&server).create_folder("photos/2025").await.unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "PUT");
    assert_eq!(requests[0].path(), "/objport-browser-bucket/photos/2025/");
    assert_eq!(requests[0].header("x-oss-forbid-overwrite"), Some("true"));
    assert!(requests[0].body.is_empty());
}

#[tokio::test]
async fn create_folder_conflict_maps_to_already_exists() {
    let body = r#"<Error><Code>FileAlreadyExists</Code><Message>x</Message><RequestId>r</RequestId></Error>"#;
    let server = mock(vec![response("409 Conflict", &[], body)]).await;
    let error = browse(&server)
        .create_folder("photos/2025/")
        .await
        .unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::AlreadyExists));
    assert_eq!(error.request_id.as_deref(), Some("r"));
}

#[tokio::test]
async fn delete_quiet_accounts_confirmed_failed_and_unconfirmed_keys() {
    let body = r#"<DeleteResult><Deleted><Key>a.bin</Key></Deleted><Error><Key>b.bin</Key><Code>AccessDenied</Code><Message>secret text</Message></Error></DeleteResult>"#;
    let server = mock(vec![ok(
        &[("x-oss-request-id", "delete-1"), ("x-oss-ec", "ec-delete")],
        body,
    )])
    .await;
    let keys = vec![
        ObjectKey::new("a.bin").unwrap(),
        ObjectKey::new("b.bin").unwrap(),
        ObjectKey::new("c.bin").unwrap(),
    ];
    let result = browse(&server).delete_quiet(&keys).await.unwrap();
    assert_eq!(result.confirmed, vec![ObjectKey::new("a.bin").unwrap()]);
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].key, ObjectKey::new("b.bin").unwrap());
    assert_eq!(
        result.failed[0].error.error_code.as_deref(),
        Some("ec-delete")
    );
    assert!(!result.failed[0].error.to_string().contains("secret text"));
    assert_eq!(result.unconfirmed, vec![ObjectKey::new("c.bin").unwrap()]);

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0].method(), "POST");
    assert!(requests[0].path().contains("delete"));
    assert!(String::from_utf8_lossy(&requests[0].body).contains("<Quiet>false</Quiet>"));
    assert!(requests[0].header("content-md5").is_some());
}

#[tokio::test]
async fn restore_maps_priorities_and_requires_head_expiry_for_already_restored() {
    let started = mock(vec![response(
        "202 Accepted",
        &[("x-oss-request-id", "restore-202")],
        "",
    )])
    .await;
    let key = ObjectKey::new("cold.bin").unwrap();
    let outcome = browse(&started)
        .restore(&key, 30, RestorePriority::High)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        objport_core::browser::RestoreOutcome::Initiated
    ));
    {
        let requests = started.requests.lock().unwrap();
        assert!(String::from_utf8_lossy(&requests[0].body).contains("<Tier>Expedited</Tier>"));
    }

    let already = mock(vec![
        ok(&[("x-oss-object-restore-priority", "Standard")], ""),
        response(
            "200 OK",
            &[
                ("content-length", "1"),
                ("etag", "\"E\""),
                ("x-oss-storage-class", "ColdArchive"),
                (
                    "x-oss-restore",
                    "ongoing-request=\"false\", expiry-date=\"Fri, 21 Dec 2012 00:00:00 GMT\"",
                ),
            ],
            "",
        ),
    ])
    .await;
    let outcome = browse(&already)
        .restore(&key, 2, RestorePriority::Standard)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        objport_core::browser::RestoreOutcome::AlreadyRestored {
            expiry: "Fri, 21 Dec 2012 00:00:00 GMT".into()
        }
    );
    let requests = already.requests.lock().unwrap();
    assert!(!String::from_utf8_lossy(&requests[0].body).contains("<Tier>"));
    assert!(String::from_utf8_lossy(&requests[0].body).contains("<Days>2</Days>"));
    assert_eq!(requests[1].method(), "HEAD");
}

#[tokio::test]
async fn fragments_page_with_both_markers_and_abort_the_named_upload() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListMultipartUploadsResult>
  <Bucket>objport-browser-bucket</Bucket>
  <IsTruncated>true</IsTruncated>
  <NextKeyMarker>photos/b.nef</NextKeyMarker>
  <NextUploadIdMarker>upload-2</NextUploadIdMarker>
  <Upload>
    <Key>photos/a.nef</Key>
    <UploadId>upload-1</UploadId>
    <Initiated>2024-02-03T04:05:06.000Z</Initiated>
    <StorageClass>Standard</StorageClass>
  </Upload>
</ListMultipartUploadsResult>"#;
    let server = mock(vec![ok(&[], body), response("204 No Content", &[], "")]).await;
    let adapter = browse(&server);
    let page = adapter.list_fragments("photos/", None, None).await.unwrap();
    assert_eq!(page.fragments.len(), 1);
    assert_eq!(page.fragments[0].key.as_str(), "photos/a.nef");
    assert_eq!(page.fragments[0].upload_id, "upload-1");
    assert_eq!(page.next_key.as_deref(), Some("photos/b.nef"));
    assert_eq!(page.next_upload.as_deref(), Some("upload-2"));

    let key = ObjectKey::new("photos/a.nef").unwrap();
    adapter.abort_fragment(&key, "upload-1").await.unwrap();
    let requests = server.requests.lock().unwrap();
    assert!(requests[0].path().contains("uploads"));
    assert_eq!(requests[1].method(), "DELETE");
    assert!(requests[1].path().contains("uploadId=upload-1"));
}

#[test]
fn bucket_specific_endpoint_keeps_the_region_and_bucket_in_the_target() {
    // Construction performs no I/O. The caller supplies the bucket's own
    // region and endpoint; the adapter must retain both and never derive them
    // from an error later.
    let adapter = OssBrowseStorage::new(
        OssConfig::new("second-bucket", "ap-southeast-1")
            .with_endpoint("oss-ap-southeast-1.aliyuncs.com"),
        credentials(),
    )
    .unwrap();
    assert_eq!(adapter.region(), "ap-southeast-1");
    assert_eq!(adapter.bucket(), "second-bucket");
    assert_eq!(
        adapter.target().scope(),
        "provider=oss\u{1f}bucket=second-bucket\u{1f}region=ap-southeast-1"
    );
}

#[tokio::test]
async fn delete_object_and_abort_missing_are_typed_not_found() {
    let server = mock(vec![
        response("404 Not Found", &[], ""),
        response(
            "404 Not Found",
            &[],
            "<Error><Code>NoSuchUpload</Code><Message>x</Message><RequestId>upload-r</RequestId></Error>",
        ),
    ])
    .await;
    let adapter = browse(&server);
    let key = ObjectKey::new("missing.bin").unwrap();
    let error = adapter.delete_object(&key).await.unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::NotFound));
    let error = adapter
        .abort_fragment(&key, "missing-upload")
        .await
        .unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::NotFound));
    assert_eq!(error.request_id.as_deref(), Some("upload-r"));
}

#[tokio::test]
async fn folder_marker_with_a_nonzero_size_is_not_hidden() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <Name>objport-browser-bucket</Name>
  <Contents>
    <Key>photos/not-a-marker/</Key>
    <Size>7</Size>
    <StorageClass>Standard</StorageClass>
  </Contents>
</ListBucketResult>"#;
    let server = mock(vec![ok(&[], body)]).await;
    let error = browse(&server)
        .list_dir("photos/", None, None)
        .await
        .unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::Integrity));
}

#[tokio::test]
async fn not_found_and_unrestored_errors_are_typed() {
    let server = mock(vec![
        response("404 Not Found", &[], ""),
        response(
            "403 Forbidden",
            &[],
            r#"<Error><Code>InvalidObjectState</Code><Message>x</Message><RequestId>r2</RequestId></Error>"#,
        ),
    ])
    .await;
    let adapter = browse(&server);
    let key = ObjectKey::new("missing.bin").unwrap();
    let error = adapter.head_details(&key).await.unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::NotFound));

    let error = adapter.get_range(&key, 0, "\"ETAG\"").await.unwrap_err();
    assert!(matches!(error.kind, BrowseErrorKind::NotRestored));
    assert_eq!(error.request_id.as_deref(), Some("r2"));
}
