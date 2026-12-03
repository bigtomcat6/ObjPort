# AGENTS.md

- Alibaba Cloud OSS implementation reference (API semantics, billing, DeepColdArchive, project policy): [docs/aliyun-oss-reference.md](docs/aliyun-oss-reference.md)
- Alibaba Cloud OSS REST API field index with official public page links (verified 2026-12-02): [docs/aliyun-oss-api.md](docs/aliyun-oss-api.md)

## Project guardrails

- Use the official public pages linked from these docs as the source of truth. `docs/aliyun-oss-api/` holds third-party official Chinese snapshots, is excluded from public commits, and must not be modified, moved, or deleted.
- Upload to Standard first; mark `Archived` only after `HEAD` reconciliation. Automatic and manual batch archiving share one queue and one rule set, process only objects registered and verified by this application, and manual mode never auto-transitions. Oversized objects stay in Standard.
- `CompleteMultipartUpload` must send `x-oss-forbid-overwrite: true`, but this is valid only for buckets that have never enabled versioning. A 409 is a conflict, not success. Persist `uploadId -> partNumber -> ETag/size/CRC64` and build the completion list from local records, not `ListParts`.
- Tests and cost estimates use no real credentials and send no OSS requests; billing figures are paper estimates, not measured bills. Never log `Authorization`, STS tokens, cookies, signed URL query strings, or AccessKey secrets; keep `RequestId`/`HostId`/`Code`/`EC` for diagnosis.
- ETag is not a content MD5; a missing CRC64 is not a pass. Unknown or ambiguous states must never become `Archived` or success.
- The native SDK v0.1.0 ObjPort slice remains the chosen SDK; its planned scope includes `PutObject`, while this application's upload path is multipart. The official Rust SDK dev-preview and community crates are reference only, not Cargo dependencies.
