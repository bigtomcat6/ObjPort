use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::FileExt;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::checksum::Checksum;
use crate::error::{Error, Result};
use crate::scan::{FileFingerprint, ScanEntry};
use crate::storage::{HeadObject, ObjectIdentity, ObjectKey, StorageClass};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectStatus {
    Pending,
    Uploading,
    Paused,
    CompleteUncertain,
    Verified,
    TransitionPending,
    TransitionUncertain,
    Archived,
    TransitionNotEligible,
    Failed,
    Aborted,
    /// An upload was skipped because the remote key already exists with a
    /// different identity than this attempt. No bytes were written and nothing
    /// was claimed. A repeated attempt fresh-HEADs before deciding to skip
    /// again or upload.
    SkippedRemoteExisting,
}

impl ObjectStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Uploading => "uploading",
            Self::Paused => "paused",
            Self::CompleteUncertain => "complete_uncertain",
            Self::Verified => "verified",
            Self::TransitionPending => "transition_pending",
            Self::TransitionUncertain => "transition_uncertain",
            Self::Archived => "archived",
            Self::TransitionNotEligible => "transition_not_eligible",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::SkippedRemoteExisting => "skipped_remote_existing",
        }
    }

    pub const fn is_incomplete_upload(self) -> bool {
        matches!(self, Self::Pending | Self::Uploading | Self::Paused)
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "pending" => Self::Pending,
            "uploading" => Self::Uploading,
            "paused" => Self::Paused,
            "complete_uncertain" => Self::CompleteUncertain,
            "verified" => Self::Verified,
            "transition_pending" => Self::TransitionPending,
            "transition_uncertain" => Self::TransitionUncertain,
            "archived" => Self::Archived,
            "transition_not_eligible" => Self::TransitionNotEligible,
            "failed" => Self::Failed,
            "aborted" => Self::Aborted,
            "skipped_remote_existing" => Self::SkippedRemoteExisting,
            other => return Err(Error::Manifest(format!("unknown object status {other:?}"))),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Planned,
    Initiated,
    Uploading,
    ReadyToComplete,
    CompleteUncertain,
    Completed,
    Aborted,
    Failed,
}

impl AttemptStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Initiated => "initiated",
            Self::Uploading => "uploading",
            Self::ReadyToComplete => "ready_to_complete",
            Self::CompleteUncertain => "complete_uncertain",
            Self::Completed => "completed",
            Self::Aborted => "aborted",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "planned" => Self::Planned,
            "initiated" => Self::Initiated,
            "uploading" => Self::Uploading,
            "ready_to_complete" => Self::ReadyToComplete,
            "complete_uncertain" => Self::CompleteUncertain,
            "completed" => Self::Completed,
            "aborted" => Self::Aborted,
            "failed" => Self::Failed,
            other => return Err(Error::Manifest(format!("unknown attempt status {other:?}"))),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartStatus {
    Planned,
    Uploaded,
}

impl PartStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Uploaded => "uploaded",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "planned" => Self::Planned,
            "uploaded" => Self::Uploaded,
            other => return Err(Error::Manifest(format!("unknown part status {other:?}"))),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionReason {
    Oversize,
    UnsupportedClass,
    SameKeyUnsupported,
    MissingCapability,
}

