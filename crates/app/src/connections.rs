// SPDX-License-Identifier: Apache-2.0
//! Multi-connection, non-secret application settings.
//!
//! This module replaces the single-connection settings shape for the layout-C
//! UI. A [`ConnectionsProfile`] holds any number of Alibaba Cloud OSS
//! connections, global transfer preferences, and a small set of favorite
//! locations. The access key secret is never part of this data: it is owned by
//! [`crate::credentials`] and is addressed by the access key ID, so two
//! connections that use the same ID share the same keychain item.
//!
//! Persistence rules:
//!
//! * The profile file starts with an explicit [`PROFILE_VERSION`] marker.
//! * Missing, unreadable, malformed, old-version, or semantically invalid
//!   profiles load as [`ConnectionsProfile::default`] (empty connections and
//!   default preferences). A reset is reported through [`LoadOutcome`] and the
//!   damaged file is not rewritten until the operator saves something.
//! * Saves are atomic: the new JSON is written to a sibling temporary file,
//!   synced, permission-restricted, and renamed over the profile path.
//! * A failed save rolls the in-memory profile back. If the mutation also
//!   changed a secret, the previous keychain value is restored or deleted.
//! * A keychain secret is removed only after the last connection referencing
//!   that access key ID is gone. Cleanup failures after a successful save are
//!   returned as warnings, never silently ignored.
//! * A custom endpoint is validated before it is stored. Its `Debug` output is
//!   redacted, and malformed profile JSON is reported by error category and
//!   line/column, never by a raw serde message that could quote pasted text.
//!
//! This module deliberately does not edit or read the legacy
//! [`crate::settings`] file. The integrator chooses when the legacy wizard and
//! backend retire.

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::credentials::{CredentialError, CredentialStore, SecretString};
use serde_json::error::Category;

/// Serialized profile version. A profile with any other value is treated as
/// unsupported and loads as an empty default profile.
pub const PROFILE_VERSION: u32 = 1;

/// Region preselected for a new connection.
pub const DEFAULT_CONNECTION_REGION: &str = "cn-hangzhou";

/// Global OSS transfer-acceleration host. When acceleration is enabled this
/// host is used regardless of the endpoint mode.
pub const ACCELERATED_ENDPOINT: &str = "oss-accelerate.aliyuncs.com";

/// Default number of concurrent part uploads.
pub const DEFAULT_CONCURRENCY: u16 = 4;
/// Largest accepted number of concurrent part uploads.
pub const MAX_CONCURRENCY: u16 = 16;
/// Default multipart part size (8 MiB).
pub const DEFAULT_PART_SIZE_BYTES: u64 = 8 * 1024 * 1024;
/// Smallest accepted multipart part size (100 KiB).
pub const MIN_PART_SIZE_BYTES: u64 = 100 * 1024;
/// Largest accepted multipart part size (5 GiB).
pub const MAX_PART_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// The only supported provider in this profile version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    AlibabaOss,
}

impl Provider {
    pub const ALL: [Provider; 1] = [Provider::AlibabaOss];

    pub fn label(self) -> &'static str {
        match self {
            Self::AlibabaOss => "Alibaba Cloud OSS",
        }
    }
}

/// How the connection resolves its OSS endpoint.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EndpointMode {
    /// Derive `oss-{default_region}.aliyuncs.com` from the connection's
    /// default region.
    #[default]
    Auto,
    /// Use an explicitly entered endpoint host. A missing scheme means
    /// `https`. The value must be a DNS name, an IPv4 literal, or an IPv6
    /// literal (bracketed when a port follows), optionally followed by a port
    /// in `1..=65535`. Paths, userinfo, queries and fragments are rejected so
    /// a pasted signed URL cannot put secret material into the config file.
    Custom { endpoint: String },
}

/// The custom endpoint can be a raw pasted URL before validation. Even a
/// rejected signed URL may contain secret query material, so `Debug` never
/// renders it. `Debug` is therefore implemented by hand rather than derived.
impl fmt::Debug for EndpointMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => formatter.write_str("Auto"),
            Self::Custom { .. } => formatter
                .debug_struct("Custom")
                .field("endpoint", &"<redacted>")
                .finish(),
        }
    }
}

impl EndpointMode {
    pub fn custom(endpoint: impl Into<String>) -> Self {
        Self::Custom {
            endpoint: endpoint.into(),
        }
    }

    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Which upload strategy the operator selected for this app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    /// Upload to Standard, verify with HEAD, then convert verified objects.
    #[default]
    StandardVerifiedThenConvert,
    /// Upload directly to the selected archive class.
    Direct,
    /// Upload to Standard and let a bucket lifecycle rule convert objects.
    Lifecycle,
}

impl WriteMode {
    pub const ALL: [WriteMode; 3] = [
        WriteMode::StandardVerifiedThenConvert,
        WriteMode::Direct,
        WriteMode::Lifecycle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::StandardVerifiedThenConvert => "Standard upload, verify, then convert",
            Self::Direct => "Direct upload to the target class",
            Self::Lifecycle => "Standard upload, bucket lifecycle converts",
        }
    }
}

/// UI language preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanguagePreference {
    #[default]
    System,
    Zh,
    En,
}

impl LanguagePreference {
    pub const ALL: [LanguagePreference; 3] = [
        LanguagePreference::System,
        LanguagePreference::Zh,
        LanguagePreference::En,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Zh => "Chinese",
            Self::En => "English",
        }
    }
}

