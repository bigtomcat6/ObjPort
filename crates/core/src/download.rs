//! Download workflow: private `.part` staging, identity-bound Range resume and
//! exact CRC64/XZ verification before an anchored no-clobber publish.
//!
//! The workflow never overwrites an existing destination. Bytes are streamed
//! into `<file>.part` (mode 0600) under an already-open destination directory
//! handle; every path component below the user-chosen root is opened with
//! `O_NOFOLLOW`, and the final file is published with `linkat` relative to that
//! handle so a replaced path component cannot redirect the write or the link.
//! On non-Unix targets the same checks run on `symlink_metadata` paths instead
//! of directory handles; that keeps compilation and behavior but is weaker
//! against a concurrent path swap.
//!
//! A staged part is resumable only when `<file>.part.meta` records the exact
//! target scope, object key, ETag, total size and CRC64/XZ that the current
//! `HEAD` still reports. A part without that record, or with a record that no
//! longer matches, is refused (`InvalidPartial`/`DestinationExists`) and is
//! never appended to. Transient stream failures keep the validated prefix for
//! a later resume; an integrity failure removes the staging pair.

use std::ffi::OsString;
use std::io::{ErrorKind, Read, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use fs4::FileExt;
use futures_util::StreamExt;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::browser::{BrowseError, BrowseStorage, DownloadStream, ObjectDetails};
use crate::checksum::{Checksum, ChecksumAlgorithm};
use crate::storage::ObjectKey;

/// The relative local path and storage key for one download. `relative_path`
/// is resolved under `destination_root`; absolute paths, `..`, `.`, empty
/// segments and backslashes are rejected before any request is made.
///
/// Resume is automatic: if a valid, identity-bound `<file>.part` exists, the
/// workflow continues from its length with a ranged request for the same
/// ETag/size/CRC. No separate offset parameter is needed by callers.
#[derive(Clone, Debug)]
pub struct DownloadRequest<'a> {
    pub key: &'a ObjectKey,
    pub relative_path: &'a str,
    pub destination_root: &'a Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub etag: String,
    pub crc64_xz: Checksum,
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error(transparent)]
    Browse(#[from] BrowseError),
    #[error("unsafe destination path: {0}")]
    UnsafePath(String),
    #[error("destination already exists: {}", .0.display())]
    DestinationExists(PathBuf),
    #[error("invalid partial download at {}: {detail}", .path.display())]
    InvalidPartial { path: PathBuf, detail: String },
    #[error("local file error: {0}")]
    Local(#[from] std::io::Error),
}

const PART_META_MAGIC: &str = "objport-download-part-1";
const PART_META_MAX_BYTES: u64 = 64 * 1024;
const READ_CHUNK: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct PartialIdentity {
    target: String,
    key: String,
    etag: String,
    size: u64,
    crc64_xz: Checksum,
}

impl PartialIdentity {
    fn encode(&self) -> String {
        format!(
            "{PART_META_MAGIC}\ntarget={}\nkey={}\netag={}\nsize={}\ncrc64_xz={}\n",
            hex::encode(self.target.as_bytes()),
            hex::encode(self.key.as_bytes()),
            hex::encode(self.etag.as_bytes()),
            self.size,
            self.crc64_xz.value()
        )
    }

    fn decode(text: &str) -> Result<Self, String> {
        let mut lines = text.lines();
        if lines.next() != Some(PART_META_MAGIC) {
            return Err("unrecognized staging metadata header".into());
        }
        let mut target = None;
        let mut key = None;
        let mut etag = None;
        let mut size = None;
        let mut crc64 = None;
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let (name, value) = line
                .split_once('=')
                .ok_or_else(|| format!("malformed staging metadata line {line:?}"))?;
            let slot = match name {
                "target" => &mut target,
                "key" => &mut key,
                "etag" => &mut etag,
                "size" => &mut size,
                "crc64_xz" => &mut crc64,
                _ => return Err(format!("unknown staging metadata field {name:?}")),
            };
            if slot.is_some() {
                return Err(format!("duplicate staging metadata field {name:?}"));
            }
            *slot = Some(value.to_owned());
        }
        let decode_hex = |name: &str, value: Option<String>| -> Result<String, String> {
            let value = value.ok_or_else(|| format!("staging metadata is missing {name}"))?;
            let bytes =
                hex::decode(&value).map_err(|_| format!("staging metadata {name} is not hex"))?;
            String::from_utf8(bytes).map_err(|_| format!("staging metadata {name} is not UTF-8"))
        };
        let target = decode_hex("target", target)?;
        let key = decode_hex("key", key)?;
        let etag = decode_hex("etag", etag)?;
        if target.is_empty() || key.is_empty() || etag.is_empty() {
            return Err("staging metadata identity is empty".into());
        }
        let size = size
            .ok_or_else(|| "staging metadata is missing size".to_owned())?
            .parse::<u64>()
            .map_err(|_| "staging metadata size is not a number".to_owned())?;
        let crc64 = crc64.ok_or_else(|| "staging metadata is missing crc64_xz".to_owned())?;
        if crc64.len() != 16 || !crc64.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("staging metadata crc64_xz is not 16 hex digits".into());
        }
        Ok(Self {
            target,
            key,
            etag,
            size,
            crc64_xz: Checksum::new(ChecksumAlgorithm::Crc64Xz, crc64),
        })
    }
}

