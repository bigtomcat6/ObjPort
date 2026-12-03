# objport-app

The macOS desktop front end for ObjPort, built with GPUI. This crate was
developed independently of `objport-core` and is intentionally not a member of a
Cargo workspace yet. The integrator is expected to add it to the repository
workspace, create the shared `Cargo.lock`, and connect the real transfer engine
behind the app-owned bridge described below.

## Integration entry point

`objport_app::launch()` starts the shipping placeholder build. An integrator
connects the real engine without touching the UI by calling:

```rust
objport_app::launch_with(bridge, credential_store, settings_path);
```

`bridge` is any `Box<dyn TransferBridge>`, `credential_store` is an
`Arc<dyn CredentialStore>`, and `settings_path` points at the nonsecret settings
file.

## What this build actually does

Working today, with no cloud credentials and no network:

- Opens a native macOS window with Setup, Library, Upload, Browse and Settings
  pages.
- Picks a local folder with the native folder picker and rescans it on demand.
- Scans the folder on a background executor (never on the GPUI thread) for
  regular files whose extensions match the configured allowlist. Symlinks are
  not followed, and results are sorted deterministically.
- Shows real local counts, byte totals and a paper request-fee estimate.
- Validates and persists non-secret settings to
  `~/Library/Application Support/ObjPort/settings.json` (mode `0600`, atomic
  replace). The secret access key is never written to that file. The file also
  records a non-secret "credential configured" flag so a restart does not need
  an automatic Keychain read to render the settings state.
- Stores the secret access key in the macOS Keychain through the Security
  framework directly, behind the `CredentialStore` trait. Keychain work runs on
  a background executor. The secret uses a zeroizing container and redacted
  `Debug` output. Tests only use an in-memory store. No Keychain prompt was
  triggered during development.
- Exposes the upload, listing (with continuation), pause, resume, retry, conflict
  and manual archive controls, status receipts, progress and item-level next
  steps. A conflict can be skipped without overwriting anything.
- Keeps manual one-click batch archive separate from the optional automatic
  archive setting, which is off by default, and keeps oversized objects in
  Standard using a conservative same-key `CopyObject` limit.

Deliberately not connected in this build:

- **No OSS requests.** The only production bridge is `UnavailableBridge`. It
  answers every remote command with an explicit "not connected" error event. It
  never emits upload progress, verification, archive success or listed objects,
  so no success is simulated.
- No V4 signing, multipart upload, `HEAD` reconciliation or `CopyObject`
  transitions. Those belong to the core crate and the future OSS adapter.
- No credential check that the key works against Alibaba Cloud.
- No upload speed, ETA or bill. The estimate is arithmetic over recorded
  Hangzhou request rates and says so.
- GPUI 0.2.2 has no accessibility tree. The app provides keyboard focus, tab
  order, visible labels, and Enter/Space activation through its components, but
  VoiceOver semantics are a framework-level gap, not claimed here.

## Bridge contract for the integrator

Everything the future adapter must implement is in `src/bridge.rs`.

```rust
pub trait TransferBridge: Send + Sync + 'static {
    fn capabilities(&self) -> BridgeCapabilities;
    fn send(&self, command: BridgeCommand) -> Result<(), BridgeError>;
    fn check_settings(&self, settings: &AppSettings) -> SettingsCheck;
    fn events(&self) -> async_channel::Receiver<BridgeEvent>;
    fn recent_events(&self) -> Vec<BridgeEvent>;
    fn shutdown(&self);
    fn backend_label(&self) -> &'static str;
}
```

Commands:

```rust
pub enum BridgeCommand {
    Connect { settings: AppSettings, credentials: AccessCredentials },
    Disconnect,
    UploadStart(Box<BatchRequest>),
    Pause,
    Resume,
    Retry(ItemId),
    RetryAllFailed,
    SkipConflict(ItemId),
    ArchiveBatch,
    ArchiveItem(ItemId),
    ListRefresh(ListRequest),
    Shutdown,
}
```

Events:

```rust
pub enum BridgeEvent {
    ConnectionChanged { mode: ConnectionMode, detail: String },
    BatchStarted { total: usize },
    BatchAccepted(BatchReceipt),
    ItemStatus(ItemStatus),
    BatchFinished { succeeded: usize, failed: usize, skipped: usize },
    ListingStarted,
    ListingLoaded {
        objects: Vec<RemoteObject>,
        truncated: bool,
        next_continuation_token: Option<String>,
        append: bool,
    },
    Message { level: MessageLevel, text: String },
}
```

Listing request signature:

```rust
pub struct ListRequest {
    pub settings: AppSettings,
    pub credentials: AccessCredentials,
    pub continuation_token: Option<String>,
    pub max_keys: u32,
}
```

Rules the UI already enforces:

- `BatchAccepted` is the state receipt. It must be emitted only after work has
  been durably accepted, and it is what the UI shows as the batch receipt.
- `ItemStatus` is the only path to `Verified`, `Archived`, `Conflict` or
  `Failed`. The UI never fabricates those states.
- A key collision is `ItemPhase::Conflict`, never success, and nothing is
  overwritten.
- `BatchRequest::manual_archive` is the explicit one-click batch choice;
  `BatchRequest::auto_archive` mirrors the opt-in setting. They are separate
  fields so the adapter can enforce the policy.
- `settings.validate_for_remote` must pass and a saved secret must exist before
  the UI sends an upload or listing command.
- Transfer acceleration is fixed off in this build; the settings validator
  rejects `true`. The estimate does not price it.

The expected adapter mapping is: translate `BatchRequest` into
`objport_core::Engine::scan` / `upload_key` / `snapshot` / `transition_key`, and
translate `objport_core::Event` into `BridgeEvent`. `ItemId` maps to
`objport_core::ObjectKey`. A conflict is the engine's `x-oss-forbid-overwrite`
409 path.

## Verification

Run from this directory (it has its own `Cargo.lock` and does not require the
repository workspace):

```sh
cargo check --all-targets
cargo test
```

The test suite is GPUI-free and covers: settings normalization, validation and
nonsecret persistence; memory credential round-trip, overwrite, delete and
debug redaction; scan determinism, extension filtering, symlink refusal and
progress; multipart request counting against the reference examples; archive
gating (verified, oversized, opt-in automatic versus manual); the bridge state
receipt; conflict handling; and the `UnavailableBridge` guarantee that remote
commands never produce success events.

## License

The crate is licensed under Apache-2.0. See the repository `LICENSE`.

## Platform note

`gpui = "=0.2.2"` on macOS compiles Metal shaders at build time by default. If
the host has no Metal toolchain (`xcrun metal` fails with "missing Metal
Toolchain"), this crate enables GPUI's `runtime_shaders` feature so compilation
succeeds and shaders are compiled when the app runs. No GUI launch was performed
during development; validation is compile-only plus the headless tests.