/// UI theme preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const ALL: [ThemePreference; 3] = [
        ThemePreference::System,
        ThemePreference::Light,
        ThemePreference::Dark,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// A bucket the operator entered manually. The region travels with the bucket
/// so a connection may address buckets in different regions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct BucketEntry {
    pub name: String,
    pub region: String,
}

impl BucketEntry {
    pub fn new(name: impl Into<String>, region: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            region: region.into(),
        }
    }

    fn normalized(&self) -> Self {
        Self {
            name: self.name.trim().to_ascii_lowercase(),
            region: self.region.trim().to_ascii_lowercase(),
        }
    }
}

/// Stable, opaque connection identity. It is generated once when the connection
/// is created and never changes when the label or other fields are edited.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConnectionId(String);

impl ConnectionId {
    /// Generate a new stable connection identity.
    pub fn generate() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let counter = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(format!(
            "conn-{:x}-{nanos:x}-{counter:x}",
            std::process::id()
        ))
    }

    /// Build an identity from an existing opaque string, rejecting empty values
    /// or values with surrounding whitespace/control characters. Use this only
    /// when restoring an identity from UI-owned state; connections loaded from
    /// the profile are validated by [`ConnectionsProfile::validate`].
    pub fn from_stored(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        if is_valid_connection_id(&value) {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Convert an identity owned by another module (for example the browser
    /// state's own `ConnectionId`). The string is checked, so an empty or
    /// whitespace-bearing value returns `None`.
    pub fn from_external(value: impl AsRef<str>) -> Option<Self> {
        Self::from_stored(value.as_ref().to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConnectionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ConnectionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

fn is_valid_connection_id(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

/// Non-secret fields of one OSS connection. Secrets are passed separately to
/// [`ConnectionSettings::create_connection`] or
/// [`ConnectionSettings::update_connection`] and never enter this type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct Connection {
    pub id: ConnectionId,
    pub label: String,
    #[serde(default)]
    pub provider: Provider,
    /// Non-secret access key identifier, also the keychain account name.
    pub access_key_id: String,
    /// Region used for the automatic endpoint and as the form default.
    pub default_region: String,
    pub endpoint: EndpointMode,
    pub transfer_acceleration: bool,
    /// Manually maintained buckets. The list may be empty while a connection is
    /// being set up.
    pub buckets: Vec<BucketEntry>,
}

impl Connection {
    /// A copy of the editable fields, suitable for the connection dialog. The
    /// id and provider are deliberately not part of the draft.
    pub fn draft(&self) -> ConnectionDraft {
        ConnectionDraft {
            label: self.label.clone(),
            access_key_id: self.access_key_id.clone(),
            default_region: self.default_region.clone(),
            endpoint: self.endpoint.clone(),
            transfer_acceleration: self.transfer_acceleration,
            buckets: self.buckets.clone(),
        }
    }

    /// The endpoint host for account-level calls. Transfer acceleration wins
    /// while enabled; otherwise a custom endpoint is returned as entered or the
    /// connection's default regional virtual-host endpoint is derived.
    pub fn endpoint_host(&self) -> String {
        self.endpoint_host_for_region(&self.default_region)
    }

    /// The endpoint host for a bucket in `region`. Acceleration wins, then the
    /// custom endpoint, then `oss-{region}.aliyuncs.com`. Signing still uses the
    /// bucket's own region.
    pub fn endpoint_host_for_region(&self, region: &str) -> String {
        if self.transfer_acceleration {
            ACCELERATED_ENDPOINT.to_owned()
        } else {
            match &self.endpoint {
                EndpointMode::Auto => format!("oss-{region}.aliyuncs.com"),
                EndpointMode::Custom { endpoint } => endpoint.clone(),
            }
        }
    }

    /// Bucket-scoped endpoint, using the bucket entry's own region.
    pub fn bucket_endpoint_host(&self, bucket: &BucketEntry) -> String {
        self.endpoint_host_for_region(&bucket.region)
    }

    pub fn bucket_entry(&self, name: &str) -> Option<&BucketEntry> {
        self.buckets.iter().find(|bucket| bucket.name == name)
    }

    pub fn bucket_region(&self, name: &str) -> Option<&str> {
        self.bucket_entry(name).map(|bucket| bucket.region.as_str())
    }

    fn normalized(&self) -> Self {
        let mut endpoint = self.endpoint.clone();
        if let EndpointMode::Custom { endpoint: host } = &mut endpoint {
            *host = host.trim().to_ascii_lowercase();
        }
        Self {
            id: self.id.clone(),
            label: self.label.trim().to_owned(),
            provider: Provider::AlibabaOss,
            access_key_id: self.access_key_id.trim().to_owned(),
            default_region: self.default_region.trim().to_ascii_lowercase(),
            endpoint,
            transfer_acceleration: self.transfer_acceleration,
            buckets: self.buckets.iter().map(BucketEntry::normalized).collect(),
        }
    }

    pub fn validate(&self) -> Result<(), Vec<ConnectionsIssue>> {
        let normalized = self.normalized();
        let mut issues = Vec::new();
        if !is_valid_connection_id(normalized.id.as_str()) {
            issues.push(ConnectionsIssue::new(
                "id",
                Some(&normalized.id),
                "Connection ID must be non-empty and contain no whitespace.",
            ));
        }
        validate_connection_fields(Some(&normalized.id), &normalized.draft(), &mut issues);
        finish_issues(issues)
    }
}

/// Editable connection fields. The provider is fixed to Alibaba OSS in this
/// profile version, so the dialog does not submit it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionDraft {
    pub label: String,
    pub access_key_id: String,
    pub default_region: String,
    pub endpoint: EndpointMode,
    pub transfer_acceleration: bool,
    pub buckets: Vec<BucketEntry>,
}

impl Default for ConnectionDraft {
    fn default() -> Self {
        Self {
            label: String::new(),
            access_key_id: String::new(),
            default_region: DEFAULT_CONNECTION_REGION.to_owned(),
            endpoint: EndpointMode::Auto,
            transfer_acceleration: false,
            buckets: Vec::new(),
        }
    }
}

impl ConnectionDraft {
    pub fn normalized(&self) -> Self {
        normalize_connection_fields(self.clone())
    }

    pub fn validate(&self) -> Result<(), Vec<ConnectionsIssue>> {
        let normalized = self.normalized();
        let mut issues = Vec::new();
        validate_connection_fields(None, &normalized, &mut issues);
        finish_issues(issues)
    }

    /// Build a validated, non-persisted [`Connection`] for a "test connection"
    /// probe before the dialog is saved. The temporary ID is never stored.
    pub fn provisional(&self) -> Result<Connection, Vec<ConnectionsIssue>> {
        let normalized = self.normalized();
        let mut issues = Vec::new();
        validate_connection_fields(None, &normalized, &mut issues);
        finish_issues(issues)?;
        Ok(Connection::from_draft(ConnectionId::generate(), normalized))
    }
}

impl Connection {
    fn from_draft(id: ConnectionId, draft: ConnectionDraft) -> Self {
        let draft = normalize_connection_fields(draft);
        Self {
            id,
            label: draft.label,
            provider: Provider::AlibabaOss,
            access_key_id: draft.access_key_id,
            default_region: draft.default_region,
            endpoint: draft.endpoint,
            transfer_acceleration: draft.transfer_acceleration,
            buckets: draft.buckets,
        }
    }
}

fn normalize_connection_fields(draft: ConnectionDraft) -> ConnectionDraft {
    ConnectionDraft {
        label: draft.label.trim().to_owned(),
        access_key_id: draft.access_key_id.trim().to_owned(),
        default_region: draft.default_region.trim().to_ascii_lowercase(),
        endpoint: match draft.endpoint {
            EndpointMode::Auto => EndpointMode::Auto,
            EndpointMode::Custom { endpoint } => EndpointMode::Custom {
                endpoint: endpoint.trim().to_ascii_lowercase(),
            },
        },
        transfer_acceleration: draft.transfer_acceleration,
        buckets: draft.buckets.iter().map(BucketEntry::normalized).collect(),
    }
}

/// Global preferences shared by every connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct Preferences {
    pub concurrency: u16,
    pub part_size_bytes: u64,
    pub write_mode: WriteMode,
    pub language: LanguagePreference,
    pub theme: ThemePreference,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_CONCURRENCY,
            part_size_bytes: DEFAULT_PART_SIZE_BYTES,
            write_mode: WriteMode::default(),
            language: LanguagePreference::default(),
            theme: ThemePreference::default(),
        }
    }
}

impl Preferences {
    pub fn validate(&self) -> Result<(), Vec<ConnectionsIssue>> {
        let mut issues = Vec::new();
        if !(1..=MAX_CONCURRENCY).contains(&self.concurrency) {
            issues.push(ConnectionsIssue::new(
                "concurrency",
                None,
                format!("Concurrency must be between 1 and {MAX_CONCURRENCY}."),
            ));
        }
        if !(MIN_PART_SIZE_BYTES..=MAX_PART_SIZE_BYTES).contains(&self.part_size_bytes) {
            issues.push(ConnectionsIssue::new(
                "part_size",
                None,
                format!(
                    "Part size must be between {} MiB and {} MiB.",
                    MIN_PART_SIZE_BYTES / (1024 * 1024),
                    MAX_PART_SIZE_BYTES / (1024 * 1024)
                ),
            ));
        }
        finish_issues(issues)
    }

    pub fn part_size_mib_text(&self) -> String {
        let mib = self.part_size_bytes as f64 / (1024.0 * 1024.0);
        if mib.fract().abs() < f64::EPSILON {
            format!("{mib:.0}")
        } else {
            format!("{mib:.2}")
        }
    }
}

/// A favorite location: a configured bucket and an optional folder prefix
/// (empty means the bucket root).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct Favorite {
    pub connection_id: ConnectionId,
    pub bucket: String,
    /// Prefix without leading or trailing whitespace or slashes. Interior
    /// spaces and repeated slashes are preserved exactly.
    pub prefix: String,
}