impl TransitionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Oversize => "oversize",
            Self::UnsupportedClass => "unsupported_class",
            Self::SameKeyUnsupported => "same_key_unsupported",
            Self::MissingCapability => "missing_capability",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "oversize" => Self::Oversize,
            "unsupported_class" => Self::UnsupportedClass,
            "same_key_unsupported" => Self::SameKeyUnsupported,
            "missing_capability" => Self::MissingCapability,
            other => {
                return Err(Error::Manifest(format!(
                    "unknown transition reason {other:?}"
                )))
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRecord {
    pub key: ObjectKey,
    pub source_path: PathBuf,
    pub fingerprint: FileFingerprint,
    pub status: ObjectStatus,
    pub desired_class: StorageClass,
    pub storage_class: Option<StorageClass>,
    pub sha256: Option<Checksum>,
    pub attempt_token: Option<String>,
    pub identity: Option<ObjectIdentity>,
    pub crc_after_copy: Option<bool>,
    pub transition_class: Option<StorageClass>,
    pub transition_reason: Option<TransitionReason>,
    pub last_error: Option<String>,
    pub updated_at_millis: i64,
}

impl ObjectRecord {
    pub fn size(&self) -> u64 {
        self.fingerprint.size
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadAttempt {
    pub token: String,
    pub upload_id: Option<String>,
    pub sha256: Checksum,
    pub size: u64,
    pub whole_crc64_xz: Option<Checksum>,
    pub part_size: u64,
    pub part_count: u32,
    pub status: AttemptStatus,
    pub created_at_millis: i64,
    pub updated_at_millis: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartRecord {
    pub number: u32,
    pub offset: u64,
    pub size: u64,
    pub sha256: Option<Checksum>,
    pub crc64_xz: Option<Checksum>,
    pub opaque: Option<String>,
    pub status: PartStatus,
}

impl PartRecord {
    /// A durable upload receipt exists. The opaque provider token is optional:
    /// providers that do not return one are still verified by recorded size and
    /// the durable part plan, never by a remote token alone.
    pub fn uploaded(&self) -> bool {
        self.status == PartStatus::Uploaded
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectSnapshot {
    pub key: ObjectKey,
    pub source_path: PathBuf,
    pub fingerprint: FileFingerprint,
    pub status: ObjectStatus,
    pub desired_class: StorageClass,
    pub storage_class: Option<StorageClass>,
    pub sha256: Option<Checksum>,
    pub attempt_token: Option<String>,
    pub upload_id: Option<String>,
    pub identity: Option<ObjectIdentity>,
    pub parts_uploaded: u32,
    pub parts_total: u32,
    pub crc_after_copy: Option<bool>,
    pub transition_class: Option<StorageClass>,
    pub transition_reason: Option<TransitionReason>,
    pub last_error: Option<String>,
    pub updated_at_millis: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanPersist {
    pub inserted: Vec<ObjectKey>,
    pub refreshed: usize,
    pub known: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartPlan {
    pub number: u32,
    pub offset: u64,
    pub size: u64,
    pub sha256: Checksum,
    pub crc64_xz: Checksum,
}

/// SQLite-backed manifest with a process-exclusive file lock.
pub struct Manifest {
    conn: Mutex<Connection>,
    _lock: File,
}

pub(crate) struct BeginAttempt<'a> {
    pub scope: &'a str,
    pub key: &'a ObjectKey,
    pub token: &'a str,
    pub sha256: &'a Checksum,
    pub whole_crc64_xz: &'a Checksum,
    pub size: u64,
    pub part_size: u64,
    pub parts: &'a [PartPlan],
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS objects (
    scope TEXT NOT NULL,
    key TEXT NOT NULL,
    source_path TEXT NOT NULL,
    source_size INTEGER NOT NULL,
    source_mtime_ms INTEGER NOT NULL,
    status TEXT NOT NULL,
    desired_class TEXT NOT NULL,
    storage_class TEXT,
    sha256 TEXT,
    attempt_token TEXT,
    etag TEXT,
    version_id TEXT,
    crc_after_copy INTEGER,
    transition_class TEXT,
    transition_reason TEXT,
    last_error TEXT,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (scope, key)
);
CREATE TABLE IF NOT EXISTS attempts (
    token TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    key TEXT NOT NULL,
    upload_id TEXT,
    sha256 TEXT NOT NULL,
    size INTEGER NOT NULL,
    whole_crc64 TEXT,
    part_size INTEGER NOT NULL,
    part_count INTEGER NOT NULL,
    status TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS attempts_object ON attempts(scope, key);
CREATE TABLE IF NOT EXISTS parts (
    token TEXT NOT NULL,
    number INTEGER NOT NULL,
    offset INTEGER NOT NULL,
    size INTEGER NOT NULL,
    sha256 TEXT,
    crc64 TEXT,
    opaque TEXT,
    status TEXT NOT NULL,
    PRIMARY KEY (token, number)
);
"#;

impl Manifest {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::InvalidInput("manifest path has no file name".into()))?;
        let lock_path = path.with_file_name(format!("{file_name}.lock"));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        lock.try_lock_exclusive().map_err(|_| {
            Error::Locked(format!("manifest lock is held: {}", lock_path.display()))
        })?;

        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
            _lock: lock,
        })
    }

    fn connection(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| Error::Manifest("manifest mutex poisoned".into()))
    }

    #[cfg(test)]
    pub(crate) fn set_test_busy_handler(
        &self,
        handler: impl FnMut(i32) -> bool + Send + 'static,
    ) -> Result<()> {
        Ok(self.connection()?.busy_handler(Some(handler))?)
    }

    pub fn record_scan(
        &self,
        scope: &str,
        entries: &[ScanEntry],
        desired_class: StorageClass,
    ) -> Result<ScanPersist> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        let mut inserted = Vec::new();
        let mut refreshed = 0_usize;
        let mut known = 0_usize;
        for entry in entries {
            let source_path = entry
                .absolute_path
                .to_str()
                .ok_or_else(|| Error::InvalidInput("source path is not valid UTF-8".into()))?;
            let mtime = i64::try_from(entry.fingerprint.modified_unix_millis)
                .map_err(|_| Error::InvalidInput("source mtime does not fit SQLite".into()))?;
            let size = i64::try_from(entry.fingerprint.size)
                .map_err(|_| Error::InvalidInput("source size does not fit SQLite".into()))?;
            let changed = tx.execute(
                r#"
                INSERT OR IGNORE INTO objects
                (scope, key, source_path, source_size, source_mtime_ms, status, desired_class, updated_at_ms)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
                params![
                    scope,
                    entry.key.as_str(),
                    source_path,
                    size,
                    mtime,
                    ObjectStatus::Pending.as_str(),
                    desired_class.as_str(),
                    now
                ],
            )?;
            if changed == 1 {
                inserted.push(entry.key.clone());
                continue;
            }
            // Only rows that have not started uploading may adopt a new source
            // identity. Verified, archived and in-progress rows are immutable
            // until the user explicitly restarts them.
            let refreshed_rows = tx.execute(
                r#"
                UPDATE objects
                SET source_path = ?3, source_size = ?4, source_mtime_ms = ?5, updated_at_ms = ?6
                WHERE scope = ?1 AND key = ?2
                  AND status = 'pending'
                  AND (source_path != ?3 OR source_size != ?4 OR source_mtime_ms != ?5)
                "#,
                params![scope, entry.key.as_str(), source_path, size, mtime, now],
            )?;
            if refreshed_rows == 1 {
                refreshed += 1;
            } else {
                known += 1;
            }
        }
        tx.commit()?;
        Ok(ScanPersist {
            inserted,
            refreshed,
            known,
        })
    }

    pub fn object(&self, scope: &str, key: &ObjectKey) -> Result<Option<ObjectRecord>> {
        let conn = self.connection()?;
        conn.query_row(
            r#"
            SELECT key, source_path, source_size, source_mtime_ms, status, desired_class,
                   storage_class, sha256, attempt_token, etag, version_id, crc_after_copy,
                   transition_class, transition_reason, last_error, updated_at_ms
            FROM objects WHERE scope = ?1 AND key = ?2
            "#,
            params![scope, key.as_str()],
            object_from_row,
        )
        .optional()
        .map_err(Error::from)
    }

    pub fn objects(&self, scope: &str) -> Result<Vec<ObjectRecord>> {
        let conn = self.connection()?;
        let mut statement = conn.prepare(
            r#"
            SELECT key, source_path, source_size, source_mtime_ms, status, desired_class,
                   storage_class, sha256, attempt_token, etag, version_id, crc_after_copy,
                   transition_class, transition_reason, last_error, updated_at_ms
            FROM objects WHERE scope = ?1 ORDER BY key
            "#,
        )?;
        let rows = statement.query_map(params![scope], object_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub fn attempt(&self, token: &str) -> Result<Option<UploadAttempt>> {
        let conn = self.connection()?;
        conn.query_row(
            r#"
            SELECT token, upload_id, sha256, size, whole_crc64, part_size, part_count,
                   status, created_at_ms, updated_at_ms
            FROM attempts WHERE token = ?1
            "#,
            params![token],
            attempt_from_row,
        )
        .optional()
        .map_err(Error::from)
    }

    pub fn parts(&self, token: &str) -> Result<Vec<PartRecord>> {
        let conn = self.connection()?;
        let mut statement = conn.prepare(
            r#"
            SELECT number, offset, size, sha256, crc64, opaque, status
            FROM parts WHERE token = ?1 ORDER BY number
            "#,
        )?;
        let rows = statement.query_map(params![token], part_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)
    }

    pub(crate) fn begin_attempt(&self, attempt: BeginAttempt<'_>) -> Result<UploadAttempt> {
        let BeginAttempt {
            scope,
            key,
            token,
            sha256,
            whole_crc64_xz,
            size,
            part_size,
            parts,
        } = attempt;
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        let part_count =
            u32::try_from(parts.len()).map_err(|_| Error::InvalidInput("too many parts".into()))?;
        let part_size_i64 = i64::try_from(part_size)
            .map_err(|_| Error::InvalidInput("part size does not fit SQLite".into()))?;
        let updated = tx
            .execute(
                r#"
            UPDATE objects
            SET status = ?3, attempt_token = ?4, sha256 = ?5, storage_class = NULL,
                etag = NULL, version_id = NULL, crc_after_copy = NULL,
                transition_class = NULL, transition_reason = NULL, last_error = NULL,
                updated_at_ms = ?6
            WHERE scope = ?1 AND key = ?2
              AND status IN ('pending', 'paused')
            "#,
                params![
                    scope,
                    key.as_str(),
                    ObjectStatus::Uploading.as_str(),
                    token,
                    sha256.value(),
                    now
                ],
            )
            .map_err(|error| Error::Manifest(format!("cannot begin attempt: {error}")))?;
        if updated != 1 {
            return Err(Error::Manifest(
                "object is not ready to begin a new upload attempt".into(),
            ));
        }
        tx.execute(
            r#"
            INSERT INTO attempts
            (token, scope, key, upload_id, sha256, size, whole_crc64, part_size, part_count,
             status, created_at_ms, updated_at_ms)
            VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
            "#,
            params![
                token,
                scope,
                key.as_str(),
                sha256.value(),
                i64::try_from(size)
                    .map_err(|_| Error::InvalidInput("object size does not fit SQLite".into()))?,
                whole_crc64_xz.value(),
                part_size_i64,
                i64::from(part_count),
                AttemptStatus::Planned.as_str(),
                now
            ],
        )?;
        for part in parts {
            tx.execute(
                r#"
                INSERT INTO parts (token, number, offset, size, sha256, crc64, opaque, status)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)
                "#,
                params![
                    token,
                    i64::from(part.number),
                    i64::try_from(part.offset).map_err(|_| Error::InvalidInput(
                        "part offset does not fit SQLite".into()
                    ))?,
                    i64::try_from(part.size)
                        .map_err(|_| Error::InvalidInput("part size does not fit SQLite".into()))?,
                    part.sha256.value(),
                    part.crc64_xz.value(),
                    PartStatus::Planned.as_str(),
                ],
            )?;
        }
        tx.commit()?;
        drop(conn);
        self.attempt(token)?
            .ok_or_else(|| Error::Manifest("attempt disappeared after insert".into()))
    }

    pub(crate) fn set_upload_id(&self, token: &str, upload_id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE attempts SET upload_id = ?2, status = ?3, updated_at_ms = ?4 WHERE token = ?1",
            params![
                token,
                upload_id,
                AttemptStatus::Initiated.as_str(),
                now_millis()?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn set_attempt_status(&self, token: &str, status: AttemptStatus) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE attempts SET status = ?2, updated_at_ms = ?3 WHERE token = ?1",
            params![token, status.as_str(), now_millis()?],
        )?;
        Ok(())
    }

    pub(crate) fn mark_part_uploaded(&self, token: &str, part: &PartRecord) -> Result<()> {
        let conn = self.connection()?;
        let updated = conn.execute(
            r#"
            UPDATE parts
            SET opaque = ?3, status = ?4
            WHERE token = ?1 AND number = ?2
            "#,
            params![
                token,
                i64::from(part.number),
                part.opaque,
                part.status.as_str()
            ],
        )?;
        if updated != 1 {
            return Err(Error::Manifest(format!(
                "part {} is not in the durable plan",
                part.number
            )));
        }
        Ok(())
    }

    pub(crate) fn set_object_state(
        &self,
        scope: &str,
        key: &ObjectKey,
        status: ObjectStatus,
        last_error: Option<&str>,
    ) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            r#"
            UPDATE objects SET status = ?3, last_error = ?4, updated_at_ms = ?5
            WHERE scope = ?1 AND key = ?2
            "#,
            params![
                scope,
                key.as_str(),
                status.as_str(),
                last_error,
                now_millis()?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn mark_paused(&self, scope: &str, key: &ObjectKey) -> Result<()> {
        self.set_object_state(scope, key, ObjectStatus::Paused, None)
    }

    /// Record a terminal "skipped because the remote key already exists" row.
    ///
    /// This is deliberately not `Failed` and not `Verified`: nothing was
    /// written and no ownership is claimed. When `completion_rejected` is set,
    /// the durable attempt is moved from `CompleteUncertain` back to
    /// `ReadyToComplete` in the same transaction, because an explicit
    /// `FileAlreadyExists` answer proves the completion was not applied. That
    /// keeps the multipart upload abortable and resumable without losing part
    /// receipts.
    pub(crate) fn mark_skipped_remote_existing(
        &self,
        scope: &str,
        key: &ObjectKey,
        token: Option<&str>,
        completion_rejected: bool,
        message: &str,
    ) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        if let (Some(token), true) = (token, completion_rejected) {
            tx.execute(
                "UPDATE attempts SET status = ?2, updated_at_ms = ?3
                 WHERE token = ?1 AND status = 'complete_uncertain'",
                params![token, AttemptStatus::ReadyToComplete.as_str(), now],
            )?;
        }
        tx.execute(
            "UPDATE objects SET status = ?3, last_error = ?4, updated_at_ms = ?5
             WHERE scope = ?1 AND key = ?2",
            params![
                scope,
                key.as_str(),
                ObjectStatus::SkippedRemoteExisting.as_str(),
                message,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn mark_failed(&self, scope: &str, key: &ObjectKey, message: &str) -> Result<()> {
        let conn = self.connection()?;
        let now = now_millis()?;
        let token: Option<String> = conn
            .query_row(
                "SELECT attempt_token FROM objects WHERE scope = ?1 AND key = ?2",
                params![scope, key.as_str()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(token) = &token {
            conn.execute(
                "UPDATE attempts SET status = ?2, updated_at_ms = ?3 WHERE token = ?1",
                params![token, AttemptStatus::Failed.as_str(), now],
            )?;
        }
        conn.execute(
            "UPDATE objects SET status = ?3, last_error = ?4, updated_at_ms = ?5 WHERE scope = ?1 AND key = ?2",
            params![
                scope,
                key.as_str(),
                ObjectStatus::Failed.as_str(),
                message,
                now
            ],
        )?;
        Ok(())
    }

    pub(crate) fn mark_complete_uncertain(
        &self,
        scope: &str,
        key: &ObjectKey,
        token: &str,
        message: &str,
    ) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        tx.execute(
            "UPDATE attempts SET status = ?2, updated_at_ms = ?3 WHERE token = ?1",
            params![token, AttemptStatus::CompleteUncertain.as_str(), now],
        )?;
        tx.execute(
            "UPDATE objects SET status = ?3, last_error = ?4, updated_at_ms = ?5 WHERE scope = ?1 AND key = ?2",
            params![
                scope,
                key.as_str(),
                ObjectStatus::CompleteUncertain.as_str(),
                message,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    // Only the caller that just checkpointed Complete and has not dispatched it
    // may use this. If the transaction fails, leave HEAD reconciliation in charge.
    pub(crate) fn mark_complete_paused_before_dispatch(
        &self,
        scope: &str,
        key: &ObjectKey,
        token: &str,
    ) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        let attempt_updated = tx.execute(
            "UPDATE attempts SET status = ?4, updated_at_ms = ?5
             WHERE scope = ?1 AND key = ?2 AND token = ?3 AND status = 'complete_uncertain'",
            params![
                scope,
                key.as_str(),
                token,
                AttemptStatus::ReadyToComplete.as_str(),
                now
            ],
        )?;
        let object_updated = tx.execute(
            "UPDATE objects SET status = ?4, last_error = NULL, updated_at_ms = ?5
             WHERE scope = ?1 AND key = ?2 AND attempt_token = ?3 AND status = 'complete_uncertain'",
            params![scope, key.as_str(), token, ObjectStatus::Paused.as_str(), now],
        )?;
        if attempt_updated != 1 || object_updated != 1 {
            return Err(Error::Manifest(
                "cannot pause the undispatched Complete checkpoint".into(),
            ));
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn mark_complete_ready_after_missing(
        &self,
        scope: &str,
        key: &ObjectKey,
        token: &str,
    ) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        tx.execute(
            "UPDATE attempts SET status = ?2, updated_at_ms = ?3 WHERE token = ?1",
            params![token, AttemptStatus::ReadyToComplete.as_str(), now],
        )?;
        tx.execute(
            "UPDATE objects SET status = ?3, last_error = NULL, updated_at_ms = ?4 WHERE scope = ?1 AND key = ?2",
            params![scope, key.as_str(), ObjectStatus::Uploading.as_str(), now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn mark_verified(
        &self,
        scope: &str,
        key: &ObjectKey,
        token: &str,
        head: &HeadObject,
        crc_after_copy: Option<bool>,
    ) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        tx.execute(
            "UPDATE attempts SET status = ?2, updated_at_ms = ?3 WHERE token = ?1",
            params![token, AttemptStatus::Completed.as_str(), now],
        )?;
        let etag = head.identity.etag.clone();
        let version = head.identity.version_id.clone();
        tx.execute(
            r#"
            UPDATE objects
            SET status = ?3, storage_class = ?4, etag = ?5, version_id = ?6,
                crc_after_copy = ?7, transition_reason = NULL, last_error = NULL,
                updated_at_ms = ?8
            WHERE scope = ?1 AND key = ?2
            "#,
            params![
                scope,
                key.as_str(),
                ObjectStatus::Verified.as_str(),
                head.class.as_str(),
                etag,
                version,
                crc_after_copy.map(|present| if present { 1_i64 } else { 0_i64 }),
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn mark_transition_pending(
        &self,
        scope: &str,
        key: &ObjectKey,
        class: StorageClass,
    ) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            r#"
            UPDATE objects
            SET status = ?3, transition_class = ?4, transition_reason = NULL,
                last_error = NULL, updated_at_ms = ?5
            WHERE scope = ?1 AND key = ?2
            "#,
            params![
                scope,
                key.as_str(),
                ObjectStatus::TransitionPending.as_str(),
                class.as_str(),
                now_millis()?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn mark_transition_uncertain(
        &self,
        scope: &str,
        key: &ObjectKey,
        class: StorageClass,
        message: &str,
    ) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            r#"
            UPDATE objects
            SET status = ?3, transition_class = ?4, last_error = ?5, updated_at_ms = ?6
            WHERE scope = ?1 AND key = ?2
            "#,
            params![
                scope,
                key.as_str(),
                ObjectStatus::TransitionUncertain.as_str(),
                class.as_str(),
                message,
                now_millis()?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn mark_transition_not_eligible(
        &self,
        scope: &str,
        key: &ObjectKey,
        class: StorageClass,
        reason: TransitionReason,
    ) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            r#"
            UPDATE objects
            SET status = ?3, transition_class = ?4, transition_reason = ?5,
                last_error = NULL, updated_at_ms = ?6
            WHERE scope = ?1 AND key = ?2
            "#,
            params![
                scope,
                key.as_str(),
                ObjectStatus::TransitionNotEligible.as_str(),
                class.as_str(),
                reason.as_str(),
                now_millis()?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn mark_archived(
        &self,
        scope: &str,
        key: &ObjectKey,
        head: &HeadObject,
        crc_after_copy: bool,
    ) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            r#"
            UPDATE objects
            SET status = ?3, storage_class = ?4, etag = ?5, version_id = ?6,
                crc_after_copy = ?7, transition_reason = NULL, last_error = NULL,
                updated_at_ms = ?8
            WHERE scope = ?1 AND key = ?2
            "#,
            params![
                scope,
                key.as_str(),
                ObjectStatus::Archived.as_str(),
                head.class.as_str(),
                head.identity.etag,
                head.identity.version_id,
                if crc_after_copy { 1_i64 } else { 0_i64 },
                now_millis()?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn mark_aborted(&self, scope: &str, key: &ObjectKey, token: &str) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let now = now_millis()?;
        tx.execute(
            "UPDATE attempts SET status = ?2, updated_at_ms = ?3 WHERE token = ?1",
            params![token, AttemptStatus::Aborted.as_str(), now],
        )?;
        tx.execute(
            "UPDATE objects SET status = ?3, last_error = ?4, updated_at_ms = ?5 WHERE scope = ?1 AND key = ?2",
            params![
                scope,
                key.as_str(),
                ObjectStatus::Aborted.as_str(),
                "upload aborted by user",
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Explicit user restart of a failed, aborted, or skipped-remote-existing
    /// object. The old attempt and its part plan stay in the manifest as
    /// history; the object drops its attempt token so the next upload starts
    /// fresh. An explicit restart may adopt the current local source
    /// fingerprint, but only for those terminal rows that are not ambiguous.
    pub(crate) fn restart_object(
        &self,
        scope: &str,
        key: &ObjectKey,
        source_path: &str,
        size: u64,
        modified_unix_millis: u128,
    ) -> Result<bool> {
        let conn = self.connection()?;
        let updated = conn.execute(
            r#"
            UPDATE objects
            SET status = ?3, source_path = ?4, source_size = ?5, source_mtime_ms = ?6,
                attempt_token = NULL, sha256 = NULL, storage_class = NULL,
                etag = NULL, version_id = NULL, crc_after_copy = NULL,
                transition_class = NULL, transition_reason = NULL, last_error = NULL,
                updated_at_ms = ?7
            WHERE scope = ?1 AND key = ?2 AND status IN ('failed', 'aborted', 'skipped_remote_existing')
            "#,
            params![
                scope,
                key.as_str(),
                ObjectStatus::Pending.as_str(),
                source_path,
                i64::try_from(size)
                    .map_err(|_| Error::InvalidInput("source size does not fit SQLite".into()))?,
                i64::try_from(modified_unix_millis)
                    .map_err(|_| Error::InvalidInput("source mtime does not fit SQLite".into()))?,
                now_millis()?
            ],
        )?;
        Ok(updated == 1)
    }

    pub fn snapshot(&self, scope: &str, key: &ObjectKey) -> Result<Option<ObjectSnapshot>> {
        let Some(object) = self.object(scope, key)? else {
            return Ok(None);
        };
        let attempt = match &object.attempt_token {
            Some(token) => self.attempt(token)?,
            None => None,
        };
        let parts = match &object.attempt_token {
            Some(token) => self.parts(token)?,
            None => Vec::new(),
        };
        let parts_uploaded = parts.iter().filter(|part| part.uploaded()).count() as u32;
        Ok(Some(ObjectSnapshot {
            key: object.key,
            source_path: object.source_path,
            fingerprint: object.fingerprint,
            status: object.status,
            desired_class: object.desired_class,
            storage_class: object.storage_class,
            sha256: object.sha256,
            attempt_token: object.attempt_token,
            upload_id: attempt
                .as_ref()
                .and_then(|attempt| attempt.upload_id.clone()),
            identity: object.identity,
            parts_uploaded,
            parts_total: attempt.as_ref().map_or(0, |attempt| attempt.part_count),
            crc_after_copy: object.crc_after_copy,
            transition_class: object.transition_class,
            transition_reason: object.transition_reason,
            last_error: object.last_error,
            updated_at_millis: object.updated_at_millis,
        }))
    }

    pub fn snapshots(&self, scope: &str) -> Result<Vec<ObjectSnapshot>> {
        let objects = self.objects(scope)?;
        let mut snapshots = Vec::with_capacity(objects.len());
        for object in objects {
            snapshots.push(
                self.snapshot(scope, &object.key)?
                    .ok_or_else(|| Error::Manifest("object disappeared during snapshot".into()))?,
            );
        }
        Ok(snapshots)
    }
}

fn object_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ObjectRecord> {
    let key_text: String = row.get(0)?;
    let key = ObjectKey::new(key_text).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message,
            )),
        )
    })?;
    let source_path: String = row.get(1)?;
    let size: i64 = row.get(2)?;
    let mtime: i64 = row.get(3)?;
    let status: String = row.get(4)?;
    let desired: String = row.get(5)?;
    let storage_class: Option<String> = row.get(6)?;
    let sha256: Option<String> = row.get(7)?;
    let attempt_token: Option<String> = row.get(8)?;
    let etag: Option<String> = row.get(9)?;
    let version_id: Option<String> = row.get(10)?;
    let crc_after_copy: Option<i64> = row.get(11)?;
    let transition_class: Option<String> = row.get(12)?;
    let transition_reason: Option<String> = row.get(13)?;
    let last_error: Option<String> = row.get(14)?;
    let updated_at_millis: i64 = row.get(15)?;

    Ok(ObjectRecord {
        key,
        source_path: PathBuf::from(source_path),
        fingerprint: FileFingerprint {
            size: size as u64,
            modified_unix_millis: mtime as u128,
        },
        status: ObjectStatus::parse(&status).map_err(to_sql_error)?,
        desired_class: parse_class(&desired).map_err(to_sql_error)?,
        storage_class: storage_class
            .as_deref()
            .map(parse_class)
            .transpose()
            .map_err(to_sql_error)?,
        sha256: sha256.map(|value| Checksum::new(crate::ChecksumAlgorithm::Sha256, value)),
        attempt_token,
        identity: match (etag, version_id) {
            (Some(etag), version_id) => Some(ObjectIdentity {
                etag: Some(etag),
                version_id,
            }),
            (None, Some(version_id)) => Some(ObjectIdentity {
                etag: None,
                version_id: Some(version_id),
            }),
            (None, None) => None,
        },
        crc_after_copy: crc_after_copy.map(|value| value != 0),
        transition_class: transition_class
            .as_deref()
            .map(parse_class)
            .transpose()
            .map_err(to_sql_error)?,
        transition_reason: transition_reason
            .as_deref()
            .map(TransitionReason::parse)
            .transpose()
            .map_err(to_sql_error)?,
        last_error,
        updated_at_millis,
    })
}

fn attempt_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UploadAttempt> {
    let token: String = row.get(0)?;
    let upload_id: Option<String> = row.get(1)?;
    let sha256: String = row.get(2)?;
    let size: i64 = row.get(3)?;
    let whole_crc64: Option<String> = row.get(4)?;
    let part_size: i64 = row.get(5)?;
    let part_count: i64 = row.get(6)?;
    let status: String = row.get(7)?;
    let created_at: i64 = row.get(8)?;
    let updated_at: i64 = row.get(9)?;
    Ok(UploadAttempt {
        token,
        upload_id,
        sha256: Checksum::new(crate::ChecksumAlgorithm::Sha256, sha256),
        size: size as u64,
        whole_crc64_xz: whole_crc64
            .map(|value| Checksum::new(crate::ChecksumAlgorithm::Crc64Xz, value)),
        part_size: part_size as u64,
        part_count: part_count as u32,
        status: AttemptStatus::parse(&status).map_err(to_sql_error)?,
        created_at_millis: created_at,
        updated_at_millis: updated_at,
    })
}

fn part_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PartRecord> {
    let number: i64 = row.get(0)?;
    let offset: i64 = row.get(1)?;
    let size: i64 = row.get(2)?;
    let sha256: Option<String> = row.get(3)?;
    let crc64: Option<String> = row.get(4)?;
    let opaque: Option<String> = row.get(5)?;
    let status: String = row.get(6)?;
    Ok(PartRecord {
        number: number as u32,
        offset: offset as u64,
        size: size as u64,
        sha256: sha256.map(|value| Checksum::new(crate::ChecksumAlgorithm::Sha256, value)),
        crc64_xz: crc64.map(|value| Checksum::new(crate::ChecksumAlgorithm::Crc64Xz, value)),
        opaque,
        status: PartStatus::parse(&status).map_err(to_sql_error)?,
    })
}

fn parse_class(value: &str) -> Result<StorageClass> {
    Ok(match value {
        "Standard" => StorageClass::Standard,
        "IA" => StorageClass::Ia,
        "Archive" => StorageClass::Archive,
        "ColdArchive" => StorageClass::ColdArchive,
        "DeepColdArchive" => StorageClass::DeepColdArchive,
        other => return Err(Error::Manifest(format!("unknown storage class {other:?}"))),
    })
}

fn to_sql_error(error: Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            error.to_string(),
        )),
    )
}

fn now_millis() -> Result<i64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Manifest("system clock predates the epoch".into()))?
        .as_millis();
    i64::try_from(millis).map_err(|_| Error::Manifest("system clock does not fit SQLite".into()))
}
