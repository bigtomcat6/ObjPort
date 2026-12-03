// SPDX-License-Identifier: Apache-2.0
//! Deterministic local scan for native-picker file and folder selections.
//!
//! This scan is intentionally format-agnostic: every regular file is included,
//! not only the configured RAW extensions. It is used for local inventory and
//! for building the confirmed object list that the upload queue and download
//! destination policy consume.
//!
//! Folder selections contribute paths relative to the selected folder. File
//! selections contribute their file name. The same relative key reached twice
//! has exactly two outcomes: skip the later file or rename it with a numeric
//! suffix. Nothing is overwritten, and the source filesystem is never mutated.
//! Symlinks are never followed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use walkdir::WalkDir;

use objport_core::ObjectKey;

use crate::jobs::error::JobError;

const DEFAULT_MAX_FILES: usize = 200_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DuplicatePolicy {
    /// Keep the first key and skip every later collision.
    #[default]
    Skip,
    /// Keep the first key and rename later collisions with ` (n)`.
    Rename,
}

impl DuplicatePolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Skip => "Skip duplicates",
            Self::Rename => "Rename duplicates",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalScanRequest {
    /// Native-picker paths. A directory is walked recursively; a file is added
    /// by name. Duplicate path selections are scanned once.
    pub paths: Vec<PathBuf>,
    /// Object-key prefix applied to every selected relative path. It is
    /// normalized to have no leading or trailing slash.
    pub prefix: String,
    pub duplicate_policy: DuplicatePolicy,
    /// Include dotfiles and files under dot-directories when walking a
    /// selected folder. Off by default so a folder selection does not sweep
    /// up `.DS_Store`. A file picked directly is always included regardless of
    /// this flag.
    pub include_hidden: bool,
    pub max_files: usize,
}