impl Favorite {
    pub fn new(
        connection_id: ConnectionId,
        bucket: impl Into<String>,
        prefix: impl Into<String>,
    ) -> Self {
        Self {
            connection_id,
            bucket: bucket.into(),
            prefix: prefix.into(),
        }
        .normalized()
    }

    fn normalized(&self) -> Self {
        Self {
            connection_id: self.connection_id.clone(),
            bucket: self.bucket.trim().to_ascii_lowercase(),
            prefix: normalize_favorite_prefix(&self.prefix),
        }
    }

    fn matches(&self, connection_id: &ConnectionId, bucket: &str, prefix: &str) -> bool {
        &self.connection_id == connection_id && self.bucket == bucket && self.prefix == prefix
    }
}

/// The complete serialized profile. Every field is non-secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct ConnectionsProfile {
    /// Explicit version marker. Old or future versions reset to default.
    pub profile_version: u32,
    pub connections: Vec<Connection>,
    pub preferences: Preferences,
    pub favorites: Vec<Favorite>,
}

impl Default for ConnectionsProfile {
    fn default() -> Self {
        Self {
            profile_version: PROFILE_VERSION,
            connections: Vec::new(),
            preferences: Preferences::default(),
            favorites: Vec::new(),
        }
    }
}

impl ConnectionsProfile {
    pub fn normalized(&self) -> Self {
        Self {
            profile_version: self.profile_version,
            connections: self
                .connections
                .iter()
                .map(Connection::normalized)
                .collect(),
            preferences: self.preferences,
            favorites: self.favorites.iter().map(Favorite::normalized).collect(),
        }
    }

