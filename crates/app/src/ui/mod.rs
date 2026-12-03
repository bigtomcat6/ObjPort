// SPDX-License-Identifier: Apache-2.0
//! GPUI presentation layer for the Scheme C main window.
//!
//! The module split follows the design's four surfaces:
//!
//! * [`chrome`] - toolbar, connection tree, tabs, breadcrumb, status bar.
//! * [`objects`] - the virtualized object table and the fragments/favorites
//!   centre pages.
//! * [`inspector`] - the persistent right-hand property pane.
//! * [`panel`] - the collapsible transfers/logs panel.
//! * [`palette`] - the command palette.
//! * [`overlays`] - shell-owned folder/delete/restore confirmations and the
//!   settings sheet.
//!
//! `shell.rs` owns `ObjPortApp` and all state transitions. `dialogs/**` (owned
//! separately) provides typed connection/upload/restore/class/delete/download
//! dialogs; the shell only hosts their outcomes.
//!
//! Every label comes from [`crate::i18n`]; no translated literal lives in this
//! source tree.

mod assets;
mod chrome;
pub mod dialogs;
mod inspector;
mod jobs_wiring;
mod objects;
mod overlays;
mod palette;
mod panel;
pub mod session;
mod shell;
mod strings;
mod theme;
mod widgets;
mod wiring;

#[cfg(feature = "demo")]
pub mod demo_support;

pub use session::{
    BrowserProvider, FragmentSeed, LogSeed, NoBrowserProvider, SeedLevel, SeedPhase, ShellDeps,
    ShellSeed, TransferSeed,
};
pub use shell::{launch_shell, open_window, ObjPortApp};

use std::path::PathBuf;
use std::sync::Arc;

use crate::bridge::{TransferBridge, UnavailableBridge};
use crate::connections::{default_connections_path, ConnectionSettings};
use crate::credentials::CredentialStore;
use crate::settings::default_settings_path;

/// Launch the shipping shell with the saved OSS profile and bucket-bound job queues.
pub fn launch() {
    #[cfg(all(feature = "demo", debug_assertions))]
    if crate::demo::DemoRequest::is_enabled() {
        // A requested demo must never fall back to the production path: that
        // would read the real connections profile and the macOS Keychain even
        // though the operator asked for synthetic data. Report the failure and
        // stop instead.
        match crate::demo::DemoBootstrap::from_env() {
            Ok(Some(bootstrap)) => demo_support::launch(bootstrap),
            Ok(None) => {}
            Err(error) => eprintln!("ObjPort demo could not start: {error}"),
        }
        return;
    }
    launch_with(
        Box::new(UnavailableBridge::start_unavailable(
            "Production transfers use the bucket job queue, not the legacy bridge.".to_owned(),
        )),
        platform_credential_store(),
        default_settings_path(),
    );
}

/// Compatibility entry point retained for the integrator and main.rs.
///
/// This builds the full Scheme C shell from the saved connection profile.
/// `settings_path` remains the legacy non-secret settings file used by the
/// upload model; the multi-connection profile lives at
/// `connections.json` next to it.
pub fn launch_with(
    bridge: Box<dyn TransferBridge>,
    credentials: Arc<dyn CredentialStore>,
    settings_path: PathBuf,
) {
    let connections =
        ConnectionSettings::load_file(default_connections_path(), credentials.clone());
    let locale = locale_from_preferences(connections.preferences().language);
    let theme = Some(connections.preferences().theme);
    let provider = Arc::new(session::RegionalProvider(
        crate::provider::ProviderRegistry::from_settings(&connections, credentials.clone()),
    ));
    let deps = ShellDeps::new(
        bridge,
        credentials,
        settings_path,
        connections,
        provider,
        locale,
    );
    let mut deps = deps;
    deps.theme = theme;
    launch_shell(deps);
}

/// Build and launch the shell from fully supplied deps. Used by the demo
/// bootstrap and by the integrator once a real provider exists.
pub fn launch_with_deps(deps: ShellDeps) {
    launch_shell(deps);
}

/// Launch the developer demo. The demo module is compiled only with
/// `feature = "demo"` in a debug build, and its bootstrap uses in-memory
/// credential/profile stores plus a temp settings path. This entry point is
/// used by `main.rs` for `--demo` and by [`launch`] for `OBJPORT_DEMO=1`.
#[cfg(all(feature = "demo", debug_assertions))]
pub fn launch_demo() {
    match crate::demo::DemoBootstrap::from_env() {
        Ok(Some(bootstrap)) => demo_support::launch(bootstrap),
        Ok(None) => eprintln!("ObjPort demo is not enabled; set OBJPORT_DEMO=1."),
        Err(error) => eprintln!("ObjPort demo could not start: {error}"),
    }
}

fn locale_from_preferences(preference: crate::connections::LanguagePreference) -> crate::Locale {
    use crate::connections::LanguagePreference;
    match preference {
        LanguagePreference::System => crate::Locale::from_system(),
        LanguagePreference::Zh => crate::Locale::Zh,
        LanguagePreference::En => crate::Locale::En,
    }
}

#[cfg(target_os = "macos")]
fn platform_credential_store() -> Arc<dyn CredentialStore> {
    Arc::new(crate::credentials::macos::KeychainCredentialStore::new())
}

#[cfg(not(target_os = "macos"))]
fn platform_credential_store() -> Arc<dyn CredentialStore> {
    Arc::new(crate::credentials::UnsupportedCredentialStore)
}
