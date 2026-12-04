// SPDX-License-Identifier: Apache-2.0
//! Synthetic fixture data for the developer-only demo.
//!
//! Every account, bucket, object, key id and checksum in this module is
//! fabricated. Nothing here is read from the real profile, the environment's
//! credentials, or a cloud API. Chinese and English fixture strings live here
//! because `demo` is allowed to contain localised sample data; production UI
//! files must use `crate::i18n` instead.

use objport_core::browser::RestoreState;
use objport_core::StorageClass;

use crate::connections::{
    BucketEntry, Connection, ConnectionId, ConnectionsProfile, EndpointMode, LanguagePreference,
    Preferences, ThemePreference, WriteMode, PROFILE_VERSION,
};
use crate::settings::AppSettings;

use super::DemoRequest;

pub const PERSONAL_ACCOUNT: &str = "demo-personal";
pub const STUDIO_ACCOUNT: &str = "demo-studio";
pub const RESTRICTED_ACCOUNT: &str = "demo-restricted";

pub const PHOTO_ARCHIVE: &str = "photo-archive";
pub const RAW_2025_SG: &str = "raw-2025-sg";
pub const MISC_BACKUP: &str = "misc-backup";
pub const MANUAL_DEMO: &str = "manual-demo";
pub const EMPTY_DEMO: &str = "empty-demo";
pub const MANY_DEMO: &str = "many-demo";
pub const CLIENT_DELIVERIES: &str = "client-deliveries";
pub const RESTRICTED_MANUAL: &str = "restricted-manual";

pub const DEMO_ACCESS_KEY_1: &str = "LTAI-DEMO-000000000001";
pub const DEMO_ACCESS_KEY_2: &str = "LTAI-DEMO-000000000002";
pub const DEMO_ACCESS_KEY_3: &str = "LTAI-DEMO-000000000003";
pub const DEMO_SECRET_SENTINEL: &str = "demo-secret-not-a-credential";

/// The two locales the demo can render. This maps one-to-one to
/// [`crate::i18n::Locale`], but stays a separate type so the demo can be
/// exercised without adding UI-only methods to the shared i18n enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DemoLocale {
    #[default]
    En,
    Zh,
}

impl DemoLocale {
    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Zh => "zh-CN",
        }
    }

    pub const fn ui(self) -> crate::i18n::Locale {
        match self {
            Self::En => crate::i18n::Locale::En,
            Self::Zh => crate::i18n::Locale::Zh,
        }
    }

    pub const fn from_ui(locale: crate::i18n::Locale) -> Self {
        match locale {
            crate::i18n::Locale::En => Self::En,
            crate::i18n::Locale::Zh => Self::Zh,
        }
    }
}

/// The demo takes the theme as data; the shell maps it to its own theme mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DemoTheme {
    #[default]
    Light,
    Dark,
}

impl DemoTheme {
    pub const fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DemoScenario {
    #[default]
    EnLight,
    ZhLight,
    Dark,
    /// Connected fixtures with an empty bucket selected. This is an empty
    /// folder inside a workspace, not a first launch.
    Empty,
    /// No saved connection at all: the shell's production zero-connection
    /// state, with no synthetic account or bucket pretending to exist.
    FirstRun,
}

impl DemoScenario {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EnLight => "en-light",
            Self::ZhLight => "zh-light",
            Self::Dark => "dark",
            Self::Empty => "empty",
            Self::FirstRun => "first-run",
        }
    }

    pub const fn locale(self) -> DemoLocale {
        match self {
            Self::ZhLight => DemoLocale::Zh,
            Self::EnLight | Self::Dark | Self::Empty | Self::FirstRun => DemoLocale::En,
        }
    }

    pub const fn theme(self) -> DemoTheme {
        match self {
            Self::Dark => DemoTheme::Dark,
            Self::EnLight | Self::ZhLight | Self::Empty | Self::FirstRun => DemoTheme::Light,
        }
    }

    pub const fn is_empty(self) -> bool {
        matches!(self, Self::Empty)
    }

    pub const fn is_first_run(self) -> bool {
        matches!(self, Self::FirstRun)
    }
}

/// Initial view requested by the scenario switch. The shell decides how much
/// chrome to render around the fixture; this value only selects the entry
/// point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DemoView {
    #[default]
    Main,
    Breadcrumb,
    Upload,
    Connection,
}

impl DemoView {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Breadcrumb => "breadcrumb",
            Self::Upload => "upload",
            Self::Connection => "connection",
        }
    }
}

/// A fully resolved fixture label. The demo never uses user-supplied labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoLabel {
    pub en: String,
    pub zh: String,
}

impl DemoLabel {
    pub fn new(en: impl Into<String>, zh: impl Into<String>) -> Self {
        Self {
            en: en.into(),
            zh: zh.into(),
        }
    }

    pub fn text(&self, locale: DemoLocale) -> &str {
        match locale {
            DemoLocale::En => &self.en,
            DemoLocale::Zh => &self.zh,
        }
    }