    pub fn validate(&self) -> Result<(), Vec<ConnectionsIssue>> {
        let mut issues = Vec::new();
        if self.profile_version != PROFILE_VERSION {
            issues.push(ConnectionsIssue::new(
                "profile_version",
                None,
                format!(
                    "Profile version {} is unsupported; expected {PROFILE_VERSION}.",
                    self.profile_version
                ),
            ));
        }

        let mut seen_ids: Vec<&ConnectionId> = Vec::new();
        for connection in &self.connections {
            if seen_ids.contains(&&connection.id) {
                issues.push(ConnectionsIssue::new(
                    "connections",
                    Some(&connection.id),
                    "Connection IDs must be unique.",
                ));
            } else {
                seen_ids.push(&connection.id);
            }
            if let Err(mut connection_issues) = connection.validate() {
                issues.append(&mut connection_issues);
            }
        }

        if let Err(mut preference_issues) = self.preferences.validate() {
            issues.append(&mut preference_issues);
        }

        let mut seen_favorites: Vec<Favorite> = Vec::new();
        for favorite in &self.favorites {
            let favorite = favorite.normalized();
            if seen_favorites.contains(&favorite) {
                issues.push(ConnectionsIssue::new(
                    "favorites",
                    Some(&favorite.connection_id),
                    "Favorite locations must be unique.",
                ));
            } else {
                seen_favorites.push(favorite.clone());
            }
            let connection = self
                .connections
                .iter()
                .find(|connection| connection.id == favorite.connection_id);
            match connection {
                None => issues.push(ConnectionsIssue::new(
                    "favorites",
                    Some(&favorite.connection_id),
                    "Favorite location references a connection that does not exist.",
                )),
                Some(connection) if connection.bucket_entry(&favorite.bucket).is_none() => {
                    issues.push(ConnectionsIssue::new(
                        "favorites",
                        Some(&favorite.connection_id),
                        "Favorite location references a bucket that is not in the connection's bucket list.",
                    ));
                }
                Some(_) => {}
            }
            validate_favorite_prefix(&favorite.prefix, Some(&favorite.connection_id), &mut issues);
        }

        finish_issues(issues)
    }
}

fn finish_issues(issues: Vec<ConnectionsIssue>) -> Result<(), Vec<ConnectionsIssue>> {
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues)
    }
}

/// A field-level validation problem. The field names match the form and
/// profile keys so the UI can attach errors without parsing messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionsIssue {
    pub field: &'static str,
    /// `None` for global preference fields, otherwise the connection being
    /// validated.
    pub connection_id: Option<ConnectionId>,
    pub message: String,
}

impl ConnectionsIssue {
    fn new(
        field: &'static str,
        connection_id: Option<&ConnectionId>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            field,
            connection_id: connection_id.cloned(),
            message: message.into(),
        }
    }
}

fn validate_connection_fields(
    connection_id: Option<&ConnectionId>,
    connection: &ConnectionDraft,
    issues: &mut Vec<ConnectionsIssue>,
) {
    if connection.label.is_empty() {
        issues.push(ConnectionsIssue::new(
            "label",
            connection_id,
            "Enter a connection name.",
        ));
    } else if connection
        .label
        .chars()
        .any(|character| character.is_control())
    {
        issues.push(ConnectionsIssue::new(
            "label",
            connection_id,
            "Connection name must not contain control characters.",
        ));
    }

    if connection.access_key_id.is_empty() {
        issues.push(ConnectionsIssue::new(
            "access_key_id",
            connection_id,
            "Enter an access key ID.",
        ));
    } else if connection
        .access_key_id
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        issues.push(ConnectionsIssue::new(
            "access_key_id",
            connection_id,
            "Access key ID must not contain whitespace or control characters.",
        ));
    }

    validate_region(
        &connection.default_region,
        "default_region",
        connection_id,
        issues,
    );
    validate_endpoint(&connection.endpoint, connection_id, issues);

    for bucket in &connection.buckets {
        validate_bucket_name(&bucket.name, connection_id, issues);
        validate_region(&bucket.region, "buckets", connection_id, issues);
    }

    let mut seen_names: Vec<&str> = Vec::new();
    for bucket in &connection.buckets {
        if seen_names.contains(&bucket.name.as_str()) {
            issues.push(ConnectionsIssue::new(
                "buckets",
                connection_id,
                "Bucket names must be unique within a connection.",
            ));
        } else {
            seen_names.push(&bucket.name);
        }
    }
}

fn validate_region(
    region: &str,
    field: &'static str,
    connection_id: Option<&ConnectionId>,
    issues: &mut Vec<ConnectionsIssue>,
) {
    if region.is_empty() {
        issues.push(ConnectionsIssue::new(
            field,
            connection_id,
            "Enter an OSS region.",
        ));
    } else if !region.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
    }) {
        issues.push(ConnectionsIssue::new(
            field,
            connection_id,
            "Region may contain lowercase letters, digits and hyphens only.",
        ));
    }
}

