// SPDX-License-Identifier: Apache-2.0
//! Developer-only, offline demo for the Layout-C UI.
//!
//! This module is compiled only with `feature = "demo"` in a debug build. It
//! provides synthetic accounts, buckets and objects through the same provider
//! interfaces as the production adapters, plus an in-memory credential store
//! and a temporary settings file. No Keychain read, network request, real
//! credential, or real settings file is used.
//!
//! See the coordination document `demo.md` for the startup environment, the
//! shell wiring contract, and the synthetic-data rules.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use objport_core::browser::{BrowseStorage, Discovery};
use objport_core::Storage;

use crate::bridge::TransferBridge;
use crate::credentials::CredentialStore;
use crate::settings::{AppSettings, FileSettingsStore, SettingsStore};

mod bridge;
mod data;
mod fake;
pub use bridge::DemoBridge;
pub use data::{
    DemoAccount, DemoBrowseSelection, DemoBucket, DemoBucketAccess, DemoBucketOrigin, DemoCatalog,
    DemoClassOption, DemoConnectionDialog, DemoConnectionSelection, DemoConnectionStatus,
    DemoEntry, DemoFolder, DemoFooter, DemoFragment, DemoInitialState, DemoLabel, DemoLocalState,
    DemoLocale, DemoManyObjects, DemoObject, DemoProvider, DemoProviderRow, DemoScenario,
    DemoSpeed, DemoTheme, DemoTone, DemoTransfer, DemoTransferPhase, DemoUploadDialog,
    DemoUploadGroup, DemoUploadSelection, DemoView, DemoWriteModeOption, CLIENT_DELIVERIES,
    DEMO_ACCESS_KEY_1, DEMO_ACCESS_KEY_2, DEMO_ACCESS_KEY_3, DEMO_SECRET_SENTINEL, EMPTY_DEMO,
    MANUAL_DEMO, MANY_DEMO, MISC_BACKUP, PERSONAL_ACCOUNT, PHOTO_ARCHIVE, RAW_2025_SG,
    RESTRICTED_ACCOUNT, RESTRICTED_MANUAL, STUDIO_ACCOUNT,
};
pub use fake::{
    DemoConnectionsStore, DemoCredentialStore, DemoDiscovery, DemoMemorySettingsStore, DemoStorage,
    DemoStore,
};

/// Environment switches. The shell reads these through [`DemoRequest::from_env`]
/// (preferred) or with [`DemoRequest::from_args`] when a CLI is added.
pub const DEMO_ENV: &str = "OBJPORT_DEMO";
pub const SCENARIO_ENV: &str = "OBJPORT_DEMO_SCENARIO";
pub const VIEW_ENV: &str = "OBJPORT_DEMO_VIEW";
pub const MANY_ENV: &str = "OBJPORT_DEMO_MANY";
pub const PAGE_SIZE_ENV: &str = "OBJPORT_DEMO_PAGE_SIZE";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct DemoRequest {
    pub scenario: DemoScenario,
    pub locale: DemoLocale,
    pub theme: DemoTheme,
    pub view: DemoView,
    pub many_objects: bool,
    pub page_size: usize,
}

impl DemoRequest {
    pub fn from_env() -> Result<Option<Self>, DemoError> {
        if !Self::is_enabled() {
            return Ok(None);
        }
        // `from_env` is deliberately forgiving: the shell falls through to the
        // production Keychain path only when this returns `Ok(None)`. A typo in
        // a screenshot script must still start the synthetic demo. Strict
        // validation belongs in `parse`/`from_args` where the caller can show
        // the error.
        let mut request = match std::env::var(SCENARIO_ENV) {
            Ok(value) if !value.trim().is_empty() => {
                Self::parse(&value).unwrap_or_else(|_| Self::from_scenario(DemoScenario::EnLight))
            }
            _ => Self::from_scenario(DemoScenario::EnLight),
        };
        if let Ok(value) = std::env::var(VIEW_ENV) {
            if !value.trim().is_empty() {
                request.view = DemoView::parse(&value).unwrap_or(DemoView::Main);
            }
        }
        if let Ok(value) = std::env::var(MANY_ENV) {
            request.many_objects = truthy(&value);
        }
        if let Ok(value) = std::env::var(PAGE_SIZE_ENV) {
            if let Ok(page) = value.trim().parse::<usize>() {
                if let Ok(page) = checked_page_size(page) {
                    request.page_size = page;
                }
            }
        }
        Ok(Some(request))
    }

