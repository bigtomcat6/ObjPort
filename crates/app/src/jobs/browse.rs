// SPDX-License-Identifier: Apache-2.0
//! Provider-neutral browse view models and action key rules.
//!
//! The transport trait is `objport_core::browser::BrowseStorage`; this module
//! only defines the row/capability shapes the dialogs need and the exact
//! conversions from core's `ObjectEntry`/`ObjectDetails`/`RestoreState`. It
//! never constructs a cloud request and never reads a credential.

use std::path::{Component, Path, PathBuf};

use objport_core::browser::{
    BrowseError, BrowseErrorKind, ObjectDetails, ObjectEntry, RestorePriority,
    RestoreState as CoreRestoreState,
};
use objport_core::{StorageClass, Target};

pub use objport_core::browser::{BrowseStorage, BrowseStorageHandle};

/// One listed object or folder in the dialog's view. Folder keys always end
/// with `/`; object keys never do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowseObject {
    pub key: String,
    pub size: u64,
    pub class: StorageClass,
    pub last_modified: Option<String>,
    pub etag: Option<String>,
    pub restore: RestoreState,
    /// Provider SHA-256 metadata, when reported by HEAD.
    pub sha256: Option<String>,
    pub is_folder: bool,
}

impl BrowseObject {
    pub fn from_entry(entry: ObjectEntry) -> Self {
        Self {
            restore: restore_from_core(entry.restore.as_ref(), entry.storage_class),
            key: entry.key.as_str().to_owned(),
            size: entry.size,
            class: entry.storage_class,
            last_modified: entry.last_modified,
            etag: entry.etag,
            sha256: None,
            is_folder: entry.key.is_folder_marker(),
        }
    }

    pub fn from_details(details: ObjectDetails) -> Self {
        Self {
            restore: restore_from_core(details.restore.as_ref(), details.storage_class),
            key: details.key.as_str().to_owned(),
            size: details.size,
            class: details.storage_class,
            last_modified: details.last_modified,
            etag: details.etag,
            sha256: details.sha256.map(|checksum| checksum.value().to_owned()),
            is_folder: false,
        }
    }

    pub fn folder(prefix: &str) -> Self {
        let key = if prefix.ends_with('/') {
            prefix.to_owned()
        } else {
            format!("{prefix}/")
        };
        Self {
            key,
            size: 0,
            class: StorageClass::Standard,
            last_modified: None,
            etag: None,
            restore: RestoreState::NotApplicable,
            sha256: None,
            is_folder: true,
        }
    }

    pub fn is_restore_needed(&self) -> bool {
        matches!(self.restore, RestoreState::NotRestored) && is_archive_class(self.class)
    }

    pub fn name(&self) -> &str {
        let trimmed = self.key.trim_end_matches('/');
        trimmed.rsplit('/').next().unwrap_or(trimmed)
    }
}

/// Storage classes that require a restore before their bytes can be read.
pub fn is_archive_class(class: StorageClass) -> bool {
    matches!(
        class,
        StorageClass::Archive | StorageClass::ColdArchive | StorageClass::DeepColdArchive
    )
}

/// Dialog-facing restore state. Core reduces provider responses to
/// `Pending`/`Ready`/`Unrestored`; this view retains a class-specific
/// not-applicable marker and an explicit unknown state for legacy UI rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreState {
    NotApplicable,
    NotRestored,
    InProgress {
        mode: String,
        expires_at: Option<u64>,
    },
    Restored {
        expires_at: Option<u64>,
    },
    Unknown(String),
}

pub fn restore_from_core(state: Option<&CoreRestoreState>, class: StorageClass) -> RestoreState {
    match state {
        Some(CoreRestoreState::Pending) => RestoreState::InProgress {
            mode: "provider-reported".to_owned(),
            expires_at: None,
        },
        Some(CoreRestoreState::Ready { .. }) => RestoreState::Restored { expires_at: None },
        Some(CoreRestoreState::Unrestored) => RestoreState::NotRestored,
        None if is_archive_class(class) => RestoreState::NotRestored,
        None => RestoreState::NotApplicable,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreMode {
    /// Provider high-priority restore. OSS calls this Expedited for cold
    /// classes; Archive has no tier and uses Standard.
    Expedited,
    Standard,
    Bulk,
}

impl RestoreMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expedited => "Expedited",
            Self::Standard => "Standard",
            Self::Bulk => "Bulk",
        }
    }

    pub const fn to_priority(self) -> RestorePriority {
        match self {
            Self::Expedited => RestorePriority::High,
            Self::Standard => RestorePriority::Standard,
            Self::Bulk => RestorePriority::Bulk,
        }
    }
}

