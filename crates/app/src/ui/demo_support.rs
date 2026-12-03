// SPDX-License-Identifier: Apache-2.0
//! Developer-demo bootstrap for the shell.
//!
//! Compiled only with `demo` in a debug build. Every handle is synthetic: the
//! discovery/browse adapters are the demo's in-memory fixtures, the credential
//! store is in-memory, and the settings path is under the process temp dir.
//! This module never contacts OSS and never reads the macOS Keychain.

use std::sync::Arc;

use objport_core::browser::{BrowseStorage, Discovery};

use crate::demo::{
    DemoBootstrap, DemoConnectionStatus, DemoLocale, DemoProvider as _DemoProvider, DemoTheme,
    DemoTransferPhase, DemoWorld,
};
use crate::ui::session::{
    BrowserProvider, LogSeed, SeedLevel, SeedPhase, ShellDeps, ShellSeed, TransferSeed,
};
use crate::ui::shell::launch_shell;
use crate::Locale;

struct DemoBrowserProvider {
    world: DemoWorld,
}

impl BrowserProvider for DemoBrowserProvider {
    fn discovery(&self, connection: &str) -> Option<Arc<dyn Discovery>> {
        self.world.discovery(connection)
    }

    fn browse(&self, connection: &str, bucket: &str) -> Option<Arc<dyn BrowseStorage>> {
        self.world.browse(connection, bucket)
    }
}

/// Launch the shell from a parsed demo bootstrap. The caller is `ui::launch`
/// (or a dedicated demo binary) and must already have initialized GPUI.
pub fn launch(bootstrap: DemoBootstrap) {
    let DemoBootstrap {
        world,
        bridge,
        credentials,
    } = bootstrap;
    let locale = match world.request.locale {
        DemoLocale::En => Locale::En,
        DemoLocale::Zh => Locale::Zh,
    };
    let theme = match world.request.theme {
        DemoTheme::Light => crate::connections::ThemePreference::Light,
        DemoTheme::Dark => crate::connections::ThemePreference::Dark,
    };
    let browser = world.seed_browser_state();
    let connections = world.connections_settings();
    let settings_path = world.settings_path.clone();
    let catalog = world.catalog.clone();
    let demo_locale = world.request.locale;
    let mut transfers = Vec::new();
    for transfer in &catalog.transfers {
        transfers.push(TransferSeed {
            name: transfer.name.clone(),
            size_bytes: transfer.size_bytes,
            bytes_done: transfer.bytes_done,
            phase: match transfer.phase {
                DemoTransferPhase::Queued => SeedPhase::Queued,
                DemoTransferPhase::Uploading => SeedPhase::Uploading,
                DemoTransferPhase::Verifying => SeedPhase::Verifying,
                DemoTransferPhase::Paused => SeedPhase::Paused,
                DemoTransferPhase::Done => SeedPhase::Done,
                DemoTransferPhase::Failed => SeedPhase::Failed,
            },
            speed_bps: transfer.speed.as_ref().map(|speed| speed.bytes_per_second),
            message: transfer.message.text(demo_locale).to_owned(),
        });
    }
    let logs = catalog
        .logs
        .iter()
        .map(|log| LogSeed {
            time: log.time.clone(),
            text: log.text.text(demo_locale).to_owned(),
            level: SeedLevel::Info,
        })
        .collect();
    let fragments = catalog
        .fragments
        .iter()
        .map(|fragment| crate::ui::session::FragmentSeed {
            key: fragment.key.clone(),
            upload_id: fragment.upload_id.clone(),
            initiated: fragment.initiated.clone(),
            class: fragment.class.as_str().to_owned(),
            parts: fragment.parts,
            bytes: fragment.bytes,
        })
        .collect();
    let browse = catalog.initial_browse();
    let initial_crumb_menu = browse.crumb_menu;
    let (initial_connection_dialog, initial_upload_dialog) = match &catalog.initial {
        crate::demo::DemoInitialState::Connection(_) => (true, false),
        crate::demo::DemoInitialState::Upload(_) => (false, true),
        crate::demo::DemoInitialState::Browse(_) => (false, false),
    };
    let _ = DemoConnectionStatus::Connected;
    let _ = _DemoProvider::AliyunOss;
    // A zero-connection scenario has no account or bucket, so let the shell's
    // own production "Not connected" / "No bucket selected" copy show instead
    // of a synthetic footer value.
    let has_accounts = !catalog.accounts.is_empty();
    let seed = ShellSeed {
        transfers,
        logs,
        fragments,
        footer_account: has_accounts.then(|| catalog.footer.account.text(demo_locale).to_owned()),
        footer_bucket: has_accounts.then(|| catalog.footer.bucket.text(demo_locale).to_owned()),
        footer_policy: has_accounts
            .then(|| catalog.footer.default_policy.text(demo_locale).to_owned()),
        demo_notice: Some(crate::tr(locale, "status.demo").to_owned()),
        initial_crumb_menu,
        initial_connection_dialog,
        initial_upload_dialog,
    };
    let provider = Arc::new(DemoBrowserProvider {
        world: world.clone(),
    });
    launch_shell(ShellDeps {
        bridge,
        credentials,
        settings_path: settings_path.clone(),
        connections_path: settings_path,
        demo_mode: true,
        connections,
        browser,
        provider,
        locale,
        theme: Some(theme),
        seed,
    });
}
