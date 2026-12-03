// SPDX-License-Identifier: Apache-2.0
//! Non-secret application settings and their on-disk representation.
//!
//! Credentials deliberately do not live in this module. The access key secret
//! is owned by [`crate::credentials`] and survives only in the macOS Keychain.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_REGION: &str = "cn-hangzhou";
pub const DEFAULT_CONCURRENCY: u16 = 4;
pub const MAX_CONCURRENCY: u16 = 16;
pub const DEFAULT_PART_SIZE_BYTES: u64 = 8 * 1024 * 1024;
pub const MIN_PART_SIZE_BYTES: u64 = 100 * 1024;
pub const MAX_PART_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Conservative same-key `CopyObject` limit used by the UI before the core
/// performs the official check. The public OSS documentation states that a
/// same-key storage-class change must not exceed 1 GB but does not state the
/// byte boundary, so ObjPort uses the smaller decimal gigabyte value.
pub const ARCHIVE_COPY_MAX_BYTES: u64 = 1_000_000_000;

pub const DEFAULT_EXTENSIONS: &[&str] = &[
    "3fr", "arw", "cr2", "cr3", "dng", "erf", "heic", "heif", "jpeg", "jpg", "mos", "nef", "orf",
    "pef", "raf", "raw", "rw2", "sr2", "tif", "tiff", "x3f", "xmp",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    /// The access key identifier is not a secret and is persisted so the form
    /// can be restored. The matching secret never enters this struct.
    pub access_key_id: String,
    pub extensions: Vec<String>,
    pub concurrency: u16,
    pub part_size_bytes: u64,
    pub transfer_acceleration: bool,
    pub auto_archive_after_verify: bool,
    /// Named key prefix that the operator asserts is exclusively enforced by
    /// bucket policy, IAM or an equivalent external control. It is only used
    /// for archive transitions when `exclusive_prefix_enforced` is true.
    pub exclusive_prefix: String,
    /// Explicit assertion that the exclusive prefix is enforced outside this
    /// app. Without it, archive transitions are not attempted at all.
    pub exclusive_prefix_enforced: bool,
    /// Non-secret bookkeeping: the app saved a secret to the credential store
    /// and has not deleted or invalidated it since. It is never the secret
    /// itself and it does not prove the Keychain item still exists.
    pub credential_configured: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            region: DEFAULT_REGION.to_owned(),
            bucket: String::new(),
            prefix: String::new(),
            access_key_id: String::new(),
            extensions: DEFAULT_EXTENSIONS
                .iter()
                .map(|extension| (*extension).to_owned())
                .collect(),
            concurrency: DEFAULT_CONCURRENCY,
            part_size_bytes: DEFAULT_PART_SIZE_BYTES,
            transfer_acceleration: false,
            auto_archive_after_verify: false,
            exclusive_prefix: String::new(),
            exclusive_prefix_enforced: false,
            credential_configured: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsIssue {
    pub field: &'static str,
    pub message: String,
}

impl SettingsIssue {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

impl AppSettings {
    /// Normalize user input before it is stored or used to build a request.
    /// The operation is idempotent.
    pub fn normalized(mut self) -> Self {
        self.region = self.region.trim().to_ascii_lowercase();
        self.bucket = self.bucket.trim().to_ascii_lowercase();
        self.prefix = normalize_prefix(&self.prefix);
        self.exclusive_prefix = normalize_prefix(&self.exclusive_prefix);
        self.access_key_id = self.access_key_id.trim().to_owned();
        self.extensions = normalize_extensions(&self.extensions);
        self
    }

    /// Validate fields that must always be well formed before the settings file
    /// is written. Bucket and access key id may still be empty at this stage.
    pub fn validate(&self) -> Result<(), Vec<SettingsIssue>> {
        let mut issues = Vec::new();
        validate_region(&self.region, &mut issues);
        if !self.bucket.is_empty() {
            validate_bucket(&self.bucket, &mut issues);
        }
        validate_prefix(&self.prefix, &mut issues);
        if self.extensions.is_empty() {
            issues.push(SettingsIssue::new(
                "extensions",
                "Enter at least one file extension.",
            ));
        } else if let Some(invalid) = self
            .extensions
            .iter()
            .find(|extension| extension.is_empty() || extension.contains(['/', '\\', '\0', ' ']))
        {
            issues.push(SettingsIssue::new(
                "extensions",
                format!("Invalid file extension: {invalid:?}."),
            ));
        }
        if !(1..=MAX_CONCURRENCY).contains(&self.concurrency) {
            issues.push(SettingsIssue::new(
                "concurrency",
                format!("Concurrency must be between 1 and {MAX_CONCURRENCY}."),
            ));
        }
        if !(MIN_PART_SIZE_BYTES..=MAX_PART_SIZE_BYTES).contains(&self.part_size_bytes) {
            issues.push(SettingsIssue::new(
                "part_size",
                format!(
                    "Part size must be between {} MiB and {} MiB.",
                    MIN_PART_SIZE_BYTES / (1024 * 1024),
                    MAX_PART_SIZE_BYTES / (1024 * 1024)
                ),
            ));
        }
        if self.transfer_acceleration {
            issues.push(SettingsIssue::new(
                "transfer_acceleration",
                "Transfer acceleration is fixed off in this build.",
            ));
        }
        if self.exclusive_prefix.is_empty() && self.exclusive_prefix_enforced {
            issues.push(SettingsIssue::new(
                "exclusive_prefix",
                "Enter the externally enforced exclusive prefix or stop asserting enforcement.",
            ));
        }
        if self.exclusive_prefix_enforced {
            let object_prefix = self.prefix.trim_end_matches('/');
            let exclusive = self.exclusive_prefix.trim_end_matches('/');
            let inside = object_prefix == exclusive
                || object_prefix
                    .strip_prefix(exclusive)
                    .is_some_and(|rest| rest.starts_with('/'));
            if !inside {
                issues.push(SettingsIssue::new(
                    "exclusive_prefix",
                    "The object prefix must be inside the externally enforced exclusive prefix.",
                ));
            }
        }
        if self.auto_archive_after_verify && !self.exclusive_prefix_enforced {
            issues.push(SettingsIssue::new(
                "auto_archive",
                "Automatic archive requires an externally enforced exclusive prefix.",
            ));
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    /// Additional checks required before a cloud request is made.
    pub fn validate_for_remote(&self) -> Result<(), Vec<SettingsIssue>> {
        let mut issues = match self.validate() {
            Ok(()) => Vec::new(),
            Err(issues) => issues,
        };
        if self.bucket.is_empty() {
            issues.push(SettingsIssue::new("bucket", "Enter a bucket name."));
        }
        if self.access_key_id.is_empty() {
            issues.push(SettingsIssue::new(
                "access_key_id",
                "Enter an access key ID.",
            ));
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    pub fn extensions_text(&self) -> String {
        self.extensions.join(", ")
    }

    pub fn part_size_mib_text(&self) -> String {
        let mib = self.part_size_bytes as f64 / (1024.0 * 1024.0);
        if (mib.fract()).abs() < f64::EPSILON {
            format!("{mib:.0}")
        } else {
            format!("{mib:.2}")
        }
    }

    pub fn endpoint_host_preview(&self) -> String {
        if self.region.is_empty() {
            "oss-<region>.aliyuncs.com".to_owned()
        } else {
            format!("oss-{}.aliyuncs.com", self.region)
        }
    }
}

fn normalize_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim().trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}/")
    }
}

fn normalize_extensions(extensions: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for extension in extensions {
        for part in extension.split(|character: char| {
            character == ',' || character == ';' || character.is_whitespace()
        }) {
            let part = part.trim().trim_start_matches('.').to_ascii_lowercase();
            if !part.is_empty() && !normalized.contains(&part) {
                normalized.push(part);
            }
        }
    }
    normalized
}

fn validate_region(region: &str, issues: &mut Vec<SettingsIssue>) {
    if region.is_empty() {
        issues.push(SettingsIssue::new("region", "Enter an OSS region."));
    } else if !region.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
    }) {
        issues.push(SettingsIssue::new(
            "region",
            "Region may contain lowercase letters, digits and hyphens only.",
        ));
    }
}

fn validate_bucket(bucket: &str, issues: &mut Vec<SettingsIssue>) {
    let valid = (3..=63).contains(&bucket.len())
        && bucket.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
        && !bucket.starts_with('-')
        && !bucket.ends_with('-');
    if !valid {
        issues.push(SettingsIssue::new(
            "bucket",
            "Bucket names must be 3-63 lowercase letters, digits or hyphens and may not start or end with a hyphen.",
        ));
    }
}

fn validate_prefix(prefix: &str, issues: &mut Vec<SettingsIssue>) {
    if prefix.starts_with('/') {
        issues.push(SettingsIssue::new(
            "prefix",
            "Prefix must be relative and must not start with '/'.",
        ));
    }
    for segment in prefix.split('/') {
        if segment == "." || segment == ".." {
            issues.push(SettingsIssue::new(
                "prefix",
                "Prefix must not contain '.' or '..' path segments.",
            ));
            break;
        }
    }
}

pub fn parse_extensions(raw: &str) -> Result<Vec<String>, String> {
    let extensions = normalize_extensions(&[raw.to_owned()]);
    if extensions.is_empty() {
        Err("Enter at least one file extension.".to_owned())
    } else if let Some(invalid) = extensions
        .iter()
        .find(|extension| extension.contains(['/', '\\', '\0']))
    {
        Err(format!("Invalid file extension: {invalid:?}."))
    } else {
        Ok(extensions)
    }
}

pub fn parse_concurrency(raw: &str) -> Result<u16, String> {
    let value: u16 = raw
        .trim()
        .parse()
        .map_err(|_| "Enter a whole number for concurrency.".to_owned())?;
    if !(1..=MAX_CONCURRENCY).contains(&value) {
        Err(format!(
            "Concurrency must be between 1 and {MAX_CONCURRENCY}."
        ))
    } else {
        Ok(value)
    }
}

pub fn parse_part_size_mib(raw: &str) -> Result<u64, String> {
    let mib: f64 = raw
        .trim()
        .parse()
        .map_err(|_| "Enter a part size in MiB.".to_owned())?;
    if !mib.is_finite() || mib <= 0.0 {
        return Err("Enter a positive part size in MiB.".to_owned());
    }
    let bytes = (mib * 1024.0 * 1024.0).round();
    if bytes < MIN_PART_SIZE_BYTES as f64 || bytes > MAX_PART_SIZE_BYTES as f64 {
        return Err(format!(
            "Part size must be between {} MiB and {} MiB.",
            MIN_PART_SIZE_BYTES / (1024 * 1024),
            MAX_PART_SIZE_BYTES / (1024 * 1024)
        ));
    }
    Ok(bytes as u64)
}

#[derive(Debug, Error)]
pub enum SettingsStoreError {
    #[error("settings I/O error: {0}")]
    Io(String),
    #[error("settings file is not valid JSON: {0}")]
    Json(String),
    #[error("settings file contains invalid values")]
    Invalid(Vec<SettingsIssue>),
}

pub trait SettingsStore: Send + Sync + 'static {
    fn load(&self) -> Result<Option<AppSettings>, SettingsStoreError>;
    fn save(&self, settings: &AppSettings) -> Result<(), SettingsStoreError>;
}

