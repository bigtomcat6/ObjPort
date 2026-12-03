# objport-app build and integration notes

This document is app-internal. It records the current wiring and the remaining
hand-off for the UI owner and integrator. Product behavior lives in `README.md`;
this file is about module boundaries and build integration.

## Current status

`crates/app` is a member of the repository workspace and builds against
`crates/core` and `crates/oss`. Root `cargo` commands use the shared
`Cargo.lock`. `crates/core` and `crates/oss` keep tracked crate-local lockfiles
for standalone checks; the app's crate-local lock is ignored.

`main.rs` calls `objport_app::ui::launch()`, which opens the Scheme C shell from
`ui/mod.rs`. The normal launch constructs `ShellDeps` from the saved connection
profile with `UnavailableBridge` and `NoBrowserProvider`; saved connections and
buckets render, but no remote request is made. `launch_with` accepts an injected
transfer bridge and still uses `NoBrowserProvider`; `launch_with_deps` accepts a
complete `ShellDeps` with a real provider. The debug demo bootstrap is dispatched
from `ui::launch()` only under the feature/debug gate.

The non-UI modules are registered in `src/lib.rs`: `bridge`, `browser_state`,
`connections`, `credentials`, `engine_bridge`, `estimate`, `i18n`, `jobs`,
`model`, `provider`, `scan`, `settings` and `ui`, plus the debug-only `demo`.
`provider` and `demo` are no longer registration handoffs.

## Workspace and dependencies

| Dependency | Version | Reason |
|---|---|---|
| `gpui` | `=0.2.2` | Current compatible GPUI release. |
| `gpui-component` | `=0.5.1` | Compatible with `gpui = 0.2.2`; later releases use `gpui-pre`. |
| `async-channel` | `=2.5.0` | Bridge and dialog event boundary. |
| `objport-core` | path | Multipart engine, manifest and browser/download contracts. |
| `objport-oss` | path | OSS storage and browser adapter. |
| `security-framework` | `=3.7.0` | Direct macOS Keychain API, no subprocess. |
| `zeroize` | `=1.9.2` | Zeroizing secret container. |
| `walkdir` | `=2.5.1` | Local folder scan without following symlinks. |
| `serde` / `serde_json` | `=1.0.229` / `=1.0.154` | Non-secret settings/profile persistence. |
| `sys-locale` | `=0.3.2` | Real preferred-language detection for the UI locale. |
| `toml` | `=0.8.23` | Embedded flat locale files. |
| `thiserror` | `=2.0.21` | Error types. |
| `tempfile` | `=3.27.0` | Dev-only tests. |

`gpui` is built with `default-features = false` and `font-kit` +
`runtime_shaders`. The host has no Metal toolchain, so build-time shader
compilation is not possible; `runtime_shaders` keeps `cargo check`/`cargo test`
working and shaders compile when the app runs.

The OSS adapter pins its `oss-native-sdk` SDK dependency to the
squash-merged main revision `da79e2bf693603c0e1f931143cbdb1be0aa68621` in the
SDK's GitHub repository. Cargo fetches that exact revision; there is no mutable
sibling path or registry-release claim.

## Module boundaries

```
ui/mod.rs                 Scheme C shell entry, module declarations, launch
ui/shell.rs, ui/session.rs ObjPortApp/ShellDeps, browser provider seam
ui/chrome.rs, ui/objects.rs, ui/inspector.rs, ui/panel.rs, ui/palette.rs,
ui/overlays.rs            header/tree/tabs, objects, inspector, panel, palette, modals
ui/dialogs/               connection/upload/restore/class/delete/download dialogs
ui/assets.rs, strings.rs, theme.rs, widgets.rs, demo_support.rs
                          presentation helpers; demo_support is feature-gated

bridge.rs                 TransferBridge trait, commands, scoped events
engine_bridge.rs          production bridge over objport-core + objport_oss
model.rs                  upload model/state used by the shell
settings.rs               legacy single-connection AppSettings + settings.json
credentials.rs            CredentialStore, SecretString, Keychain macOS impl
connections.rs            multi-connection profile (connections.json), preferences
provider.rs               OSS discovery/browse factory and signed probe
browser_state.rs          provider-neutral browser state and HEAD policy
jobs.rs                   transfer/action queue, plans, local scan, logs
i18n.rs                   en/zh-CN flat TOML lookup and component locale
demo/                     debug-only offline fixture (feature-gated)
scan.rs, estimate.rs      local scan and paper estimate
```