/// Download one object, resuming from a validated partial when possible. All
/// local identity checks happen before a byte is appended; the final CRC64/XZ
/// is checked before the no-clobber publish, and an integrity failure removes
/// the staging pair so the destination name is never created.
pub async fn download_object(
    storage: &dyn BrowseStorage,
    request: DownloadRequest<'_>,
) -> Result<DownloadReport, DownloadError> {
    let relative = safe_relative_path(request.relative_path)?;
    let file_name = relative
        .file_name()
        .ok_or_else(|| DownloadError::UnsafePath("destination has no file name".into()))?
        .to_os_string();
    let parent_relative = relative
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    let part_name = suffixed(&file_name, ".part");
    let meta_name = suffixed(&part_name, ".meta");
    let final_path = request.destination_root.join(&relative);
    let part_path = final_path.with_file_name(&part_name);
    let meta_path = final_path.with_file_name(&meta_name);

    // Resolve every parent below the user-chosen root with directory handles.
    // The root itself is the user's choice; beneath it, a symlink component is
    // refused instead of followed.
    let root = anchor::Dir::open_root(request.destination_root).map_err(DownloadError::Local)?;
    let parent = root
        .open_parent(&parent_relative)
        .map_err(parent_path_error)?;
    if parent.stat(&file_name)?.is_some() {
        return Err(DownloadError::DestinationExists(final_path));
    }

    // Classify staging before any network request. A part without metadata may
    // belong to the user or another tool, so it is never overwritten or read.
    let part_stat = parent.stat(&part_name)?;
    let meta_stat = parent.stat(&meta_name)?;
    let mut identity = None;
    let staged = match (part_stat, meta_stat) {
        (None, None) => None,
        (None, Some(meta)) => {
            if !meta.is_file || meta.is_symlink {
                return Err(DownloadError::UnsafePath(format!(
                    "staged metadata is not a regular file: {}",
                    meta_path.display()
                )));
            }
            // This workflow writes metadata before the part, so this state is
            // only a crash between the two creates. It carries no bytes, but
            // deleting it could race a concurrent attempt that is about to
            // create the part; refuse and let the user remove the orphan.
            return Err(DownloadError::InvalidPartial {
                path: meta_path,
                detail: "staging metadata exists without a staged part".into(),
            });
        }
        (Some(_), None) => {
            return Err(DownloadError::DestinationExists(part_path));
        }
        (Some(stat), Some(meta)) => {
            if !stat.is_file || stat.is_symlink {
                return Err(DownloadError::UnsafePath(format!(
                    "staged part is not a regular file: {}",
                    part_path.display()
                )));
            }
            if !meta.is_file || meta.is_symlink {
                return Err(DownloadError::UnsafePath(format!(
                    "staged metadata is not a regular file: {}",
                    meta_path.display()
                )));
            }
            identity = Some(read_identity(&parent, &meta_name, &meta_path)?);
            ensure_same_object(
                identity.as_ref().expect("identity just read"),
                storage,
                request.key,
                &meta_path,
            )?;
            Some(stat)
        }
    };
    let staged_identity = identity;

    let details = storage.head_details(request.key).await?;
    if details.key != *request.key {
        return Err(BrowseError::integrity("HEAD returned a different object key").into());
    }
    if !details.readable() {
        return Err(BrowseError::not_restored()
            .with_detail(format!(
                "{} is {} and has no ready temporary copy",
                details.key, details.storage_class
            ))
            .into());
    }
    let expected_etag = details
        .etag
        .as_deref()
        .filter(|etag| !etag.is_empty())
        .ok_or_else(|| {
            BrowseError::unsupported(
                "HEAD details did not include an ETag for a conditional range read",
            )
        })?
        .to_owned();

    // A staged part is usable only when it is bound to the object HEAD still
    // describes. Any difference is an explicit refusal, never a silent append.
    let mut offset = 0u64;
    let mut expected_crc = None;
    if let (Some(stat), Some(identity)) = (&staged, &staged_identity) {
        if identity.etag != expected_etag {
            return Err(DownloadError::InvalidPartial {
                path: meta_path.clone(),
                detail: format!(
                    "staged part ETag {} does not match the current ETag {expected_etag}",
                    identity.etag
                ),
            });
        }
        if identity.size != details.size {
            return Err(DownloadError::InvalidPartial {
                path: meta_path.clone(),
                detail: format!(
                    "staged part total size {} does not match the current size {}",
                    identity.size, details.size
                ),
            });
        }
        if let Some(head_crc) = details.crc64_xz.as_ref() {
            if head_crc != &identity.crc64_xz {
                return Err(DownloadError::InvalidPartial {
                    path: meta_path.clone(),
                    detail: format!(
                        "staged part CRC64/XZ {} does not match the current CRC64/XZ {}",
                        identity.crc64_xz.value(),
                        head_crc.value()
                    ),
                });
            }
        }
        if stat.size > details.size {
            return Err(DownloadError::InvalidPartial {
                path: part_path.clone(),
                detail: format!(
                    "staged part has {} bytes, more than the object's {}",
                    stat.size, details.size
                ),
            });
        }
        offset = stat.size;
        expected_crc = Some(identity.crc64_xz.clone());
    }

    if staged.is_some() && offset == details.size {
        // The bytes were already staged completely (for example a crash between
        // sync and publish). Re-verify the whole-file CRC, then publish.
        let std_file = parent.open_append(&part_name)?;
        lock_part(&std_file, &part_path)?;
        verify_staged_size(&std_file, offset, &part_path)?;
        let mut file = tokio::fs::File::from_std(std_file);
        let observed = checksum_staged(&mut file, offset, &part_path).await?;
        let expected = expected_crc.expect("a staged part always carries its CRC");
        if observed != expected {
            drop(file);
            let _ = cleanup_staging(&parent, &part_name, &meta_name);
            return Err(crc_mismatch(&final_path, &expected, &observed));
        }
        file.sync_all().await?;
        let std_file = file.into_std().await;
        let staged_id = anchor::file_identity(&std_file);
        publish(
            &parent,
            &part_name,
            &meta_name,
            &file_name,
            &final_path,
            staged_id,
        )?;
        drop(std_file);
        return Ok(DownloadReport {
            path: final_path,
            bytes: details.size,
            etag: expected_etag,
            crc64_xz: expected,
        });
    }
    let stream = storage
        .get_range_stream(request.key, offset, &expected_etag)
        .await?;
    let expected_crc = validate_stream(
        &details,
        &stream,
        offset,
        &expected_etag,
        expected_crc.as_ref(),
    )?;

    // Only now, with an allegedly valid response and a known expected CRC, is
    // the staging pair created. Fresh staging is private (0600) and create-new.
    let std_file = if staged.is_some() {
        let file = parent.open_append(&part_name)?;
        lock_part(&file, &part_path)?;
        verify_staged_size(&file, offset, &part_path)?;
        file
    } else {
        // Write the identity record first: a crash between the two creates
        // leaves metadata without a part. Preflight refuses that orphan
        // instead of risking a concurrent delete. A crash after the part
        // create but before the first byte leaves an empty part that resumes
        // from offset zero.
        write_meta(
            &parent,
            &meta_name,
            &PartialIdentity {
                target: storage.target().scope(),
                key: request.key.as_str().to_owned(),
                etag: expected_etag.clone(),
                size: details.size,
                crc64_xz: expected_crc.clone(),
            },
        )?;
        let file = match parent.create_new(&part_name) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let _ = parent.unlink(&meta_name);
                return Err(DownloadError::DestinationExists(part_path));
            }
            Err(error) => {
                let _ = parent.unlink(&meta_name);
                return Err(DownloadError::Local(error));
            }
        };
        if let Err(error) = lock_part(&file, &part_path) {
            let _ = parent.unlink(&part_name);
            let _ = parent.unlink(&meta_name);
            return Err(error);
        }
        file
    };
    let staged_id = anchor::file_identity(&std_file);
    let mut file = tokio::fs::File::from_std(std_file);

    let stream_result = consume_stream(&mut file, stream).await;
    match stream_result {
        Ok(()) => {}
        Err(DownloadError::Browse(error)) if error.is_transient() => {
            // A transport/body failure leaves a valid prefix for a later resume.
            let _ = file.sync_all().await;
            return Err(DownloadError::Browse(error));
        }
        Err(error) => {
            // Any non-transient failure makes the staged bytes unusable; never
            // publish or silently resume from them.
            drop(file);
            let _ = cleanup_staging(&parent, &part_name, &meta_name);
            return Err(error);
        }
    }

    file.sync_all().await?;
    let length = file.metadata().await?.len();
    if length != details.size {
        drop(file);
        let _ = cleanup_staging(&parent, &part_name, &meta_name);
        return Err(BrowseError::integrity(format!(
            "staged file {} has {length} bytes, expected {}",
            final_path.display(),
            details.size
        ))
        .into());
    }
    // Hash the bytes actually on disk before publishing, not only the bytes
    // the stream delivered.
    let observed = checksum_staged(&mut file, details.size, &part_path).await?;
    if observed != expected_crc {
        drop(file);
        let _ = cleanup_staging(&parent, &part_name, &meta_name);
        return Err(crc_mismatch(&final_path, &expected_crc, &observed));
    }

    let std_file = file.into_std().await;
    publish(
        &parent,
        &part_name,
        &meta_name,
        &file_name,
        &final_path,
        staged_id,
    )?;
    drop(std_file);
    Ok(DownloadReport {
        path: final_path,
        bytes: details.size,
        etag: expected_etag,
        crc64_xz: expected_crc,
    })
}

