# objport-core

Vendor-neutral multipart upload engine for ObjPort. This crate owns the durable
manifest, scan planning, upload orchestration, checksum policy, conditional
transitions, reconciliation and the integrator event channel. It deliberately
contains no cloud-specific client code and never reads credentials or contacts a
storage provider on its own.

## Integrator surface

- `Storage` (async, `Send + Sync`, bucket/target scoped) is the adapter boundary:
  `prepare_create`, `initiate_multipart`, `upload_part`, `list_parts`,
  `complete_multipart`, `abort_multipart`, `head_object`, `copy_transition`.
  Adapters map create-only/conditional semantics and portable metadata
  (`sha256`, `attempt_token`) to their provider without exposing provider headers.
- `Engine::open(storage, manifest_path, EngineConfig)` opens a SQLite manifest
  guarded by an exclusive file lock. Configuration bounds part size, memory,
  concurrent parts, concurrent keys (`max_concurrent_uploads`), retries and the
  optional automatic transition target.
- `Engine::scan(planner, root, prefix)` registers configured RAW extensions as
  relative object keys with source fingerprints. Rescanning refreshes a
  fingerprint only while the row is still `pending`, never after upload work
  starts.
- `Engine::scan_selected(prefix, files)` registers the exact files a user
  selected in the native picker, without the configured extension allowlist.
  Extensionless files and dotfiles are accepted; only the listed files are
  read, so a single-file selection never registers siblings. Each source must
  be an absolute regular file (symlinks are refused) and keeps its confirmed
  destination key; duplicate keys fail closed.
- `Engine::upload_key`, `reconcile`, `transition_key`, `abort_key`,
  `restart_key`, `snapshot_key`, `snapshot`, `head`, `pause_uploads`,
  `resume_uploads`.
- `Engine::subscribe` yields `Event` values for the GUI/integrator channel
  (broadcast, drop-oldest on a lagging receiver).

## Adapter contract

Implement `Storage` with `#[async_trait]`. The engine treats the adapter as the
only cloud-aware layer:

- `prepare_create` is read-only and class/size aware. Return
  `ExistingObject::Missing` only for a provider-explicit missing-object result,
  and `CreateEligibility::Ineligible` for a definitive preflight refusal.
- `Checksum` values are canonical lower-case hex. Convert provider values (for
  example OSS's decimal `x-oss-hash-crc64ecma`) before constructing one.
  `upload_part` must return the provider CRC64/XZ; a missing checksum is an
  integrity failure, never success.
- `complete_multipart` must map `create_only: true` to an atomic provider
  condition. `copy_transition` must atomically apply `expected` identity and
  preserve the supplied portable metadata. No lifecycle/bucket mutation or
  object deletion belongs in the adapter.
- `head_object` maps only a provider-explicit 404 to
  `StorageError::MissingObject`; every other error propagates and fails closed.
- The adapter owns provider metadata names. It maps `sha256` and `attempt_token`
  at initiate/copy time and reconstructs them in every `HeadObject`.

## Safety rules encoded here

- Create-only completion; a pre-existing foreign object is never modified.
- Standard is the default; direct archive classes are supported when the adapter
  advertises them.
- Part checksums must be CRC64/XZ and present; missing checksum is a failure, not
  success. Portable SHA-256 is required in object metadata.
- Durable attempt token and part plan; resumption reuses the same multipart
  upload and never adopts arbitrary remote ETags.
- Ambiguous `Complete` and `CopyObject` outcomes are persisted and resolved only
  by HEAD of the owned signature. They are never blindly replayed.
- Transitions require the object to be manifest-owned and verified, match the
  exact current identity, and sit under a configured externally enforced
  exclusive prefix. Oversize/unsupported transitions stay Standard with a
  distinct status and are not retried.
- CRC absence after a copy is recorded distinctly (`crc_after_copy = false`);
  SHA-256 metadata and HEAD signature remain the integrity evidence.
- No bucket lifecycle configuration and no object deletion are performed.

## License

Apache-2.0.