    pub fn from_args<I, S>(args: I) -> Result<Option<Self>, DemoError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut enabled = false;
        let mut scenario: Option<String> = None;
        let mut view: Option<String> = None;
        let mut many = false;
        let mut page_size: Option<usize> = None;
        for argument in args {
            let argument = argument.as_ref();
            match argument {
                "--demo" => enabled = true,
                "--demo-many" => {
                    enabled = true;
                    many = true;
                }
                _ if argument.starts_with("--demo-scenario=") => {
                    enabled = true;
                    scenario = Some(argument["--demo-scenario=".len()..].to_owned());
                }
                _ if argument.starts_with("--demo-view=") => {
                    enabled = true;
                    view = Some(argument["--demo-view=".len()..].to_owned());
                }
                _ if argument.starts_with("--demo-page-size=") => {
                    enabled = true;
                    let raw = &argument["--demo-page-size=".len()..];
                    page_size = Some(raw.parse::<usize>().map_err(|_| {
                        DemoError::PageSize(format!("invalid --demo-page-size: {raw:?}"))
                    })?);
                }
                _ if argument == "--demo-scenario" => {
                    return Err(DemoError::Scenario(
                        "--demo-scenario needs a value".to_owned(),
                    ));
                }
                _ => {}
            }
        }
        if !enabled {
            return Ok(None);
        }
        let mut request = match scenario {
            Some(value) => Self::parse(&value)?,
            None => Self::from_scenario(DemoScenario::EnLight),
        };
        if let Some(value) = view {
            request.view = DemoView::parse(&value)?;
        }
        request.many_objects = many;
        if let Some(page) = page_size {
            request.page_size = checked_page_size(page)?;
        }
        Ok(Some(request))
    }

    /// Probe the enable switch without parsing the rest of the environment.
    pub fn is_enabled() -> bool {
        std::env::var(DEMO_ENV)
            .map(|value| truthy(&value))
            .unwrap_or(false)
    }

    pub fn from_scenario(scenario: DemoScenario) -> Self {
        Self {
            scenario,
            locale: scenario.locale(),
            theme: scenario.theme(),
            view: DemoView::Main,
            many_objects: false,
            page_size: 500,
        }
    }

    /// Parse `en-light`, `zh-light`, `dark`, `empty`, `first-run` and the
    /// convenience aliases (`en`, `zh`, `zh-dark`, `zh-empty`, `onboarding`,
    /// `zero-connection`). Spaces and underscores are accepted because shell
    /// scripts often pass human labels.
    pub fn parse(value: &str) -> Result<Self, DemoError> {
        let normalized = value.trim().to_ascii_lowercase().replace([' ', '_'], "-");
        let mut request = match normalized.as_str() {
            "en-light" | "light" | "en" => Self::from_scenario(DemoScenario::EnLight),
            "zh-light" | "zh" | "chinese" | "zh-cn" => Self::from_scenario(DemoScenario::ZhLight),
            "dark" | "en-dark" => Self::from_scenario(DemoScenario::Dark),
            "zh-dark" => {
                let mut request = Self::from_scenario(DemoScenario::ZhLight);
                request.theme = DemoTheme::Dark;
                request
            }
            "empty" | "en-empty" => Self::from_scenario(DemoScenario::Empty),
            "zh-empty" => {
                let mut request = Self::from_scenario(DemoScenario::Empty);
                request.locale = DemoLocale::Zh;
                request
            }
            "first-run" | "firstrun" | "first-launch" | "onboarding" | "zero-connection"
            | "no-connection" | "no-connections" | "fresh" => {
                Self::from_scenario(DemoScenario::FirstRun)
            }
            _ => return Err(DemoError::Scenario(value.to_owned())),
        };
        request.page_size = checked_page_size(request.page_size)?;
        Ok(request)
    }
}

