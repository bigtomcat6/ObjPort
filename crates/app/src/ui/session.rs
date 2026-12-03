// SPDX-License-Identifier: Apache-2.0
//! Provider seam for the shell.
//!
//! The shell knows how to render and drive a browser, but it never constructs
//! an OSS client or reads a secret itself. [`BrowserProvider`] is the
//! adapter-owned seam: the production implementation maps a saved
//! [`crate::connections::Connection`] to discovery and bucket-scoped browse
//! handles; the developer demo supplies its own offline implementation.
//!
//! There is deliberately no `objport_oss` import here.

use std::path::PathBuf;
use std::sync::Arc;

use objport_core::browser::BrowseStorageHandle;
use objport_core::browser::Discovery;

use crate::bridge::TransferBridge;
use crate::browser_state::{BrowserState, ConnectionId};
use crate::connections::{Connection, ConnectionSettings, ThemePreference};
use crate::credentials::CredentialStore;
use crate::Locale;

/// Resolve provider handles for a connection or a bucket.
pub trait BrowserProvider: Send + Sync + 'static {
    /// Account-scoped bucket discovery. `None` means the provider is not
    /// configured for this connection in this build.
    fn discovery(&self, connection: &str) -> Option<Arc<dyn Discovery>>;

    /// Bucket-scoped browse/object handle. `None` means the provider is not
    /// configured for this bucket in this build.
    fn browse(&self, connection: &str, bucket: &str) -> Option<BrowseStorageHandle>;

    fn browse_with_region(
        &self,
        connection: &str,
        bucket: &str,
        _region: &str,
    ) -> Option<BrowseStorageHandle> {
        self.browse(connection, bucket)
    }

    /// Replace one persisted connection after an edit. Implementations that
    /// derive handles lazily should install that connection and invalidate only
    /// its caches; already-issued bucket handles keep the endpoint and
    /// credentials they were built with. Stateless demo adapters can keep the
    /// default no-op.
    fn replace_connection(&self, _connection: &Connection) {}

    /// Replace the saved-profile snapshot after an edit. Implementations that
    /// derive handles lazily should rebuild their connection map; stateless
    /// demo adapters can keep the default no-op.
    fn refresh_connections(&self, _connections: &[crate::connections::Connection]) {}
}

pub(super) struct RegionalProvider(pub crate::provider::ProviderRegistry);

impl BrowserProvider for RegionalProvider {
    fn discovery(&self, connection: &str) -> Option<Arc<dyn Discovery>> {
        self.0.discovery(connection)
    }

    fn browse(&self, connection: &str, bucket: &str) -> Option<BrowseStorageHandle> {
        self.0.browse(connection, bucket)
    }

    fn browse_with_region(
        &self,
        connection: &str,
        bucket: &str,
        region: &str,
    ) -> Option<BrowseStorageHandle> {
        self.0.browse_with_region(connection, bucket, region)
    }

    fn replace_connection(&self, connection: &Connection) {
        self.0.replace_connection(connection.clone());
    }

    fn refresh_connections(&self, connections: &[crate::connections::Connection]) {
        self.0.replace_connections(connections.iter().cloned());
    }
}

pub(super) fn resolve_bucket(
    provider: &dyn BrowserProvider,
    bucket: &crate::browser_state::BucketId,
) -> Option<BrowseStorageHandle> {
    provider.browse_with_region(bucket.connection().as_str(), bucket.name(), bucket.region())
}

/// Placeholder for builds that have no provider wiring yet. Every lookup is
/// absent; the shell renders saved buckets and an honest "no provider" reason
/// instead of pretending to list objects.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoBrowserProvider;

impl BrowserProvider for NoBrowserProvider {
    fn discovery(&self, _connection: &str) -> Option<Arc<dyn Discovery>> {
        None
    }

    fn browse(&self, _connection: &str, _bucket: &str) -> Option<BrowseStorageHandle> {
        None
    }
}

/// Everything the window needs at construction time.
pub struct ShellDeps {
    pub bridge: Box<dyn TransferBridge>,
    pub credentials: Arc<dyn CredentialStore>,
    pub settings_path: PathBuf,
    /// Path to the multi-connection `connections.json` profile. The demo uses
    /// its temp settings path here but `demo_mode` keeps it in memory.
    pub connections_path: PathBuf,
    /// True only for the developer demo: no disk/Keychain write is allowed.
    pub demo_mode: bool,
    pub connections: ConnectionSettings,
    pub browser: BrowserState,
    pub provider: Arc<dyn BrowserProvider>,
    pub locale: Locale,
    pub theme: Option<ThemePreference>,
    pub seed: ShellSeed,
}

/// Presentation seed for the developer demo, translated into shell-owned
/// types so the normal build never references the demo module.
#[derive(Clone, Debug, Default)]
pub struct ShellSeed {
    pub transfers: Vec<TransferSeed>,
    pub logs: Vec<LogSeed>,
    pub fragments: Vec<FragmentSeed>,
    pub footer_account: Option<String>,
    pub footer_bucket: Option<String>,
    pub footer_policy: Option<String>,
    pub demo_notice: Option<String>,
    pub initial_crumb_menu: Option<usize>,
    pub initial_connection_dialog: bool,
    pub initial_upload_dialog: bool,
}

#[derive(Clone, Debug)]
pub struct TransferSeed {
    pub name: String,
    pub size_bytes: u64,
    pub bytes_done: u64,
    pub phase: SeedPhase,
    pub speed_bps: Option<u64>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedPhase {
    Queued,
    Uploading,
    Verifying,
    Paused,
    Done,
    Failed,
}

#[derive(Clone, Debug)]
pub struct LogSeed {
    pub time: String,
    pub text: String,
    pub level: SeedLevel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub struct FragmentSeed {
    pub key: String,
    pub upload_id: String,
    pub initiated: String,
    pub class: String,
    pub parts: u32,
    pub bytes: u64,
}

impl ShellDeps {
    /// Build the normal-build dependency bundle. `connections` may be empty;
    /// the shell still renders the empty state and never invents a bucket.
    pub fn new(
        bridge: Box<dyn TransferBridge>,
        credentials: Arc<dyn CredentialStore>,
        settings_path: PathBuf,
        connections: ConnectionSettings,
        provider: Arc<dyn BrowserProvider>,
        locale: Locale,
    ) -> Self {
        let mut browser = BrowserState::new();
        for connection in connections.connections() {
            let id = ConnectionId::new(connection.id.as_str());
            browser.add_connection(id.clone(), connection.label.clone());
            for bucket in &connection.buckets {
                browser.add_saved_bucket(&id, bucket.name.clone(), bucket.region.clone());
            }
        }
        let theme = Some(connections.preferences().theme);
        Self {
            bridge,
            credentials,
            settings_path,
            connections_path: crate::connections::default_connections_path(),
            demo_mode: false,
            connections,
            browser,
            provider,
            locale,
            theme,
            seed: ShellSeed::default(),
        }
    }
}