/// Static adapter capabilities used by the dialogs. The core browse trait does
/// not advertise a capability method, so the shell passes the adapter's
/// capability set into [`crate::jobs::JobQueueOptions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowseCapabilities {
    pub list_objects: bool,
    pub delete_objects: bool,
    pub batch_delete: bool,
    pub create_folder: bool,
    pub restore: bool,
    pub change_class: bool,
    pub fragments: bool,
    pub download_sha256: bool,
    pub ranged_download: bool,
    pub download: bool,
    pub change_classes: Vec<StorageClass>,
    pub direct_classes: Vec<StorageClass>,
    pub max_change_class_bytes: Option<u64>,
    pub restore_classes: Vec<StorageClass>,
}

impl BrowseCapabilities {
    pub fn conservative() -> Self {
        Self {
            list_objects: true,
            delete_objects: true,
            batch_delete: true,
            create_folder: true,
            restore: true,
            change_class: true,
            fragments: true,
            download_sha256: true,
            ranged_download: true,
            download: true,
            change_classes: vec![
                StorageClass::Standard,
                StorageClass::Ia,
                StorageClass::Archive,
                StorageClass::ColdArchive,
                StorageClass::DeepColdArchive,
            ],
            direct_classes: vec![StorageClass::Standard],
            max_change_class_bytes: Some(crate::settings::ARCHIVE_COPY_MAX_BYTES),
            restore_classes: vec![
                StorageClass::Archive,
                StorageClass::ColdArchive,
                StorageClass::DeepColdArchive,
            ],
        }
    }

    pub fn can_restore_class(&self, class: StorageClass) -> bool {
        self.restore && self.restore_classes.contains(&class)
    }

    pub fn can_change_to(&self, class: StorageClass) -> bool {
        self.change_class && self.change_classes.contains(&class)
    }

    /// Convert the OSS adapter's static browse capabilities into the dialog
    /// shape. This keeps the jobs layer provider-neutral for every other
    /// adapter and gives the shell one exact conversion point.
    pub fn from_oss(capabilities: &objport_oss::OssBrowseCapabilities) -> Self {
        Self {
            list_objects: capabilities.list_objects,
            delete_objects: capabilities.delete_objects,
            batch_delete: capabilities.batch_delete,
            create_folder: capabilities.create_folder,
            restore: capabilities.restore,
            change_class: true,
            fragments: capabilities.fragments,
            download_sha256: true,
            ranged_download: capabilities.ranged_download,
            download: capabilities.ranged_download,
            change_classes: capabilities.supported_storage_classes.to_vec(),
            direct_classes: capabilities.direct_upload_classes.to_vec(),
            max_change_class_bytes: capabilities.max_transition_bytes,
            restore_classes: capabilities.restore_classes.to_vec(),
        }
    }
}

/// Safe diagnostic fields retained from a provider error. No credential or
/// signed URL is copied here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostics {
    pub request_id: Option<String>,
    pub host_id: Option<String>,
    pub code: Option<String>,
    pub ec: Option<String>,
}

impl Diagnostics {
    pub fn empty() -> Self {
        Self {
            request_id: None,
            host_id: None,
            code: None,
            ec: None,
        }
    }

    pub fn from_browse_error(error: &BrowseError) -> Self {
        Self {
            request_id: error.request_id.clone(),
            host_id: None,
            code: Some(format!("{:?}", error.kind)),
            ec: error.error_code.clone(),
        }
    }
}