impl DemoView {
    pub fn parse(value: &str) -> Result<Self, DemoError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "main" | "browse" | "browser" => Ok(Self::Main),
            "breadcrumb" | "crumbs" => Ok(Self::Breadcrumb),
            "upload" | "upload-dialog" => Ok(Self::Upload),
            "connection" | "add-connection" | "connect" => Ok(Self::Connection),
            _ => Err(DemoError::View(value.to_owned())),
        }
    }
}

fn checked_page_size(page_size: usize) -> Result<usize, DemoError> {
    if (1..=10_000).contains(&page_size) {
        Ok(page_size)
    } else {
        Err(DemoError::PageSize(format!(
            "page size must be between 1 and 10000, got {page_size}"
        )))
    }
}

fn truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

#[derive(Debug, thiserror::Error)]
pub enum DemoError {
    #[error("unknown demo scenario: {0} (expected en-light, zh-light, dark, empty or first-run)")]
    Scenario(String),
    #[error("unknown demo view: {0} (expected main, breadcrumb, upload or connection)")]
    View(String),
    #[error("{0}")]
    PageSize(String),
    #[error("could not prepare the demo settings file: {0}")]
    Settings(String),
}

/// One synthetic world. All handles returned from this value read the same
/// in-memory objects, so a delete/restore job and a later listing agree.
#[derive(Clone)]
pub struct DemoWorld {
    pub request: DemoRequest,
    pub catalog: DemoCatalog,
    pub settings: AppSettings,
    /// Always under the process temporary directory. Never the real profile.
    pub settings_path: PathBuf,
    pub connections: crate::connections::ConnectionsProfile,
    store: Arc<DemoStore>,
    credentials: Arc<DemoCredentialStore>,
}

impl DemoWorld {
    pub fn from_env() -> Result<Option<Self>, DemoError> {
        match DemoRequest::from_env()? {
            Some(request) => Self::new(request).map(Some),
            None => Ok(None),
        }
    }

    pub fn new(request: DemoRequest) -> Result<Self, DemoError> {
        let catalog = data::build_catalog(&request);
        let selection = &catalog.browse;
        let settings = data::fixture_settings(&request, &selection.prefix, &selection.bucket);
        let connections = data::fixture_connections(&request);
        // The many-object fixture is a bucket inside a populated workspace; it
        // must not leak into the genuine zero-connection state.
        let many_objects = request.many_objects && !request.scenario.is_first_run();
        let store = Arc::new(DemoStore::new(
            catalog.clone(),
            request.page_size,
            request.locale,
            many_objects,
        ));
        let credentials = Arc::new(if request.scenario.is_first_run() {
            DemoCredentialStore::empty()
        } else {
            DemoCredentialStore::new()
        });
        let settings_path = demo_settings_path(&request);
        Ok(Self {
            request,
            catalog,
            settings,
            settings_path,
            connections,
            store,
            credentials,
        })
    }

    pub fn bootstrap(self) -> Result<DemoBootstrap, DemoError> {
        self.seed_settings()?;
        let credentials = self.credentials();
        let bridge = self.bridge();
        Ok(DemoBootstrap {
            world: self,
            bridge,
            credentials,
        })
    }

