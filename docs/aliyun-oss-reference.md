# Alibaba Cloud OSS Reference (for ObjPort)

**Verified:** 2026-12-02 (local date; no NTP check).
**Scope:** Alibaba Cloud OSS China site; CNY; Hangzhou (`cn-hangzhou`) examples.
**Pricing status:** Only the example unit prices and rules observed in this review are recorded. Capacity, GET, restore, and temporary-copy prices change; use the [live pricing page](https://www.aliyun.com/price/product#/oss/detail/oss). This document does not pin regional prices.
**Evidence tags:** [Official] = Alibaba Cloud Help Center or official SDK source; [Project] = user-approved product policy; [Unverified] = not tested or not stated explicitly by Alibaba Cloud.
**Boundary:** No real cloud credentials were used, no OSS request was sent, and no bill was generated. All amounts are arithmetic examples based on official unit prices.

## 1. Quick reference

- [Project] Upload to Standard first; archive only after verification. Process only objects uploaded and verified by this application.
- [Project] Prefer same-key `CopyObject` for storage-class changes (the official limit for a changed storage class is ≤ 1 GB). Keep oversized objects in Standard; do not automatically use the more expensive multipart copy.
- [Official] DeepColdArchive (DCA) is LRS-only; each object is billed at a 64 KB minimum; minimum storage is 180 days from the actual transition time; restore typically takes 12/48 hours.
- [Official] Requests are billed per API call: `ListObjects`/`ListObjectsV2` and `ListParts` are PUT-class; `HeadObject` is GET-class; 4xx/5xx responses are not charged.
- [Project] Lifecycle transition is optional and off by default; it is not an automatic fallback for large files.
- [Project] Estimates use the actual path, part count, HEADs, and retries; `350x` is only the Hangzhou Standard PUT vs DCA PUT unit-price ratio, not a total-cost multiplier.

## 2. Product choices (project policy, not Alibaba Cloud facts)

| # | Decision | Meaning | Evidence |
|---|---|---|---|
| 1 | Standard first, then verify | Uploads write to Standard only; later steps start only after verification passes | [Project] |
| 2 | One rule set for automatic and manual archiving | Optional "archive after verification" auto-queue plus a manual one-click batch archive; both use the same queue and rules | [Project] |
| 3 | Registered objects only | Process only objects uploaded by this application and already verified; do not scan or transition unregistered objects | [Project] |
| 4 | Manual mode does not auto-transition | Manual mode performs only explicitly triggered batches; lifecycle is off by default | [Project] |
| 5 | No automatic transition for oversized objects | Objects above the application's conservative threshold stay in Standard and are shown as "not transitioned"; do not automatically attempt the costlier multipart copy | [Project] |
| 6 | Reconcile after transition | Set `Archived` only after the transition completes and a `HEAD` check confirms size, metadata, and checksum | [Project] |
| 7 | Estimates do not use the real cloud | Implementation and tests use no real credentials and send no real OSS requests; costs are paper estimates only | [Project] |

## 3. API and semantics

### 3.1 Operations and billing classes

| Operation | Billing class [Official] | Key limits / notes |
|---|---|---|
| `PutObject` | PUT | Direct write to Standard; single-object limit is defined on the official `PutObject` page |
| `InitiateMultipartUpload` | PUT, once | Starts a multipart upload; returns `UploadId` |
| `UploadPart` | PUT, once per part | Part size 100 KB–5 GB; the last part may be smaller than 100 KB; at most 10,000 parts |
| `CompleteMultipartUpload` | PUT, once | Every part except the last must be ≥ 100 KB; `PartNumber` 1–10000 in ascending order; `ETag` is not MD5 |
| `ListParts` | **PUT**, once | Default and maximum `max-parts` are both 1000; Alibaba Cloud recommends generating the part list from local records, not from `ListParts` PartNumber/ETag values |
| `AbortMultipartUpload` | PUT, once | Cancels the upload and deletes uploaded parts |
| `CopyObject` | PUT, once; **billed at the source storage-class unit price** | The request is counted on the destination bucket; when changing storage class or encryption, the destination must be ≤ 1 GB |
| `UploadPartCopy` | PUT, once per part; **billed at the destination storage-class unit price** | Multipart copy; this project does not use it as an automatic fallback for oversized objects |
| `HeadObject` | GET | Returns `Content-Length`, `x-oss-storage-class`, `x-oss-meta-*`, and `x-oss-hash-crc64ecma` (if present) |
| `ListObjects` / `ListObjectsV2` | PUT, once per call | Default `max-keys=100`, maximum 1000; listing 10,000 objects takes 100 calls by default or 10 calls at the maximum |
| `RestoreObject` | PUT-class for Archive; restore request for Cold/Deep Cold Archive | Restore also incurs restored-capacity and temporary-copy charges; it does not change the storage class |
| `DeleteObject` | PUT, once | Lifecycle deletion of a DCA object does not incur a PUT; manual deletion does |

> 4xx/5xx requests incur no request fee, but successful retries are billed. A timed-out request may already have succeeded server-side; the bill is authoritative. [Official + Unverified]

### 3.2 Hard constraints for `CopyObject` transitions

- [Official] When copying to the same key while changing storage class or encryption, the destination object must not exceed **1 GB**; larger objects require `UploadPartCopy`. (Same-bucket copies without a type/encryption change may exceed 5 GB; cross-bucket copies without a type/encryption change are limited to 5 GB.) The official page gives no GB-to-bytes conversion, so ObjPort does not guess an exact boundary; the application uses an explicit conservative threshold and keeps objects above it in Standard.
- [Official] For the same key with versioning disabled, source metadata is ignored regardless of `x-oss-metadata-directive`; the destination uses only metadata specified in the request. `Content-Type`, `x-oss-meta-*`, the business SHA-256, and other metadata must therefore be written explicitly.
- [Official] `x-oss-copy-source-if-match` and similar conditions constrain only the source object's ETag/time. [Project] They are not an atomic write guard for the destination and do not replace exclusive writes. Confirm the operation identity and source version/checksum before the copy, ensure the destination prefix is exclusively writable by this task, and set `Archived` only after `HEAD` reconciliation succeeds.
- [Official] If `x-oss-server-side-encryption` is omitted, the destination is not encrypted and does not inherit the source encryption; specify encryption explicitly when required.
- [Official] `CopyObject`/`UploadPartCopy` do not guarantee CRC64 generation; do not assume the server has a CRC after a transition. Verify with the business SHA-256 and `HEAD` results.
- [Official] If bucket-level overwrite protection is enabled, `CopyObject` cannot change an object's storage class; Alibaba Cloud recommends lifecycle rules instead. The `x-oss-forbid-overwrite` request header only prevents overwriting an existing object on upload/copy; it is not equivalent to a storage-class transition, and the two must not be mixed in the transition path.
- [Official] `x-oss-forbid-overwrite: true` has no effect when the destination bucket has versioning enabled or suspended; it works only for buckets that have never enabled versioning. Setting the header reduces QPS; contact technical support above 1000 QPS.
- [Project] `CompleteMultipartUpload` must send `x-oss-forbid-overwrite: true`; if the bucket has ever enabled versioning, the header is ineffective, so ensure the bucket has never enabled it.
- [Project] Concurrency handles different keys only; never submit the same key twice. Set `Archived` only after post-transition `HEAD` reconciliation. Never set `Archived` from an unknown or ambiguous state.

### 3.3 Multipart, listing, and integrity

- [Official] Part size is 100 KB–5 GB; the last part may be smaller than 100 KB. `PartNumber` is 1–10000; part numbers may be non-contiguous but must be ascending.
- [Official] `ListParts` defaults to and allows at most `max-parts=1000`; results are ordered by part number ascending.
- [Official] `CompleteMultipartUpload` validates that every part except the last is ≥ 100 KB and checks each `PartNumber`/`ETag`. `ETag` is not MD5; verify content with CRC64 or the business SHA-256.
- [Official] CRC64 uses **CRC-64/XZ**: polynomial `0x142F0E1EBA9EA3693`, `initCrc=0`, `xorOut=0xffffffffffffffff`, `rev=True`; the response header is `x-oss-hash-crc64ecma`.
- [Official] Known test vector: CRC64/XZ of `b"123456789"` is `0x995DC9BBDF1939FA` (official Go SDK `crc_test.go:195`).
- [Official] `PutObject`, `AppendObject`, `PostObject`, and `UploadPart` return CRC64; `GetObject`/`HeadObject`/`GetObjectMeta` return an existing CRC64; `CopyObject`/`UploadPartCopy` do not guarantee one.

### 3.4 Signing and endpoints

- [Official] V4 signing (recommended): [Include a V4 signature in the header](https://help.aliyun.com/zh/oss/developer-reference/recommend-to-use-signature-version-4). Since 2025-09-01, new buckets no longer support V1; use V4. V4 requires a `Region` (for example `cn-hangzhou`).
- [Official] Regions and endpoints: [Regions and endpoints](https://help.aliyun.com/zh/oss/user-guide/regions-and-endpoints). Hangzhou internet endpoint example: `https://oss-cn-hangzhou.aliyuncs.com`.

## 4. DeepColdArchive facts

| Item | Value | Evidence |
|---|---|---|
| Redundancy | LRS only; no ZRS | [Official] [Storage classes](https://help.aliyun.com/zh/oss/user-guide/overview-53) |
| Supported regions | Hangzhou, Shanghai, Beijing, Ulanqab, Shenzhen, Singapore, and other regions in the official list (subject to change) | [Official] Same as above |
| Minimum billable size | 64 KB per object; smaller objects are billed as 64 KB | [Official] Same as above |
| Minimum storage | 180 days, counted from the time the object **actually transitions** to DCA | [Official] [Lifecycle fees](https://help.aliyun.com/zh/oss/user-guide/fees-related-to-lifecycle-rules) |
| Restore time | About 12 hours for high priority and 48 hours for standard; typical values, not an SLA | [Official] [Storage classes](https://help.aliyun.com/zh/oss/user-guide/overview-53) |
| Restore side effect | Creates a temporary Standard LRS copy with separate temporary-storage charges; restore does not change the storage class | [Official] [Storage classes](https://help.aliyun.com/zh/oss/user-guide/overview-53), [Lifecycle fees](https://help.aliyun.com/zh/oss/user-guide/fees-related-to-lifecycle-rules) |
| Deletion | Lifecycle deletion of a DCA object incurs no PUT; manual `DeleteObject` incurs one PUT | [Official] [DCA best practices](https://help.aliyun.com/zh/oss/user-guide/deep-cold-archive-storage-usage-best-practices) |
| Direct PUT | Hangzhou example: DCA direct PUT CNY 3.5 per 10,000 requests; Standard PUT CNY 0.01 per 10,000 requests | [Official] [DCA best practices](https://help.aliyun.com/zh/oss/user-guide/deep-cold-archive-storage-usage-best-practices) |

## 5. Billing map and estimates

### 5.1 Rules

| Item | Rule | Evidence |
|---|---|---|
| Standard PUT | Hangzhou example CNY 0.01 per 10,000 requests | [Official] [DCA best practices](https://help.aliyun.com/zh/oss/user-guide/deep-cold-archive-storage-usage-best-practices), [pricing page](https://www.aliyun.com/price/product#/oss/detail/oss) |
| DCA direct PUT | Hangzhou example CNY 3.5 per 10,000 requests | [Official] Same as above |
| `CopyObject` | One PUT, billed at the **source** storage-class unit price | [Official] [Request fees](https://help.aliyun.com/zh/oss/api-operation-calling-fees) |
| `UploadPartCopy` | One PUT per part, billed at the **destination** storage-class unit price | [Official] Same as above |
| `UploadPart` | One PUT per part | [Official] Same as above |
| Init/Complete/ListParts/Abort | One PUT each | [Official] Same as above; [ListParts](https://help.aliyun.com/zh/oss/developer-reference/listparts) |
| `HeadObject` | GET | [Official] [Request fees](https://help.aliyun.com/zh/oss/api-operation-calling-fees) |
| `ListObjects`/V2 | One PUT per call; `max-keys` affects the number of calls | [Official] [Request fees](https://help.aliyun.com/zh/oss/api-operation-calling-fees) |
| Lifecycle transition | One PUT per matched object, billed at the **source** storage-class unit price | [Official] [Lifecycle fees](https://help.aliyun.com/zh/oss/user-guide/fees-related-to-lifecycle-rules) |
| 4xx/5xx | No request fee; successful retries are billed | [Official] [Request fees](https://help.aliyun.com/zh/oss/api-operation-calling-fees) |
| Billing cycle | Hourly billing; amounts below CNY 0.01 are accumulated and billed later | [Official] [Billing overview](https://help.aliyun.com/zh/oss/billing-overview) |

### 5.2 Formula

```text
PUT count =
  single-file upload: N
  multipart upload:   Σ ceil(size_i / part_size) + N_init + N_complete (+ N_list + N_abort)
  transition:         N_copy                         # one CopyObject per object
  HEAD:               N_head
  listing:            ceil(N_objects / max_keys)
  retries:            successful retry count

request fee = PUT count / 10000 × unit price per 10,000
```

- `4xx/5xx` themselves are not billed, but successful retries are; a request that timed out but actually succeeded may also be billed. The final bill is authoritative.
- Capacity, minimum storage duration, restore, temporary copies, internet egress, and transfer acceleration are **separate dimensions**; do not combine them into one multiplier.

### 5.3 Examples

**Example A: 10,000 verified Standard objects, each transitioned to DCA with one `CopyObject`**

```text
PUT = 10,000
fee = 10,000 / 10,000 × 0.01 = CNY 0.01
```

Excludes upload, HEAD, retries, capacity, minimum storage duration, and restore. `3.5 / 0.01 = 350` applies only to the Hangzhou Standard PUT vs DCA PUT unit-price comparison; it is not a total-cost multiplier.

**Example B: 10,000 objects with 6 parts each (illustrates part amplification only; not a project default path)**

```text
UploadPart = 60,000
Init       = 10,000
Complete   = 10,000
PUT total  = 80,000

Standard unit price: 80,000 / 10,000 × 0.01 = CNY 0.08
DCA direct unit price: 80,000 / 10,000 × 3.5 = CNY 28.00
```

The per-operation billing class for DCA direct multipart was not measured here; the figures are arithmetic examples using official unit prices and must be checked against a bill. The project does not automatically use this path for oversized objects.

**Example C: Listing and HEAD**

```text
10,000 objects, max-keys=1000: 10 ListObjects calls = 10 PUTs
10,000 objects, default max-keys=100: 100 PUTs
10,000 objects with one HEAD each: 10,000 GETs
```

See the live pricing page for GET unit prices; this document does not pin them.

### 5.4 Cost dimensions

| Dimension | Notes | Unit price pinned here? |
|---|---|---|
| Capacity | Per GB-month, billed hourly; DCA has a 64 KB minimum billable size | No; link to live pricing |
| Minimum storage duration | IA 30 days, Archive 60 days, Cold/Deep Cold Archive 180 days; shortfalls are charged | Rule only; no unit price |
| Restore | Restore request + restored capacity + temporary copy, depending on priority | No |
| Requests | PUT/GET classes, billed per API call; List/ListParts are also PUT | Hangzhou PUT examples only |
| Internet egress | Upload ingress is free; internet download is charged separately | No |
| Transfer acceleration | Off by default; separately billed when enabled, in addition to internet egress | No |
| Lifecycle | Optional; transitions are PUT-class at the source type; off by default | Rules only |
| Delete/overwrite | Overwrite = delete old + write new; a shortfall may be charged within 180 days | Rules only |

## 6. Not tested / unverified

- [Unverified] This document has no real bill. Capacity, GET, restore, temporary-copy, internet-egress, and transfer-acceleration prices are not pinned; open the live pricing page before use.
- [Unverified] The official page gives no byte conversion for the `CopyObject` 1 GB boundary; the application threshold must be defined explicitly and conservatively at implementation time.
- [Unverified] Alibaba Cloud does not state whether lifecycle transition requests fall within a free quota; this document estimates at list price.
- [Unverified] DCA restore times of 12/48 hours are typical values, not an SLA; large objects, queues, and regional load may extend them.
- [Unverified] DCA supported regions change; check the official storage-class page before creating a bucket.
- [Unverified] The QPS performance effect and versioning behavior of `x-oss-forbid-overwrite` were not load-tested; contact technical support above 1000 QPS.
- [Unverified] Tax/invoice handling, coupons, vouchers, and rounding rules were not verified.
- [Unverified] Per-operation billing classes for DCA direct multipart were not measured against a bill; do not treat the arithmetic examples as measurements.

## 7. Sources (all accessed 2026-12-02)

| Source | URL | Use |
|---|---|---|
| CopyObject | https://help.aliyun.com/zh/oss/developer-reference/copyobject | 1 GB limit, same-key metadata, encryption, forbid-overwrite conflict |
| CompleteMultipartUpload | https://help.aliyun.com/zh/oss/developer-reference/completemultipartupload | 100 KB/10,000 parts, forbid-overwrite, ETag |
| ListParts | https://help.aliyun.com/zh/oss/developer-reference/listparts | default/max 1000, PUT class |
| Multipart upload | https://help.aliyun.com/zh/oss/user-guide/multipart-upload | 100 KB–5 GB, workflow |
| CRC64 | https://help.aliyun.com/zh/oss/user-guide/check-data-transmission-integrity-by-using-crc-64 | CRC64/XZ, header, coverage |
| CRC64 test vector | https://github.com/aliyun/aliyun-oss-go-sdk/blob/master/oss/conn_test.go#L971 | `0x995DC9BBDF1939FA` |
| Storage classes | https://help.aliyun.com/zh/oss/user-guide/overview-53 | DCA LRS, regions, 64 KB, 180 days, 12/48 h |
| DCA best practices | https://help.aliyun.com/zh/oss/user-guide/deep-cold-archive-storage-usage-best-practices | 3.5/10k, Standard PUT 0.01/10k, lifecycle guidance |
| Request fees | https://help.aliyun.com/zh/oss/api-operation-calling-fees | PUT/GET classes, List special case, 4xx/5xx |
| Lifecycle fees | https://help.aliyun.com/zh/oss/user-guide/fees-related-to-lifecycle-rules | transition billed at source type, 180-day start |
| Billing overview | https://help.aliyun.com/zh/oss/billing-overview | hourly billing, sub-0.01 accumulation |
| Lifecycle troubleshooting | https://help.aliyun.com/zh/oss/analysis-of-the-reasons-why-the-oss-configuration-file-does-not-take-effect-after-its-lifecycle | entry point for rules not taking effect |
| Product pricing | https://www.aliyun.com/price/product#/oss/detail/oss | live capacity/GET/restore/egress prices |
| Regions and endpoints | https://help.aliyun.com/zh/oss/user-guide/regions-and-endpoints | endpoints, region |
| V4 signing | https://help.aliyun.com/zh/oss/developer-reference/recommend-to-use-signature-version-4 | V4 signing and region |
| Transfer acceleration fees | https://help.aliyun.com/zh/oss/transfer-acceleration-fees | off by default, separate billing |
