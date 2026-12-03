# ObjPort

ObjPort is an early-stage native macOS app for batch-uploading camera RAW files
to Alibaba Cloud OSS. The upload path writes to Standard storage and verifies
object integrity. It can then move verified objects to Deep Cold Archive, either
as an explicit manual batch or, optionally, automatically after verification.
ObjPort does not create or change OSS lifecycle rules.

## Status

The core engine, native OSS adapter, GPUI app, and production app-to-engine
bridge are connected in one Cargo workspace for a local trial. No packaged build
or release exists; this is not a stable release.

Validation so far is offline. The workspace builds, the headless tests pass, and
the adapter is exercised against synthetic loopback servers. No real OSS request,
live price check, or manual macOS GUI session has been performed.

**In place**

- `crates/core` (`objport-core`): a vendor-neutral Rust multipart upload engine
  with RAW folder scanning, SHA-256 and CRC64/XZ checksums, bounded concurrent
  part upload with retries, conditional storage-class transitions, and a durable
  SQLite manifest.
- `crates/oss` (`objport-oss`): the Alibaba Cloud OSS adapter over the audited
  `oss-native-sdk` v0.1.0. It implements Standard multipart uploads, `HEAD`
  reconciliation, and guarded same-key `CopyObject` transitions. Create-only
  completion requires a bucket that has never enabled versioning. It performs no
  `ListObjects` discovery, lifecycle change, or object deletion.
- `crates/app` (`objport-app`): the macOS GPUI front end with folder scanning,
  validated non-secret settings, Keychain-backed secret storage, upload controls,
  conflict handling, verification status, and manual or opt-in automatic
  archiving. `launch()` wires the production bridge to the core engine and OSS
  adapter.

**Not yet available or verified**

- No real OSS request, live price, or bill. Tests use synthetic credentials and
  local loopback servers; all billing figures remain paper estimates.
- No manual macOS GUI smoke test. The window is compile-validated only; behavior
  tests are headless.
- No remote object discovery: `ListObjects` is not implemented, so Browse cannot
  list bucket contents. Work starts from a locally scanned folder and the local
  manifest.
- No public source push, packaged build, public binary, or tagged release. This
  is a trial build, not a stable release.

## Local build

Run from the repository root:

```sh
cargo run --locked -p objport-app
```

The app targets macOS and requires Rust 1.89 or newer. The command starts the
GUI; no manual GUI run was part of the validation above.

The workspace uses a local path dependency, so the SDK directory must already
exist as a sibling. From this repository root the expected location is
`../alibabacloud-oss`:

```text
<parent>/
  ObjPort/                 this repository and workspace root
  alibabacloud-oss/       audited `oss-native-sdk` v0.1.0
```

`crates/oss/Cargo.toml` refers to
`../../../alibabacloud-oss` and requires `version = "=0.1.0"`. Cargo resolves that local
directory, not a registry or public release; no public SDK release is claimed.
Offline checks from the workspace root are `cargo check --locked -p objport-app`
and `cargo test --locked`.

## Lowest-risk first trial

Start with a dedicated bucket that has never enabled versioning, uses LRS, and
sits in a region that supports Deep Cold Archive. Keep it dedicated: do not share
it with other tools, and do not enable versioning later.

**Bucket and versioning.** Create the bucket for this trial and choose LRS; Deep
Cold Archive has no ZRS option. The create-only guarantee sends
`x-oss-forbid-overwrite`, which OSS honors only when versioning has never been
enabled. The adapter reads `GetBucketVersioning` before a new upload and again
immediately before completion; an enabled or suspended bucket is refused. See
[the OSS reference](docs/aliyun-oss-reference.md) for the current Deep Cold
Archive region list. This README does not pin regions or live prices.

**Alibaba Cloud RAM permissions.** Grant only the operations the code calls:

| OSS operation | RAM action | Used for |
| --- | --- | --- |
| `GetBucketVersioning` | `oss:GetBucketVersioning` | Read-only bucket query; two reads on a normal new-object path: preflight and immediately before complete. |
| `HeadObject` | `oss:GetObject` | Preflight, post-complete verification, retries, and transition checks. |
| `InitiateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload` | `oss:PutObject` | Every new object. The single-request `PutObject` is not used. |
| `ListParts` | `oss:ListParts` | Part reconciliation before upload and on resume. |
| `AbortMultipartUpload` | `oss:AbortMultipartUpload` | Restarting an incomplete attempt only. |
| `CopyObject` | `oss:GetObject`, `oss:PutObject` | Same-key archive transition, source read and destination write. |

Scope bucket-level actions to the trial bucket and object actions to the trial
prefix. No `oss:DeleteObject`, `oss:PutBucketLifecycle`,
`oss:PutBucketVersioning`, or `oss:ListObjects` action is used or needed.
`AbortMultipartUpload` discards only an incomplete multipart attempt; it does not
delete a completed object. These are the only OSS operations in the adapter.
The action names come from the official OSS documentation; none was tested
against a live bucket. If a source object is KMS-encrypted, the same-key `CopyObject`
also needs `kms:GenerateDataKey` and `kms:Decrypt` per the official page. An
unencrypted or AES256-only trial does not.

**Archive path.** Keep automatic archive off for the first run. The default is
to upload and verify, review the result, then use the manual batch archive
action. Automatic archive is opt-in and uses the same verified-only rule.
Objects larger than 1,000,000,000 bytes stay in Standard and are shown as
skipped. ObjPort does not silently fall back to a multipart copy.

**Exclusive prefix.** Archive conversion is attempted only when a prefix is
configured. You must also assert that an external control (bucket policy, IAM,
or equivalent) enforces exclusive writes under it; ObjPort cannot verify that
control. The adapter sends `x-oss-copy-source-if-match` on the same-key copy.
That condition detects a changed source ETag; it is not a destination
compare-and-swap, so another writer could still replace the same key. Without
the external guarantee, ObjPort refuses the transition.

## Design commitments

- **Standard first:** every object is uploaded to Standard storage.
- **Integrity verification:** a completed upload is reconciled with `HEAD`
  against local size, metadata, and checksum records. ETag is not treated as a
  content MD5, and a missing CRC64 is not a pass.
- **Verified archiving:** manual batch archiving and optional automatic
  archiving after verification share one queue and one rule set. Manual mode
  never transitions objects on its own, and objects above the conservative
  same-key copy limit stay in Standard.
- **Fail closed:** unknown or ambiguous states never become `Archived` or
  success.
- **No lifecycle configuration:** archiving is driven by this application, not
  by bucket lifecycle rules.
- **No real cloud in tests:** tests and cost estimates use no real credentials
  and send no OSS requests; billing figures are paper estimates.

## Documentation

- [Alibaba Cloud OSS reference](docs/aliyun-oss-reference.md): API semantics,
  integrity, billing, Deep Cold Archive facts, and project policy.
- [Alibaba Cloud OSS REST API index](docs/aliyun-oss-api.md): field-level
  request and response reference with links to the official public pages.

## License

Licensed under the [Apache License 2.0](LICENSE).