    pub fn bootstrap_from_env() -> Result<Option<DemoBootstrap>, DemoError> {
        match Self::from_env()? {
            Some(world) => {
                // A demo must never fall through to the production Keychain
                // path just because the temp settings file could not be
                // written. The synthetic bridge/credentials are still valid;
                // the shell will show defaults if the file is absent.
                let _ = world.seed_settings();
                let credentials = world.credentials();
                let bridge = world.bridge();
                Ok(Some(DemoBootstrap {
                    world,
                    bridge,
                    credentials,
                }))
            }
            None => Ok(None),
        }
    }

    pub fn credentials(&self) -> Arc<dyn CredentialStore> {
        self.credentials.clone()
    }

    pub fn settings_store(&self) -> Box<dyn SettingsStore> {
        Box::new(DemoMemorySettingsStore::new(self.settings.clone()))
    }

    pub fn bridge(&self) -> Box<dyn TransferBridge> {
        Box::new(DemoBridge::new(self))
    }

    pub fn discovery(&self, account: &str) -> Option<Arc<dyn Discovery>> {
        self.catalog.account(account)?;
        Some(Arc::new(DemoDiscovery::new(
            self.store.clone(),
            account.to_owned(),
            self.request.locale,
        )))
    }

    pub fn browse(&self, account: &str, bucket: &str) -> Option<Arc<dyn BrowseStorage>> {
        self.catalog.bucket(account, bucket)?;
        Some(Arc::new(
            DemoStorage::new(self.store.clone(), account, bucket)
                .expect("fixture buckets have valid synthetic targets"),
        ))
    }

    pub fn storage(&self, account: &str, bucket: &str) -> Option<Arc<dyn Storage>> {
        self.browse(account, bucket)
            .map(|storage| storage as Arc<dyn Storage>)
    }

    /// The personal fixture account, when this scenario has one. The
    /// zero-connection scenario deliberately returns `None`.
    pub fn default_discovery(&self) -> Option<Arc<dyn Discovery>> {
        self.discovery(PERSONAL_ACCOUNT)
    }

    pub fn default_browse(&self, bucket: &str) -> Option<Arc<dyn BrowseStorage>> {
        self.browse(PERSONAL_ACCOUNT, bucket)
    }

    pub fn connections_settings(&self) -> crate::connections::ConnectionSettings {
        crate::connections::ConnectionSettings::new(
            Box::new(DemoConnectionsStore::new(self.connections.clone())),
            self.credentials(),
        )
    }

    /// Write the synthetic legacy settings file to the temporary path. The
    /// caller may then pass `settings_path` to `launch_with`.
    pub fn seed_settings(&self) -> Result<PathBuf, DemoError> {
        if !self.settings_path.starts_with(std::env::temp_dir()) {
            return Err(DemoError::Settings(
                "refusing to seed settings outside the temporary directory".to_owned(),
            ));
        }
        FileSettingsStore::new(self.settings_path.clone())
            .save(&self.settings)
            .map_err(|error| DemoError::Settings(error.to_string()))?;
        Ok(self.settings_path.clone())
    }