    pub fn to_string_for(&self, locale: DemoLocale) -> String {
        self.text(locale).to_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoProvider {
    AliyunOss,
    TencentCos,
    AwsS3,
    S3Compatible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoConnectionStatus {
    Connected,
    Disconnected,
    Denied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoBucketOrigin {
    Saved,
    Manual,
    Discovered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoBucketAccess {
    Allowed,
    Denied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum DemoTone {
    Muted,
    Info,
    Success,
    Warning,
    Danger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoLocalState {
    NotLocal,
    Uploaded,
    Verified,
    Archived,
    Conflict,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoTransferPhase {
    Queued,
    Uploading,
    Verifying,
    Paused,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoSpeed {
    pub bytes_per_second: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoObject {
    pub key: String,
    pub display: DemoLabel,
    pub size_bytes: u64,
    pub class: StorageClass,
    pub restore: Option<RestoreState>,
    pub last_modified: String,
    pub etag: String,
    pub crc64_xz: String,
    pub sha256: Option<String>,
    pub local: DemoLocalState,
    pub note: Option<DemoLabel>,
    pub tone: DemoTone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoFolder {
    pub display: DemoLabel,
    pub prefix: String,
    pub children: Vec<DemoEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DemoEntry {
    Folder(DemoFolder),
    Object(DemoObject),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoFragment {
    pub key: String,
    pub upload_id: String,
    pub initiated: String,
    pub class: StorageClass,
    pub parts: u32,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoBucket {
    pub name: String,
    pub region: String,
    pub region_label: DemoLabel,
    pub origin: DemoBucketOrigin,
    pub access: DemoBucketAccess,
    pub entries: Vec<DemoEntry>,
    pub fragments: Vec<DemoFragment>,
    pub empty: bool,
}

impl DemoBucket {
    /// Flatten this bucket's synthetic tree into object records. Folders exist
    /// only as full prefixes on each record; the listing adapter derives
    /// `CommonPrefixes` from them.
    pub fn objects(&self) -> Vec<DemoObject> {
        fn walk(entries: &[DemoEntry], output: &mut Vec<DemoObject>) {
            for entry in entries {
                match entry {
                    DemoEntry::Folder(folder) => walk(&folder.children, output),
                    DemoEntry::Object(object) => output.push(object.clone()),
                }
            }
        }

        let mut output = Vec::new();
        walk(&self.entries, &mut output);
        output
    }

    pub fn folders(&self) -> Vec<String> {
        fn walk(entries: &[DemoEntry], output: &mut Vec<String>) {
            for entry in entries {
                match entry {
                    DemoEntry::Folder(folder) => {
                        output.push(folder.prefix.clone());
                        walk(&folder.children, output);
                    }
                    DemoEntry::Object(_) => {}
                }
            }
        }

        let mut output = Vec::new();
        walk(&self.entries, &mut output);
        output
    }

    pub fn folder(&self, prefix: &str) -> Option<&DemoFolder> {
        fn walk<'a>(entries: &'a [DemoEntry], prefix: &str) -> Option<&'a DemoFolder> {
            for entry in entries {
                if let DemoEntry::Folder(folder) = entry {
                    if folder.prefix == prefix {
                        return Some(folder);
                    }
                    if let Some(found) = walk(&folder.children, prefix) {
                        return Some(found);
                    }
                }
            }
            None
        }

        walk(&self.entries, prefix)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoAccount {
    pub id: String,
    pub name: DemoLabel,
    pub provider: DemoProvider,
    pub status: DemoConnectionStatus,
    pub access_key_hint: String,
    pub buckets: Vec<DemoBucket>,
    pub status_detail: Option<DemoLabel>,
}

impl DemoAccount {
    pub fn bucket(&self, name: &str) -> Option<&DemoBucket> {
        self.buckets.iter().find(|bucket| bucket.name == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoTransfer {
    pub name: String,
    pub size_bytes: u64,
    pub bytes_done: u64,
    pub phase: DemoTransferPhase,
    pub speed: Option<DemoSpeed>,
    pub attempts: u32,
    pub message: DemoLabel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoLog {
    pub time: String,
    pub text: DemoLabel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoFooter {
    pub account: DemoLabel,
    pub bucket: DemoLabel,
    pub active_uploads: u32,
    pub throughput: Option<u64>,
    pub default_policy: DemoLabel,
    pub locale: DemoLabel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoUploadGroup {
    pub name: DemoLabel,
    pub files: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DemoClassOption {
    pub name: DemoLabel,
    pub description: DemoLabel,
    pub price_cny_per_gb_month: f64,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoWriteModeOption {
    pub name: DemoLabel,
    pub description: DemoLabel,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DemoUploadDialog {
    pub title: DemoLabel,
    pub target: DemoLabel,
    pub pending: DemoLabel,
    pub groups: Vec<DemoUploadGroup>,
    pub classes: Vec<DemoClassOption>,
    pub write_modes: Vec<DemoWriteModeOption>,
    pub show_write_modes: bool,
    pub conflict_policy: DemoLabel,
    pub warning: DemoLabel,
    pub note: DemoLabel,
    pub estimate: DemoLabel,
    pub primary: DemoLabel,
    pub total_files: usize,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoProviderRow {
    pub provider: DemoProvider,
    pub name: DemoLabel,
    pub badge: String,
    pub supported: bool,
    pub detail: DemoLabel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoConnectionDialog {
    pub title: DemoLabel,
    pub providers: Vec<DemoProviderRow>,
    pub name: DemoLabel,
    pub access_key_hint: String,
    pub region_options: Vec<DemoLabel>,
    pub selected_region: DemoLabel,
    pub endpoint_auto: DemoLabel,
    pub endpoint_custom: DemoLabel,
    pub acceleration: DemoLabel,
    pub acceleration_note: DemoLabel,
    pub test_result: DemoLabel,
    pub save: DemoLabel,
    pub cancel: DemoLabel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoManyObjects {
    pub bucket: String,
    pub prefix: String,
    pub count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoBrowseSelection {
    pub account_id: String,
    pub bucket: String,
    pub prefix: String,
    pub selected_key: Option<String>,
    pub crumb_menu: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoUploadSelection {
    pub browse: DemoBrowseSelection,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoConnectionSelection {
    pub provider: DemoProvider,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DemoInitialState {
    Browse(DemoBrowseSelection),
    Upload(DemoUploadSelection),
    Connection(DemoConnectionSelection),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DemoCatalog {
    pub accounts: Vec<DemoAccount>,
    pub transfers: Vec<DemoTransfer>,
    pub fragments: Vec<DemoFragment>,
    pub logs: Vec<DemoLog>,
    pub footer: DemoFooter,
    pub upload: DemoUploadDialog,
    pub connection: DemoConnectionDialog,
    /// The location the shell should show behind any dialog.
    pub browse: DemoBrowseSelection,
    pub initial: DemoInitialState,
    pub many_objects: Option<DemoManyObjects>,
}

impl DemoCatalog {
    pub fn buckets(&self) -> impl Iterator<Item = &DemoBucket> {
        self.accounts
            .iter()
            .flat_map(|account| account.buckets.iter())
    }

    pub fn account(&self, id: &str) -> Option<&DemoAccount> {
        self.accounts.iter().find(|account| account.id == id)
    }

    pub fn bucket(&self, account_id: &str, bucket: &str) -> Option<&DemoBucket> {
        self.account(account_id)?.bucket(bucket)
    }

    pub fn initial_browse(&self) -> &DemoBrowseSelection {
        &self.browse
    }
}

impl DemoInitialState {
    fn browse(selection: DemoBrowseSelection) -> Self {
        Self::Browse(selection)
    }

    /// The browse location to show behind the initial dialog (or the main
    /// screen). A connection dialog still needs a background location.
    pub fn browse_location<'a>(
        &'a self,
        catalog_browse: &'a DemoBrowseSelection,
    ) -> &'a DemoBrowseSelection {
        match self {
            Self::Browse(selection) | Self::Upload(DemoUploadSelection { browse: selection }) => {
                selection
            }
            Self::Connection(_) => catalog_browse,
        }
    }
}

/// Build the settings handed to the legacy `launch_with` seam. The new
/// multi-connection profile is built separately so the shell can use either
/// while the migration is in progress. The first-run scenario returns the
/// production defaults so no legacy target or credential hint leaks into the
/// zero-connection state.
pub(crate) fn fixture_settings(request: &DemoRequest, prefix: &str, bucket: &str) -> AppSettings {
    if request.scenario.is_first_run() {
        return AppSettings::default();
    }
    let exclusive_prefix = if prefix.is_empty() {
        String::new()
    } else {
        "RAW/".to_owned()
    };
    AppSettings {
        bucket: bucket.to_owned(),
        region: "cn-hangzhou".to_owned(),
        prefix: prefix.to_owned(),
        access_key_id: DEMO_ACCESS_KEY_1.to_owned(),
        extensions: crate::settings::DEFAULT_EXTENSIONS
            .iter()
            .map(|extension| (*extension).to_owned())
            .collect(),
        concurrency: 4,
        part_size_bytes: crate::settings::DEFAULT_PART_SIZE_BYTES,
        transfer_acceleration: false,
        auto_archive_after_verify: false,
        exclusive_prefix,
        exclusive_prefix_enforced: !prefix.is_empty(),
        credential_configured: true,
    }
}

pub(crate) fn fixture_connections(request: &DemoRequest) -> ConnectionsProfile {
    if request.scenario.is_first_run() {
        return ConnectionsProfile::default();
    }
    let locale = request.locale;
    let personal = DemoLabel::new("Personal account", "个人账号").to_string_for(locale);
    let studio = DemoLabel::new("Studio account", "工作室账号").to_string_for(locale);
    let restricted = DemoLabel::new("Restricted account", "受限账号").to_string_for(locale);

    let connections = vec![
        Connection {
            id: ConnectionId::from_stored(PERSONAL_ACCOUNT).expect("static demo id"),
            label: personal,
            provider: crate::connections::Provider::AlibabaOss,
            access_key_id: DEMO_ACCESS_KEY_1.to_owned(),
            default_region: "cn-hangzhou".to_owned(),
            endpoint: EndpointMode::Auto,
            transfer_acceleration: false,
            buckets: vec![
                BucketEntry::new(PHOTO_ARCHIVE, "cn-hangzhou"),
                BucketEntry::new(RAW_2025_SG, "ap-southeast-1"),
                BucketEntry::new(MISC_BACKUP, "cn-beijing"),
                BucketEntry::new(MANUAL_DEMO, "cn-shanghai"),
                BucketEntry::new(EMPTY_DEMO, "cn-hangzhou"),
                BucketEntry::new(MANY_DEMO, "cn-hangzhou"),
            ],
        },
        Connection {
            id: ConnectionId::from_stored(STUDIO_ACCOUNT).expect("static demo id"),
            label: studio,
            provider: crate::connections::Provider::AlibabaOss,
            access_key_id: DEMO_ACCESS_KEY_2.to_owned(),
            default_region: "ap-southeast-1".to_owned(),
            endpoint: EndpointMode::Auto,
            transfer_acceleration: false,
            buckets: vec![BucketEntry::new(CLIENT_DELIVERIES, "ap-southeast-1")],
        },
        Connection {
            id: ConnectionId::from_stored(RESTRICTED_ACCOUNT).expect("static demo id"),
            label: restricted,
            provider: crate::connections::Provider::AlibabaOss,
            access_key_id: DEMO_ACCESS_KEY_3.to_owned(),
            default_region: "cn-hangzhou".to_owned(),
            endpoint: EndpointMode::Auto,
            transfer_acceleration: false,
            buckets: vec![BucketEntry::new(RESTRICTED_MANUAL, "cn-hangzhou")],
        },
    ];

    ConnectionsProfile {
        profile_version: PROFILE_VERSION,
        connections,
        preferences: Preferences {
            concurrency: 4,
            part_size_bytes: crate::settings::DEFAULT_PART_SIZE_BYTES,
            write_mode: WriteMode::StandardVerifiedThenConvert,
            language: match locale {
                DemoLocale::En => LanguagePreference::En,
                DemoLocale::Zh => LanguagePreference::Zh,
            },
            theme: ThemePreference::Light,
        },
        favorites: Vec::new(),
    }
}

/// A demo restore expiry that is always ahead of the local clock.
///
/// `build_catalog` runs once per scene, so every request in that scene sees the
/// same instant. Computing it from the current time keeps the ready fixture
/// actionable indefinitely; a hard-coded date would eventually parse as past
/// and the inspector would offer Restore instead of Download.
fn demo_restore_expiry(days: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    format_utc_iso(now + days * 86_400)
}

/// Format Unix seconds as the ISO-8601 UTC form the provider fixtures use
/// (`2030-01-01T12:00:00Z`). Kept local so the demo has no UI dependency.
fn format_utc_iso(seconds: i64) -> String {
    let day = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, date) = civil_from_days(day);
    format!(
        "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        (time % 3_600) / 60,
        time % 60
    )
}

/// Proleptic Gregorian calendar date for a count of days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Build the full synthetic world for one request. The folder and object names
/// are resolved to ASCII keys for `En` and Chinese keys for `Zh`, so a locale
/// switch changes the browser tree itself rather than only the chrome.
pub(crate) fn build_catalog(request: &DemoRequest) -> DemoCatalog {
    let locale = request.locale;
    let name = |en: &str, zh: &str| DemoLabel::new(en, zh);
    let t = |label: &DemoLabel| label.to_string_for(locale);

    if request.scenario.is_first_run() {
        return first_run_catalog(request, &name);
    }

    let raw = "RAW".to_owned();
    let y2023 = "2023".to_owned();
    let y2024 = "2024".to_owned();
    let iceland = name("Iceland", "冰岛").to_string_for(locale);
    let tokyo = name("Tokyo", "东京").to_string_for(locale);
    let kyoto = name("Kyoto", "京都").to_string_for(locale);
    let osaka = name("Osaka", "大阪").to_string_for(locale);
    let raw_files = name("Raw files", "原片").to_string_for(locale);
    let retouched = name("Retouched", "精修").to_string_for(locale);
    let exports = name("Exports", "导出").to_string_for(locale);
    let client_deliveries = name("Client deliverables", "客户交付").to_string_for(locale);
    let incoming = name("Incoming", "收件箱").to_string_for(locale);
    let restricted_folder = name("Recovered files", "找回的文件").to_string_for(locale);
    let trip_notes = name("Trip notes.txt", "行程备注.txt");

    let tokyo_prefix = format!("{raw}/{y2024}/{tokyo}/");
    let raw_files_prefix = format!("{tokyo_prefix}{raw_files}/");
    let retouched_prefix = format!("{tokyo_prefix}{retouched}/");
    let kyoto_prefix = format!("{raw}/{y2024}/{kyoto}/");
    let osaka_prefix = format!("{raw}/{y2024}/{osaka}/");
    let iceland_prefix = format!("{raw}/{y2023}/{iceland}/");
    let exports_prefix = format!("{exports}/");
    let sg_prefix = format!("{client_deliveries}/");
    let manual_prefix = format!("{incoming}/");
    let restricted_prefix = format!("{restricted_folder}/");

    let raw_note = name("Verified · waiting to archive", "已校验 · 待转深度冷归档");
    let deep_note = name("Thawing · about 41 hours", "解冻中 · 约 41 小时");
    let ready_note = name("Restored · 6 days left", "已解冻 · 剩余 6 天");
    let local_not = name("Not in the local upload record", "不在本机上传记录中");
    let no_thaw = name("No restore needed", "无需解冻");

    let tokyo_objects = vec![
        DemoObject {
            key: format!("{tokyo_prefix}DSC01021.ARW"),
            display: name("DSC01021.ARW", "DSC01021.ARW"),
            size_bytes: 50_960_384,
            class: StorageClass::DeepColdArchive,
            restore: Some(RestoreState::Unrestored),
            last_modified: "2026-11-03 21:14".to_owned(),
            etag: "demo-etag-01021".to_owned(),
            crc64_xz: "demo-crc64-01021".to_owned(),
            sha256: Some("demo-sha256-01021".to_owned()),
            local: DemoLocalState::Archived,
            note: Some(no_thaw.clone()),
            tone: DemoTone::Muted,
        },
        DemoObject {
            key: format!("{tokyo_prefix}DSC01022.ARW"),
            display: name("DSC01022.ARW", "DSC01022.ARW"),
            size_bytes: 50_226_688,
            class: StorageClass::DeepColdArchive,
            restore: Some(RestoreState::Pending),
            last_modified: "2026-11-03 21:15".to_owned(),
            etag: "demo-etag-01022".to_owned(),
            crc64_xz: "demo-crc64-01022".to_owned(),
            sha256: Some("demo-sha256-01022".to_owned()),
            local: DemoLocalState::Archived,
            note: Some(deep_note),
            tone: DemoTone::Warning,
        },
        DemoObject {
            key: format!("{tokyo_prefix}DSC01023.ARW"),
            display: name("DSC01023.ARW", "DSC01023.ARW"),
            size_bytes: 51_589_529,
            class: StorageClass::DeepColdArchive,
            restore: Some(RestoreState::Ready {
                expiry: demo_restore_expiry(6),
            }),
            last_modified: "2026-11-03 21:15".to_owned(),
            etag: "demo-etag-01023".to_owned(),
            crc64_xz: "demo-crc64-01023".to_owned(),
            sha256: Some("demo-sha256-01023".to_owned()),
            local: DemoLocalState::Archived,
            note: Some(ready_note),
            tone: DemoTone::Success,
        },
        DemoObject {
            key: format!("{tokyo_prefix}DSC01024.ARW"),
            display: name("DSC01024.ARW", "DSC01024.ARW"),
            size_bytes: 50_436_096,
            class: StorageClass::Standard,
            restore: None,
            last_modified: "2026-12-02 23:40".to_owned(),
            etag: "demo-etag-01024".to_owned(),
            crc64_xz: "demo-crc64-01024".to_owned(),
            sha256: Some("demo-sha256-01024".to_owned()),
            local: DemoLocalState::Verified,
            note: Some(raw_note),
            tone: DemoTone::Muted,
        },
        DemoObject {
            key: format!("{tokyo_prefix}IMG_0042.CR3"),
            display: name("IMG_0042.CR3", "IMG_0042.CR3"),
            size_bytes: 32_925_286,
            class: StorageClass::Standard,
            restore: None,
            last_modified: "2026-12-02 23:41".to_owned(),
            etag: "demo-etag-0042".to_owned(),
            crc64_xz: "demo-crc64-0042".to_owned(),
            sha256: None,
            local: DemoLocalState::NotLocal,
            note: Some(local_not.clone()),
            tone: DemoTone::Muted,
        },
        DemoObject {
            key: format!("{tokyo_prefix}{}", t(&trip_notes)),
            display: trip_notes,
            size_bytes: 2_048,
            class: StorageClass::Standard,
            restore: None,
            last_modified: "2026-11-01 18:03".to_owned(),
            etag: "demo-etag-tripnotes".to_owned(),
            crc64_xz: "demo-crc64-tripnotes".to_owned(),
            sha256: None,
            local: DemoLocalState::NotLocal,
            note: Some(local_not),
            tone: DemoTone::Muted,
        },
    ];

    let raw_files_children = vec![DemoObject {
        key: format!("{raw_files_prefix}DSC01001.ARW"),
        display: name("DSC01001.ARW", "DSC01001.ARW"),
        size_bytes: 49_283_072,
        class: StorageClass::DeepColdArchive,
        restore: Some(RestoreState::Unrestored),
        last_modified: "2026-10-28 09:12".to_owned(),
        etag: "demo-etag-01001".to_owned(),
        crc64_xz: "demo-crc64-01001".to_owned(),
        sha256: Some("demo-sha256-01001".to_owned()),
        local: DemoLocalState::Archived,
        note: Some(name("Archived · no restore copy", "已归档 · 无解冻副本")),
        tone: DemoTone::Muted,
    }];

    let retouched_children = vec![DemoObject {
        key: format!("{retouched_prefix}DSC01022-edit.tif"),
        display: name("DSC01022-edit.tif", "DSC01022-edit.tif"),
        size_bytes: 120_586_240,
        class: StorageClass::Standard,
        restore: None,
        last_modified: "2026-11-08 14:20".to_owned(),
        etag: "demo-etag-edit".to_owned(),
        crc64_xz: "demo-crc64-edit".to_owned(),
        sha256: Some("demo-sha256-edit".to_owned()),
        local: DemoLocalState::Uploaded,
        note: Some(name(
            "Working copy · keep in Standard",
            "工作副本 · 保留标准存储",
        )),
        tone: DemoTone::Muted,
    }];

    let photo_archive_bucket = DemoBucket {
        name: PHOTO_ARCHIVE.to_owned(),
        region: "cn-hangzhou".to_owned(),
        region_label: name("East China 1 (Hangzhou)", "华东1（杭州）"),
        origin: DemoBucketOrigin::Saved,
        access: DemoBucketAccess::Allowed,
        entries: vec![
            DemoEntry::Folder(DemoFolder {
                display: name("RAW", "RAW"),
                prefix: format!("{raw}/"),
                children: vec![
                    DemoEntry::Folder(DemoFolder {
                        display: name("2023", "2023"),
                        prefix: format!("{raw}/{y2023}/"),
                        children: vec![DemoEntry::Folder(DemoFolder {
                            display: name("Iceland", "冰岛"),
                            prefix: iceland_prefix,
                            children: Vec::new(),
                        })],
                    }),
                    DemoEntry::Folder(DemoFolder {
                        display: name("2024", "2024"),
                        prefix: format!("{raw}/{y2024}/"),
                        children: vec![
                            DemoEntry::Folder(DemoFolder {
                                display: name("Tokyo", "东京"),
                                prefix: tokyo_prefix.clone(),
                                children: {
                                    let mut children = vec![
                                        DemoEntry::Folder(DemoFolder {
                                            display: name("Raw files", "原片"),
                                            prefix: raw_files_prefix,
                                            children: raw_files_children
                                                .into_iter()
                                                .map(DemoEntry::Object)
                                                .collect(),
                                        }),
                                        DemoEntry::Folder(DemoFolder {
                                            display: name("Retouched", "精修"),
                                            prefix: retouched_prefix,
                                            children: retouched_children
                                                .into_iter()
                                                .map(DemoEntry::Object)
                                                .collect(),
                                        }),
                                    ];
                                    children
                                        .extend(tokyo_objects.into_iter().map(DemoEntry::Object));
                                    children
                                },
                            }),
                            DemoEntry::Folder(DemoFolder {
                                display: name("Kyoto", "京都"),
                                prefix: kyoto_prefix,
                                children: Vec::new(),
                            }),
                            DemoEntry::Folder(DemoFolder {
                                display: name("Osaka", "大阪"),
                                prefix: osaka_prefix,
                                children: Vec::new(),
                            }),
                        ],
                    }),
                ],
            }),
            DemoEntry::Folder(DemoFolder {
                display: name("Exports", "导出"),
                prefix: exports_prefix,
                children: Vec::new(),
            }),
        ],
        fragments: vec![
            DemoFragment {
                key: format!("{tokyo_prefix}DSC01188.ARW"),
                upload_id: "demo-upload-188".to_owned(),
                initiated: "2026-12-02 22:19".to_owned(),
                class: StorageClass::DeepColdArchive,
                parts: 3,
                bytes: 18_940_000,
            },
            DemoFragment {
                key: format!("{tokyo_prefix}DSC01189.ARW"),
                upload_id: "demo-upload-189".to_owned(),
                initiated: "2026-12-02 22:24".to_owned(),
                class: StorageClass::DeepColdArchive,
                parts: 5,
                bytes: 31_870_000,
            },
        ],
        empty: false,
    };

    let raw_2025_bucket = DemoBucket {
        name: RAW_2025_SG.to_owned(),
        region: "ap-southeast-1".to_owned(),
        region_label: name("Singapore", "新加坡"),
        origin: DemoBucketOrigin::Saved,
        access: DemoBucketAccess::Allowed,
        entries: vec![DemoEntry::Folder(DemoFolder {
            display: name("Client deliverables", "客户交付"),
            prefix: sg_prefix.clone(),
            children: vec![DemoEntry::Object(DemoObject {
                key: format!("{sg_prefix}client-preview-01.jpg"),
                display: name("client-preview-01.jpg", "client-preview-01.jpg"),
                size_bytes: 4_718_592,
                class: StorageClass::Standard,
                restore: None,
                last_modified: "2026-11-30 10:30".to_owned(),
                etag: "demo-etag-preview-01".to_owned(),
                crc64_xz: "demo-crc64-preview-01".to_owned(),
                sha256: None,
                local: DemoLocalState::NotLocal,
                note: None,
                tone: DemoTone::Muted,
            })],
        })],
        fragments: Vec::new(),
        empty: false,
    };

    let misc_bucket = DemoBucket {
        name: MISC_BACKUP.to_owned(),
        region: "cn-beijing".to_owned(),
        region_label: name("North China 2 (Beijing)", "华北2（北京）"),
        origin: DemoBucketOrigin::Saved,
        access: DemoBucketAccess::Allowed,
        entries: Vec::new(),
        fragments: Vec::new(),
        empty: true,
    };

    let manual_bucket = DemoBucket {
        name: MANUAL_DEMO.to_owned(),
        region: "cn-shanghai".to_owned(),
        region_label: name("East China 2 (Shanghai)", "华东2（上海）"),
        origin: DemoBucketOrigin::Manual,
        access: DemoBucketAccess::Allowed,
        entries: vec![DemoEntry::Folder(DemoFolder {
            display: name("Incoming", "收件箱"),
            prefix: manual_prefix,
            children: Vec::new(),
        })],
        fragments: Vec::new(),
        empty: false,
    };

    let empty_bucket = DemoBucket {
        name: EMPTY_DEMO.to_owned(),
        region: "cn-hangzhou".to_owned(),
        region_label: name("East China 1 (Hangzhou)", "华东1（杭州）"),
        origin: DemoBucketOrigin::Saved,
        access: DemoBucketAccess::Allowed,
        entries: Vec::new(),
        fragments: Vec::new(),
        empty: true,
    };

    let many_bucket = DemoBucket {
        name: MANY_DEMO.to_owned(),
        region: "cn-hangzhou".to_owned(),
        region_label: name("East China 1 (Hangzhou)", "华东1（杭州）"),
        origin: DemoBucketOrigin::Saved,
        access: DemoBucketAccess::Allowed,
        entries: vec![DemoEntry::Folder(DemoFolder {
            display: name("Many objects", "大量对象"),
            prefix: "many/".to_owned(),
            children: Vec::new(),
        })],
        fragments: Vec::new(),
        empty: false,
    };

    let client_deliveries_bucket = DemoBucket {
        name: CLIENT_DELIVERIES.to_owned(),
        region: "ap-southeast-1".to_owned(),
        region_label: name("Singapore", "新加坡"),
        origin: DemoBucketOrigin::Saved,
        access: DemoBucketAccess::Allowed,
        entries: vec![DemoEntry::Folder(DemoFolder {
            display: name("Client deliverables", "客户交付"),
            prefix: "deliveries/".to_owned(),
            children: Vec::new(),
        })],
        fragments: Vec::new(),
        empty: false,
    };

    let restricted_bucket = DemoBucket {
        name: RESTRICTED_MANUAL.to_owned(),
        region: "cn-hangzhou".to_owned(),
        region_label: name("East China 1 (Hangzhou)", "华东1（杭州）"),
        origin: DemoBucketOrigin::Manual,
        access: DemoBucketAccess::Allowed,
        entries: vec![DemoEntry::Folder(DemoFolder {
            display: name("Recovered files", "找回的文件"),
            prefix: restricted_prefix,
            children: Vec::new(),
        })],
        fragments: Vec::new(),
        empty: false,
    };

    let deny_label = name(
        "ListBuckets was denied for this demo AccessKey. This is synthetic.",
        "该演示 AccessKey 没有 ListBuckets 权限（合成提示）。",
    );

    let accounts = vec![
        DemoAccount {
            id: PERSONAL_ACCOUNT.to_owned(),
            name: name("Personal account", "个人账号"),
            provider: DemoProvider::AliyunOss,
            status: DemoConnectionStatus::Connected,
            access_key_hint: "LTAI-DEMO-****-0001".to_owned(),
            buckets: vec![
                photo_archive_bucket,
                raw_2025_bucket,
                misc_bucket,
                manual_bucket,
                empty_bucket,
                many_bucket,
            ],
            status_detail: None,
        },
        DemoAccount {
            id: STUDIO_ACCOUNT.to_owned(),
            name: name("Studio account", "工作室账号"),
            provider: DemoProvider::AliyunOss,
            status: DemoConnectionStatus::Disconnected,
            access_key_hint: "LTAI-DEMO-****-0002".to_owned(),
            buckets: vec![client_deliveries_bucket],
            status_detail: Some(name("Not connected", "未连接")),
        },
        DemoAccount {
            id: RESTRICTED_ACCOUNT.to_owned(),
            name: name("Restricted account", "受限账号"),
            provider: DemoProvider::AliyunOss,
            status: DemoConnectionStatus::Denied,
            access_key_hint: "LTAI-DEMO-****-0003".to_owned(),
            buckets: vec![restricted_bucket],
            status_detail: Some(deny_label),
        },
    ];

    let empty = request.scenario.is_empty();
    let selected_bucket = if empty { EMPTY_DEMO } else { PHOTO_ARCHIVE };
    let selected_prefix = if empty {
        String::new()
    } else {
        tokyo_prefix.clone()
    };
    let selected_key = if empty {
        None
    } else {
        // The inspector opens on the restored (ready) row so the screenshot
        // shows all three archive states plus the live restore countdown.
        Some(format!("{tokyo_prefix}DSC01023.ARW"))
    };

    let transfers = if empty {
        Vec::new()
    } else {
        vec![
            DemoTransfer {
                name: "DSC01101.ARW".to_owned(),
                size_bytes: 50_650_000,
                bytes_done: 31_400_000,
                phase: DemoTransferPhase::Uploading,
                speed: Some(DemoSpeed {
                    bytes_per_second: 12_400_000,
                }),
                attempts: 1,
                message: name("synthetic", "合成"),
            },
            DemoTransfer {
                name: "DSC01102.ARW".to_owned(),
                size_bytes: 49_900_000,
                bytes_done: 49_900_000,
                phase: DemoTransferPhase::Verifying,
                speed: None,
                attempts: 1,
                message: name("CRC64 · synthetic", "CRC64 · 合成"),
            },
            DemoTransfer {
                name: "DSC01098.ARW".to_owned(),
                size_bytes: 50_400_000,
                bytes_done: 17_600_000,
                phase: DemoTransferPhase::Failed,
                speed: None,
                attempts: 5,
                message: name("Network timeout · 5 retries", "网络超时 · 已重试 5 次"),
            },
        ]
    };

    let fragments = if empty {
        Vec::new()
    } else {
        accounts
            .iter()
            .flat_map(|account| account.buckets.iter())
            .flat_map(|bucket| bucket.fragments.iter().cloned())
            .collect()
    };

    let logs = if empty {
        Vec::new()
    } else {
        vec![
            DemoLog {
                time: "01:12:03".to_owned(),
                text: name(
                    "DSC01099.ARW  CRC64 matched; CopyObject moved it to DeepColdArchive",
                    "DSC01099.ARW  CRC64 一致，已用 CopyObject 转为深度冷归档",
                ),
            },
            DemoLog {
                time: "01:11:47".to_owned(),
                text: name(
                    "DSC01098.ARW  part #4 timed out; retrying in 5s (attempt 5)",
                    "DSC01098.ARW  分片 #4 超时，5 秒后重试（第 5 次）",
                ),
            },
            DemoLog {
                time: "01:10:02".to_owned(),
                text: name(
                    "Started uploading 312 files to photo-archive/RAW/2024/Tokyo/",
                    "开始上传 312 个文件到 photo-archive/RAW/2024/东京/",
                ),
            },
        ]
    };

    let footer = DemoFooter {
        account: name(
            "Personal account · Alibaba Cloud OSS",
            "个人账号 · 阿里云 OSS",
        ),
        bucket: name(
            "photo-archive · East China 1 (Hangzhou)",
            "photo-archive · 华东1（杭州）",
        ),
        active_uploads: if empty { 0 } else { 3 },
        throughput: if empty { None } else { Some(12_400_000) },
        default_policy: name(
            "Uploads default: Standard first, verify then Deep Cold Archive",
            "上传默认：先标准，校验后转深度冷归档",
        ),
        locale: name("English", "简体中文"),
    };

    let upload = upload_dialog(&name, empty);
    let connection = connection_dialog(&name);

    let many_objects = request.many_objects.then(|| DemoManyObjects {
        bucket: MANY_DEMO.to_owned(),
        prefix: "many/".to_owned(),
        count: 1_001,
    });
    let browse = DemoBrowseSelection {
        account_id: PERSONAL_ACCOUNT.to_owned(),
        bucket: selected_bucket.to_owned(),
        prefix: selected_prefix.clone(),
        selected_key: selected_key.clone(),
        crumb_menu: if request.view == DemoView::Breadcrumb {
            Some(2)
        } else {
            None
        },
    };
    let initial = match request.view {
        DemoView::Upload => DemoInitialState::Upload(DemoUploadSelection {
            browse: browse.clone(),
        }),
        DemoView::Connection => DemoInitialState::Connection(DemoConnectionSelection {
            provider: DemoProvider::AliyunOss,
        }),
        DemoView::Breadcrumb | DemoView::Main => DemoInitialState::browse(browse.clone()),
    };

    DemoCatalog {
        accounts,
        transfers,
        fragments,
        logs,
        footer,
        upload,
        connection,
        browse,
        initial,
        many_objects,
    }
}

/// A genuinely empty profile: no account, bucket, transfer, log, fragment or
/// secret is fabricated. The shell's own zero-connection state supplies the
/// onboarding copy and the Connect action.
fn first_run_catalog(request: &DemoRequest, name: &dyn Fn(&str, &str) -> DemoLabel) -> DemoCatalog {
    let browse = DemoBrowseSelection {
        account_id: String::new(),
        bucket: String::new(),
        prefix: String::new(),
        selected_key: None,
        crumb_menu: None,
    };
    // The connection dialog is the production first-run action. Breadcrumb and
    // upload views need a workspace target, so they fall back to the same empty
    // main screen instead of inventing a folder or upload destination.
    let initial = match request.view {
        DemoView::Connection => DemoInitialState::Connection(DemoConnectionSelection {
            provider: DemoProvider::AliyunOss,
        }),
        DemoView::Main | DemoView::Breadcrumb | DemoView::Upload => {
            DemoInitialState::browse(browse.clone())
        }
    };
    DemoCatalog {
        accounts: Vec::new(),
        transfers: Vec::new(),
        fragments: Vec::new(),
        logs: Vec::new(),
        footer: DemoFooter {
            account: name("", ""),
            bucket: name("", ""),
            active_uploads: 0,
            throughput: None,
            default_policy: name("", ""),
            locale: name("English", "简体中文"),
        },
        upload: upload_dialog(name, true),
        connection: connection_dialog(name),
        browse,
        initial,
        many_objects: None,
    }
}

fn upload_dialog(name: &dyn Fn(&str, &str) -> DemoLabel, empty: bool) -> DemoUploadDialog {
    let target = name(
        "photo-archive / RAW / 2024 / Tokyo /",
        "photo-archive / RAW / 2024 / 东京 /",
    );
    let file_count = if empty { 0 } else { 312 };
    let total_bytes = if empty { 0 } else { 15_892_000_000 };
    DemoUploadDialog {
        title: name("Upload", "上传"),
        target,
        pending: name("Pending", "待上传"),
        groups: if empty {
            Vec::new()
        } else {
            vec![
                DemoUploadGroup {
                    name: name("Raw files/", "原片/"),
                    files: 286,
                    bytes: 13_600_000_000,
                },
                DemoUploadGroup {
                    name: name("Retouched/", "精修/"),
                    files: 26,
                    bytes: 1_200_000_000,
                },
            ]
        },
        classes: vec![
            DemoClassOption {
                name: name("Standard", "标准"),
                description: name(
                    "Read anytime; no minimum storage duration",
                    "随时读取，无最短存储时长",
                ),
                price_cny_per_gb_month: 0.12,
                selected: false,
            },
            DemoClassOption {
                name: name("Infrequent Access", "低频访问"),
                description: name(
                    "Minimum 30 days · retrieval fee",
                    "最短 30 天 · 读取时收取回费",
                ),
                price_cny_per_gb_month: 0.08,
                selected: false,
            },
            DemoClassOption {
                name: name("Archive", "归档"),
                description: name(
                    "Minimum 60 days · restore about 1 minute",
                    "最短 60 天 · 解冻约 1 分钟",
                ),
                price_cny_per_gb_month: 0.033,
                selected: false,
            },
            DemoClassOption {
                name: name("Cold Archive", "冷归档"),
                description: name(
                    "Minimum 180 days · restore 1–12 hours",
                    "最短 180 天 · 解冻 1–12 小时",
                ),
                price_cny_per_gb_month: 0.015,
                selected: false,
            },
            DemoClassOption {
                name: name("Deep Cold Archive", "深度冷归档"),
                description: name(
                    "Minimum 180 days · restore 12–48 hours · cheapest",
                    "最短 180 天 · 解冻 12–48 小时 · 最便宜",
                ),
                price_cny_per_gb_month: 0.0075,
                selected: true,
            },
        ],
        write_modes: vec![
            DemoWriteModeOption {
                name: name(
                    "Upload to Standard first, verify, then convert to Deep Cold Archive (recommended)",
                    "先以标准上传，校验后转为深度冷归档（推荐）",
                ),
                description: name(
                    "The Standard request fee is much lower than direct archive writes.",
                    "阿里云按标准存储的单价收这一步的请求费，比直接上传便宜得多。",
                ),
                selected: true,
            },
            DemoWriteModeOption {
                name: name(
                    "Upload directly as Deep Cold Archive",
                    "直接以深度冷归档上传",
                ),
                description: name(
                    "One fewer step, but every part uses the archive request price.",
                    "少一次转换，但每个分片都按深度冷归档的请求单价计费。",
                ),
                selected: false,
            },
            DemoWriteModeOption {
                name: name(
                    "Upload to Standard and let a bucket lifecycle rule convert",
                    "以标准上传，由 Bucket 生命周期规则转换",
                ),
                description: name(
                    "Requires a console rule; Standard billing applies for 1–3 days.",
                    "需要你在控制台配置规则；转换前按标准存储计费 1–3 天。",
                ),
                selected: false,
            },
        ],
        show_write_modes: true,
        conflict_policy: name(
            "Skip · rename · overwrite (demo shows skip)",
            "跳过 · 自动重命名 · 覆盖（演示选中跳过）",
        ),
        warning: name(
            "Overwriting an archive object before its minimum storage duration is charged for the remaining days.",
            "覆盖未满最短存储时长的归档类对象，会补收剩余天数的存储费。",
        ),
        note: name(
            "CRC64 verification after upload; convert only after it matches. Part size 8 MiB, concurrency 4.",
            "上传后用 CRC64 校验，校验通过才转换存储类型。分片 8 MB，并发 4。",
        ),
        estimate: name(
            "Storage about ¥0.06/month · request fee under ¥0.01",
            "存储费约 ¥0.06/月 · 请求费不到 ¥0.01",
        ),
        primary: name(
            "Start uploading 312 files",
            "开始上传 312 个文件",
        ),
        total_files: file_count,
        total_bytes,
    }
}

fn connection_dialog(name: &dyn Fn(&str, &str) -> DemoLabel) -> DemoConnectionDialog {
    DemoConnectionDialog {
        title: name("Add connection", "添加连接"),
        providers: vec![
            DemoProviderRow {
                provider: DemoProvider::AliyunOss,
                name: name("Alibaba Cloud OSS", "阿里云 OSS"),
                badge: "OSS".to_owned(),
                supported: true,
                detail: name("Supported", "已支持"),
            },
            DemoProviderRow {
                provider: DemoProvider::TencentCos,
                name: name("Tencent Cloud COS", "腾讯云 COS"),
                badge: "COS".to_owned(),
                supported: false,
                detail: name("Coming soon", "即将支持"),
            },
            DemoProviderRow {
                provider: DemoProvider::AwsS3,
                name: name("AWS S3", "AWS S3"),
                badge: "S3".to_owned(),
                supported: false,
                detail: name("Coming soon", "即将支持"),
            },
            DemoProviderRow {
                provider: DemoProvider::S3Compatible,
                name: name("S3-compatible storage", "S3 兼容存储"),
                badge: "S3+".to_owned(),
                supported: false,
                detail: name("MinIO, R2, etc. · coming soon", "MinIO、R2 等 · 即将支持"),
            },
        ],
        name: name("Personal account", "个人账号"),
        access_key_hint: "LTAI-DEMO-****-0001".to_owned(),
        region_options: vec![
            name(
                "East China 1 (Hangzhou) · oss-cn-hangzhou",
                "华东1（杭州）· oss-cn-hangzhou",
            ),
            name(
                "East China 2 (Shanghai) · oss-cn-shanghai",
                "华东2（上海）· oss-cn-shanghai",
            ),
            name(
                "North China 2 (Beijing) · oss-cn-beijing",
                "华北2（北京）· oss-cn-beijing",
            ),
            name(
                "Singapore · oss-ap-southeast-1",
                "新加坡 · oss-ap-southeast-1",
            ),
        ],
        selected_region: name(
            "East China 1 (Hangzhou) · oss-cn-hangzhou",
            "华东1（杭州）· oss-cn-hangzhou",
        ),
        endpoint_auto: name("Automatic by region", "按地域自动"),
        endpoint_custom: name("Custom endpoint", "自定义"),
        acceleration: name("Use the transfer-acceleration endpoint", "使用传输加速域名"),
        acceleration_note: name(
            "Only enable it when uploads from abroad are unstable; it is billed separately and must be enabled on the bucket first.",
            "境外上传不稳定时再开；按加速流量另收费，Bucket 需先开通。",
        ),
        test_result: name(
            "3 buckets accessible (synthetic)",
            "可访问 3 个 Bucket（合成）",
        ),
        save: name("Save", "保存"),
        cancel: name("Cancel", "取消"),
    }
}
