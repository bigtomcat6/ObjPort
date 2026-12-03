# objport-app build plan and integration notes

This document is app-internal. It records the decisions the implementer made
while building the front end independently of `objport-core`, and it is the
hand-off to the integrator who will connect the real engine.

## Scope and boundaries

- Owned by this crate: `crates/app/**` only.
- Not edited: root workspace files, `crates/core`, `crates/oss-*`, docs and Git.
- No unresolved path dependency on `objport-core` was added. The crate carries
  its own `Cargo.lock` so it can be checked and tested now. The integrator adds
  the crate to the workspace and replaces the app-owned bridge, not the UI.

## Dependency decisions

| Dependency | Version | Reason |
|---|---|---|
| `gpui` | `=0.2.2` | Current compatible published version on crates.io. |
| `gpui-component` | `=0.5.1` | The published component release that depends on `gpui = 0.2.2`. Later releases depend on `gpui-pre`, so they are not compatible. |
| `async-channel` | `=2.5.0` | Bridge event boundary, compatible with the GPUI foreground executor. |
| `security-framework` | `=3.7.0` | Direct macOS Keychain generic-password API, no subprocess. |
| `zeroize` | `=1.9.2` | Zeroizing secret container. |
| `walkdir` | `=2.5.1` | Local RAW folder scan without following symlinks. |
| `serde` / `serde_json` | `=1.0.229` / `=1.0.154` | Nonsecret settings persistence. |
| `thiserror` | `=2.0.21` | Error types. |
| `tempfile` | `=3.27.0` | Dev-only tests. |

`gpui` is built with `default-features = false` and the `font-kit` and
`runtime_shaders` features. The host has no Metal toolchain installed
(`xcrun metal` fails with "missing Metal Toolchain"), so build-time Metal shader
compilation is not possible. `runtime_shaders` keeps `cargo check` and
`cargo test` working; the shaders compile when the app actually launches.

## Architecture

```
ui/  (GPUI only)
  - window, navigation, folder picker, form widgets, progress rendering
  - never calls a cloud API; never blocks the foreground thread

model.rs (GPUI-free)
  - AppModel: settings, library, batch, browse, status
  - pure form parsing and validation
  - bridge event application (state receipt boundary)

bridge.rs (GPUI-free)
  - TransferBridge trait, BridgeCommand, BridgeEvent, BatchRequest, ListRequest
  - UnavailableBridge: production placeholder, rejects remote commands
  - RecordingBridge: test-only, records the command surface

settings.rs (GPUI-free)
  - AppSettings, validation, FileSettingsStore, atomic 0600 JSON persistence

credentials.rs (GPUI-free)
  - CredentialStore trait, SecretString, AccessCredentials
  - KeychainCredentialStore on macOS, UnsupportedCredentialStore elsewhere
  - MemoryCredentialStore only under #[cfg(test)]

scan.rs (GPUI-free)
  - deterministic local scan with extension filter and no symlink following

estimate.rs (GPUI-free)
  - paper request-fee arithmetic and archive gating
```

Threading:

- The GPUI foreground thread owns `AppModel`.
- Folder scans run on `cx.background_spawn`; progress and the final outcome
  return through an `async_channel`, and the model is updated on the foreground
  thread.
- Keychain reads and writes run on `cx.background_spawn`. The UI never dereferences
  a secret on the foreground thread and never stores it in the model.
- The bridge has its own channel. The UI awaits `Receiver<BridgeEvent>` on the
  GPUI executor with `cx.spawn`, so no bridge call blocks rendering.

## Bridge behavior in this build

`UnavailableBridge` starts a small worker so the command and event paths are
exercised. It has no network code.

| Command | Result |
|---|---|
| `Connect`, `UploadStart`, `ListRefresh`, `ArchiveBatch`, `ArchiveItem` | error event: "not connected", no state change |
| `Retry`, `RetryAllFailed`, `SkipConflict` | warning event: no transfer connected, no state change |
| `Pause`, `Resume`, `Disconnect` | local warning, no transfer state change |
| `Shutdown` | stops the worker |