#[derive(Clone, Debug)]
pub struct FileSettingsStore {
    path: PathBuf,
}

impl FileSettingsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl SettingsStore for FileSettingsStore {
    fn load(&self) -> Result<Option<AppSettings>, SettingsStoreError> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => {
                let settings: AppSettings = serde_json::from_str(&raw)
                    .map_err(|error| SettingsStoreError::Json(error.to_string()))?;
                let settings = settings.normalized();
                settings.validate().map_err(SettingsStoreError::Invalid)?;
                Ok(Some(settings))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(SettingsStoreError::Io(error.to_string())),
        }
    }

    fn save(&self, settings: &AppSettings) -> Result<(), SettingsStoreError> {
        let settings = settings.clone().normalized();
        settings.validate().map_err(SettingsStoreError::Invalid)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| SettingsStoreError::Io(error.to_string()))?;
        }
        let raw = serde_json::to_string_pretty(&settings)
            .map_err(|error| SettingsStoreError::Json(error.to_string()))?;
        let temporary = self.path.with_extension("json.tmp");
        {
            let mut file = fs::File::create(&temporary)
                .map_err(|error| SettingsStoreError::Io(error.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            file.write_all(raw.as_bytes())
                .map_err(|error| SettingsStoreError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| SettingsStoreError::Io(error.to_string()))?;
        }
        fs::rename(&temporary, &self.path)
            .map_err(|error| SettingsStoreError::Io(error.to_string()))?;
        Ok(())
    }
}