impl Default for LocalScanRequest {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            prefix: String::new(),
            duplicate_policy: DuplicatePolicy::Skip,
            include_hidden: false,
            max_files: DEFAULT_MAX_FILES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalFile {
    pub source_path: PathBuf,
    pub relative_path: String,
    pub key: ObjectKey,
    pub size_bytes: u64,
    pub modified_unix_millis: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalScanSkip {
    pub path: Option<PathBuf>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalDuplicate {
    pub source_path: PathBuf,
    /// The key that collided with an earlier selected file.
    pub collided_key: String,
    /// The final key after the selected policy, or `None` when skipped.
    pub resolved_key: Option<String>,
    pub policy: DuplicatePolicy,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalScanResult {
    pub files: Vec<LocalFile>,
    pub duplicates: Vec<LocalDuplicate>,
    pub skipped: Vec<LocalScanSkip>,
    pub total_bytes: u64,
}

impl LocalScanResult {
    pub fn keys(&self) -> Vec<ObjectKey> {
        self.files.iter().map(|file| file.key.clone()).collect()
    }
}

pub fn scan_local(request: &LocalScanRequest) -> Result<LocalScanResult, JobError> {
    if request.paths.is_empty() {
        return Err(JobError::InvalidInput(
            "select at least one file or folder".into(),
        ));
    }
    let prefix = crate::jobs::scope::normalize_prefix(request.prefix.trim_start_matches('/'))?;
    let max_files = if request.max_files == 0 {
        DEFAULT_MAX_FILES
    } else {
        request.max_files
    };

    let mut result = LocalScanResult::default();
    let mut used_keys = BTreeMap::<String, PathBuf>::new();
    let mut selected_paths = BTreeSet::<PathBuf>::new();
    let mut candidates = Vec::<Candidate>::new();

    for selected in &request.paths {
        let metadata = match fs::symlink_metadata(selected) {
            Ok(metadata) => metadata,
            Err(_) => {
                result.skipped.push(LocalScanSkip {
                    path: Some(selected.clone()),
                    reason: "selection could not be read".to_owned(),
                });
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            result.skipped.push(LocalScanSkip {
                path: Some(selected.clone()),
                reason: "symlinks are not followed".to_owned(),
            });
            continue;
        }
        let absolute = absolute_path(selected)?;
        if !selected_paths.insert(absolute.clone()) {
            continue;
        }
        if metadata.is_dir() {
            scan_directory(
                &absolute,
                request.include_hidden,
                &mut result,
                &mut candidates,
            )?;
        } else if metadata.is_file() {
            let name = absolute
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    JobError::InvalidInput(format!("non-UTF-8 file name: {}", absolute.display()))
                })?;
            // An explicitly picked file is always part of the selection, even
            // when its name starts with a dot. `include_hidden` only governs
            // recursive folder walks, so a folder pick does not sweep up
            // `.DS_Store` while a direct pick of `.env` still uploads.
            candidates.push(candidate(absolute.clone(), name.to_owned())?);
        } else {
            result.skipped.push(LocalScanSkip {
                path: Some(absolute),
                reason: "not a regular file or folder".to_owned(),
            });
        }
    }

    if candidates.len() > max_files {
        return Err(JobError::InvalidInput(format!(
            "selection has {} files, above the {max_files} file limit",
            candidates.len()
        )));
    }

    // Directory walk order and file-name order are deterministic; the final
    // sort makes file selection order irrelevant as well.
    candidates.sort_by(|left, right| {
        left.relative
            .cmp(&right.relative)
            .then_with(|| left.source.cmp(&right.source))
    });

    let mut resolved = BTreeMap::<String, Candidate>::new();
    for candidate in candidates {
        let base_key = join_key(&prefix, &candidate.relative)?;
        let key_text = base_key.as_str().to_owned();
        match resolved.get(&key_text) {
            None => {
                resolved.insert(key_text.clone(), candidate);
                used_keys.insert(key_text, PathBuf::new());
            }
            Some(_existing) => match request.duplicate_policy {
                DuplicatePolicy::Skip => result.duplicates.push(LocalDuplicate {
                    source_path: candidate.source.clone(),
                    collided_key: key_text.clone(),
                    resolved_key: None,
                    policy: DuplicatePolicy::Skip,
                }),
                DuplicatePolicy::Rename => {
                    let renamed_relative =
                        unique_relative(&candidate.relative, &prefix, &resolved)?;
                    let renamed_key = join_key(&prefix, &renamed_relative)?;
                    let renamed_text = renamed_key.as_str().to_owned();
                    result.duplicates.push(LocalDuplicate {
                        source_path: candidate.source.clone(),
                        collided_key: key_text.clone(),
                        resolved_key: Some(renamed_text.clone()),
                        policy: DuplicatePolicy::Rename,
                    });
                    resolved.insert(
                        renamed_text.clone(),
                        Candidate {
                            relative: renamed_relative,
                            ..candidate
                        },
                    );
                    used_keys.insert(renamed_text, PathBuf::new());
                }
            },
        }
        if resolved.len() > max_files {
            return Err(JobError::InvalidInput(format!(
                "selection has more than {max_files} unique keys"
            )));
        }
    }

    for (_key, candidate) in resolved {
        let metadata = match fs::metadata(&candidate.source) {
            Ok(metadata) => metadata,
            Err(_) => {
                result.skipped.push(LocalScanSkip {
                    path: Some(candidate.source),
                    reason: "file changed during scan".to_owned(),
                });
                continue;
            }
        };
        let relative_path = candidate.relative.clone();
        let key = join_key(&prefix, &relative_path)?;
        if !metadata.is_file() {
            result.skipped.push(LocalScanSkip {
                path: Some(candidate.source),
                reason: "not a regular file".to_owned(),
            });
            continue;
        }
        let modified_unix_millis = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis())
            .unwrap_or_default();
        result.total_bytes = result.total_bytes.saturating_add(metadata.len());
        result.files.push(LocalFile {
            source_path: candidate.source,
            relative_path,
            key,
            size_bytes: metadata.len(),
            modified_unix_millis,
        });
    }
    result
        .files
        .sort_by(|left, right| left.key.as_str().cmp(right.key.as_str()));
    Ok(result)
}

#[derive(Clone, Debug)]
struct Candidate {
    source: PathBuf,
    relative: String,
}

fn candidate(source: PathBuf, relative: String) -> Result<Candidate, JobError> {
    validate_relative(&relative)?;
    Ok(Candidate { source, relative })
}

fn scan_directory(
    root: &Path,
    include_hidden: bool,
    result: &mut LocalScanResult,
    candidates: &mut Vec<Candidate>,
) -> Result<(), JobError> {
    let walker = WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    for item in walker {
        let item = match item {
            Ok(item) => item,
            Err(_) => {
                result.skipped.push(LocalScanSkip {
                    path: None,
                    reason: "directory entry could not be read".to_owned(),
                });
                continue;
            }
        };
        let file_type = item.file_type();
        if file_type.is_symlink() {
            result.skipped.push(LocalScanSkip {
                path: Some(item.path().to_path_buf()),
                reason: "symlinks are not followed".to_owned(),
            });
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let path = item.path();
        let relative = match path.strip_prefix(root) {
            Ok(relative) => relative,
            Err(_) => continue,
        };
        let relative = relative
            .components()
            .map(|component| match component {
                Component::Normal(part) => part.to_str().map(str::to_owned),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| JobError::InvalidInput(format!("non-UTF-8 path: {}", path.display())))?;
        if relative.is_empty() {
            continue;
        }
        let relative = relative.join("/");
        if !include_hidden && is_hidden_relative(&relative) {
            result.skipped.push(LocalScanSkip {
                path: Some(path.to_path_buf()),
                reason: "hidden file".to_owned(),
            });
            continue;
        }
        candidates.push(candidate(path.to_path_buf(), relative)?);
    }
    Ok(())
}

fn unique_relative(
    relative: &str,
    prefix: &str,
    resolved: &BTreeMap<String, Candidate>,
) -> Result<String, JobError> {
    let (stem, extension) = split_extension(relative);
    for number in 1..=u32::MAX {
        let proposed = if extension.is_empty() {
            format!("{stem} ({number})")
        } else {
            format!("{stem} ({number}).{extension}")
        };
        let key = join_key(prefix, &proposed)?;
        if !resolved.contains_key(key.as_str()) {
            return Ok(proposed);
        }
    }
    Err(JobError::InvalidInput(format!(
        "could not rename duplicate {relative:?}"
    )))
}

fn split_extension(relative: &str) -> (&str, &str) {
    match relative.rsplit_once('.') {
        Some((stem, extension)) if !stem.ends_with('/') => (stem, extension),
        _ => (relative, ""),
    }
}

fn join_key(prefix: &str, relative: &str) -> Result<ObjectKey, JobError> {
    ObjectKey::join(prefix, relative).map_err(JobError::InvalidInput)
}

fn validate_relative(relative: &str) -> Result<(), JobError> {
    if relative.is_empty() || relative.starts_with('/') || relative.ends_with('/') {
        return Err(JobError::InvalidInput(format!(
            "unsafe relative path: {relative:?}"
        )));
    }
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(JobError::InvalidInput(format!(
                "unsafe relative path: {relative:?}"
            )));
        }
    }
    Ok(())
}

fn absolute_path(path: &Path) -> Result<PathBuf, JobError> {
    fs::canonicalize(path).map_err(|error| {
        JobError::InvalidInput(format!("could not resolve {}: {error}", path.display()))
    })
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

fn is_hidden_relative(relative: &str) -> bool {
    relative.split('/').any(is_hidden_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = fs::File::create(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    #[test]
    fn scans_files_and_folders_in_all_formats() {
        let temp = tempfile::tempdir().unwrap();
        write(&temp.path().join("folder/a.jpg"), b"jpeg");
        write(&temp.path().join("folder/raw/b.NEF"), b"nef");
        write(&temp.path().join("folder/notes.txt"), b"text");
        write(&temp.path().join("folder/.hidden"), b"hidden");
        write(&temp.path().join("single.pdf"), b"pdf");
        let request = LocalScanRequest {
            paths: vec![temp.path().join("folder"), temp.path().join("single.pdf")],
            prefix: "/upload/".into(),
            ..LocalScanRequest::default()
        };
        let result = scan_local(&request).unwrap();
        let keys: Vec<&str> = result.files.iter().map(|file| file.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "upload/a.jpg",
                "upload/notes.txt",
                "upload/raw/b.NEF",
                "upload/single.pdf"
            ]
        );
        assert_eq!(result.total_bytes, 4 + 3 + 4 + 3);
        assert!(result
            .skipped
            .iter()
            .any(|skip| skip.path.as_ref().is_some_and(|p| p.ends_with(".hidden"))));
    }

    #[test]
    fn duplicate_policy_skip_and_rename_never_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        write(&temp.path().join("one/a.jpg"), b"one");
        write(&temp.path().join("two/a.jpg"), b"two");
        let paths = vec![temp.path().join("one"), temp.path().join("two")];
        let skip = scan_local(&LocalScanRequest {
            paths: paths.clone(),
            duplicate_policy: DuplicatePolicy::Skip,
            ..LocalScanRequest::default()
        })
        .unwrap();
        assert_eq!(skip.files.len(), 1);
        assert_eq!(skip.duplicates.len(), 1);
        assert!(skip.duplicates[0].resolved_key.is_none());

        let rename = scan_local(&LocalScanRequest {
            paths,
            duplicate_policy: DuplicatePolicy::Rename,
            ..LocalScanRequest::default()
        })
        .unwrap();
        let keys: Vec<&str> = rename.files.iter().map(|file| file.key.as_str()).collect();
        assert_eq!(keys, vec!["a (1).jpg", "a.jpg"]);
        assert_eq!(rename.duplicates.len(), 1);
        assert_eq!(
            rename.duplicates[0].resolved_key.as_deref(),
            Some("a (1).jpg")
        );
    }

    #[test]
    fn directly_picked_dotfile_is_included_while_folder_hidden_stays_skipped() {
        let temp = tempfile::tempdir().unwrap();
        write(&temp.path().join("folder/.DS_Store"), b"metadata");
        write(&temp.path().join(".env"), b"secrets");
        let request = LocalScanRequest {
            paths: vec![temp.path().join("folder"), temp.path().join(".env")],
            prefix: "upload".into(),
            ..LocalScanRequest::default()
        };
        let result = scan_local(&request).unwrap();
        let keys: Vec<&str> = result.files.iter().map(|file| file.key.as_str()).collect();
        assert_eq!(keys, vec!["upload/.env"]);
        assert_eq!(result.total_bytes, 7);
        assert!(result.skipped.iter().any(|skip| skip
            .path
            .as_ref()
            .is_some_and(|path| path.ends_with(".DS_Store"))));
    }
}
