// SPDX-License-Identifier: Apache-2.0
//! Read-only local folder inventory.
//!
//! Scanning is deliberately local and does not talk to OSS. It exists so the
//! front end can show real file counts, byte totals, multipart counts and a
//! paper request-fee estimate before a transfer backend is connected.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use thiserror::Error;
use walkdir::WalkDir;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedFile {
    pub id: u64,
    pub absolute_path: PathBuf,
    /// Relative path using `/` separators.
    pub relative_path: String,
    /// Prefix-adjusted object key.
    pub key: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanOutcome {
    pub files: Vec<ScannedFile>,
    pub skipped_nonmatching: u64,
    pub skipped_non_file: u64,
    pub read_errors: u64,
}

impl ScanOutcome {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size_bytes).sum()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanProgress {
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("scan root is not a directory: {0}")]
    InvalidRoot(String),
    #[error("invalid prefix: {0}")]
    InvalidPrefix(String),
    #[error("invalid extension list: {0}")]
    InvalidExtensions(String),
    #[error("non-UTF-8 path cannot be represented as an object key: {0}")]
    NonUtf8Path(String),
    #[error("two local files map to the same object key: {0}")]
    DuplicateKey(String),
    #[error("could not read the directory tree: {0}")]
    Walk(String),
}

#[derive(Clone, Debug)]
pub struct ScanRequest {
    pub root: PathBuf,
    pub prefix: String,
    pub extensions: Vec<String>,
}

/// Walk `root` without following symlinks. Only regular files whose extension
/// is in the configured allowlist are returned. Results are sorted by key and
/// assigned stable, monotonically increasing IDs.
pub fn scan_folder(
    request: &ScanRequest,
    mut progress: impl FnMut(ScanProgress),
) -> Result<ScanOutcome, ScanError> {
    if !request.root.is_dir() {
        return Err(ScanError::InvalidRoot(request.root.display().to_string()));
    }
    let prefix = normalize_prefix(&request.prefix)?;
    let extensions = normalize_extensions(&request.extensions)?;

    let mut entries = BTreeMap::<String, (PathBuf, String, u64)>::new();
    let mut skipped_nonmatching = 0_u64;
    let mut skipped_non_file = 0_u64;
    let mut read_errors = 0_u64;
    let walker = WalkDir::new(&request.root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();

    for item in walker {
        let item = match item {
            Ok(item) => item,
            Err(_) => {
                read_errors += 1;
                continue;
            }
        };
        let file_type = item.file_type();
        if !file_type.is_file() {
            if file_type.is_symlink() {
                skipped_non_file += 1;
            }
            continue;
        }
        let path = item.path();
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.to_ascii_lowercase());
        let Some(extension) = extension else {
            skipped_nonmatching += 1;
            continue;
        };
        if !extensions.contains(&extension) {
            skipped_nonmatching += 1;
            continue;
        }
        let relative = path
            .strip_prefix(&request.root)
            .map_err(|_| ScanError::InvalidRoot(request.root.display().to_string()))?;
        let relative_path = relative
            .components()
            .map(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| ScanError::NonUtf8Path(path.display().to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?
            .join("/");
        let key = if prefix.is_empty() {
            relative_path.clone()
        } else {
            format!("{prefix}{relative_path}")
        };
        let metadata = match item.metadata() {
            Ok(metadata) => metadata,
            Err(_) => {
                read_errors += 1;
                continue;
            }
        };
        if entries
            .insert(
                key.clone(),
                (path.to_path_buf(), relative_path, metadata.len()),
            )
            .is_some()
        {
            return Err(ScanError::DuplicateKey(key));
        }

        if entries.len() % 128 == 0 {
            let bytes = entries.values().map(|(_, _, size)| *size).sum();
            progress(ScanProgress {
                files: entries.len() as u64,
                bytes,
            });
        }
    }

    let mut files = Vec::with_capacity(entries.len());
    let mut bytes_seen = 0_u64;
    for (index, (key, (absolute_path, relative_path, size_bytes))) in
        entries.into_iter().enumerate()
    {
        files.push(ScannedFile {
            id: index as u64 + 1,
            absolute_path,
            relative_path,
            key,
            size_bytes,
        });
        bytes_seen += size_bytes;
    }
    progress(ScanProgress {
        files: files.len() as u64,
        bytes: bytes_seen,
    });
    Ok(ScanOutcome {
        files,
        skipped_nonmatching,
        skipped_non_file,
        read_errors,
    })
}

fn normalize_prefix(prefix: &str) -> Result<String, ScanError> {
    let trimmed = prefix.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ScanError::InvalidPrefix(prefix.to_owned()));
        }
    }
    Ok(format!("{trimmed}/"))
}