fn validate_bucket_name(
    bucket: &str,
    connection_id: Option<&ConnectionId>,
    issues: &mut Vec<ConnectionsIssue>,
) {
    let valid = (3..=63).contains(&bucket.len())
        && bucket.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
        && !bucket.starts_with('-')
        && !bucket.ends_with('-');
    if !valid {
        issues.push(ConnectionsIssue::new(
            "buckets",
            connection_id,
            "Bucket names must be 3-63 lowercase letters, digits or hyphens and may not start or end with a hyphen.",
        ));
    }
}

fn validate_endpoint(
    endpoint: &EndpointMode,
    connection_id: Option<&ConnectionId>,
    issues: &mut Vec<ConnectionsIssue>,
) {
    let EndpointMode::Custom { endpoint } = endpoint else {
        return;
    };
    if endpoint_host_is_valid(endpoint) {
        return;
    }
    issues.push(ConnectionsIssue::new(
        "endpoint",
        connection_id,
        "Endpoint must be a DNS name or IP address, optionally followed by a port between 1 and 65535 (http/https is optional), without a path, userinfo, query or fragment.",
    ));
}

/// A custom endpoint is a bare authority: `[http(s)://]host[:port]` with no
/// path, userinfo, query or fragment. `host` is a DNS name, an IPv4 literal or
/// a bracketed IPv6 literal; a bare (unbracketed) IPv6 address is accepted only
/// when the whole value parses as an address. The port must be a nonzero,
/// in-range decimal.
fn endpoint_host_is_valid(raw: &str) -> bool {
    let authority = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    if authority.is_empty()
        || authority.contains("://")
        || authority.chars().any(|character| {
            matches!(character, '/' | '?' | '#' | '@' | '\\')
                || character.is_control()
                || character.is_whitespace()
        })
    {
        return false;
    }
    valid_endpoint_authority(authority)
}

fn valid_endpoint_authority(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((address, after)) = rest.split_once(']') else {
            return false;
        };
        return !address.is_empty()
            && address.parse::<std::net::Ipv6Addr>().is_ok()
            && match after {
                "" => true,
                _ => after.strip_prefix(':').is_some_and(valid_endpoint_port),
            };
    }
    if authority.contains(['[', ']']) {
        return false;
    }
    if authority.contains(':') {
        // A bare IPv6 address has several colons and no port. Bracketed IPv6
        // is the standard way to combine an IPv6 literal with a port.
        if authority.parse::<std::net::Ipv6Addr>().is_ok() {
            return true;
        }
        let Some((host, port)) = authority.rsplit_once(':') else {
            return false;
        };
        return valid_endpoint_host(host) && valid_endpoint_port(port);
    }
    valid_endpoint_host(authority)
}

fn valid_endpoint_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|parsed| parsed != 0)
}

fn valid_endpoint_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    // A host made only of digits and dots that does not parse as IPv4 is a
    // malformed address, not a DNS name.
    if host
        .chars()
        .all(|character| character.is_ascii_digit() || character == '.')
    {
        return false;
    }
    // A single trailing dot is the absolute DNS form; anything else must be
    // nonempty RFC 1123-ish labels.
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty() {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn validate_favorite_prefix(
    prefix: &str,
    connection_id: Option<&ConnectionId>,
    issues: &mut Vec<ConnectionsIssue>,
) {
    if prefix.contains(['\\', '\0']) || prefix.chars().any(|character| character.is_control()) {
        issues.push(ConnectionsIssue::new(
            "favorites",
            connection_id,
            "Favorite prefix must be a relative object prefix.",
        ));
        return;
    }
    for segment in prefix.split('/') {
        if segment == "." || segment == ".." {
            issues.push(ConnectionsIssue::new(
                "favorites",
                connection_id,
                "Favorite prefix must not contain '.' or '..' path segments.",
            ));
            break;
        }
    }
}

/// Canonical favorite prefix: no leading or trailing whitespace or `/`.
/// Trimming both character classes in one pass is idempotent, so a value that
/// passes validation is never changed into an invalid one by a later load.
/// Interior text, including interior spaces and slashes, is preserved.
fn normalize_favorite_prefix(prefix: &str) -> String {
    prefix
        .trim_matches(|character: char| character == '/' || character.is_whitespace())
        .to_owned()
}

/// How a saved profile was treated during startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadOutcome {
    /// A valid current-version profile was loaded.
    Loaded,
    /// No profile file exists yet; defaults are in memory and nothing was
    /// written.
    Missing,
    /// The profile was old, unreadable, malformed or invalid. Defaults are in
    /// memory and the original file was left untouched.
    Reset { reason: String },
}

impl LoadOutcome {
    pub fn reset_reason(&self) -> Option<&str> {
        match self {
            Self::Reset { reason } => Some(reason),
            Self::Loaded | Self::Missing => None,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConnectionsStoreError {
    #[error("connections settings I/O error: {0}")]
    Io(String),
    /// The profile JSON could not be parsed as the expected shape. The raw
    /// serde message can quote the offending value (a pasted endpoint or other
    /// secret-like text), so only the error category and line/column are kept.
    #[error(
        "connections settings are not valid JSON ({category} at line {line}, column {column})"
    )]
    Json {
        category: &'static str,
        line: usize,
        column: usize,
    },
}

impl ConnectionsStoreError {
    fn json(error: &serde_json::Error) -> Self {
        let category = match error.classify() {
            Category::Io => "I/O",
            Category::Syntax => "syntax",
            Category::Data => "data",
            Category::Eof => "unexpected end of input",
        };
        Self::Json {
            category,
            line: error.line(),
            column: error.column(),
        }
    }
}

/// Storage boundary for the profile. Production uses
/// [`FileConnectionsStore`]; tests use an in-memory implementation.
pub trait ConnectionsStore: Send + Sync + 'static {
    fn load(&self) -> Result<Option<ConnectionsProfile>, ConnectionsStoreError>;
    fn save(&self, profile: &ConnectionsProfile) -> Result<(), ConnectionsStoreError>;
}

