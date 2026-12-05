# ObjPort

ObjPort is an early-stage native macOS app for browsing Alibaba Cloud OSS and
archiving camera RAW files. Its default upload path writes to Standard storage,
verifies the object, and can then move verified objects to a colder class. The
product also defines manual class-changing copy, restore, download, and delete
actions on an explicit selection.

ObjPort does not create, delete, or configure buckets. It does not change
bucket versioning, lifecycle rules, bucket ACLs, or other bucket settings, and
it does not generate signed URLs. An explicitly confirmed class-changing copy
reapplies the selected object's own current ACL; that is an object-level
preservation step, not bucket-ACL administration. The layout-C browser and
multi-connection UI are still being implemented; this is not a stable release.

## Status

The core engine, native OSS adapter, GPUI app, and production app-to-engine
bridge are connected in one Cargo workspace for a local trial. No packaged build
or release exists.

Validation so far is offline. The workspace builds, the headless tests pass, and
the adapter is exercised against synthetic loopback servers. No real OSS request,
live price check, real credential, Keychain prompt, or manual macOS GUI session
has been performed. Billing figures are arithmetic estimates, not a bill or a
billing validation.

**In place**

- `crates/core` (`objport-core`): a vendor-neutral Rust multipart upload engine
  with RAW folder scanning, SHA-256 and CRC64/XZ checksums, bounded concurrent
  part upload with retries, conditional storage-class transitions, and a durable
  SQLite manifest.
- `crates/oss` (`objport-oss`): the Alibaba Cloud OSS adapter over the audited
  `oss-native-sdk` v0.1.0. The existing upload slice implements Standard
  multipart uploads, `HEAD` reconciliation, and guarded same-key `CopyObject`
  transitions. The broader SDK data-plane slice is the intended transport for
  the browsing and manual operations described below; it is the Task 1
  expansion of the audited SDK, pinned by revision, and those app paths are
  still being wired and are not claimed as verified.
- `crates/app` (`objport-app`): the macOS GPUI front end with local scanning,
  validated non-secret settings, Keychain-backed secret storage, conflict
  handling, verification status, and manual or opt-in automatic archiving.
  `launch()` wires the production bridge to the core engine and OSS adapter.

**In progress or not verified**

- Browse listing of buckets and object folders. It is read-only and is being
  wired to the SDK data plane.
- Multiple native connection profiles and the connection tree.
- Manual class-changing copy, restore, download, and delete flows, including
  progress, receipts, and the caveats below. Every explicitly confirmed manual
  class change uses the preserved same-key copy, including an object this app
  uploaded and verified; a local upload receipt cannot prove its current remote
  ACL or metadata, so manual class change never uses the engine transition,
  which remains only for automatic post-verification conversion. Objects whose
  ACL, metadata, or encryption cannot be reproduced exactly are skipped with a
  visible reason. The preserved-copy path is exercised by loopback tests only;
  no live OSS request has been made.
- Direct-to-class and existing-lifecycle-rule upload modes.
- The remote-existing skip review: the upload dialog's scoped Skip/Rename
  wording, the transient transfer-panel pending review, and the fresh-HEAD
  re-upload behavior are exercised by fake-storage tests only; no live OSS
  request has been made.
- The multi-connection local settings format and its versioned reset/fallback
  behavior.

**Not available**

- No Bucket control plane: no bucket create/delete, versioning change, lifecycle
  edit, ACL/CORS/logging/tagging change, or other bucket administration.
- No signed URLs, public share links, or credential-bearing object links.
- No class-changing copy for an object whose exact current object ACL, six
  standard HTTP metadata fields, user metadata, or HEAD-visible encryption
  cannot be read and replayed exactly. Such objects are skipped with a visible,
  non-secret reason and left unchanged; this is a known class-change scope gap,
  not a claim that every unusual object is preservable.
- No real OSS request, live price, bill, or live Keychain test. Tests use
  synthetic credentials and local loopback servers.
- No manual macOS GUI smoke test. The window is compile-validated only; behavior
  tests are headless.
- No packaged build, public binary, or tagged release.

The HTML files under `design/layout-c/`, any demo fixtures, and the app's
development-only demo feature are development/review artifacts only. Demo data
must not ship in a release build, and its sample connections, buckets, objects,
restore states, and receipts are not real. Design drafts may also show controls
the build does not support, such as creating a bucket or choosing an
S3-compatible provider; neither is implemented.

