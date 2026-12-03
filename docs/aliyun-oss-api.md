# Alibaba Cloud OSS REST API Reference Index (ObjPort)

**Verified:** 2026-12-02 (local date; no NTP check).
**Scope:** Alibaba Cloud OSS China site; public Markdown sources for the REST API. This document indexes API fields, request headers, query parameters, XML, examples, and error tables. Billing and product policy are covered separately in [docs/aliyun-oss-reference.md](aliyun-oss-reference.md).
**Purpose:** Field-by-field REST contract checks during implementation and by later agents. Example commands, SDK samples, and error-handling advice in the official pages were not executed.
**Boundary:** No real credentials were used; no request was sent to an OSS data-plane endpoint; no bill was generated. Pages were fetched only with `GET help.aliyun.com` `.md` URLs.
**Local snapshots:** Eighteen official Chinese Markdown snapshots were captured for verification. They remain local, are excluded from public commits by `/docs/aliyun-oss-api/` in the root `.gitignore`, and are not required for reading this document. Official public URLs are linked below.

## 1. Official pages

The public visual page is the `.md` URL with `.md` removed. The Markdown and visual page can differ; use the visual page when in doubt.

| Operation / topic | Official page | Content |
|---|---|---|
| InitiateMultipartUpload | https://help.aliyun.com/zh/oss/developer-reference/initiatemultipartupload | Starts a multipart upload; `UploadId` response element |
| UploadPart | https://help.aliyun.com/zh/oss/developer-reference/uploadpart | Uploads one part; `partNumber`/`uploadId`, MD5/CRC64 response headers |
| CompleteMultipartUpload | https://help.aliyun.com/zh/oss/developer-reference/completemultipartupload | Combines parts; part list, `x-oss-forbid-overwrite`, error table |
| ListParts | https://help.aliyun.com/zh/oss/developer-reference/listparts | Lists uploaded parts; pagination fields |
| AbortMultipartUpload | https://help.aliyun.com/zh/oss/developer-reference/abortmultipartupload | Cancels a multipart upload; 204 response and `NoSuchUpload` |
| HeadObject | https://help.aliyun.com/zh/oss/developer-reference/headobject | HEAD metadata; no object body; conditional headers and error statuses |
| CopyObject | https://help.aliyun.com/zh/oss/developer-reference/copyobject | CopyObject; same-key copy, source conditions, destination overwrite protection |
| GetBucketVersioning | https://help.aliyun.com/zh/oss/developer-reference/getbucketversioning | Reads bucket versioning state; no `Status` when versioning has never been enabled |
| GetBucketInfo | https://help.aliyun.com/zh/oss/developer-reference/getbucketinfo | Reads bucket info; endpoint, storage class, versioning |
| Signature V4 | https://help.aliyun.com/zh/oss/developer-reference/recommend-to-use-signature-version-4 | Header V4 algorithm, Authorization format, full example |
| CRC64 | https://help.aliyun.com/zh/oss/user-guide/check-data-transmission-integrity-by-using-crc-64 | CRC-64/XZ, `x-oss-hash-crc64ecma`, official verification example |
| Common HTTP headers | https://help.aliyun.com/zh/oss/developer-reference/common-http-headers | Common request and response headers |
| Error response | https://help.aliyun.com/zh/oss/user-guide/overview-14 | XML Error fields, `x-oss-ec`, EC/RecommendDoc semantics |
| EC error codes | https://help.aliyun.com/zh/oss/user-guide/error-codes | EC error-code index grouped by domain |
| HTTP status codes | https://help.aliyun.com/zh/oss/user-guide/http-status-code | HTTP status error index |
| Regions and endpoints | https://help.aliyun.com/zh/oss/user-guide/regions-and-endpoints | Region IDs; internet, internal, and dual-stack endpoints |
| SDK overview | https://help.aliyun.com/zh/oss/developer-reference/overview-63 | Official OSS SDK language list (for SDK checks) |
| S3 compatibility | https://help.aliyun.com/zh/oss/developer-reference/compatibility-with-amazon-s3 | OSS/S3 differences; DeepColdArchive has no S3 equivalent |

## 2. Project operation index

"Project notes" are ObjPort implementation constraints. Official pages define fields and examples.