/// Atomic JSON file store. The temp file and final permissions are owner-only.
#[derive(Clone, Debug)]
pub struct FileConnectionsStore {
    path: PathBuf,
}

impl FileConnectionsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn temporary_path(&self) -> PathBuf {
        match self.path.file_name() {
            Some(name) => {
                let mut temporary = name.to_os_string();
                temporary.push(".tmp");
                self.path.with_file_name(temporary)
            }
            None => self.path.with_extension("tmp"),
        }
    }
}

impl ConnectionsStore for FileConnectionsStore {
    fn load(&self) -> Result<Option<ConnectionsProfile>, ConnectionsStoreError> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map(Some)
                .map_err(|error| ConnectionsStoreError::json(&error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ConnectionsStoreError::Io(error.to_string())),
        }
    }

    fn save(&self, profile: &ConnectionsProfile) -> Result<(), ConnectionsStoreError> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .map_err(|error| ConnectionsStoreError::Io(error.to_string()))?;
        }
        let raw = serde_json::to_string_pretty(profile)
            .map_err(|error| ConnectionsStoreError::json(&error))?;
        let temporary = self.temporary_path();

        let result = (|| -> Result<(), ConnectionsStoreError> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&temporary)
                .map_err(|error| ConnectionsStoreError::Io(error.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|error| ConnectionsStoreError::Io(error.to_string()))?;
            }
            file.write_all(raw.as_bytes())
                .map_err(|error| ConnectionsStoreError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| ConnectionsStoreError::Io(error.to_string()))?;
            drop(file);
            fs::rename(&temporary, &self.path)
                .map_err(|error| ConnectionsStoreError::Io(error.to_string()))?;
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;

        #[cfg(unix)]
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if let Ok(directory) = fs::File::open(parent) {
                let _ = directory.sync_all();
            }
        }
        Ok(())
    }
}

/// Default profile location. The file name is new, so the legacy
/// `settings.json` is never read or overwritten by this module.
pub fn default_connections_path() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Library/Application Support/ObjPort"))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("connections.json")
}

#[derive(Debug, Error)]
pub enum ConnectionsError {
    #[error("connection settings are invalid ({} issue(s))", .0.len())]
    Invalid(Vec<ConnectionsIssue>),
    #[error("connection not found: {0}")]
    NotFound(ConnectionId),
    #[error("access key secret must not be empty")]
    EmptySecret,
    #[error(transparent)]
    Store(#[from] ConnectionsStoreError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error("connection settings were not saved: {save}; the previous secret could not be restored: {rollback}")]
    SaveAndRollback { save: String, rollback: String },
}

impl From<Vec<ConnectionsIssue>> for ConnectionsError {
    fn from(issues: Vec<ConnectionsIssue>) -> Self {
        Self::Invalid(issues)
    }
}

/// Result of an edit that may have removed the last secret reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionUpdate {
    pub connection: Connection,
    /// Post-save credential cleanup problems. The profile change is already
    /// durable when this list is non-empty.
    pub warnings: Vec<String>,
}

/// Result of deleting a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionDeletion {
    pub removed: Connection,
    /// Post-save credential cleanup problems. The profile change is already
    /// durable when this list is non-empty.
    pub warnings: Vec<String>,
}

struct SecretRollback {
    access_key_id: String,
    previous: Option<SecretString>,
}

/// Owns the persisted profile and applies validated mutations.
///
/// Keychain operations happen inside create/update/delete: create/update read
/// the prior secret to support rollback, and delete removes a secret once its
/// last reference is gone. The GPUI layer should call those methods from a
/// worker thread, as it already does for credential reads in [`crate::model`].
pub struct ConnectionSettings {
    store: Box<dyn ConnectionsStore>,
    credentials: Arc<dyn CredentialStore>,
    profile: ConnectionsProfile,
    load_outcome: LoadOutcome,
}

impl ConnectionSettings {
    /// Load the profile through `store`. This constructor never fails: missing
    /// or damaged data becomes an empty default profile and is described by
    /// [`Self::load_outcome`].
    pub fn new(store: Box<dyn ConnectionsStore>, credentials: Arc<dyn CredentialStore>) -> Self {
        let (profile, load_outcome) = load_profile(store.as_ref());
        Self {
            store,
            credentials,
            profile,
            load_outcome,
        }
    }

    /// Convenience constructor for the production file location.
    pub fn load_file(path: impl Into<PathBuf>, credentials: Arc<dyn CredentialStore>) -> Self {
        Self::new(Box::new(FileConnectionsStore::new(path)), credentials)
    }

    pub fn load_outcome(&self) -> &LoadOutcome {
        &self.load_outcome
    }

    pub fn profile(&self) -> &ConnectionsProfile {
        &self.profile
    }

    pub fn connections(&self) -> &[Connection] {
        &self.profile.connections
    }

    pub fn connection(&self, id: &ConnectionId) -> Option<&Connection> {
        self.profile
            .connections
            .iter()
            .find(|connection| &connection.id == id)
    }