`BatchAccepted` is never emitted by `UnavailableBridge`, and `ItemStatus` is
never emitted, so the UI cannot show a simulated upload, verification or archive
success.

## Integration entry point

`objport_app::launch()` starts the shipping placeholder build. The integrator
calls `objport_app::launch_with(bridge, credential_store, settings_path)`
instead; it accepts any `Box<dyn TransferBridge>`, a
`Arc<dyn CredentialStore>` and the settings file path, and needs no other UI
change.

## Integration TODO for the core connection

1. Add `crates/app` to the repository workspace, keeping `gpui = "=0.2.2"` and
   `gpui-component = "=0.5.1"` pins, then call `launch_with` with the real
   bridge.
2. Implement `TransferBridge` over `objport_core::Engine` plus the OSS adapter.
3. Map `ItemId` to `objport_core::ObjectKey`; map `StorageClass` names into
   `RemoteObject::class`.
4. Emit `BatchAccepted` after `Engine::scan` succeeds and the manifest has the
   registered keys; emit one `ItemStatus` per engine `Event`.
5. Emit `ItemPhase::Conflict` for a `x-oss-forbid-overwrite` 409 and never report
   success; emit `ItemPhase::ArchiveSkipped` with the engine's transition reason.
6. Emit `ListingLoaded { append, next_continuation_token }` from the list page
   response; request the next page with the stored token.
7. Emit `ConnectionChanged` with `Paused` when `Engine::pause_uploads` is active
   and `Connected` when resumed.
8. Keep `check_settings` non-mutating and network-free; it may later use
   `Engine::head` only if the product decides a cloud preflight is acceptable.

## Deliberate product behavior

- Manual batch archive and automatic archive are separate flags. Automatic is
  off by default. Both use the same verified-only rule.
- Objects above the conservative same-key copy limit stay in Standard.
- A conflicting key is a visible conflict, never a quiet overwrite.
- Retry is user-initiated. No automatic retry loop is exposed in the UI.
- Pause and resume only forward commands; the engine owns the actual pause
  semantics.
- Estimates are always labeled as paper estimates. Storage, retrieval,
  temporary copies, traffic, acceleration, minimum-storage and taxes are
  explicitly excluded. GET-class HEAD fees are counted but not priced because the
  local reference does not record a GET rate.
- Transfer acceleration is kept false in this build. The checkbox is disabled
  and settings validation rejects `true` so no build can quietly request a
  separately billed feature. The integrator can lift this only with an adapter
  that implements acceleration.
- Settings are written atomically to
  `~/Library/Application Support/ObjPort/settings.json` at mode 0600. The access
  key id and a non-secret "credential configured" flag are stored; the secret
  never is. The flag is last known state, not proof that the Keychain item still
  exists, and deletes/access-key changes clear it.
- Changing the access key id invalidates the "secret saved" indicator until the
  matching secret is saved again.
- The secret is stored as a macOS generic password with service
  `com.objport.app` and account `oss-secret-access-key`.

## Validation performed

- `cargo check --all-targets`
- `cargo test` (57 tests, GPUI-free)
- `cargo fmt --all -- --check`
- `cargo clippy --all-targets`
- Source scan for non-ASCII text in project files (none outside build output).
- No GUI launch; no real Keychain prompt; no OSS request; no credentials used.

## Known gaps and honest limits

- `UnavailableBridge` means the app cannot upload, list or archive in this build.
- The UI has been compile-validated, not interacted with under a window server.
- The estimate does not price HEAD or listing because the local reference does
  not record those rates.
- The exact same-key `CopyObject` byte boundary is defined conservatively as
  1,000,000,000 bytes and is owned by `settings::ARCHIVE_COPY_MAX_BYTES`.
- The workspace `Cargo.lock` for the whole repository does not exist yet; this
  crate's lock is local to the crate directory.
