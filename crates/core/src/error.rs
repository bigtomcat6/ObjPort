use thiserror::Error;

use crate::storage::{RemoteHeadDetails, StorageError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Bad caller input or an invalid configuration.
    InvalidInput,
    /// Provider capability or eligibility refused the operation.
    Capability,
    /// Durable manifest refused the operation (conflict, wrong state).
    Manifest,
    /// Local filesystem problem.
    Local,
    /// Provider reported a failure.
    Storage,
    /// Integrity evidence was missing or did not match.
    Integrity,
    /// An operation is ambiguous and needs reconciliation/resume.
    Ambiguous,
    /// Another engine process currently owns the manifest.
    Locked,
    /// The target key already exists remotely with a different identity; the
    /// upload was skipped without writing. Distinct from Conflict (local source
    /// mismatch) and Failed (transient/permanent error).
    SkippedRemoteExisting,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    Capability(String),
    #[error("{0}")]
    Manifest(String),
    #[error("local file error: {0}")]
    Local(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("{0}")]
    Integrity(String),
    #[error("{0}")]
    Ambiguous(String),
    #[error("{0}")]
    Locked(String),
    #[error("manifest database error: {0}")]
    Database(#[from] rusqlite::Error),
    /// The remote key already exists and is not this attempt's object. No
    /// bytes were written; the caller reports it as skipped, never as success
    /// or conflict.
    #[error("{message}")]
    SkippedRemoteExisting {
        message: String,
        details: RemoteHeadDetails,
    },
}

impl Error {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidInput(_) => ErrorKind::InvalidInput,
            Self::Capability(_) => ErrorKind::Capability,
            Self::Manifest(_) => ErrorKind::Manifest,
            Self::Local(_) => ErrorKind::Local,
            Self::Storage(_) => ErrorKind::Storage,
            Self::Integrity(_) => ErrorKind::Integrity,
            Self::Ambiguous(_) => ErrorKind::Ambiguous,
            Self::Locked(_) => ErrorKind::Locked,
            Self::Database(_) => ErrorKind::Manifest,
            Self::SkippedRemoteExisting { .. } => ErrorKind::SkippedRemoteExisting,
        }
    }

    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Storage(err) if err.is_transient())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