The shell drives remote work through `BrowserProvider` and `jobs`; the current
normal launch supplies `NoBrowserProvider`, so it does not contact OSS. A real
provider must come from `provider.rs` through the `BrowserProvider` seam.
`EngineBridge` is implemented and exported but not selected by `ui::launch`.
The legacy `AppSettings` path is still used for the upload model and
`settings.json`; `connections.json` is the multi-connection profile. Do not let
both paths delete the same access key ID independently.

## Bridge behavior in this build

`ui::launch()` starts the shell with `UnavailableBridge` and
`NoBrowserProvider`. Remote commands therefore return an explicit error and the
browser shows saved state without listing objects; no success is simulated. The
debug demo dispatch uses an offline bridge/provider and never touches OSS or the
Keychain.

`EngineBridge` is available for integration and is started explicitly through
`launch_with`/`launch_with_deps`. It keeps all cloud and SQLite work on a
dedicated worker runtime and publishes scoped `BridgeEvent`s to the GPUI thread.
Important invariants:

- `BatchAccepted` is the durable receipt; `ItemStatus` is the only source of
  verified, archived, conflict or failed phases.
- A conflict is a visible `ItemPhase::Conflict`, never a success.
- Paused, pending and uncertain outcomes are reported separately from failures.
- `check_settings` is non-mutating and network-free.
- The test suite uses fake storage; it does not perform live OSS requests.

## Entry points and remaining hand-off

1. Supply a real `BrowserProvider` and `EngineBridge` through `launch_with_deps`
   (or extend `launch_with`) so saved buckets can list and transfers can use the
   engine. The current normal launch deliberately uses `NoBrowserProvider` and
   `UnavailableBridge`.
2. Keep the demo dispatch behind
   `#[cfg(all(feature = "demo", debug_assertions))]`; it already uses
   `DemoBootstrap::from_env` and the same `ShellDeps` seam with in-memory
   credentials, a temp settings file and offline fixtures.
3. Decide and implement legacy settings/profile retirement. Until then,
   `settings.json` remains the upload model's file and `connections.json` is the
   multi-connection profile; no migration exists.
4. Connect the connection dialog's `ConnectionTester` to
   `provider::test_connection`/`test_connection_from_store` in the shell.

## Threading

- The GPUI foreground thread owns the view state and `AppModel`.
- The shell's browser runtime keeps provider calls off the foreground thread and
  returns results through channels or `cx.spawn`; `EngineBridge`, when supplied,
  uses its own worker runtime.
- Keychain reads/writes run on a background executor. The UI never dereferences
  a secret on the foreground thread and never stores it in the model.
- Provider results are fed back into `BrowserState` on the foreground thread.

## Deliberate product behavior

- Manual batch archive and automatic archive are separate. Automatic is off by
  default and applies only to verified objects this app uploaded.
- Objects above the conservative same-key `CopyObject` limit stay in Standard.
- A conflicting key is a visible conflict, never a quiet overwrite.
- Retry is user-initiated. No automatic retry loop is exposed.
- Pause and resume only forward commands; the engine owns pause semantics.
- Estimates are paper estimates. Storage, retrieval, temporary copies, traffic,
  acceleration, minimum-storage and taxes are excluded.
- The legacy upload model's `AppSettings` rejects transfer acceleration. The
  multi-connection profile/provider supports it per connection; it is a
  separately billed OSS feature and must remain explicit.
- Settings writes are atomic and `0600`. The secret is never stored in JSON;
  only the access key ID and a non-secret "credential configured" flag are kept.
- The macOS generic-password service is `com.objport.app.oss-access-key`; the
  account is the access key ID. Connections that share an access key share one
  Keychain item.

## Validation policy

Run checks from the repository root with the shared target caches and lock:

```sh
cargo check -p objport-app --all-targets
cargo test -p objport-app
cargo clippy -p objport-app --all-targets
```

All automated tests use in-memory stores, fake/loopback storage, temp files and
synthetic fixtures. No test opens the real macOS Keychain, reads the real
settings/profile, sends an OSS request, or launches the GUI. A full-workspace
check can be blocked by another module still being edited; the failure must be
reported against the owning module rather than worked around here.

## Known gaps

- The normal launch has no real `BrowserProvider` or `TransferBridge`; saved
  connections render with "no provider" and remote commands fail explicitly.
- The jobs queue and provider factory are not yet connected to the shell's
  launch path.
- Legacy `settings.json`/`AppSettings` retirement and migration to the
  multi-connection profile are not implemented.
- No live OSS or real-Keychain validation has been performed.
- The paper estimate remains arithmetic; it is not a bill.
- GPUI 0.2.2 has no accessibility tree.
