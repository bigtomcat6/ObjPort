# objport-app

The macOS desktop front end for ObjPort, built with GPUI. `crates/app` is a
member of the repository workspace and builds against `objport-core` and the
`objport-oss` adapter from the shared workspace lock.

## Entry points

- `objport_app::ui::launch()` is the current application entry point; `main.rs`
  calls it directly and the library re-exports it as `objport_app::launch()`.
  It opens the Scheme C shell. The normal build supplies `UnavailableBridge` and
  `NoBrowserProvider`, so saved connections and buckets render but no cloud
  request is made and no remote success is simulated.
- `objport_app::launch_with(bridge, credential_store, settings_path)` loads the
  saved multi-connection profile and opens the same shell with the supplied
  `Box<dyn TransferBridge>` and credential store. Browser access remains
  `NoBrowserProvider`.
- `ui::launch_with_deps(ShellDeps)` is the full injection seam for a shell with a
  real `BrowserProvider`, browser state, locale, theme and presentation seed.
  This is what the demo bootstrap and the eventual production provider use.
- The `demo` feature is developer-only. With debug assertions and
  `OBJPORT_DEMO` enabled, `ui::launch()` starts the offline demo bootstrap
  instead of the saved profile. `DemoWorld` and `DemoBootstrap` provide synthetic
  accounts, buckets, objects, a fake bridge/provider and temporary settings. A
  release build rejects `--features demo`.

### Demo scenarios and views

Set `OBJPORT_DEMO=1` plus these optional switches:

| Variable | Meaning |
|---|---|
| `OBJPORT_DEMO_SCENARIO` | `en-light` (default), `zh-light`, `dark`, `empty`, or `first-run` |
| `OBJPORT_DEMO_VIEW` | `main` (default), `breadcrumb`, `upload`, or `connection` |
| `OBJPORT_DEMO_MANY` | `1` adds the 1,001-object fixture to `many-demo` |
| `OBJPORT_DEMO_PAGE_SIZE` | Listing page size, 1–10,000 |

`empty` is a connected workspace with an empty bucket selected (an empty
folder). `first-run` (aliases: `onboarding`, `zero-connection`) has no
connection profile, no synthetic account, bucket, object, transfer, log, secret
or footer account; it exercises the shell's production zero-connection
onboarding state. With `first-run`, only `main` and `connection` are meaningful
views; `breadcrumb` and `upload` fall back to the empty main screen because no
workspace target exists.

## What is wired

Wired in this build:

- The Scheme C main window opens with connection tree, tabs, breadcrumb, object
  table, inspector, transfer/log panel, command palette and dialogs. It renders
  the saved multi-connection profile. Until a real `BrowserProvider` is supplied,
  saved buckets show an honest "no provider" state instead of an empty success.
- The normal launch uses `UnavailableBridge`: upload, listing, archive and other
  remote commands return an explicit error and never fabricate progress or
  success. `launch_with`/`launch_with_deps` exist so integration can supply the
  real bridge and provider.
- Non-secret connection profiles are written atomically to
  `~/Library/Application Support/ObjPort/connections.json` at mode `0600`. The
  legacy non-secret settings file remains at `settings.json` for the upload
  model used by the shell. The secret is never written to either file.
- The secret access key is stored as a macOS generic password through the
  Security framework behind the `CredentialStore` trait. The current service is
  `com.objport.app.oss-access-key` and the account is the access key ID. Secrets
  use a zeroizing container and redacted `Debug` output. Keychain work is kept
  off the GPUI foreground thread.
- The backend modules are present and registered: multi-connection profiles
  (`connections.rs`), object browsing state (`browser_state.rs`), the transfer
  and browse-action queue (`jobs.rs`), the OSS provider factory (`provider.rs`),
  the production engine bridge (`engine_bridge.rs`), localization (`i18n.rs`)
  and the debug-only demo. Their automated tests use fake/loopback storage and
  in-memory credentials; production provider and credential operations can touch
  OSS or the Keychain only when the shell invokes them.
- Manual batch archive and automatic archive remain separate choices. Automatic
  archive is off by default and only applies to objects this application
  uploaded and verified. Oversized objects stay in Standard under the
  conservative same-key `CopyObject` limit. These rules are enforced by the
  engine/bridge once a real backend is supplied.

## Bridge contract

`TransferBridge` is the app-owned command/event boundary. The current command and
event shapes, including scope tokens, are defined in `src/bridge.rs`. The
production implementation is `src/engine_bridge.rs`, but the current UI launch
selects `UnavailableBridge`; supply `EngineBridge` through
`launch_with`/`launch_with_deps` to use it. The UI treats these rules as
invariants:

- `BatchAccepted` is a durable state receipt, not progress. It must be emitted
  only after work has been accepted, and it is what the UI shows as the batch
  receipt.
- `ItemStatus` is the only path to `Verified`, `Archived`, `Conflict`, `Failed`
  or other item phases. The UI never fabricates those states.
- A key collision is `ItemPhase::Conflict`, never success, and nothing is
  overwritten.
- `BatchRequest::manual_archive` is the explicit one-click batch choice;
  `BatchRequest::auto_archive` mirrors the opt-in setting. They are separate
  fields so the adapter can enforce the policy.
- Settings must validate for remote use and a saved secret must exist before an
  upload or listing command is sent.
- The legacy upload model's `AppSettings` rejects transfer acceleration. The
  multi-connection profile and provider factory support acceleration per
  connection; enabling it is a separately billed OSS feature.

## Module map

| Path | Purpose |
|---|---|
| `bridge.rs` | App-owned `TransferBridge` contract and test/placeholder bridges. |
| `engine_bridge.rs` | Production bridge over the core engine and OSS adapter. |
| `settings.rs` / `credentials.rs` | Legacy upload-model settings and Keychain boundary. |
| `connections.rs` | Multi-connection, non-secret profile and secret lifecycle. |
| `provider.rs` | OSS discovery/browse factory and signed connection probe. |
| `browser_state.rs` | Provider-neutral browser state, tabs, rows and HEAD policy. |
| `jobs.rs` | Upload/download/delete/restore/class-change queue and plans. |
| `i18n.rs` + `locales/` | English/Simplified-Chinese UI strings and component locale. |
| `demo/` | Debug-only offline fixture; no real settings, Keychain or network. |
| `ui/` | GPUI Scheme C presentation: `shell.rs`, `chrome.rs`, `objects.rs`, `inspector.rs`, `panel.rs`, `palette.rs`, `overlays.rs`, `session.rs` and `dialogs/`. |

## Verification

Run from the repository root so the shared workspace lock is used:

```sh
cargo check -p objport-app --all-targets
cargo test -p objport-app
cargo clippy -p objport-app --all-targets
```

The test suite is GPUI-free for the model, bridge, provider, browser, jobs,
connections, settings, credentials and localization modules. Tests use fake or
in-memory stores and loopback fakes; they do not use real credentials, the real
Keychain, a real settings file, or a live OSS endpoint. No GUI launch or live
cloud validation is claimed here.

The app cannot be considered release-ready until the full workspace builds and
a real `BrowserProvider`/`TransferBridge` is supplied through the shell seam. The
paper estimate remains an arithmetic comparison, not a bill. GPUI 0.2.2 has no
accessibility tree; keyboard focus and visible labels are provided, but
VoiceOver semantics are a framework-level gap.

## License

The crate is licensed under Apache-2.0. See the repository `LICENSE`.
