use std::collections::{BTreeMap, BTreeSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::storage::ObjectKey;

/// Cheap local file identity used to reject stale part plans.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub size: u64,
    pub modified_unix_millis: u128,
}

impl FileFingerprint {
    pub fn from_metadata(metadata: &Metadata) -> Result<Self> {
        let modified = metadata.modified()?;
        let millis = modified
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::InvalidInput("file modified time predates the epoch".into()))?
            .as_millis();
        Ok(Self {
            size: metadata.len(),
            modified_unix_millis: millis,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanEntry {
    pub absolute_path: PathBuf,
    pub relative_path: String,
    pub key: ObjectKey,
    pub fingerprint: FileFingerprint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanPlan {
    pub root: PathBuf,
    pub prefix: String,
    pub entries: Vec<ScanEntry>,
    pub skipped_non_file: usize,
    pub skipped_non_raw: usize,
}

/// One regular file the user selected explicitly in the native picker.
///
/// Unlike [`ScanPlanner::scan`], an explicit selection is not subject to the
/// configured RAW extension allowlist. `relative_path` is the confirmed
/// destination under the upload prefix; no directory is walked, so sibling
/// files are never discovered or registered by this selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedFile {
    /// Absolute path of the selected regular file. Symlinks are rejected.
    pub absolute_path: PathBuf,
    /// Destination path relative to the upload prefix, using `/` separators.
    pub relative_path: String,
}

/// Validate explicitly selected files and map each to its destination key.
///
/// Only the listed files are read. Each must be an absolute path to a
/// regular file that is not a symlink; the fingerprint is taken from
/// `symlink_metadata` so a link can never be followed. Duplicate keys are a
/// hard failure rather than a silent winner.
pub(crate) fn selected_plan(prefix: &str, files: &[SelectedFile]) -> Result<ScanPlan> {
    let prefix = validate_prefix(prefix)?;
    let mut entries = Vec::with_capacity(files.len());
    let mut seen = BTreeMap::<String, PathBuf>::new();
    for file in files {
        if !file.absolute_path.is_absolute() {
            return Err(Error::InvalidInput(format!(
                "selected file path must be absolute: {}",
                file.absolute_path.display()
            )));
        }
        if file.absolute_path.to_str().is_none() {
            return Err(Error::InvalidInput(format!(
                "selected file path is not valid UTF-8: {}",
                file.absolute_path.display()
            )));
        }
        let metadata = std::fs::symlink_metadata(&file.absolute_path)?;
        if metadata.file_type().is_symlink() {
            return Err(Error::InvalidInput(format!(
                "symlinks are not followed: {}",
                file.absolute_path.display()
            )));
        }
        if !metadata.is_file() {
            return Err(Error::InvalidInput(format!(
                "selected path is not a regular file: {}",
                file.absolute_path.display()
            )));
        }
        validate_relative(&file.relative_path)?;
        let key = ObjectKey::join(&prefix, &file.relative_path).map_err(Error::InvalidInput)?;
        if let Some(existing) = seen.insert(key.as_str().to_owned(), file.absolute_path.clone()) {
            return Err(Error::InvalidInput(format!(
                "duplicate object key {:?} from {} and {}",
                key,
                existing.display(),
                file.absolute_path.display()
            )));
        }
        entries.push(ScanEntry {
            absolute_path: file.absolute_path.clone(),
            relative_path: file.relative_path.clone(),
            key,
            fingerprint: FileFingerprint::from_metadata(&metadata)?,
        });
    }
    entries.sort_by(|left, right| left.key.as_str().cmp(right.key.as_str()));
    Ok(ScanPlan {
        // A direct selection has no single scanned directory. Keep the plan
        // root empty so no caller mistakes it for a walked folder.
        root: PathBuf::new(),
        prefix,
        entries,
        skipped_non_file: 0,
        skipped_non_raw: 0,
    })
}

#[derive(Clone, Debug)]
pub struct ScanPlanner {
    raw_extensions: BTreeSet<String>,
}

impl ScanPlanner {
    /// Build a planner from configuration. Extensions are case-insensitive and
    /// may be written with or without a leading `.`.
    pub fn new<I, S>(extensions: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut raw_extensions = BTreeSet::new();
        for extension in extensions {
            let normalized = extension
                .as_ref()
                .trim()
                .trim_start_matches('.')
                .to_ascii_lowercase();
            if normalized.is_empty() || normalized.contains(['/', '\\', '\0']) {
                return Err(Error::InvalidInput(format!(
                    "invalid RAW extension: {:?}",
                    extension.as_ref()
                )));
            }
            raw_extensions.insert(normalized);
        }
        if raw_extensions.is_empty() {
            return Err(Error::InvalidInput(
                "at least one RAW extension is required".into(),
            ));
        }
        Ok(Self { raw_extensions })
    }

    pub fn raw_extensions(&self) -> impl Iterator<Item = &str> {
        self.raw_extensions.iter().map(String::as_str)
    }

    pub fn is_raw(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| self.raw_extensions.contains(&ext.to_ascii_lowercase()))
            .unwrap_or(false)
    }

    /// Walk `root`, keep only matching RAW files, and map them to relative keys
    /// under a validated `prefix`. Symlinks are never followed. The result is
    /// sorted by key for deterministic manifests and tests.
    pub fn scan(&self, root: impl AsRef<Path>, prefix: &str) -> Result<ScanPlan> {
        let root = root.as_ref();
        if !root.is_dir() {
            return Err(Error::InvalidInput(format!(
                "scan root is not a directory: {}",
                root.display()
            )));
        }
        let prefix = validate_prefix(prefix)?;

        let mut entries = Vec::new();
        let mut skipped_non_file = 0_usize;
        let mut skipped_non_raw = 0_usize;
        let walker = walkdir::WalkDir::new(root).follow_links(false).into_iter();
        for item in walker {
            let item = item.map_err(|err| Error::Local(err.into()))?;
            let file_type = item.file_type();
            if file_type.is_symlink() {
                skipped_non_file += 1;
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let path = item.path();
            if !self.is_raw(path) {
                skipped_non_raw += 1;
                continue;
            }
            let relative = path.strip_prefix(root).map_err(|_| {
                Error::InvalidInput(format!("path escaped scan root: {}", path.display()))
            })?;
            let relative_path = relative
                .components()
                .map(|component| {
                    component
                        .as_os_str()
                        .to_str()
                        .ok_or_else(|| {
                            Error::InvalidInput(format!("non-UTF-8 path: {}", path.display()))
                        })
                        .map(str::to_owned)
                })
                .collect::<Result<Vec<_>>>()?
                .join("/");
            let key = ObjectKey::join(&prefix, &relative_path).map_err(Error::InvalidInput)?;
            let metadata = std::fs::metadata(path)?;
            entries.push(ScanEntry {
                absolute_path: path.to_path_buf(),
                relative_path,
                key,
                fingerprint: FileFingerprint::from_metadata(&metadata)?,
            });
        }
        entries.sort_by(|left, right| left.key.as_str().cmp(right.key.as_str()));
        Ok(ScanPlan {
            root: root.to_path_buf(),
            prefix,
            entries,
            skipped_non_file,
            skipped_non_raw,
        })
    }

    /// Group entries by object key and reject duplicate stems. Two RAW files
    /// mapping to one key (case-insensitive filesystems, repeated extensions
    /// after normalisation) are a hard failure: an uploader must never choose
    /// a winner silently.
    pub fn unique_by_key<'a>(&self, plan: &'a ScanPlan) -> Result<BTreeMap<String, &'a ScanEntry>> {
        let mut unique = BTreeMap::new();
        for entry in &plan.entries {
            if let Some(existing) = unique.insert(entry.key.as_str().to_owned(), entry) {
                return Err(Error::InvalidInput(format!(
                    "duplicate object key {:?} from {} and {}",
                    entry.key,
                    existing.absolute_path.display(),
                    entry.absolute_path.display()
                )));
            }
        }
        Ok(unique)
    }
}

fn validate_relative(relative: &str) -> Result<()> {
    if relative.is_empty() || relative.starts_with('/') || relative.ends_with('/') {
        return Err(Error::InvalidInput(format!(
            "unsafe selected relative path: {relative:?}"
        )));
    }
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(Error::InvalidInput(format!(
                "unsafe selected relative path: {relative:?}"
            )));
        }
    }
    Ok(())
}

fn validate_prefix(prefix: &str) -> Result<String> {
    let trimmed = prefix.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.starts_with('/') {
        return Err(Error::InvalidInput(format!(
            "prefix must be relative: {prefix:?}"
        )));
    }
    ObjectKey::new(trimmed).map_err(Error::InvalidInput)?;
    Ok(trimmed.to_owned())
}