async fn consume_stream(
    file: &mut tokio::fs::File,
    mut stream: DownloadStream,
) -> Result<(), DownloadError> {
    let mut received = 0u64;
    while let Some(chunk) = stream.body.next().await {
        let chunk = chunk?;
        if chunk.is_empty() {
            continue;
        }
        let length = chunk.len() as u64;
        if received.saturating_add(length) > stream.content_length {
            return Err(BrowseError::integrity(format!(
                "range response exceeded its declared {} bytes",
                stream.content_length
            ))
            .into());
        }
        file.write_all(&chunk).await?;
        received += length;
    }
    if received != stream.content_length {
        return Err(BrowseError::integrity(format!(
            "range response declared {} bytes but delivered {received}",
            stream.content_length
        ))
        .into());
    }
    Ok(())
}

fn validate_stream(
    details: &ObjectDetails,
    stream: &DownloadStream,
    offset: u64,
    expected_etag: &str,
    expected_crc: Option<&Checksum>,
) -> Result<Checksum, BrowseError> {
    if stream.etag != expected_etag {
        return Err(BrowseError::integrity(format!(
            "object identity changed: expected ETag {expected_etag}, got {}",
            stream.etag
        )));
    }
    let expected_status = if offset > 0 { 206 } else { 200 };
    if stream.http_status != expected_status {
        return Err(BrowseError::range_invalid(format!(
            "expected HTTP {expected_status} for an object read at offset {offset}, got {}",
            stream.http_status
        )));
    }
    let remaining = details.size.checked_sub(offset).ok_or_else(|| {
        BrowseError::range_invalid(format!(
            "resume offset {offset} exceeds the object size {}",
            details.size
        ))
    })?;
    if stream.content_length != remaining {
        return Err(BrowseError::integrity(format!(
            "range response length {} does not match the expected {remaining} bytes",
            stream.content_length
        )));
    }
    if let Some(object_size) = stream.object_size {
        if object_size != details.size {
            return Err(BrowseError::integrity(format!(
                "range response total size {object_size} does not match HEAD size {}",
                details.size
            )));
        }
    }
    match stream.content_range.as_deref() {
        Some(range) => {
            let parsed = parse_content_range(range)?;
            if parsed.end < parsed.start {
                return Err(BrowseError::range_invalid(format!(
                    "Content-Range end precedes start in {range:?}"
                )));
            }
            let total = parsed.total.ok_or_else(|| {
                BrowseError::range_invalid(format!(
                    "Content-Range {range:?} does not declare the total size"
                ))
            })?;
            if total != details.size {
                return Err(BrowseError::range_invalid(format!(
                    "Content-Range total {total} does not match object size {}",
                    details.size
                )));
            }
            if details.size == 0 {
                return Err(BrowseError::range_invalid(
                    "empty object must not return a Content-Range",
                ));
            }
            if parsed.start != offset || parsed.end != details.size - 1 {
                return Err(BrowseError::range_invalid(format!(
                    "Content-Range {range:?} does not cover bytes {offset}-{}",
                    details.size - 1
                )));
            }
        }
        None => {
            if offset > 0 {
                return Err(BrowseError::range_invalid(
                    "provider ignored the requested Range and returned the whole object",
                ));
            }
        }
    }

    let head_crc = details.crc64_xz.as_ref();
    let response_crc = stream.crc64_xz.as_ref();
    if let Some(expected) = expected_crc {
        for present in [head_crc, response_crc].into_iter().flatten() {
            if present != expected {
                return Err(BrowseError::integrity(format!(
                    "CRC64/XZ {} does not match the staged identity {}",
                    present.value(),
                    expected.value()
                )));
            }
        }
        return Ok(expected.clone());
    }
    match (head_crc, response_crc) {
        (Some(head), Some(response)) if head != response => Err(BrowseError::integrity(format!(
            "HEAD CRC64/XZ {} differs from response CRC64/XZ {}",
            head.value(),
            response.value()
        ))),
        (Some(head), _) => Ok(head.clone()),
        (None, Some(response)) => Ok(response.clone()),
        (None, None) => Err(BrowseError::integrity(
            "CRC64/XZ is missing from both HEAD and the range response",
        )),
    }
}

struct ParsedContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_content_range(range: &str) -> Result<ParsedContentRange, BrowseError> {
    let rest = range.strip_prefix("bytes ").ok_or_else(|| {
        BrowseError::range_invalid(format!("unsupported Content-Range {range:?}"))
    })?;
    let (span, total) = rest
        .split_once('/')
        .ok_or_else(|| BrowseError::range_invalid(format!("malformed Content-Range {range:?}")))?;
    let (start, end) = span
        .split_once('-')
        .ok_or_else(|| BrowseError::range_invalid(format!("malformed Content-Range {range:?}")))?;
    let start = start.parse::<u64>().map_err(|_| {
        BrowseError::range_invalid(format!("malformed Content-Range start {range:?}"))
    })?;
    let end = end.parse::<u64>().map_err(|_| {
        BrowseError::range_invalid(format!("malformed Content-Range end {range:?}"))
    })?;
    let total = if total == "*" {
        None
    } else {
        Some(total.parse::<u64>().map_err(|_| {
            BrowseError::range_invalid(format!("malformed Content-Range total {range:?}"))
        })?)
    };
    Ok(ParsedContentRange { start, end, total })
}