    /// Build a browser state that matches the design's default opening tree:
    /// personal connection expanded, photo-archive/RAW/2024 open, Tokyo and the
    /// Singapore client-deliveries folder as tabs, with the restored
    /// DSC01023.ARW row selected so the inspector shows its expiry.
    pub fn seed_browser_state(&self) -> crate::browser_state::BrowserState {
        use crate::browser_state::{
            BrowserState, BucketId, ConnectionId, FolderId, RowId, SelectMode,
        };
        use objport_core::browser::{Bucket, BucketPage};
        use objport_core::ObjectKey;

        let mut state = BrowserState::new();
        let mut bucket_ids: Vec<(String, BucketId)> = Vec::new();
        for account in &self.catalog.accounts {
            let connection = ConnectionId::new(account.id.clone());
            state.add_connection(
                connection.clone(),
                account.name.text(self.request.locale).to_owned(),
            );
            if matches!(account.status, DemoConnectionStatus::Denied) {
                let detail = account
                    .status_detail
                    .as_ref()
                    .map(|label| label.text(self.request.locale).to_owned())
                    .unwrap_or_else(|| "Demo permission denied".to_owned());
                state.discovery_denied(&connection, detail);
            }
            for bucket in &account.buckets {
                let bucket_id = if matches!(bucket.origin, DemoBucketOrigin::Manual) {
                    state
                        .add_manual_bucket(&connection, &bucket.name, &bucket.region)
                        .ok()
                } else {
                    state.add_saved_bucket(&connection, &bucket.name, &bucket.region)
                };
                if let Some(id) = bucket_id {
                    bucket_ids.push((account.id.clone(), id));
                }
            }
            if !matches!(account.status, DemoConnectionStatus::Connected) {
                // Keep the design's "Not connected" / "denied" states instead of
                // pretending a discovery page arrived for them.
                continue;
            }
            // Mark the connected account as already discovered. The shell then
            // treats this seed as authoritative instead of issuing a duplicate
            // discovery request. Manual buckets stay manual and are deliberately
            // absent from the discovered page.
            let page = BucketPage {
                buckets: account
                    .buckets
                    .iter()
                    .filter(|bucket| !matches!(bucket.origin, DemoBucketOrigin::Manual))
                    .map(|bucket| Bucket {
                        name: bucket.name.clone(),
                        region: bucket.region.clone(),
                    })
                    .collect(),
                next: None,
            };
            if let Some(job) = state.request_discovery(&connection) {
                let _ = state.apply_bucket_page(&job, Ok(page));
            }
        }

        let personal = ConnectionId::new(PERSONAL_ACCOUNT.to_owned());
        state.set_connection_expanded(&personal, true);

        let selected = &self.catalog.browse;
        let open_account = selected.account_id.clone();
        let open_bucket = selected.bucket.clone();
        let open_prefix = selected.prefix.clone();

        // Load the bucket roots that the design tree shows. `set_bucket_expanded`
        // returns the first listing job; apply the fixture page immediately.
        for bucket_name in [
            PHOTO_ARCHIVE,
            RAW_2025_SG,
            MISC_BACKUP,
            MANUAL_DEMO,
            EMPTY_DEMO,
            MANY_DEMO,
        ] {
            if let Some((account, bucket_id)) = bucket_ids
                .iter()
                .find(|(_, bucket)| bucket.name() == bucket_name)
            {
                if let Some(job) = state.set_bucket_expanded(bucket_id, true) {
                    self.apply_job(&mut state, account, bucket_id, job);
                }
            }
        }

        if !matches!(self.request.scenario, DemoScenario::Empty) {
            for prefix in ["RAW/", "RAW/2024/", "Exports/"] {
                if let Some((account, bucket_id)) = bucket_ids
                    .iter()
                    .find(|(_, bucket)| bucket.name() == PHOTO_ARCHIVE)
                {
                    self.apply_folder(&mut state, account, bucket_id, prefix);
                }
            }
            for prefix in ["client-deliveries/", "deliveries/"] {
                if let Some((account, bucket_id)) = bucket_ids
                    .iter()
                    .find(|(_, bucket)| bucket.name() == RAW_2025_SG)
                {
                    self.apply_folder(&mut state, account, bucket_id, prefix);
                }
            }
        }
        if self.request.many_objects {
            if let Some((account, bucket_id)) = bucket_ids
                .iter()
                .find(|(_, bucket)| bucket.name() == MANY_DEMO)
            {
                self.apply_folder(&mut state, account, bucket_id, "many/");
            }
        }

        // Open the design's two tabs and select the fixture object.
        let mut tokyo_tab = None;
        let mut delivery_tab = None;
        if !matches!(self.request.scenario, DemoScenario::Empty) {
            if let Some((account, bucket_id)) = bucket_ids
                .iter()
                .find(|(account, bucket)| bucket.name() == open_bucket && account == &open_account)
            {
                let folder = FolderId::new(bucket_id.clone(), open_prefix.clone());
                let open = state.open_folder(folder);
                if let Some(job) = open.list {
                    self.apply_job(&mut state, account, bucket_id, job);
                }
                tokyo_tab = Some(open.tab);
            }
            if let Some((account, bucket_id)) = bucket_ids
                .iter()
                .find(|(_, bucket)| bucket.name() == RAW_2025_SG)
            {
                let sg_prefix = self
                    .catalog
                    .bucket(account, RAW_2025_SG)
                    .and_then(|bucket| {
                        bucket.entries.iter().find_map(|entry| match entry {
                            DemoEntry::Folder(folder) => Some(folder.prefix.clone()),
                            DemoEntry::Object(_) => None,
                        })
                    })
                    .unwrap_or_else(|| "client-deliveries/".to_owned());
                let folder = FolderId::new(bucket_id.clone(), sg_prefix);
                let open = state.open_folder(folder);
                if let Some(job) = open.list {
                    self.apply_job(&mut state, account, bucket_id, job);
                }
                delivery_tab = Some(open.tab);
            }
        } else if let Some((account, bucket_id)) = bucket_ids
            .iter()
            .find(|(_, bucket)| bucket.name() == EMPTY_DEMO)
        {
            let open = state.open_folder(FolderId::root(bucket_id.clone()));
            if let Some(job) = open.list {
                self.apply_job(&mut state, account, bucket_id, job);
            }
        }

        if let (Some(tokyo), Some(_delivery)) = (tokyo_tab, delivery_tab) {
            state.focus_tab(tokyo);
        }
        if let Some(key) = selected.selected_key.as_deref() {
            if let Ok(key) = ObjectKey::new(key) {
                state.select_row(&RowId::object(&key), SelectMode::Replace);
            }
        }
        state
    }