    pub fn preferences(&self) -> &Preferences {
        &self.profile.preferences
    }

    pub fn favorites(&self) -> &[Favorite] {
        &self.profile.favorites
    }

    /// Create a connection and optionally save its secret. A `None` secret
    /// leaves the keychain untouched, which is how two connections can share
    /// one access key pair.
    pub fn create_connection(
        &mut self,
        draft: &ConnectionDraft,
        secret: Option<SecretString>,
    ) -> Result<Connection, ConnectionsError> {
        let draft = draft.normalized();
        let mut issues = Vec::new();
        validate_connection_fields(None, &draft, &mut issues);
        finish_issues(issues)?;
        let id = self.unique_connection_id();
        let connection = Connection::from_draft(id, draft);
        let secret = secret.map(normalize_secret).transpose()?;
        let secret_rollback = match &secret {
            Some(secret) => Some(self.replace_secret(&connection.access_key_id, secret)?),
            None => None,
        };

        let previous_profile = self.profile.clone();
        self.profile.connections.push(connection.clone());
        match self.persist() {
            Ok(()) => Ok(connection),
            Err(error) => {
                self.profile = previous_profile;
                self.rollback_secret_or_wrap(secret_rollback, error)
            }
        }
    }

    /// Edit all non-secret fields while keeping the same stable connection ID.
    /// A `None` secret keeps the existing keychain item.
    pub fn update_connection(
        &mut self,
        id: &ConnectionId,
        draft: &ConnectionDraft,
        secret: Option<SecretString>,
    ) -> Result<ConnectionUpdate, ConnectionsError> {
        let index = self
            .index_of(id)
            .ok_or_else(|| ConnectionsError::NotFound(id.clone()))?;
        let previous_connection = self.profile.connections[index].clone();
        let draft = draft.normalized();
        let mut issues = Vec::new();
        validate_connection_fields(Some(id), &draft, &mut issues);
        finish_issues(issues)?;
        let candidate = Connection::from_draft(id.clone(), draft);
        let secret = secret.map(normalize_secret).transpose()?;
        let secret_rollback = match &secret {
            Some(secret) => Some(self.replace_secret(&candidate.access_key_id, secret)?),
            None => None,
        };

        let previous_profile = self.profile.clone();
        self.profile.connections[index] = candidate.clone();
        self.prune_favorites(&candidate);
        match self.persist() {
            Ok(()) => {
                let mut warnings = Vec::new();
                if previous_connection.access_key_id != candidate.access_key_id
                    && !self.access_key_is_referenced(&previous_connection.access_key_id)
                {
                    if let Err(error) = self.credentials.delete(&previous_connection.access_key_id)
                    {
                        warnings.push(format!(
                            "The connection was saved, but the previous access key secret could not be removed: {error}."
                        ));
                    }
                }
                Ok(ConnectionUpdate {
                    connection: candidate,
                    warnings,
                })
            }
            Err(error) => {
                self.profile = previous_profile;
                self.rollback_secret_or_wrap(secret_rollback, error)
            }
        }
    }

    /// Delete the connection, its favorites, and, only when this was the last
    /// reference, the shared keychain secret. The profile is persisted before
    /// the keychain is touched, so a failed persist cannot lose the secret of a
    /// connection that still exists.
    pub fn delete_connection(
        &mut self,
        id: &ConnectionId,
    ) -> Result<ConnectionDeletion, ConnectionsError> {
        let index = self
            .index_of(id)
            .ok_or_else(|| ConnectionsError::NotFound(id.clone()))?;
        let previous_profile = self.profile.clone();
        let removed = self.profile.connections.remove(index);
        self.profile
            .favorites
            .retain(|favorite| &favorite.connection_id != id);
        if let Err(error) = self.persist() {
            self.profile = previous_profile;
            return Err(error);
        }

        let mut warnings = Vec::new();
        if !self.access_key_is_referenced(&removed.access_key_id) {
            if let Err(error) = self.credentials.delete(&removed.access_key_id) {
                warnings.push(format!(
                    "The connection was deleted, but its access key secret could not be removed: {error}."
                ));
            }
        }
        Ok(ConnectionDeletion { removed, warnings })
    }

