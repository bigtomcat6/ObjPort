// SPDX-License-Identifier: Apache-2.0
//! Target and confirmed-scope snapshots.
//!
//! A plan is only valid for the target and prefix it was built against. The
//! revision is bumped by [`crate::jobs::JobQueue::change_scope_prefix`]; an
//! apply call compares the plan's complete stamp, so a dialog cannot redirect
//! confirmed objects to a different bucket or prefix.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use objport_core::{ObjectKey, Target};

use crate::jobs::error::JobError;

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// A target plus prefix and a monotonically increasing confirmation revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeStamp {
    target: Target,
    prefix: String,
    revision: u64,
    session: u64,
}

impl ScopeStamp {
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Normalized relative prefix without a trailing slash. Empty means the
    /// storage target's root.
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Scope string suitable for display; it contains no credentials.
    pub fn label(&self) -> String {
        if self.prefix.is_empty() {
            self.target.scope()
        } else {
            format!("{}/{}", self.target.scope(), self.prefix)
        }
    }
}

/// Initial scope supplied by the shell after the user picked a target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobScope {
    target: Target,
    prefix: String,
}

impl JobScope {
    pub fn new(target: Target, prefix: impl AsRef<str>) -> Result<Self, JobError> {
        let prefix = normalize_prefix(prefix.as_ref())?;
        Ok(Self { target, prefix })
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }
}

pub(crate) struct ScopeAuthority {
    target: Target,
    session: u64,
    prefix: Mutex<(String, u64)>,
}

impl ScopeAuthority {
    pub(crate) fn new(scope: &JobScope) -> Self {
        Self {
            target: scope.target.clone(),
            session: NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
            prefix: Mutex::new((scope.prefix.clone(), 0)),
        }
    }

    pub(crate) fn stamp(&self) -> ScopeStamp {
        let (prefix, revision) = self
            .prefix
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        ScopeStamp {
            target: self.target.clone(),
            prefix,
            revision,
            session: self.session,
        }
    }

    pub(crate) fn change_prefix(&self, prefix: &str) -> Result<ScopeStamp, JobError> {
        let prefix = normalize_prefix(prefix)?;
        {
            let mut current = self
                .prefix
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            current.0 = prefix;
            current.1 += 1;
        }
        Ok(self.stamp())
    }

    pub(crate) fn matches(&self, stamp: &ScopeStamp) -> bool {
        self.stamp() == *stamp
    }

    pub(crate) fn owns(&self, stamp: &ScopeStamp) -> bool {
        self.session == stamp.session && self.target == stamp.target
    }
}

pub(crate) fn normalize_prefix(prefix: &str) -> Result<String, JobError> {
    if prefix.is_empty() {
        return Ok(String::new());
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(JobError::InvalidInput(format!(
                "invalid scope prefix: {prefix:?}"
            )));
        }
        if segment.chars().any(|character| character.is_control()) {
            return Err(JobError::InvalidInput(
                "scope prefix contains a control character".into(),
            ));
        }
    }
    // Validate through the shared object-key rules so scope checks and keys
    // cannot disagree about what is relative or safe.
    ObjectKey::new(trimmed).map_err(JobError::InvalidInput)?;
    Ok(trimmed.to_owned())
}

pub(crate) fn key_under_prefix(key: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return !key.is_empty();
    }
    key == prefix
        || key
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_prefix_is_normalized_and_validated() {
        assert_eq!(normalize_prefix(" photos /").unwrap(), " photos ");
        assert!(normalize_prefix("/photos/").is_err());
        assert!(normalize_prefix("photos//").is_err());
        assert_eq!(normalize_prefix("").unwrap(), "");
        assert!(normalize_prefix("../escape").is_err());
        assert!(normalize_prefix("photos//x").is_err());
    }
}