fn normalize_extensions(extensions: &[String]) -> Result<BTreeSet<String>, ScanError> {
    let mut normalized = BTreeSet::new();
    for extension in extensions {
        for part in extension.split(|character: char| {
            character == ',' || character == ';' || character.is_whitespace()
        }) {
            let part = part.trim().trim_start_matches('.').to_ascii_lowercase();
            if part.is_empty() {
                continue;
            }
            if part.contains(['/', '\\', '\0']) {
                return Err(ScanError::InvalidExtensions(extension.to_owned()));
            }
            normalized.insert(part);
        }
    }
    if normalized.is_empty() {
        return Err(ScanError::InvalidExtensions(
            "at least one extension is required".to_owned(),
        ));
    }
    Ok(normalized)
}

pub fn is_valid_prefix(prefix: &str) -> bool {
    normalize_prefix(prefix).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::Path;

    fn write_file(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = fs::File::create(path).unwrap();
        file.write_all(&vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn scans_extensions_case_insensitively_and_sorts_keys() {
        let directory = tempfile::tempdir().unwrap();
        write_file(&directory.path().join("z.JPG"), 3);
        write_file(&directory.path().join("raw/a.arw"), 4);
        write_file(&directory.path().join("raw/notes.txt"), 5);
        write_file(&directory.path().join("sub/b.DNG"), 7);
        let request = ScanRequest {
            root: directory.path().to_path_buf(),
            prefix: "/photos/".to_owned(),
            extensions: vec!["jpg".into(), ".dng".into(), "arw".into()],
        };
        let mut observed = ScanProgress::default();
        let outcome = scan_folder(&request, |progress| observed = progress).unwrap();
        let keys: Vec<&str> = outcome.files.iter().map(|file| file.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["photos/raw/a.arw", "photos/sub/b.DNG", "photos/z.JPG"]
        );
        assert_eq!(outcome.files[0].id, 1);
        assert_eq!(outcome.files[0].size_bytes, 4);
        assert_eq!(outcome.total_bytes(), 14);
        assert_eq!(outcome.skipped_nonmatching, 1);
        assert_eq!(observed.files, 3);
        assert_eq!(observed.bytes, 14);
    }

    #[test]
    fn empty_prefix_keeps_relative_key() {
        let directory = tempfile::tempdir().unwrap();
        write_file(&directory.path().join("one.jpg"), 2);
        let request = ScanRequest {
            root: directory.path().to_path_buf(),
            prefix: String::new(),
            extensions: vec!["jpg".into()],
        };
        let outcome = scan_folder(&request, |_| {}).unwrap();
        assert_eq!(outcome.files[0].key, "one.jpg");
    }

    #[test]
    fn rejects_invalid_root_and_extension_list() {
        let missing = ScanRequest {
            root: PathBuf::from("/definitely/not/present/objport"),
            prefix: String::new(),
            extensions: vec!["jpg".into()],
        };
        assert!(matches!(
            scan_folder(&missing, |_| {}),
            Err(ScanError::InvalidRoot(_))
        ));

        let directory = tempfile::tempdir().unwrap();
        let invalid = ScanRequest {
            root: directory.path().to_path_buf(),
            prefix: String::new(),
            extensions: Vec::new(),
        };
        assert!(matches!(
            scan_folder(&invalid, |_| {}),
            Err(ScanError::InvalidExtensions(_))
        ));
    }

    #[test]
    fn rejects_prefix_with_parent_segment() {
        let directory = tempfile::tempdir().unwrap();
        let request = ScanRequest {
            root: directory.path().to_path_buf(),
            prefix: "photos/../raw".to_owned(),
            extensions: vec!["jpg".into()],
        };
        assert!(matches!(
            scan_folder(&request, |_| {}),
            Err(ScanError::InvalidPrefix(_))
        ));
        assert!(!is_valid_prefix("../raw"));
        assert!(is_valid_prefix("raw/"));
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write_file(&outside.path().join("outside.jpg"), 1);
        symlink(outside.path(), directory.path().join("linked")).unwrap();
        write_file(&directory.path().join("inside.jpg"), 2);
        let request = ScanRequest {
            root: directory.path().to_path_buf(),
            prefix: String::new(),
            extensions: vec!["jpg".into()],
        };
        let outcome = scan_folder(&request, |_| {}).unwrap();
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.files[0].key, "inside.jpg");
        assert_eq!(outcome.skipped_non_file, 1);
    }
}