pub fn default_settings_path() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Library/Application Support/ObjPort"))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_project_policy() {
        let settings = AppSettings::default();
        assert_eq!(settings.region, DEFAULT_REGION);
        assert_eq!(settings.concurrency, 4);
        assert_eq!(settings.part_size_bytes, 8 * 1024 * 1024);
        assert!(!settings.transfer_acceleration);
        assert!(!settings.auto_archive_after_verify);
        assert!(settings.extensions.iter().any(|ext| ext == "arw"));
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn normalization_and_validation() {
        let settings = AppSettings {
            region: " CN-HANGZHOU ".into(),
            bucket: " Photos-Archive ".into(),
            prefix: "/raw/".into(),
            access_key_id: " LTAI-test ".into(),
            extensions: vec![" .JPG ".into(), "raw, DNG".into(), "jpg".into()],
            concurrency: 4,
            part_size_bytes: 8 * 1024 * 1024,
            transfer_acceleration: false,
            auto_archive_after_verify: false,
            exclusive_prefix: String::new(),
            exclusive_prefix_enforced: false,
            credential_configured: false,
        }
        .normalized();
        assert_eq!(settings.region, "cn-hangzhou");
        assert_eq!(settings.bucket, "photos-archive");
        assert_eq!(settings.prefix, "raw/");
        assert_eq!(settings.access_key_id, "LTAI-test");
        assert_eq!(settings.extensions, vec!["jpg", "raw", "dng"]);
        assert_eq!(settings.extensions_text(), "jpg, raw, dng");
        assert_eq!(
            settings.endpoint_host_preview(),
            "oss-cn-hangzhou.aliyuncs.com"
        );
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn rejects_invalid_values() {
        let settings = AppSettings {
            region: String::new(),
            bucket: "-bad".into(),
            concurrency: 0,
            part_size_bytes: 1024,
            extensions: Vec::new(),
            ..Default::default()
        };
        let issues = settings.validate().unwrap_err();
        let fields: Vec<&str> = issues.iter().map(|issue| issue.field).collect();
        assert!(fields.contains(&"region"));
        assert!(fields.contains(&"bucket"));
        assert!(fields.contains(&"concurrency"));
        assert!(fields.contains(&"part_size"));
        assert!(fields.contains(&"extensions"));
    }

    #[test]
    fn transfer_acceleration_is_fixed_off_in_this_build() {
        let settings = AppSettings {
            transfer_acceleration: true,
            ..Default::default()
        };
        let issues = settings.validate().unwrap_err();
        assert!(issues
            .iter()
            .any(|issue| issue.field == "transfer_acceleration"));
    }

    #[test]
    fn remote_validation_requires_bucket_and_key_id() {
        let settings = AppSettings::default();
        let issues = settings.validate_for_remote().unwrap_err();
        assert!(issues.iter().any(|issue| issue.field == "bucket"));
        assert!(issues.iter().any(|issue| issue.field == "access_key_id"));
    }

    #[test]
    fn parses_user_fields() {
        assert_eq!(parse_concurrency(" 3 ").unwrap(), 3);
        assert!(parse_concurrency("0").is_err());
        assert!(parse_concurrency("17").is_err());
        assert_eq!(parse_part_size_mib("8").unwrap(), 8 * 1024 * 1024);
        assert_eq!(
            parse_part_size_mib("8.5").unwrap(),
            (8.5 * 1024.0 * 1024.0) as u64
        );
        assert!(parse_part_size_mib("0.01").is_err());
        assert_eq!(
            parse_extensions(".JPG, raw; dng  ").unwrap(),
            vec!["jpg", "raw", "dng"]
        );
        assert!(parse_extensions(" , ").is_err());
    }

    #[test]
    fn settings_round_trip_contains_no_secret() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let store = FileSettingsStore::new(&path);
        assert!(store.load().unwrap().is_none());

        let settings = AppSettings {
            bucket: "photos".into(),
            prefix: "photos/raw".into(),
            access_key_id: "LTAI-identifier".into(),
            auto_archive_after_verify: true,
            exclusive_prefix: "photos".into(),
            exclusive_prefix_enforced: true,
            ..Default::default()
        };
        store.save(&settings).unwrap();

        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded, settings.normalized());

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("access_key_id"));
        assert!(!raw.contains("secret"));
        assert!(!raw.contains("password"));
    }

    #[test]
    fn malformed_settings_fail_without_being_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, "{not json").unwrap();
        let store = FileSettingsStore::new(&path);
        assert!(matches!(store.load(), Err(SettingsStoreError::Json(_))));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }
}