    /// Persist global preferences with rollback on failure.
    pub fn set_preferences(&mut self, preferences: Preferences) -> Result<(), ConnectionsError> {
        preferences.validate()?;
        let previous = self.profile.preferences;
        self.profile.preferences = preferences;
        if let Err(error) = self.persist() {
            self.profile.preferences = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Toggle a favorite bucket/folder location. Returns `true` when the
    /// location is now favorited. The bucket must be in the connection's
    /// configured bucket list.
    pub fn toggle_favorite(
        &mut self,
        connection_id: &ConnectionId,
        bucket: &str,
        prefix: &str,
    ) -> Result<bool, ConnectionsError> {
        let bucket = bucket.trim().to_ascii_lowercase();
        let prefix = normalize_favorite_prefix(prefix);
        let Some(connection) = self.connection(connection_id) else {
            return Err(ConnectionsError::NotFound(connection_id.clone()));
        };
        let mut issues = Vec::new();
        if connection.bucket_entry(&bucket).is_none() {
            issues.push(ConnectionsIssue::new(
                "favorites",
                Some(connection_id),
                "Favorite location must reference a bucket in the connection's bucket list.",
            ));
        }
        validate_favorite_prefix(&prefix, Some(connection_id), &mut issues);
        finish_issues(issues)?;

        let existing = self
            .profile
            .favorites
            .iter()
            .position(|favorite| favorite.matches(connection_id, &bucket, &prefix));
        let previous = self.profile.favorites.clone();
        match existing {
            Some(index) => {
                self.profile.favorites.remove(index);
            }
            None => self.profile.favorites.push(Favorite {
                connection_id: connection_id.clone(),
                bucket,
                prefix,
            }),
        }
        if let Err(error) = self.persist() {
            self.profile.favorites = previous;
            return Err(error);
        }
        Ok(existing.is_none())
    }

    pub fn is_favorite(&self, connection_id: &ConnectionId, bucket: &str, prefix: &str) -> bool {
        let bucket = bucket.trim().to_ascii_lowercase();
        let prefix = normalize_favorite_prefix(prefix);
        self.profile
            .favorites
            .iter()
            .any(|favorite| favorite.matches(connection_id, &bucket, &prefix))
    }

    /// Non-interactive by contract: this only checks that the store itself is
    /// configured. It does not read any secret and cannot prompt.
    pub fn credential_store_available(&self) -> bool {
        self.credentials.is_available()
    }

    pub fn credential_backend(&self) -> &'static str {
        self.credentials.backend_name()
    }

    /// Check whether a secret is saved for an access key ID. This performs a
    /// keychain read, so call it off the GUI thread and treat a prompt/denial
    /// like any other credential error. The secret value is zeroized and not
    /// returned.
    pub fn credential_present(&self, access_key_id: &str) -> Result<bool, CredentialError> {
        Ok(self
            .credentials
            .load(access_key_id)?
            .is_some_and(|secret| !secret.is_empty()))
    }

    fn index_of(&self, id: &ConnectionId) -> Option<usize> {
        self.profile
            .connections
            .iter()
            .position(|connection| &connection.id == id)
    }

    fn unique_connection_id(&self) -> ConnectionId {
        loop {
            let id = ConnectionId::generate();
            if self.index_of(&id).is_none() {
                return id;
            }
        }
    }

    fn access_key_is_referenced(&self, access_key_id: &str) -> bool {
        self.profile
            .connections
            .iter()
            .any(|connection| connection.access_key_id == access_key_id)
    }

    fn replace_secret(
        &self,
        access_key_id: &str,
        secret: &SecretString,
    ) -> Result<SecretRollback, ConnectionsError> {
        let previous = self.credentials.load(access_key_id)?;
        self.credentials.save(access_key_id, secret)?;
        Ok(SecretRollback {
            access_key_id: access_key_id.to_owned(),
            previous,
        })
    }

    fn rollback_secret_or_wrap<T>(
        &self,
        secret_rollback: Option<SecretRollback>,
        save_error: ConnectionsError,
    ) -> Result<T, ConnectionsError> {
        if let Some(secret_rollback) = secret_rollback {
            if let Err(rollback) = self.restore_secret(&secret_rollback) {
                return Err(ConnectionsError::SaveAndRollback {
                    save: save_error.to_string(),
                    rollback: rollback.to_string(),
                });
            }
        }
        Err(save_error)
    }

    fn restore_secret(&self, rollback: &SecretRollback) -> Result<(), CredentialError> {
        match &rollback.previous {
            Some(previous) => self.credentials.save(&rollback.access_key_id, previous),
            None => {
                self.credentials.delete(&rollback.access_key_id)?;
                Ok(())
            }
        }
    }

    fn prune_favorites(&mut self, connection: &Connection) {
        let connection_id = connection.id.clone();
        let bucket_names: Vec<&str> = connection
            .buckets
            .iter()
            .map(|bucket| bucket.name.as_str())
            .collect();
        self.profile.favorites.retain(|favorite| {
            favorite.connection_id != connection_id
                || bucket_names.contains(&favorite.bucket.as_str())
        });
    }

    fn persist(&self) -> Result<(), ConnectionsError> {
        self.store.save(&self.profile)?;
        Ok(())
    }
}

fn load_profile(store: &dyn ConnectionsStore) -> (ConnectionsProfile, LoadOutcome) {
    match store.load() {
        Ok(None) => (ConnectionsProfile::default(), LoadOutcome::Missing),
        Ok(Some(profile)) => {
            if profile.profile_version != PROFILE_VERSION {
                return (
                    ConnectionsProfile::default(),
                    LoadOutcome::Reset {
                        reason: format!(
                            "profile version {} is unsupported; expected {PROFILE_VERSION}",
                            profile.profile_version
                        ),
                    },
                );
            }
            let profile = profile.normalized();
            match profile.validate() {
                Ok(()) => (profile, LoadOutcome::Loaded),
                Err(issues) => (
                    ConnectionsProfile::default(),
                    LoadOutcome::Reset {
                        reason: summarize_issues(&issues),
                    },
                ),
            }
        }
        Err(error) => (
            ConnectionsProfile::default(),
            LoadOutcome::Reset {
                reason: error.to_string(),
            },
        ),
    }
}

fn summarize_issues(issues: &[ConnectionsIssue]) -> String {
    let mut summary = format!("{} invalid field(s)", issues.len());
    if let Some(first) = issues.first() {
        summary.push_str(": ");
        summary.push_str(&first.message);
    }
    summary
}

fn normalize_secret(secret: SecretString) -> Result<SecretString, ConnectionsError> {
    let trimmed = secret.expose_secret().trim();
    if trimmed.is_empty() {
        Err(ConnectionsError::EmptySecret)
    } else {
        Ok(SecretString::new(trimmed.to_owned()))
    }
}

#[cfg(test)]
mod tests;