| Operation | Method / key query | Key request headers | Body / response shape | Project notes |
|---|---|---|---|---|
| [`InitiateMultipartUpload`](https://help.aliyun.com/zh/oss/developer-reference/initiatemultipartupload) | `POST /ObjectName?uploads` | `x-oss-forbid-overwrite`, `x-oss-storage-class`, `x-oss-server-side-encryption`, `x-oss-tagging`, `x-oss-meta-*` | No body; XML `InitiateMultipartUploadResult`: `Bucket`, `Key`, `UploadId`, `EncodingType` | Record `uploading` first; persist `UploadId`; initialization does not affect an existing object with the same name |
| [`UploadPart`](https://help.aliyun.com/zh/oss/developer-reference/uploadpart) | `PUT /ObjectName?partNumber=N&uploadId=...` | `Content-Length`; optional `Content-MD5` | Body is the raw part bytes; no XML; response headers `ETag`, `Content-MD5`, `x-oss-hash-crc64ecma` | Re-uploading the same part number overwrites it; record `partNumber`/`ETag`/`size`/`CRC64` locally |
| [`CompleteMultipartUpload`](https://help.aliyun.com/zh/oss/developer-reference/completemultipartupload) | `POST /ObjectName?uploadId=...` | **`x-oss-forbid-overwrite: true` (required by the project)**; optional `x-oss-complete-all`, `x-oss-object-acl` | XML body `CompleteMultipartUpload/Part/PartNumber+ETag`; XML `CompleteMultipartUploadResult`: `Location`, `Bucket`, `Key`, `ETag`, `EncodingType` | Submit only the locally persisted part list; `ETag` is not MD5; `HEAD` reconcile after completion |
| [`ListParts`](https://help.aliyun.com/zh/oss/developer-reference/listparts) | `GET /ObjectName?uploadId=...&max-parts=...&part-number-marker=...&encoding-type=url` | Common headers only | XML `ListPartsResult`: `Part`, `PartNumber`, `ETag`, `Size`, `IsTruncated`, `NextPartNumberMarker`, `MaxParts` | Default/maximum `max-parts` is 1000; official guidance is to record locally and not derive the completion list from `ListParts` PartNumber/ETag; paginate with `NextPartNumberMarker` |
| [`AbortMultipartUpload`](https://help.aliyun.com/zh/oss/developer-reference/abortmultipartupload) | `DELETE /ObjectName?uploadId=...` | Common headers only | No body; 204 on success; `NoSuchUpload` 404 | Cleans up an incomplete upload; not evidence that an object was archived successfully |
| [`HeadObject`](https://help.aliyun.com/zh/oss/developer-reference/headobject) | `HEAD /ObjectName` (optional `versionId`) | `If-Match`, `If-None-Match`, `If-Modified-Since`, `If-Unmodified-Since` | **No object body**; 200 metadata/size/CRC64 in response headers; errors by HTTP status plus available headers | Authoritative post-completion reconciliation call; `Content-Length` is the object size; `x-oss-hash-crc64ecma` may be missing (absence is not a pass) |
| [`CopyObject`](https://help.aliyun.com/zh/oss/developer-reference/copyobject) | `PUT /DestObjectName`; `x-oss-copy-source` required | `x-oss-copy-source`, `x-oss-metadata-directive`, `x-oss-copy-source-if-*`, `x-oss-forbid-overwrite`, `x-oss-storage-class` | No body; XML `CopyObjectResult`: `ETag`, `LastModified`; response headers include version/encryption/CRC information | Same-key copy without versioning does not inherit metadata; source ETag conditions are not a destination atomic lock; destination ≤ 1 GB when changing storage class/encryption; CRC64 is not guaranteed |
| [`GetBucketVersioning`](https://help.aliyun.com/zh/oss/developer-reference/getbucketversioning) | `GET /?versioning` | Common headers only | XML `VersioningConfiguration/Status`; **no `Status`** when versioning has never been enabled | Use to confirm versioning was never enabled; otherwise `x-oss-forbid-overwrite` is ineffective for Complete/Copy |
| [`GetBucketInfo`](https://help.aliyun.com/zh/oss/developer-reference/getbucketinfo) | `GET /?bucketInfo` | Common headers only | XML `BucketInfo`: `Location`, `ExtranetEndpoint`, `IntranetEndpoint`, `StorageClass`, `Versioning`, etc. | Read-only precheck/reconciliation; does not make destination writes atomic |

> The "PUT class" in billing is a billing category, not an HTTP method: Complete uses `POST` and ListParts uses `GET`, but both are billed as PUT-class requests. Do not mix the two dimensions in implementation or logs.

Non-mainline routes; official entry points only, never executed automatically:

- `PutObject` (future single-request upload; the SDK v0.1.0 planned scope includes this API, but this project needs only multipart; field reference only, no extra archive): https://help.aliyun.com/zh/oss/developer-reference/putobject
- `UploadPartCopy` (alternative only; **never automatic** for oversized objects): https://help.aliyun.com/zh/oss/developer-reference/uploadpartcopy
- `GetBucketLifecycle` (read-only lifecycle query; optional policy off by default, no rule changes): https://help.aliyun.com/zh/oss/developer-reference/getbucketlifecycle
- `GetBucketTags` (read-only tags; optional policy off by default, no rule changes): https://help.aliyun.com/zh/oss/developer-reference/getbuckettags

### 2.1 Per-page error tables

- `InitiateMultipartUpload`: `InvalidEncryptionAlgorithmError` 400, `InvalidArgument` 400, `KmsServiceNotEnabled` 403, `FileAlreadyExists` 409 (when sending `x-oss-forbid-overwrite=true`).
- `UploadPart`: `NoSuchUpload` 404, `InvalidArgument` 400, `InvalidDigest` 400.
- `CompleteMultipartUpload`: `InvalidDigest` 400, `FileAlreadyExists` 409 (when sending `x-oss-forbid-overwrite=true`).
- `AbortMultipartUpload`: `NoSuchUpload` 404.
- `HeadObject`: `NoSuchKey` 404, `SymlinkTargetNotExist` 404, `InvalidTargetType` 400, `NotModified` 304, `PreconditionFailed` 412.
- `CopyObject`: `InvalidArgument` 400, `PreconditionFailed` 412, `NotModified` 304, `KmsServiceNotEnabled` 403, `FileAlreadyExists` 409, `FileImmutable` 409.
- `GetBucketVersioning`: `AccessDenied` 403, `NoSuchBucket` 404.
- `GetBucketInfo`: `NoSuchBucket` 404, `AccessDenied` 403.
- `ListParts`: the page has no separate error-code table; do not infer that it cannot fail. Handle it with the common errors and HTTP status codes.

## 3. Key semantics

### 3.1 Complete and `x-oss-forbid-overwrite`

- [Official] `x-oss-forbid-overwrite: true` forbids overwriting an object with the same name during Complete; if the destination exists, the request returns `409 FileAlreadyExists`. If omitted or `false`, overwriting is allowed.
- [Official] If destination bucket versioning is `Enabled` or `Suspended`, this header is **ineffective**; it cannot be relied on even if versioning was enabled only in the past. The project must call `GetBucketVersioning` before writes and confirm versioning was never enabled (no `Status` in the response). When uncertain, having the header is not a mutual-exclusion guarantee.
- [Official] Setting this header reduces QPS; for high volume (QPS > 1000), contact technical support.
- [Project] Complete must send `x-oss-forbid-overwrite: true`, but a 409 is not success; update the index only after a `HEAD` check of the destination. If the bucket has ever enabled/suspended versioning, stop this write path; do not silently downgrade to overwrite.
- [Project] If the first Complete times out or disconnects and a retry gets 409 `FileAlreadyExists`, do not automatically treat it as either success or failure. `HEAD` the destination first; only if size, storage class, required metadata, and checksum all match this attempt may an explicit reconciliation succeed. Otherwise keep the conflict/unknown state.
- [Unverified] The Complete page reviewed here had no official statement about long requests, heartbeats, or keep-alive. The example only uses `Connection: keep-alive`; do not infer server heartbeat or timeout behavior, and do not write it into the implementation contract.

### 3.2 Same-key Copy: metadata, conditions, and ETag

- [Official] When source and destination addresses are the same and the bucket has versioning disabled, source metadata is ignored regardless of whether `x-oss-metadata-directive` is `COPY` or `REPLACE`; the destination uses the metadata specified in the request. Explicitly rewrite `Content-Type`, `x-oss-meta-*`, the business SHA-256, and similar values.
- [Official] If `x-oss-server-side-encryption` is not specified, the destination is not encrypted and does not inherit the source encryption; specify it explicitly when encryption is required.
- [Official] Conditions such as `x-oss-copy-source-if-match` apply only to the **source** object; they are not a destination write lock or idempotency lock. Before conversion, confirm this attempt's source version/checksum and ensure the destination prefix is exclusively owned by this task; after conversion, reconcile with `HEAD`.
- [Official] When changing storage class or encryption, the CopyObject destination must not exceed 1 GB; larger objects require `UploadPartCopy`. The project does not automatically use multipart copy and keeps oversized objects in Standard.
- [Official] CopyObject/UploadPartCopy do not guarantee CRC64 generation; `CopyObjectResult.ETag` is also not a content MD5. Verify with the business SHA-256 plus `HEAD` results.
- [Official + needs review] A review comparison flagged a possible conflict between the `CopyObject` source `If-Match` parameter description and the error table (the "condition not met still returns 200" line appears to be a typo). In the 2026-12-02 snapshot, the `x-oss-copy-source-if-match` parameter says "match → copy and 200", while the error table says "no match → 412"; the `x-oss-copy-source-if-none-match` parameter says "not equal → 200", while the error table says "equal → 304". This snapshot did not reproduce a separate "condition not met → 200" row; the original was preserved for review. Either way, source condition headers are not destination atomic protection, and paper guesses are not test results. No separate destination `If-Match` request header was found.

### 3.3 HEAD: no body, classify by status and headers

- [Official] HeadObject "does not return file content"; object size, storage class, user metadata, CRC64, and similar values are in the success response headers.
- [Project] HEAD has no object body. On error, do not treat "XML could not be parsed" as success, and do not require an error XML. Classify by HTTP status and available response headers (`x-oss-request-id`, `x-oss-ec` if present); reconcile with `Content-Length` as the object size, `ETag`/`x-oss-storage-class`/`x-oss-meta-*`/`x-oss-hash-crc64ecma` as needed.
- [Official] HEAD `Content-Length` is the size stored in object metadata; `x-oss-hash-crc64ecma` may be absent for objects older than CRC64 support. Absence means "cannot verify", not "verified".

### 3.4 ListParts pagination and local persistence

- [Official] `max-parts` defaults to and is capped at 1,000; parts are returned in ascending part-number order; when truncated, `IsTruncated=true` and `NextPartNumberMarker` continues the listing.
- [Official] Alibaba Cloud recommends generating the Complete part list from local records, not from `ListParts` PartNumber/ETag values. A part with the same number under an `UploadId` may be overwritten, and network errors may leave server content different from expectations.
- [Project] Persist `uploadId → partNumber → ETag/size/CRC64`; use ListParts only to reconcile after resume/restart, never as the source of success. Send only persisted and reconciled parts in Complete.
- [Official] The `UploadPart` ETag is the MD5 of the part as received by the server; the object ETag produced by Complete is not the MD5 of the object content. They serve different purposes; never treat the final ETag as a content checksum.

### 3.5 CRC64/XZ and u64 decimal

- [Official] `x-oss-hash-crc64ecma` is a 64-bit **CRC-64/XZ** value with polynomial `0x142F0E1EBA9EA3693`, `initCrc=0`, `xorOut=0xffffffffffffffff`, `rev=True`.
- [Official example] The Python example compares `str(do_crc64(...))` directly with the response header string; the response example is a decimal digit string. Store and compare as **u64 decimal**, not signed i64 and not hexadecimal.
- [Official] PutObject, AppendObject, PostObject, and UploadPart return CRC64; Complete returns the whole-object CRC64 only when every part has one; CopyObject/UploadPartCopy do not guarantee one. Missing does not mean zero and does not mean verification passed.
- [Project] Store `Option<u64>` or decimal text in the index; when HEAD has no CRC, mark "CRC unavailable" and still require business SHA-256 or size/metadata checks. Never set `Archived` from a missing CRC.

### 3.6 V4 header signing and endpoints

- [Official] The exact page is [recommend-to-use-signature-version-4](https://help.aliyun.com/zh/oss/developer-reference/recommend-to-use-signature-version-4). It covers `Authorization: OSS4-HMAC-SHA256 Credential=...`, canonical requests, the string to sign, `SigningKey`, and a complete example.
- [Official] `x-oss-content-sha256: UNSIGNED-PAYLOAD` and `x-oss-date` (ISO8601) are part of signing; V4 requires a region (for example `cn-hangzhou`). [`signature-version-4-recommend`](https://help.aliyun.com/zh/oss/developer-reference/signature-version-4-recommend) is POST Object form signing, not header signing; the `signature-version-4` `.md` path returns HTML and cannot serve as a Markdown source.
- [Official] Regions/endpoints are in [Regions and endpoints](https://help.aliyun.com/zh/oss/user-guide/regions-and-endpoints); the Hangzhou internet example is `oss-cn-hangzhou.aliyuncs.com` with region `cn-hangzhou`. Use the bucket's actual region and the official table.

## 4. Errors, failures, and index semantics

### 4.1 Common error structure and evidence

[Official] The error response page (`error-response`) documents:

| Location/field | Meaning | Implementation handling |
|---|---|---|
| HTTP status | General result, e.g. 400/403/404/409/412/500/503 | Route by status first, but never use it alone |
| `Code` | OSS general error code | Cross-check against the operation-specific table |
| `Message` | Detailed description | Keep for diagnosis; do not expose unprocessed internal details |
| `RequestId` | Unique request ID | Keep; provide when contacting support |
| `HostId` | OSS cluster accessed | Keep; compare with the request Host |
| `EC` | Fine-grained error code, consistent with `x-oss-ec` | **Diagnosis only**; officially may change and is not forward-compatible, so do not use it for business decisions |
| `RecommendDoc` | Diagnostic link for the EC | Optional; keep when present for manual troubleshooting |
| Response header `x-oss-ec` | Fine-grained error code | Confirmed by the official error page; not every error carries it, and absence does not mean success |
| Response header `x-oss-request-id` | Unique request ID | Keep; compare with XML `RequestId` (do not assume they are always equal) |

[Official index] EC index: [Error codes](https://help.aliyun.com/zh/oss/user-guide/error-codes); HTTP status index: [HTTP status codes](https://help.aliyun.com/zh/oss/user-guide/http-status-code). These describe the directory scope, not a guarantee that every runtime error can be enumerated; operation-specific tables are not exhaustive either.

### 4.2 Failure semantics (project)

| Outcome class | Determination | Local index | Retry and UI |
|---|---|---|---|
| `Succeeded` | HTTP 2xx plus complete expected XML/headers; Complete also needs HEAD reconciliation | Commit success only after verification | Normal completion; never infer success from 2xx alone |
| `Conflict` | 409 `FileAlreadyExists`/`FileImmutable`, destination exists, or conditions fail | Keep the original object state; mark conflict, do not overwrite | Do not auto-retry as success; UI shows "destination exists/protected" |
| `Rejected` | Clear 4xx (parameters, permissions, missing bucket/object, source condition failure, etc.) | Record the error, do not write success | Do not retry unchanged; UI gives a fixable reason |
| `Retryable` | Transport failure, timeout, 5xx, and the operation can be safely retried | Keep `pending`/`unknown` | Retry policy is separate from UI; Complete/Copy/Initiate need reconciliation first |
| `Unknown` | Lost connection, 2xx with unparsable/incomplete XML, unknown error code, failed CRC check, index commit failure | `needs_reconcile`; never auto-succeed | HEAD/ListParts first; keep unknown if it cannot be proven |

Additional constraints:

- **Lost connection does not prove failure:** after a request is sent, a network drop/timeout may still have succeeded server-side. Do not treat a client exception as success or failure.
- If the local index write fails while the remote operation may have succeeded, mark `index_pending`/`needs_reconcile` and recover by reconciliation. Do not roll back the remote side and do not show success in the UI.
- Preserve unknown `Code`/`EC` values, XML extension elements, and unknown response headers (redacted) for diagnosis; never map them to success. Unknown fields do not participate in success determination.
- Keep retry classification separate from UI conflict classification: the UI may show "destination conflict" while the retry policy says "do not retry"; the UI may show "network error" while automatic retry is allowed only when idempotency/reconciliation conditions hold.
- Log redaction: never log `Authorization`, STS tokens, cookies, signed URL query strings, or the real AccessKey secret; keep diagnostic fields such as `RequestId`/`HostId`/`Code`/`EC`.

## 5. SDK review (static)

**Official help list:** the [Alibaba Cloud OSS SDK list](https://help.aliyun.com/zh/oss/developer-reference/overview-63) covers Java, Python, PHP, Go, Node.js, Browser.js, C#, Android, iOS, C++, C, and Ruby and **does not list a native Rust SDK**. This reflects only what the Help Center has indexed; it does not prove Alibaba Cloud has no Rust SDK.

**Official Rust SDK dev-preview (published, not in the help list):** crate [`alibabacloud-oss-sdk-rust-v2`](https://crates.io/crates/alibabacloud-oss-sdk-rust-v2) has a single published version, `0.1.0-delta.1`, a dev-preview with **no stable release**; the upstream repository is [`aliyun/alibabacloud-oss-rust-sdk-v2`](https://github.com/aliyun/alibabacloud-oss-rust-sdk-v2), reviewed at commit `3d6331ddfa215cccad319da2ac11978d6460a95a`. Both are official Alibaba Cloud publication surfaces; "no Rust in the help list" and "an official dev-preview exists" are both true. The following facts come from inspecting the pinned source; nothing was compiled and no cloud connection was made.

- **Field coverage:** the `CompleteMultipartUpload` request struct supports a signed `x-oss-forbid-overwrite` field, an authoritative reference for this project's REST field name and serialization direction.
- **Concurrency constraint:** `ClientOptions` uses `Rc` rather than `Arc`, so a client instance is not directly `Send + Sync`; multi-threaded use needs one client per thread or external synchronization. This is a known limitation behind the project's standalone-slice choice.
- **Project policy:** continue with the standalone `alibabacloud-oss` SDK v0.1.0 exact ObjPort slice. The native SDK v0.1.0 plan includes `PutObject` (implementation not yet verified), but this project needs only the multipart path. The dev-preview is reference only and **must not be added as a Cargo dependency**. `PutObject` is already listed as an optional entry in §2; no extra fetch or archive is needed.

| Crate / version | Static facts | Conclusion |
|---|---|---|
| [`alibabacloud-oss-sdk-rust-v2 0.1.0-delta.1`](https://crates.io/crates/alibabacloud-oss-sdk-rust-v2) (aliyun; [pinned commit](https://github.com/aliyun/alibabacloud-oss-rust-sdk-v2/tree/3d6331ddfa215cccad319da2ac11978d6460a95a)) | Official Rust SDK v2 dev-preview; binds `x-oss-forbid-overwrite` in `CompleteMultipartUpload`; `ClientOptions` uses `Rc` and is not directly `Send+Sync`; no stable version | Field/signing reference only; no dependency; absence from the help list does not make it non-official |
| [`aliyun-oss-rust-sdk 0.2.2`](https://docs.rs/aliyun-oss-rust-sdk/0.2.2/aliyun_oss_rust_sdk/) (dounine; [source](https://docs.rs/crate/aliyun-oss-rust-sdk/0.2.2/source/src/)) | The crate docs claim "Alibaba Cloud Official Oss SDK", but the repository/owner is the community repo `dounine/aliyun-oss-rust-sdk`; source is roughly 103.3 kB, mainly download/signed upload/local-file basics, not a full typed REST schema | Not evidence of an official Alibaba Cloud Rust SDK; insufficient for this project's multipart/error/overwrite-protection needs |
| [`aliyun-oss 0.2.0`](https://docs.rs/aliyun-oss/0.2.0/aliyun_oss/) (EchoRust; [source](https://docs.rs/crate/aliyun-oss/0.2.0/source/src/)) | Typed public API with native V4, multipart, and Copy; `StorageClass` includes `DeepColdArchive`; `CompleteMultipartUploadBuilder` exposes `part`/`send` but no `x-oss-forbid-overwrite`; `CopyObjectBuilder` has `if_match` but no forbid-overwrite | Useful reference implementation; cannot directly replace this project's write path (does not claim low-level headers are impossible) |
| [`rs-ali-oss 0.1.7`](https://docs.rs/rs-ali-oss/0.1.7/rs_ali_oss/) (infinitete; [source](https://docs.rs/crate/rs-ali-oss/0.1.7/source/src/)) | Typed public API with native V4, multipart, and Copy; `StorageClass` includes `DeepColdArchive`; `CompleteMultipartUploadRequestBuilder` has `new`/`bucket`/`key`/`upload_id`/`part`/`parts`/`build` but no forbid-overwrite; `CopyObjectRequestBuilder` also has none | Useful reference implementation; cannot directly replace this project's write path |

Note: both community crates were verified at pinned versions to include the native `DeepColdArchive` enum. The main gap is **overwrite-protected completion**, not the storage-class enum.

**Second reference (types / wire binding only):** [official OSS Go SDK V2 v1.6.1](https://github.com/aliyun/alibabacloud-oss-go-sdk-v2/tree/v1.6.1/oss)

- Used only to cross-check field names/types/serialization direction; **do not introduce Go**, and do not treat it as a replacement for the native REST contract or an exhaustive server-error list.
- Example: in this version, `CopyObjectRequest.IfMatch` in `api_op_object.go` is `*string`, bound to `x-oss-copy-source-if-match`.

**AWS S3 compatibility candidate:** Rust [`aws-sdk-s3`](https://docs.rs/aws-sdk-s3/latest/aws_sdk_s3/) is an S3-compatible API candidate, but the official Alibaba Cloud compatibility table says OSS **DeepColdArchive** has "no corresponding class": AWS has nothing colder than `DEEP_ARCHIVE`, and `DEEP_ARCHIVE` corresponds only to OSS ColdArchive. Do not assume that sending AWS `DEEP_ARCHIVE` implements the OSS DeepColdArchive main path, and do not assume native `x-oss-*` headers/signing semantics pass through.

**Recommendation:** keep the original plan: Rust `reqwest` + `rustls` over native REST. The official dev-preview and community crates are field references only; revisit only after local mock/contract tests prove behavior. This document adds no Cargo dependency, compiles nothing, and accesses no cloud.

## 6. Unconfirmed and limitations

- This is a static documentation index. No real OSS request was made and runtime coverage of error codes was not verified; Alibaba Cloud does not promise that all runtime errors can be pre-enumerated.
- The `CompleteMultipartUpload` page reviewed here had no official statement about long requests, heartbeats, or keep-alive; the example's `Connection: keep-alive` is only an HTTP example, not a contract or SLA.
- The CopyObject page has condition-header/error-table wording that is easy to misread as "conditions not met still return 200" (the snapshot preserved the original; nothing was measured). Never treat any source condition header as destination atomic protection or a mutex.
- `HELPCODEESCAPE-*` markers in the `.md` export are upstream/export code-fence artifacts; the snapshot preserved them as-is and they are not executable content. AccessKey/Secret/Bucket values in examples are official redactions or placeholders, not project credentials.
- Official `.md` exports usually omit the page H1 title (the title is in the Help Center shell); snapshots were checked against the first paragraph/keywords and the entry mapping, not by adding titles.
- Snapshots reflect content only at the 2026-12-02 fetch time; official pages change. The visual page and `.md` source may be out of sync.
- This document does not duplicate billing or project policy; see [docs/aliyun-oss-reference.md](aliyun-oss-reference.md) and its live pricing links for capacity, request, restore, temporary-copy, and internet-egress costs.
- Upstream relative/absolute links inside the official pages were not rewritten or verified one by one; only the entries and links in this document were checked.

## 7. Verification record

Each of the 18 local snapshots was checked for `HTTP 200`, `Content-Type: text/markdown`, non-HTML/404 content, operation/protocol keywords, table structure such as `<table>`, and code/XML sample markers. Result: 18/18 passed. Entry links in this document and from `AGENTS.md` were checked as well. The snapshots remain local and are excluded from public commits by the root `.gitignore`; use the official URLs above as the public source.