## Local build

Run from the repository root:

```sh
cargo run --locked -p objport-app
```

The app targets macOS and requires Rust 1.89 or newer. The command starts the
GUI; no manual GUI run was part of the validation above.

To build a signed `ObjPort.app` and install it into `/Applications`:

```sh
scripts/macos-bundle.sh --sign "Developer ID Application: <name> (<team>)" --install
```

Without `--sign` (or `OBJPORT_SIGN_IDENTITY`) the app is signed ad hoc, so the
Keychain asks again for access after every rebuild. The bundle is built for the
current Mac's architecture and is not notarized, which suits the Mac that built
it but not sharing. `scripts/macos-icon.sh` regenerates the icon from
`crates/app/assets/macos/AppIcon.svg`.

The workspace pins the audited `oss-native-sdk` v0.1.0 SDK to the
squash-merged main revision `da79e2bf693603c0e1f931143cbdb1be0aa68621` in its
GitHub repository, as declared by `crates/oss/Cargo.toml`. Cargo fetches that
exact revision; there is no mutable sibling checkout and no public registry
release is claimed. Offline checks from the workspace root are
`cargo check --locked -p objport-app` and `cargo test --locked`.

## Connections and browse

ObjPort is designed for multiple native Alibaba Cloud OSS connection profiles.
A profile keeps its display name, region, endpoint choice, and access key ID
locally; the access key secret goes only to the macOS Keychain. Profiles can be
connected independently, and the browse tree can show each connected account's
buckets and object folders. A profile may opt into the transfer-acceleration
host; it is separately billed and remains off by default. Only Alibaba Cloud OSS
is supported in this build; the S3-compatible provider shown in design drafts is
not implemented.

Browsing is read-only. It lists buckets and object prefixes with delimiter and
pagination support, so nested folders are shown as folders rather than as one
flat list. A failed or truncated page must be visible as an error or an
incomplete page; it must never be rendered as an empty bucket.

**Restricted RAM and a manual bucket path.** A RAM principal may be allowed to
read one bucket but not list all buckets. In that case Browse can use a manually
entered bucket name and region instead of bucket discovery. A denied
`ListBuckets` is shown as a readable error with any available
`RequestId`/`HostId`/`Code`/`EC`; it is not converted into an empty result. A
wrong region or bucket name is also an explicit error, not an empty list.

**No Bucket control plane.** Browse does not create, delete, or configure
buckets, and it does not change versioning, lifecycle, ACL, encryption, tags,
logging, or other bucket settings. If a bucket has an existing lifecycle rule,
ObjPort can observe its effect only through object metadata and `HEAD`; it never
creates or edits that rule.

**No signed URLs.** ObjPort does not generate pre-signed URLs, share links, or
public object URLs. Any copy-address or copy-path action copies an unsigned
reference (for example an `oss://bucket/key` path), not a credential-bearing
link. Logs and diagnostics never include signed URL query strings.

## Upload, verify, and archive