fn parent_path_error(error: std::io::Error) -> DownloadError {
    #[cfg(unix)]
    let is_symlink_loop = error.raw_os_error() == Some(libc::ELOOP);
    #[cfg(not(unix))]
    let is_symlink_loop = false;
    if error.kind() == ErrorKind::NotADirectory
        || error.kind() == ErrorKind::InvalidInput
        || is_symlink_loop
    {
        return DownloadError::UnsafePath(error.to_string());
    }
    DownloadError::Local(error)
}

fn crc_mismatch(final_path: &Path, expected: &Checksum, observed: &Checksum) -> DownloadError {
    BrowseError::integrity(format!(
        "CRC64/XZ mismatch for {}: expected {}, got {}",
        final_path.display(),
        expected.value(),
        observed.value()
    ))
    .into()
}

fn suffixed(name: &OsString, suffix: &str) -> OsString {
    let mut suffixed = name.clone();
    suffixed.push(suffix);
    suffixed
}

fn safe_relative_path(relative: &str) -> Result<PathBuf, DownloadError> {
    let key = ObjectKey::new(relative).map_err(DownloadError::UnsafePath)?;
    let mut safe = PathBuf::new();
    for component in Path::new(key.as_str()).components() {
        match component {
            Component::Normal(part) => safe.push(part),
            _ => {
                return Err(DownloadError::UnsafePath(format!(
                    "path is not a simple relative path: {relative:?}"
                )))
            }
        }
    }
    if safe.as_os_str().is_empty() {
        return Err(DownloadError::UnsafePath("empty destination path".into()));
    }
    Ok(safe)
}

fn ensure_same_object(
    identity: &PartialIdentity,
    storage: &dyn BrowseStorage,
    key: &ObjectKey,
    meta_path: &Path,
) -> Result<(), DownloadError> {
    if identity.target != storage.target().scope() {
        return Err(DownloadError::InvalidPartial {
            path: meta_path.to_path_buf(),
            detail: "staged part belongs to a different storage target".into(),
        });
    }
    if identity.key != key.as_str() {
        return Err(DownloadError::InvalidPartial {
            path: meta_path.to_path_buf(),
            detail: "staged part belongs to a different object key".into(),
        });
    }
    Ok(())
}

fn read_identity(
    parent: &anchor::Dir,
    meta_name: &std::ffi::OsStr,
    meta_path: &Path,
) -> Result<PartialIdentity, DownloadError> {
    let raw = read_meta(parent, meta_name, meta_path)?;
    PartialIdentity::decode(&raw).map_err(|detail| DownloadError::InvalidPartial {
        path: meta_path.to_path_buf(),
        detail,
    })
}

fn read_meta(
    parent: &anchor::Dir,
    meta_name: &std::ffi::OsStr,
    meta_path: &Path,
) -> Result<String, DownloadError> {
    let stat = parent
        .stat(meta_name)?
        .ok_or_else(|| DownloadError::InvalidPartial {
            path: meta_path.to_path_buf(),
            detail: "staging metadata disappeared while opening it".into(),
        })?;
    if !stat.is_file || stat.is_symlink {
        return Err(DownloadError::UnsafePath(format!(
            "staged metadata is not a regular file: {}",
            meta_path.display()
        )));
    }
    if stat.size > PART_META_MAX_BYTES {
        return Err(DownloadError::InvalidPartial {
            path: meta_path.to_path_buf(),
            detail: format!("staging metadata is {} bytes", stat.size),
        });
    }
    let mut file = parent.open_read(meta_name)?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(PART_META_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(DownloadError::Local)?;
    let text = String::from_utf8(bytes).map_err(|_| DownloadError::InvalidPartial {
        path: meta_path.to_path_buf(),
        detail: "staging metadata is not UTF-8".into(),
    })?;
    if text.len() as u64 > PART_META_MAX_BYTES {
        return Err(DownloadError::InvalidPartial {
            path: meta_path.to_path_buf(),
            detail: "staging metadata grew while reading it".into(),
        });
    }
    Ok(text)
}

fn write_meta(
    parent: &anchor::Dir,
    meta_name: &std::ffi::OsStr,
    identity: &PartialIdentity,
) -> Result<(), DownloadError> {
    let mut file = match parent.create_new(meta_name) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let path = parent.path_of(meta_name);
            return Err(DownloadError::DestinationExists(path));
        }
        Err(error) => return Err(DownloadError::Local(error)),
    };
    let mut write = || -> std::io::Result<()> {
        file.write_all(identity.encode().as_bytes())?;
        file.flush()?;
        file.sync_all()
    };
    if let Err(error) = write() {
        let _ = parent.unlink(meta_name);
        return Err(DownloadError::Local(error));
    }
    Ok(())
}

fn lock_part(file: &std::fs::File, part_path: &Path) -> Result<(), DownloadError> {
    file.try_lock_exclusive()
        .map_err(|_| DownloadError::InvalidPartial {
            path: part_path.to_path_buf(),
            detail: "staged part is already in use by another download".into(),
        })
}

fn verify_staged_size(
    file: &std::fs::File,
    expected: u64,
    part_path: &Path,
) -> Result<(), DownloadError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(DownloadError::UnsafePath(format!(
            "staged part is not a regular file: {}",
            part_path.display()
        )));
    }
    if metadata.len() != expected {
        return Err(DownloadError::InvalidPartial {
            path: part_path.to_path_buf(),
            detail: format!(
                "staged part changed size from {expected} to {} while opening it",
                metadata.len()
            ),
        });
    }
    Ok(())
}

async fn read_prefix_checksum(
    file: &mut tokio::fs::File,
    length: u64,
    digest: &mut crc::Digest<'_, u64>,
    part_path: &Path,
) -> Result<(), DownloadError> {
    file.seek(SeekFrom::Start(0)).await?;
    let mut remaining = length;
    let mut buffer = vec![0u8; READ_CHUNK];
    while remaining > 0 {
        let take = remaining.min(READ_CHUNK as u64) as usize;
        let read = file.read(&mut buffer[..take]).await?;
        if read == 0 {
            return Err(DownloadError::InvalidPartial {
                path: part_path.to_path_buf(),
                detail: format!("staged part ended {remaining} bytes early"),
            });
        }
        digest.update(&buffer[..read]);
        remaining -= read as u64;
    }
    file.seek(SeekFrom::End(0)).await?;
    Ok(())
}

async fn checksum_staged(
    file: &mut tokio::fs::File,
    length: u64,
    part_path: &Path,
) -> Result<Checksum, DownloadError> {
    let crc64 = crc::Crc::<u64>::new(&crc::CRC_64_XZ);
    let mut digest = crc64.digest();
    read_prefix_checksum(file, length, &mut digest, part_path).await?;
    Ok(Checksum::new(
        ChecksumAlgorithm::Crc64Xz,
        format!("{:016x}", digest.finalize()),
    ))
}