    fn apply_folder(
        &self,
        state: &mut crate::browser_state::BrowserState,
        account: &str,
        bucket: &crate::browser_state::BucketId,
        prefix: &str,
    ) {
        let folder = crate::browser_state::FolderId::new(bucket.clone(), prefix);
        if state.folder_loaded(&folder) {
            let _ = state.set_folder_expanded(&folder, true);
            return;
        }
        if let Some(job) = state.set_folder_expanded(&folder, true) {
            self.apply_job(state, account, bucket, job);
        }
    }

    fn apply_job(
        &self,
        state: &mut crate::browser_state::BrowserState,
        account: &str,
        bucket: &crate::browser_state::BucketId,
        job: crate::browser_state::ListJob,
    ) {
        let page = self.store.list_dir(
            account,
            bucket.name(),
            job.prefix(),
            Some("/"),
            job.cursor.as_deref(),
        );
        state.apply_list_page(&job, page);
    }
}

fn demo_settings_path(request: &DemoRequest) -> PathBuf {
    std::env::temp_dir()
        .join("objport-demo")
        .join(format!(
            "{}-{}",
            request.scenario.as_str(),
            request.locale.code()
        ))
        .join("settings.json")
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

/// Convenience bundle for the shell. The bridge and credential store are
/// already detached from production backends; no field reads the Keychain.
pub struct DemoBootstrap {
    pub world: DemoWorld,
    pub bridge: Box<dyn TransferBridge>,
    pub credentials: Arc<dyn CredentialStore>,
}

impl DemoBootstrap {
    pub fn new(request: DemoRequest) -> Result<Self, DemoError> {
        DemoWorld::new(request)?.bootstrap()
    }

    pub fn from_env() -> Result<Option<Self>, DemoError> {
        DemoWorld::bootstrap_from_env()
    }

    pub fn settings_path(&self) -> &Path {
        &self.world.settings_path
    }

    pub fn locale(&self) -> DemoLocale {
        self.world.request.locale
    }

    pub fn theme(&self) -> DemoTheme {
        self.world.request.theme
    }

    pub fn view(&self) -> DemoView {
        self.world.request.view
    }

    pub fn catalog(&self) -> &DemoCatalog {
        &self.world.catalog
    }
}