The default upload path is Standard multipart with 8 MiB parts and 4 concurrent
parts (both adjustable within the app's limits). A completed upload is
reconciled with `HEAD` against local size, metadata, SHA-256, and CRC64/XZ
records. `ETag` is not a content MD5, and a missing CRC64 is not a pass.

**Same name, no overwrite.** Uploads never silently overwrite an existing key.
A remote object with the same key is skipped: no bytes are written, and the key
is listed in the Transfers panel as a pending skip review with its full key,
local path and size, and best-effort remote HEAD size, class, and last-modified
time (each remote field is shown as unknown when the adapter cannot report it).
The upload selection's Skip/Rename choice applies only to files in that
selection which resolve to the same object key; it never decides what happens
to an existing remote object. Multipart completion still sends
`x-oss-forbid-overwrite: true`, and a 409 `FileAlreadyExists` response is a
terminal skip, not success and not a durable failure. The skipped row is not
recorded as Failed; a repeated upload does a fresh HEAD, skips again while the
remote key exists, and uploads only if it is missing. The create-only guarantee
is valid only for a bucket that has never enabled versioning. The only same-key
replacement is an explicitly confirmed class-changing copy, described below.

**Never-versioned uploads and class conversion.** Before an upload or a
class-changing copy, ObjPort requires `GetBucketVersioning` to show no
`Status`, meaning versioning has never been enabled. For an upload, it checks
before the upload starts and again immediately before multipart completion. `Enabled`
or `Suspended` is a hard refusal for uploads and class-changing copies; those
operations do not fall back to version IDs or delete markers. A current-key
delete is not gated by this preflight and is described below. Read-only
browsing remains read-only.

Part receipts are kept in the durable local manifest as `uploadId -> partNumber
-> ETag/size/CRC64`; the completion list is built from those local records, not
from `ListParts`. `ListParts` is used only for reconciliation after a resume,
and no remote value becomes a success receipt by itself.

**Supported upload modes.** ObjPort's upload model defines three explicit modes.
The first is the default; the other two remain in progress until their UI path
is verified:

1. **Standard first, then app-driven conversion (default).** Upload to Standard,
   verify with `HEAD`, then change class only after verification and explicit
   confirmation (or the opt-in automatic rule below).
2. **Direct upload to the selected storage class.** The target class is applied
   at upload time, then the object is still verified with `HEAD`. The same
   no-overwrite and never-versioned rules apply.
3. **Existing bucket lifecycle rule.** ObjPort uploads to Standard and does not
   create or modify the lifecycle rule. It never reports the colder class until
   a `HEAD` response shows it. Lifecycle timing and charges remain the bucket
   owner's configuration.

**Automatic versus manual conversion.** Automatic post-verification archiving is
opt-in and applies only to objects this app uploaded and verified; it uses
the engine's guarded transition. Manual restore, download, and delete may
target any selected object that the operation supports, including objects not
uploaded by this app, but only after explicit confirmation. Every manual class
change uses the preserved same-key copy, including for a verified app-uploaded
object: a local receipt cannot prove that the current remote ACL, metadata, or
encryption still matches what the app wrote. The preflight reads the current
object ACL (the `GetObjectAcl` request, which a RAM principal can make only
with `oss:GetObjectAcl`), the six standard HTTP metadata fields (`Content-Type`,
`Content-Language`, `Content-Encoding`, `Content-Disposition`, `Cache-Control`,
and `Expires`), user metadata, and HEAD-visible encryption, including confirming
the absence of encryption when none is indicated. The copy proceeds only when
all of those values can be reproduced exactly. A denied or unusable ACL read,
an unknown or missing value, an unknown custom header, or an encryption form
`CopyObject` cannot replay (for example SM4, or KMS without a key id) is
skipped before the copy with a visible, non-secret reason; ObjPort never
assumes the bucket-default ACL. Tags are left to the OSS `Copy` default and no
tagging operation is added. This is a preservation scope, not a claim that every
unusual object is supported for class change, and it applies only to class
change; restore, download, and delete do not require the object to have been
uploaded by this app. No manual action widens into an unselected object, an
automatic retry, or a replay of a started job; remaining keys after a started
manual class change need a fresh inspection, preflight, and confirmation.

**Copy safety.** A class-changing same-key copy is attempted only after a fresh
`HEAD` of the source returns a usable ETag; that fresh ETag is sent as
`x-oss-copy-source-if-match` on the `CopyObject` request. A stale or stored
ETag from an earlier step is not reused. If the object is missing, its
identity changed, its eligible source storage class no longer matches the
preflight snapshot (an archive-class source is refused, and any other class
drift is a conflict), or its size exceeds the conservative 1,000,000,000-byte
same-key limit, the copy is refused and the object remains in its current
class. ObjPort does not fall back to multipart copy.

The fresh ETag condition detects a changed source; it is not a destination
compare-and-swap, so another writer could still replace the same key. ObjPort
does not claim atomicity. `x-oss-forbid-overwrite` is deliberately not sent on
this same-key copy because it would reject the copy itself; it remains mandatory
on multipart completion. After the copy, a `HEAD` must confirm the destination's
identity, storage class, size, exact metadata, and preserved encryption. `CopyObject`
does not guarantee CRC64; a missing CRC64 is not a pass. For an automatic
post-verification transition, success must rest on the expected
SHA-256/metadata recorded at upload. For a manual preserved copy, success
never relies on a local upload receipt, even when the object was uploaded by
this app; it rests on the post-copy `HEAD` matching identity, target class,
size, exact metadata, and preserved encryption, with any absence confirmed.
The post-copy object ACL must be inspected separately, because ACL equality is
not observable from `HEAD`; an ambiguous response is not success. A started
job is not replayed on resume or retry; its remaining keys require a fresh
inspection, preflight, and confirmation.

## Manual class change, restore, download, and delete

Manual actions apply only to the current explicit selection after confirmation.
Restore, download, and delete are available for any selected object that the
operation supports; they are not limited to objects this app uploaded. Every
manual class change uses the preserved same-key copy described below, including
for an object this app uploaded and verified; no manual path uses the engine
transition, and no app upload receipt is required. ObjPort shows remote values
such as `HEAD` size, class, ETag, and CRC64; an object without local upload
records has no local SHA-256 receipt, and a receipt that does exist is not used
to authorize or verify a manual copy.

**Copy / change class.** This is the same-key copy described above and is the
only manual class-change path, including for objects this app uploaded and
verified. It is a same-key replacement by design, so confirmation is required,
the size limit applies, and a post-copy `HEAD` is required. It does not detach,
rename, or preserve a version. Objects above the limit are refused and remain
in their current class. The adapter reads the current object ACL through
`GetObjectAcl` (`oss:GetObjectAcl`); a denied, unknown, missing, or unparseable
ACL is a skip before any write, never a fallback to the bucket-default ACL. It
also reads the six standard HTTP metadata fields, user metadata, and
HEAD-visible encryption, including the absence of encryption, and skips the
object with a visible reason when those cannot be replayed exactly. The copy
uses the `REPLACE` metadata directive and explicitly reapplies AES256 or KMS
with its key id, omitting encryption only when the source has no encryption
indication; tags are left to the OSS `Copy` default and no tagging operation is
added. The confirmation warns that a concurrent ACL or metadata change during
the copy can be overwritten. The bucket must still be never-versioned, the
fresh-`HEAD` ETag and source-class conditions still apply, and a post-copy
`HEAD` must confirm identity, target class, size, exact metadata, and
encryption. A mismatch is not success and is not retried or rolled back. A
started job is not replayed on resume or retry; its remaining keys require a
fresh inspection, preflight, and confirmation. Official field semantics are on
the [CopyObject](https://help.aliyun.com/zh/oss/developer-reference/copyobject),
[HeadObject](https://help.aliyun.com/zh/oss/developer-reference/headobject), and
[GetObjectAcl](https://help.aliyun.com/zh/oss/developer-reference/getobjectacl)
pages.

**Restore.** `RestoreObject` requests a temporary copy; it does not change the
object's storage class. Restore requests, restored capacity, the temporary
Standard copy, and any download traffic can each be billed separately. Deep
Cold Archive restore normally takes about 12 hours at high priority or 48 hours
at standard priority, but those are typical values, not an SLA. ObjPort must
show a requested/in-progress state until a read-only `HEAD` confirms the object
is readable, and it must not show "restored" merely because the request was
accepted. A restored copy expires.

**Download.** Download is allowed only when the object is currently readable
(for example, it is in Standard or a restore copy is available). Transfers use a
normal authenticated GET and support pause/resume with HTTP Range where the
server allows it. The app checks the byte count and, when present, CRC64; for its
own uploads it can also compare the local SHA-256. A missing checksum is not a
pass, and an interrupted transfer is not a completed download. Download traffic
can be billed as internet egress. No signed URL is created for the transfer.

**Quiet or batch delete.** Delete operates on the current key and is not gated
by a `GetBucketVersioning` preflight. In a bucket that has never enabled
versioning, the selected objects are permanently removed: there is no recycle
bin, no version recovery, and no undo. In a versioned bucket, a delete without
a `versionId` creates a delete marker for the current object and leaves
historical versions untouched; ObjPort never sends a `versionId`, so it does not
delete a specific historical version. Deleting an archived object before the
180-day minimum-storage period can incur an early-deletion charge, and retained
versions can continue to incur storage charges.

ObjPort requests verbose per-key results for a batch delete. Only keys OSS
explicitly lists as deleted are confirmed; a key missing from the response is
unconfirmed, not a success, and a quiet response leaves every key in the batch
unconfirmed. Earlier batch receipts are kept if a later batch fails; a failed,
interrupted, or ambiguous batch is not retried automatically, and keys after it
are left unattempted. A truncated, unparsable, or ambiguous response stays
unknown and is never shown as success. Delete never applies to objects outside
the confirmed selection.

## Local configuration and secrets

Non-secret settings live under `~/Library/Application Support/ObjPort/` in
`connections.json`, written atomically with mode `0600`. The file holds the
profile version, connection profiles, region, endpoint choice, manual bucket
entries, transfer preferences, language/theme, and favorites; it never holds an
access key secret.

The profile file carries an explicit version marker. A missing, unreadable,
malformed, old-version, or semantically invalid profile is loaded as an empty
default profile, and the load outcome is reported; the damaged file is left
untouched until the operator saves. This is a local fallback, not a silent
rewrite and not a cloud restore. The multi-connection module deliberately does
not read or edit the previous single-connection `settings.json`; retiring or
importing that legacy file remains an explicit integration decision.

An endpoint is derived from the selected region by default; a custom endpoint
is an explicit override. A custom endpoint must be a plain host or URL, and
paths, userinfo, queries, and fragments are rejected so a pasted signed URL
cannot put secret material into the configuration file. The raw custom endpoint
is still treated as configuration, not a secret, and is not written to
diagnostics.

Access key secrets are stored only in the macOS Keychain as generic-password
items keyed by access key ID. Multiple connection profiles that use the same
access key share one Keychain item; deleting one profile must not remove a
secret another profile still uses. Deleting the last profile that references an
access key removes the item. Keychain work runs off the UI thread, secrets are
zeroized and redacted, and tests use an in-memory store only.

## RAM permissions

Grant only the operations the selected connection needs. The action names below
are indicative; confirm the current names and resource scope on the official
OSS/RAM pages before granting anything. Some OSS operations are covered by a
single broader RAM action, so the official RAM policy page is authoritative.

| OSS operation | RAM action | Used for |
| --- | --- | --- |
| `ListBuckets` (`GetService`) | `oss:ListBuckets` | Read-only bucket discovery; optional when a manual bucket path is used. |
| `ListObjectsV2` | `oss:ListObjects` | Read-only browse of prefixes, folders, and pages. |
| `GetBucketVersioning` | `oss:GetBucketVersioning` | Refuse an upload or class-changing copy when the bucket has ever enabled versioning; delete does not call it. |
| `HeadObject` | `oss:GetObject` | Fresh source identity, upload verification, restore status, and post-copy checks. |
| `GetObjectAcl` | `oss:GetObjectAcl` | Exact current object ACL read before a preserved manual class-changing copy; a denial or unusable ACL skips the object. |
| `GetObject` | `oss:GetObject` | Download of a readable object or restored copy. |
| `InitiateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload` | `oss:PutObject` | Default Standard multipart upload. |
| `PutObject` | `oss:PutObject` | Optional direct-to-class upload. |
| `ListParts` | `oss:ListParts` | Part reconciliation after a resume; not the source of the completion list. |
| `AbortMultipartUpload` | `oss:AbortMultipartUpload` | Discarding an incomplete multipart attempt. |
| `CopyObject` | `oss:GetObject`, `oss:PutObject` | Same-key class-changing copy; the preserved manual path reads the source ACL with `GetObjectAcl`. |
| `RestoreObject` | `oss:RestoreObject` | Manual restore of an archived object. |
| `DeleteObject`, `DeleteMultipleObjects` | `oss:DeleteObject` | Manual delete, including quiet/batch delete. |

ObjPort does not need `oss:PutBucketLifecycle`, `oss:PutBucketVersioning`,
`oss:PutBucketAcl`, or `oss:DeleteBucket`; no bucket-administration path is
implemented. A restricted RAM principal that cannot call `ListBuckets` can still
use a manually entered bucket path with the object-level actions it is granted.
If a source object is KMS-encrypted, the same-key `CopyObject` also needs
`kms:GenerateDataKey` and `kms:Decrypt` according to the official page; an
unencrypted or AES256-only object does not. The preserved manual class-changing
copy also requires `oss:GetObjectAcl` to read the current object ACL before
proceeding; a denial or unparseable response is a definitive skip before any
write.

## Lowest-risk first trial

Start with a dedicated bucket that has never enabled versioning, uses LRS, and
sits in a region that supports Deep Cold Archive. Keep it dedicated: do not share
it with other tools, and do not enable versioning later.

Keep automatic conversion off for the first run. Upload and verify, review the
result, then use the manual action. Objects larger than 1,000,000,000 bytes stay
in Standard and are shown as skipped; ObjPort does not silently switch to
multipart copy. Do not create or change a lifecycle rule as part of this test.
See [the OSS reference](docs/aliyun-oss-reference.md) for the current Deep Cold
Archive region list. This README does not pin regions or live prices.

## Design commitments

- **Read-only browsing:** bucket and object discovery never mutates bucket or
  object state.
- **No Bucket control plane:** no bucket create/delete/configure, no versioning,
  lifecycle, ACL, encryption, tag, logging, or CORS administration.
- **No signed URLs:** no pre-signed or public object links, and no
  credential-bearing paths in logs.
- **Standard first by default:** the default path uploads to Standard and then
  verifies before an app-driven conversion. Direct-to-class and existing
  lifecycle-rule modes are explicit alternatives.
- **Integrity verification:** a completed upload is reconciled with `HEAD`
  against local size, metadata, and checksum records. `ETag` is not treated as a
  content MD5, and a missing CRC64 is not a pass.
- **Never-versioned uploads and class conversion:** a bucket that has ever
  enabled versioning is refused for uploads and class-changing copies. Delete
  is a current-key operation and does not require `oss:GetBucketVersioning`.
- **No overwrite:** a remote object with the same key is skipped without
  writing, listed as a transient transfer-panel review (never persisted), and
  never replaced; the selected Skip/Rename policy only handles duplicate keys
  inside the local selection. Multipart completion remains create-only with
  `x-oss-forbid-overwrite`, and a 409 `FileAlreadyExists` is a terminal skip,
  not success and not a durable Failed row. A repeated upload does a fresh
  HEAD: skip again if the remote key exists, upload if it is missing.
- **Verified automatic, confirmed manual:** automatic archiving applies only to
  objects this app uploaded and verified and uses the engine's guarded
  transition. Manual restore, download, and delete apply only to an explicit
  confirmed selection of supported objects. Manual class change also applies
  only to an explicit confirmed selection and uses the preserved same-key copy
  for every selected key regardless of app origin, so the engine transition
  remains automatic-only. The preserved copy proceeds only when the exact
  current ACL, six standard HTTP metadata fields, user metadata, and supported
  encryption (including its absence) can be read and replayed; otherwise it is
  skipped with a visible reason. The confirmation discloses that a concurrent
  ACL or metadata change can be overwritten, and a started job is never
  replayed automatically.
- **Fresh HEAD before copy:** the current source ETag and eligible source class
  are read immediately before the copy; it is a source-change check, not a
  destination CAS.
- **Fail closed:** unknown or ambiguous states never become `Archived`, a
  verified object, a completed download, or a successful delete.
- **Local settings, Keychain secrets:** non-secret configuration stays local and
  secrets never enter the settings file or logs.
- **No real cloud in tests:** tests and cost estimates use no real credentials
  and send no OSS requests. Estimates count request paths at recorded Hangzhou
  example rates; capacity, restore, temporary-copy, egress, acceleration, taxes,
  and a real bill are not validated.
- **SDK data plane:** the audited `oss-native-sdk` v0.1.0 slice is the chosen SDK.
  Its Task 1 data-plane expansion, pinned by git revision, is the transport for
  browse/list, download, copy, restore, and delete; app wiring and verification
  remain in progress. ObjPort owns policy, confirmations, and local receipts;
  it does not add a second cloud SDK or a community-crate fallback.
- **Demos are development-only:** design HTML, the app's development-only demo
  feature, and sample content are not shipped in a release and are not evidence
  of a real connection, transfer, or receipt.

## Documentation

- [Alibaba Cloud OSS reference](docs/aliyun-oss-reference.md): API semantics,
  integrity, billing rules, Deep Cold Archive facts, and project policy, with
  links to official public pages.
- [Alibaba Cloud OSS REST API index](docs/aliyun-oss-api.md): field-level
  request and response reference with links to the official public pages.

Use the official Alibaba Cloud pages linked from these documents as the source
of truth. In-app help and guides should point to official Alibaba Cloud pages
only. `docs/aliyun-oss-api/` contains third-party official Chinese snapshots; it
is excluded from public commits, is not a public guide, and must not be
modified, moved, or deleted. Design files and internal reports are not product
documentation.

## License

Licensed under the [Apache License 2.0](LICENSE).