fn cleanup_staging(
    parent: &anchor::Dir,
    part_name: &std::ffi::OsStr,
    meta_name: &std::ffi::OsStr,
) -> Result<(), DownloadError> {
    let part = parent.unlink(part_name);
    let meta = parent.unlink(meta_name);
    match (part, meta) {
        (Err(error), _) if error.kind() != ErrorKind::NotFound => Err(DownloadError::Local(error)),
        (_, Err(error)) if error.kind() != ErrorKind::NotFound => Err(DownloadError::Local(error)),
        _ => Ok(()),
    }
}

fn publish(
    parent: &anchor::Dir,
    part_name: &std::ffi::OsStr,
    meta_name: &std::ffi::OsStr,
    file_name: &std::ffi::OsStr,
    final_path: &Path,
    staged_id: Option<(u64, u64)>,
) -> Result<(), DownloadError> {
    match parent.link(part_name, file_name) {
        Ok(()) => {
            // `linkat` refused to replace an existing name; verify the linked
            // inode really is the staged one before reporting the publish.
            // A failed probe does not undo a successful no-clobber link.
            let published = parent.identity(file_name).ok().flatten();
            if let (Some(staged), Some(published)) = (staged_id, published) {
                if staged != published {
                    let _ = parent.unlink(file_name);
                    return Err(DownloadError::Local(std::io::Error::other(format!(
                        "published file {} is not the staged inode",
                        final_path.display()
                    ))));
                }
            }
            let _ = parent.unlink(part_name);
            let _ = parent.unlink(meta_name);
            let _ = parent.sync();
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            // A competing final appeared after the initial check. Refuse it and
            // remove our staging; nothing is overwritten.
            let _ = parent.unlink(part_name);
            let _ = parent.unlink(meta_name);
            Err(DownloadError::DestinationExists(final_path.to_path_buf()))
        }
        Err(error) => {
            // Keep the verified staging pair for a retry that can publish
            // without re-downloading.
            Err(DownloadError::Local(error))
        }
    }
}