/// Map a core browse error into the queue's failure presentation. Kinds that
/// mean "already there" are conflicts, never success.
pub fn error_kind(error: &BrowseError) -> ErrorClass {
    match error.kind {
        BrowseErrorKind::NotFound => ErrorClass::Missing,
        BrowseErrorKind::AlreadyExists => ErrorClass::AlreadyExists,
        BrowseErrorKind::Unsupported => ErrorClass::Unsupported,
        BrowseErrorKind::Integrity | BrowseErrorKind::RangeInvalid => ErrorClass::Integrity,
        BrowseErrorKind::Timeout | BrowseErrorKind::Transient => ErrorClass::Transient,
        BrowseErrorKind::NotRestored => ErrorClass::NotRestored,
        BrowseErrorKind::InvalidAccessKey
        | BrowseErrorKind::SignatureMismatch
        | BrowseErrorKind::PermissionDenied
        | BrowseErrorKind::RegionMismatch(_)
        | BrowseErrorKind::Versioning
        | BrowseErrorKind::Permanent => ErrorClass::Permanent,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    Missing,
    AlreadyExists,
    Unsupported,
    Integrity,
    Transient,
    NotRestored,
    Permanent,
}

/// Validate an object key. Keys are relative, use `/`, and contain no empty,
/// `.` or `..` segment. A trailing slash is not an object key.
pub fn validate_object_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("object key is empty".into());
    }
    if key.starts_with('/') || key.ends_with('/') {
        return Err("object key must be relative and must not end with '/'".into());
    }
    if key.contains('\\') {
        return Err("object key must use '/' separators".into());
    }
    if key
        .chars()
        .any(|character| character == '\0' || character.is_control())
    {
        return Err("object key contains a control character".into());
    }
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("object key has an unsafe segment".into());
        }
    }
    Ok(())
}

/// Validate a key selected for a browse action. Folder keys may end with `/`.
pub fn validate_action_key(key: &str) -> Result<bool, String> {
    if key.ends_with('/') {
        validate_folder_key(key)?;
        Ok(true)
    } else {
        validate_object_key(key)?;
        Ok(false)
    }
}

pub fn validate_folder_key(key: &str) -> Result<(), String> {
    objport_core::ObjectKey::folder_marker(key).map(|_| ())
}

/// Build a safe relative download path from an object key under `prefix`.
/// It returns `None` when the object is outside the prefix or the relative
/// path is unsafe. Empty folders are not files and are handled by the caller.
pub fn relative_download_path(key: &str, prefix: &str) -> Option<PathBuf> {
    let relative = if prefix.is_empty() {
        key
    } else if key == prefix {
        return None;
    } else {
        key.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))?
    };
    if relative.is_empty() || relative.ends_with('/') {
        return None;
    }
    let path = Path::new(relative);
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => result.push(part),
            _ => return None,
        }
    }
    Some(result)
}

pub fn target_label(target: &Target, prefix: &str) -> String {
    if prefix.is_empty() {
        target.scope()
    } else {
        format!("{}/{}", target.scope(), prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_relative_and_traversal_is_rejected() {
        assert!(validate_object_key("photos/2024/a.jpg").is_ok());
        assert!(validate_object_key("../a.jpg").is_err());
        assert!(validate_object_key("/a.jpg").is_err());
        assert!(validate_object_key("a//b.jpg").is_err());
        assert!(validate_folder_key("photos/2024/").is_ok());
        assert!(validate_action_key("photos/2024/").unwrap());
        assert!(!validate_action_key("photos/2024/a.jpg").unwrap());
    }

    #[test]
    fn download_paths_preserve_relative_folders() {
        assert_eq!(
            relative_download_path("photos/2024/a/b.jpg", "photos/2024"),
            Some(PathBuf::from("a/b.jpg"))
        );
        assert_eq!(
            relative_download_path("photos/2024/a.jpg", "photos/2024"),
            Some(PathBuf::from("a.jpg"))
        );
        assert_eq!(relative_download_path("photos/2024", "photos/2024"), None);
        assert_eq!(relative_download_path("other/a.jpg", "photos"), None);
    }

    #[test]
    fn core_restore_state_maps_without_inventing_progress() {
        assert_eq!(
            restore_from_core(None, StorageClass::Standard),
            RestoreState::NotApplicable
        );
        assert_eq!(
            restore_from_core(None, StorageClass::DeepColdArchive),
            RestoreState::NotRestored
        );
        assert_eq!(
            restore_from_core(Some(&CoreRestoreState::Pending), StorageClass::Archive),
            RestoreState::InProgress {
                mode: "provider-reported".into(),
                expires_at: None,
            }
        );
    }
}