#[cfg(unix)]
mod anchor {
    use std::ffi::{CString, OsStr};
    use std::fs::File;
    use std::io::{self, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    use std::path::{Component, Path};

    pub(crate) struct Stat {
        pub is_file: bool,
        pub is_symlink: bool,
        pub size: u64,
    }

    pub(crate) struct Dir {
        fd: OwnedFd,
        path: PathBuf,
    }

    impl Dir {
        pub(crate) fn open_root(root: &Path) -> io::Result<Self> {
            std::fs::create_dir_all(root)?;
            let file = File::open(root)?;
            if !file.metadata()?.is_dir() {
                return Err(io::Error::new(
                    ErrorKind::NotADirectory,
                    "destination root is not a directory",
                ));
            }
            Ok(Self {
                fd: file.into(),
                path: root.to_path_buf(),
            })
        }

        pub(crate) fn open_parent(mut self, parent: &Path) -> io::Result<Self> {
            for component in parent.components() {
                let Component::Normal(part) = component else {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "destination parent is not a simple relative path",
                    ));
                };
                let name = cstring(part)?;
                let dir = match open_dir(self.fd.as_raw_fd(), &name) {
                    Ok(dir) => dir,
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        let created =
                            unsafe { libc::mkdirat(self.fd.as_raw_fd(), name.as_ptr(), 0o755) };
                        if created != 0 {
                            let error = io::Error::last_os_error();
                            if error.kind() != ErrorKind::AlreadyExists {
                                return Err(error);
                            }
                            // Someone else created the name first; re-open it
                            // with O_NOFOLLOW and let the check decide.
                        }
                        open_dir(self.fd.as_raw_fd(), &name)?
                    }
                    Err(error) => return Err(error),
                };
                self.path.push(part);
                self.fd = dir;
            }
            Ok(self)
        }

        pub(crate) fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
            let name = cstring(name)?;
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::fstatat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    &mut stat,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if result != 0 {
                let error = io::Error::last_os_error();
                return if error.kind() == ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            let mode = stat.st_mode as u32;
            let kind = mode & (libc::S_IFMT as u32);
            Ok(Some(Stat {
                is_file: kind == libc::S_IFREG as u32,
                is_symlink: kind == libc::S_IFLNK as u32,
                size: stat.st_size.max(0) as u64,
            }))
        }

        pub(crate) fn create_new(&self, name: &OsStr) -> io::Result<File> {
            self.open_at(
                name,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        }

        pub(crate) fn open_append(&self, name: &OsStr) -> io::Result<File> {
            self.open_at(
                name,
                libc::O_RDWR | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )
        }

        pub(crate) fn open_read(&self, name: &OsStr) -> io::Result<File> {
            self.open_at(name, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0)
        }

        fn open_at(&self, name: &OsStr, flags: i32, mode: i32) -> io::Result<File> {
            let name = cstring(name)?;
            let fd = unsafe { libc::openat(self.fd.as_raw_fd(), name.as_ptr(), flags, mode) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        }

        pub(crate) fn link(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            let from = cstring(from)?;
            let to = cstring(to)?;
            let result = unsafe {
                libc::linkat(
                    self.fd.as_raw_fd(),
                    from.as_ptr(),
                    self.fd.as_raw_fd(),
                    to.as_ptr(),
                    0,
                )
            };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        pub(crate) fn unlink(&self, name: &OsStr) -> io::Result<()> {
            let name = cstring(name)?;
            let result = unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), 0) };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        pub(crate) fn sync(&self) -> io::Result<()> {
            let result = unsafe { libc::fsync(self.fd.as_raw_fd()) };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        pub(crate) fn identity(&self, name: &OsStr) -> io::Result<Option<(u64, u64)>> {
            let name = cstring(name)?;
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::fstatat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    &mut stat,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if result != 0 {
                let error = io::Error::last_os_error();
                return if error.kind() == ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            Ok(Some((stat.st_dev as u64, stat.st_ino as u64)))
        }

        pub(crate) fn path_of(&self, name: &OsStr) -> PathBuf {
            self.path.join(name)
        }
    }

    fn open_dir(dirfd: i32, name: &CString) -> io::Result<OwnedFd> {
        let fd = unsafe {
            libc::openat(
                dirfd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn cstring(value: &OsStr) -> io::Result<CString> {
        CString::new(value.as_bytes()).map_err(|_| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "path component contains a NUL byte",
            )
        })
    }

    pub(crate) fn file_identity(file: &File) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().ok()?;
        Some((metadata.dev(), metadata.ino()))
    }
}

#[cfg(not(unix))]
mod anchor {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{self, ErrorKind};
    use std::path::{Component, Path, PathBuf};

    pub(crate) struct Stat {
        pub is_file: bool,
        pub is_symlink: bool,
        pub size: u64,
    }

    pub(crate) struct Dir {
        path: PathBuf,
    }

    impl Dir {
        pub(crate) fn open_root(root: &Path) -> io::Result<Self> {
            std::fs::create_dir_all(root)?;
            let metadata = std::fs::symlink_metadata(root)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(io::Error::new(
                    ErrorKind::NotADirectory,
                    "destination root is not a directory",
                ));
            }
            Ok(Self {
                path: root.to_path_buf(),
            })
        }

        pub(crate) fn open_parent(mut self, parent: &Path) -> io::Result<Self> {
            for component in parent.components() {
                let Component::Normal(part) = component else {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "destination parent is not a simple relative path",
                    ));
                };
                self.path.push(part);
                match std::fs::symlink_metadata(&self.path) {
                    Ok(metadata) => {
                        if metadata.file_type().is_symlink() || !metadata.is_dir() {
                            return Err(io::Error::new(
                                ErrorKind::NotADirectory,
                                "destination parent is not a real directory",
                            ));
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        std::fs::create_dir(&self.path)?;
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(self)
        }

        pub(crate) fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
            match std::fs::symlink_metadata(self.path.join(name)) {
                Ok(metadata) => Ok(Some(Stat {
                    is_file: metadata.is_file(),
                    is_symlink: metadata.file_type().is_symlink(),
                    size: metadata.len(),
                })),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }

        pub(crate) fn create_new(&self, name: &OsStr) -> io::Result<File> {
            std::fs::OpenOptions::new()
                .write(true)
                .read(true)
                .create_new(true)
                .open(self.path.join(name))
        }

        pub(crate) fn open_append(&self, name: &OsStr) -> io::Result<File> {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .append(true)
                .open(self.path.join(name))
        }

        pub(crate) fn open_read(&self, name: &OsStr) -> io::Result<File> {
            File::open(self.path.join(name))
        }

        pub(crate) fn link(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            std::fs::hard_link(self.path.join(from), self.path.join(to))
        }

        pub(crate) fn unlink(&self, name: &OsStr) -> io::Result<()> {
            std::fs::remove_file(self.path.join(name))
        }

        pub(crate) fn sync(&self) -> io::Result<()> {
            Ok(())
        }

        pub(crate) fn identity(&self, _name: &OsStr) -> io::Result<Option<(u64, u64)>> {
            Ok(None)
        }

        pub(crate) fn path_of(&self, name: &OsStr) -> PathBuf {
            self.path.join(name)
        }
    }

    pub(crate) fn file_identity(_file: &File) -> Option<(u64, u64)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{download_object, DownloadError, DownloadRequest, PartialIdentity};
    use crate::browser::test_support::{FakeBrowseStorage, RangeFault, StreamFault};
    use crate::browser::{BrowseErrorKind, RestoreState};
    use crate::checksum::Checksum;
    use crate::storage::{Storage, StorageClass};

    fn request<'a>(
        key: &'a crate::storage::ObjectKey,
        relative_path: &'a str,
        root: &'a std::path::Path,
    ) -> DownloadRequest<'a> {
        DownloadRequest {
            key,
            relative_path,
            destination_root: root,
        }
    }

    #[tokio::test]
    async fn download_preserves_directories_and_stages_through_part() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("photos/2026/a.bin", b"hello world");
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("Downloads");

        let report = download_object(&fake, request(&key, "photos/2026/a.bin", &root))
            .await
            .unwrap();
        assert_eq!(report.bytes, 11);
        assert_eq!(report.etag, "etag-photos/2026/a.bin");
        assert_eq!(report.crc64_xz, Checksum::crc64_xz(b"hello world"));
        assert_eq!(
            fs::read(root.join("photos/2026/a.bin")).unwrap(),
            b"hello world"
        );
        assert!(!root.join("photos/2026/a.bin.part").exists());
        assert!(!root.join("photos/2026/a.bin.part.meta").exists());
        assert_eq!(fake.head_calls(), 1);
        assert_eq!(fake.get_calls(), 1);
        assert_eq!(
            fake.get_offsets(),
            vec![("photos/2026/a.bin".to_owned(), 0)]
        );
    }

    #[tokio::test]
    async fn interrupted_stream_keeps_identity_bound_part_and_resumes_with_range() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"0123456789abcdefghij");
        fake.configure(|config| {
            config.stream_chunk = 5;
            config.stream_fault = StreamFault::DropAfter(7);
        });
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            DownloadError::Browse(ref error) if error.is_transient()
        ));
        assert!(!root.join("a.bin").exists());
        assert_eq!(fs::read(root.join("a.bin.part")).unwrap(), b"0123456");
        assert!(root.join("a.bin.part.meta").is_file());

        fake.configure(|config| {
            config.stream_chunk = 4;
            config.stream_fault = StreamFault::None;
        });
        let report = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap();
        assert_eq!(report.bytes, 20);
        assert_eq!(
            fs::read(root.join("a.bin")).unwrap(),
            b"0123456789abcdefghij"
        );
        assert!(!root.join("a.bin.part").exists());
        assert!(!root.join("a.bin.part.meta").exists());
        assert_eq!(
            fake.get_offsets(),
            vec![("a.bin".to_owned(), 0), ("a.bin".to_owned(), 7)]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staging_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"0123456789");
        fake.configure(|config| config.stream_fault = StreamFault::DropAfter(4));
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        assert!(download_object(&fake, request(&key, "a.bin", root))
            .await
            .is_err());
        for name in ["a.bin.part", "a.bin.part.meta"] {
            let mode = fs::metadata(root.join(name)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{name} is not private");
        }
    }

    #[tokio::test]
    async fn resume_refuses_a_part_bound_to_a_different_etag_without_ranging() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"0123456789");
        fake.configure(|config| config.stream_fault = StreamFault::DropAfter(4));
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        assert!(download_object(&fake, request(&key, "a.bin", root))
            .await
            .is_err());
        assert_eq!(fake.get_calls(), 1);

        fake.configure(|config| config.stream_fault = StreamFault::None);
        fake.update_object("a.bin", |object| {
            object.etag = Some("changed-etag".into());
        });
        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidPartial { .. }));
        assert_eq!(fake.get_calls(), 1, "an invalid partial must not be ranged");
        assert!(!root.join("a.bin").exists());
        assert_eq!(fs::read(root.join("a.bin.part")).unwrap(), b"0123");
    }

    #[tokio::test]
    async fn resume_refuses_parts_bound_to_another_target_or_crc() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"0123456789");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join("a.bin.part"), b"0123").unwrap();
        let base = PartialIdentity {
            target: fake.target().scope(),
            key: "a.bin".into(),
            etag: "etag-a.bin".into(),
            size: 10,
            crc64_xz: Checksum::crc64_xz(b"0123456789"),
        };
        let mut wrong_target = base.clone();
        wrong_target.target = "provider=other".into();
        fs::write(root.join("a.bin.part.meta"), wrong_target.encode()).unwrap();
        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidPartial { .. }));
        assert_eq!(fake.head_calls(), 0);

        let mut wrong_key = base.clone();
        wrong_key.key = "other.bin".into();
        fs::write(root.join("a.bin.part.meta"), wrong_key.encode()).unwrap();
        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidPartial { .. }));
        assert_eq!(fake.head_calls(), 0);

        let mut wrong_size = base.clone();
        wrong_size.size = 11;
        fs::write(root.join("a.bin.part.meta"), wrong_size.encode()).unwrap();
        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidPartial { .. }));
        assert_eq!(fake.head_calls(), 1);
        assert_eq!(fake.get_calls(), 0);

        let mut wrong_crc = base.clone();
        wrong_crc.crc64_xz = Checksum::crc64_xz(b"different");
        fs::write(root.join("a.bin.part.meta"), wrong_crc.encode()).unwrap();
        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidPartial { .. }));
        assert_eq!(fake.get_calls(), 0);
    }

    #[tokio::test]
    async fn empty_object_downloads_after_crc_check() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("empty.bin", b"");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let report = download_object(&fake, request(&key, "empty.bin", root))
            .await
            .unwrap();
        assert_eq!(report.bytes, 0);
        assert_eq!(report.crc64_xz, Checksum::crc64_xz(b""));
        assert_eq!(fs::read(root.join("empty.bin")).unwrap(), b"");
        assert!(!root.join("empty.bin.part").exists());
        assert!(!root.join("empty.bin.part.meta").exists());
    }

    #[tokio::test]
    async fn orphan_metadata_is_refused_without_network_or_deletion() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let identity = PartialIdentity {
            target: fake.target().scope(),
            key: "a.bin".into(),
            etag: "etag-a.bin".into(),
            size: 7,
            crc64_xz: Checksum::crc64_xz(b"payload"),
        };
        fs::write(root.join("a.bin.part.meta"), identity.encode()).unwrap();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidPartial { .. }));
        assert_eq!(fake.head_calls(), 0);
        assert_eq!(fake.get_calls(), 0);
        assert!(!root.join("a.bin").exists());
        assert!(root.join("a.bin.part.meta").is_file());
    }

    #[tokio::test]
    async fn corrupt_staging_metadata_is_refused_before_network() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join("a.bin.part"), b"pay").unwrap();
        fs::write(root.join("a.bin.part.meta"), b"not-objport-metadata").unwrap();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidPartial { .. }));
        assert_eq!(fake.head_calls(), 0);
        assert_eq!(fake.get_calls(), 0);
        assert!(!root.join("a.bin").exists());
    }

    #[tokio::test]
    async fn complete_staged_part_publishes_without_requesting_bytes_again() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join("a.bin.part"), b"payload").unwrap();
        let identity = PartialIdentity {
            target: fake.target().scope(),
            key: "a.bin".into(),
            etag: "etag-a.bin".into(),
            size: 7,
            crc64_xz: Checksum::crc64_xz(b"payload"),
        };
        fs::write(root.join("a.bin.part.meta"), identity.encode()).unwrap();

        let report = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap();
        assert_eq!(report.bytes, 7);
        assert_eq!(fs::read(root.join("a.bin")).unwrap(), b"payload");
        assert_eq!(fake.get_calls(), 0);
        assert!(!root.join("a.bin.part").exists());
        assert!(!root.join("a.bin.part.meta").exists());
    }

    #[tokio::test]
    async fn corrupt_stream_crc_removes_staging_and_never_creates_the_filename() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.stream_fault = StreamFault::CorruptBody);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(matches!(
            error,
            DownloadError::Browse(ref error) if error.kind() == &BrowseErrorKind::Integrity
        ));
        assert!(text.contains("a.bin"), "error must name the file: {text}");
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
        assert!(!root.join("a.bin.part.meta").exists());
    }

    #[tokio::test]
    async fn corrupt_complete_part_is_refused_and_removed() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join("a.bin.part"), b"XXXXXXX").unwrap();
        let identity = PartialIdentity {
            target: fake.target().scope(),
            key: "a.bin".into(),
            etag: "etag-a.bin".into(),
            size: 7,
            crc64_xz: Checksum::crc64_xz(b"payload"),
        };
        fs::write(root.join("a.bin.part.meta"), identity.encode()).unwrap();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            DownloadError::Browse(ref error) if error.kind() == &BrowseErrorKind::Integrity
        ));
        assert_eq!(fake.get_calls(), 0);
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
        assert!(!root.join("a.bin.part.meta").exists());
    }

    #[tokio::test]
    async fn corrupt_resumed_prefix_fails_final_crc_and_creates_no_filename() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"0123456789");
        fake.configure(|config| config.stream_fault = StreamFault::DropAfter(4));
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        assert!(download_object(&fake, request(&key, "a.bin", root))
            .await
            .is_err());
        fs::write(root.join("a.bin.part"), b"XXXX").unwrap();

        fake.configure(|config| config.stream_fault = StreamFault::None);
        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(matches!(
            error,
            DownloadError::Browse(ref error) if error.kind() == &BrowseErrorKind::Integrity
        ));
        assert!(text.contains("a.bin"), "error must name the file: {text}");
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
        assert!(!root.join("a.bin.part.meta").exists());
    }

    #[tokio::test]
    async fn short_or_excess_stream_lengths_never_publish() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.stream_fault = StreamFault::ShortBody);
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        assert!(download_object(&fake, request(&key, "a.bin", root))
            .await
            .is_err());
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());

        fake.configure(|config| config.stream_fault = StreamFault::ExcessBody);
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        assert!(download_object(&fake, request(&key, "a.bin", root))
            .await
            .is_err());
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
    }

    #[tokio::test]
    async fn wrong_status_or_range_start_is_refused_before_staging() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");

        fake.configure(|config| config.stream_fault = StreamFault::WrongStatus);
        let temp = TempDir::new().unwrap();
        assert!(matches!(
            download_object(&fake, request(&key, "a.bin", temp.path())).await,
            Err(DownloadError::Browse(error)) if error.kind() == &BrowseErrorKind::RangeInvalid
        ));
        assert!(!temp.path().join("a.bin.part").exists());

        fake.configure(|config| config.stream_fault = StreamFault::BadRangeStart);
        let temp = TempDir::new().unwrap();
        assert!(matches!(
            download_object(&fake, request(&key, "a.bin", temp.path())).await,
            Err(DownloadError::Browse(error)) if error.kind() == &BrowseErrorKind::RangeInvalid
        ));
        assert!(!temp.path().join("a.bin.part").exists());
    }

    #[tokio::test]
    async fn crc_mismatch_fails_and_leaves_no_destination() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.update_object("a.bin", |object| {
            object.crc64_xz = Some(Checksum::crc64_xz(b"wrong"));
        });
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(
            matches!(error, DownloadError::Browse(ref error) if error.kind() == &BrowseErrorKind::Integrity)
        );
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
        assert!(!root.join("a.bin.part.meta").exists());
    }

    #[tokio::test]
    async fn missing_crc_fails_when_no_checksum_is_available() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.update_object("a.bin", |object| object.crc64_xz = None);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(
            matches!(error, DownloadError::Browse(ref error) if error.kind() == &BrowseErrorKind::Integrity)
        );
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
    }

    #[tokio::test]
    async fn response_crc_is_used_when_head_omits_it() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.head_omit_crc = true);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        let report = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap();
        assert_eq!(report.crc64_xz, Checksum::crc64_xz(b"payload"));
        assert_eq!(fs::read(root.join("a.bin")).unwrap(), b"payload");
    }

    #[tokio::test]
    async fn wrong_crc_from_range_response_fails() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.range_fault = RangeFault::WrongCrc);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(
            matches!(error, DownloadError::Browse(ref error) if error.kind() == &BrowseErrorKind::Integrity)
        );
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
    }

    #[tokio::test]
    async fn response_length_mismatch_fails() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.range_fault = RangeFault::ContentLengthMismatch);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        assert!(matches!(
            download_object(&fake, request(&key, "a.bin", root)).await,
            Err(DownloadError::Browse(error)) if error.kind() == &BrowseErrorKind::Integrity
        ));
        assert!(!root.join("a.bin").exists());
    }

    #[tokio::test]
    async fn response_etag_mismatch_fails_before_writing() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.range_fault = RangeFault::EtagMismatch);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        assert!(matches!(
            download_object(&fake, request(&key, "a.bin", root)).await,
            Err(DownloadError::Browse(error)) if error.kind() == &BrowseErrorKind::Integrity
        ));
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("a.bin.part").exists());
    }

    #[tokio::test]
    async fn malformed_content_range_fails() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.range_fault = RangeFault::BadContentRange);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        assert!(matches!(
            download_object(&fake, request(&key, "a.bin", root)).await,
            Err(DownloadError::Browse(error)) if error.kind() == &BrowseErrorKind::RangeInvalid
        ));
        assert!(!root.join("a.bin").exists());
    }

    #[tokio::test]
    async fn missing_head_etag_requires_identity_evidence() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        fake.configure(|config| config.head_omit_etag = true);
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        assert!(matches!(
            download_object(&fake, request(&key, "a.bin", root)).await,
            Err(DownloadError::Browse(error)) if error.kind() == &BrowseErrorKind::Unsupported
        ));
        assert_eq!(fake.get_calls(), 0);
    }

    #[tokio::test]
    async fn existing_final_file_is_never_overwritten() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join("a.bin"), b"old").unwrap();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(
            matches!(error, DownloadError::DestinationExists(path) if path == root.join("a.bin"))
        );
        assert_eq!(fs::read(root.join("a.bin")).unwrap(), b"old");
        assert_eq!(fake.head_calls(), 0);
    }

    #[tokio::test]
    async fn existing_part_file_is_never_overwritten() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join("a.bin.part"), b"old-part").unwrap();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(
            matches!(error, DownloadError::DestinationExists(path) if path == root.join("a.bin.part"))
        );
        assert_eq!(fs::read(root.join("a.bin.part")).unwrap(), b"old-part");
        assert_eq!(fake.head_calls(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn final_symlink_is_not_replaced() {
        use std::os::unix::fs::symlink;

        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let outside = temp.path().join("outside");
        fs::write(&outside, b"outside-data").unwrap();
        symlink(&outside, root.join("a.bin")).unwrap();

        let error = download_object(&fake, request(&key, "a.bin", root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::DestinationExists(_)));
        assert_eq!(fs::read(&outside).unwrap(), b"outside-data");
        assert!(fs::symlink_metadata(root.join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fake.head_calls(), 0);
    }

    #[tokio::test]
    async fn unsafe_relative_paths_are_rejected_before_network() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        for relative in [
            "",
            "/absolute",
            "../escape",
            "a/../escape",
            "a/./b",
            "a//b",
            "back\\slash",
            "dir/",
        ] {
            let error = download_object(&fake, request(&key, relative, temp.path()))
                .await
                .unwrap_err();
            assert!(
                matches!(error, DownloadError::UnsafePath(_)),
                "{relative:?} should be rejected, got {error:?}"
            );
        }
        assert_eq!(fake.head_calls(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_destination_parent_is_refused_before_network() {
        use std::os::unix::fs::symlink;

        let fake = FakeBrowseStorage::new();
        let key = fake.insert("a.bin", b"payload");
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();

        let error = download_object(&fake, request(&key, "link/a.bin", &root))
            .await
            .unwrap_err();
        assert!(matches!(error, DownloadError::UnsafePath(_)));
        assert!(!outside.join("a.bin").exists());
        assert_eq!(fake.head_calls(), 0);
    }

    #[tokio::test]
    async fn unrestored_archive_is_refused() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("cold.bin", b"payload");
        for state in [
            None,
            Some(RestoreState::Unrestored),
            Some(RestoreState::Pending),
        ] {
            fake.update_object("cold.bin", |object| {
                object.class = StorageClass::Archive;
                object.restore = state.clone();
            });
            let temp = TempDir::new().unwrap();
            let error = download_object(&fake, request(&key, "cold.bin", temp.path()))
                .await
                .unwrap_err();
            assert!(
                matches!(error, DownloadError::Browse(ref error) if error.kind() == &BrowseErrorKind::NotRestored)
            );
            assert!(!temp.path().join("cold.bin").exists());
        }
        assert_eq!(fake.get_calls(), 0);
    }

    #[tokio::test]
    async fn restored_archive_is_readable() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("cold.bin", b"payload");
        fake.update_object("cold.bin", |object| {
            object.class = StorageClass::DeepColdArchive;
            object.restore = Some(RestoreState::Ready {
                expiry: "2026-12-10".into(),
            });
        });
        let temp = TempDir::new().unwrap();
        let report = download_object(&fake, request(&key, "cold.bin", temp.path()))
            .await
            .unwrap();
        assert_eq!(report.bytes, 7);
        assert_eq!(fs::read(temp.path().join("cold.bin")).unwrap(), b"payload");
    }
}
