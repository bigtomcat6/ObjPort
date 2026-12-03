// SPDX-License-Identifier: Apache-2.0
//! Errors returned by the jobs layer.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum JobError {
    #[error("invalid job input: {0}")]
    InvalidInput(String),
    #[error("the queue is not accepting work: {0}")]
    QueueClosed(String),
    #[error("no upload engine is configured")]
    NoUploadEngine,
    #[error("the upload engine target does not match the queue scope")]
    TargetMismatch,
    #[error("the queue worker could not start: {0}")]
    Worker(String),
    #[error("remote operation failed: {0}")]
    Remote(#[from] objport_core::browser::BrowseError),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Error)]
pub enum PlanError {
    #[error("{0}")]
    Job(#[from] JobError),
    #[error("remote operation failed: {0}")]
    Remote(#[from] objport_core::browser::BrowseError),
    #[error("invalid plan request: {0}")]
    InvalidInput(String),
    #[error("object already exists: {0}")]
    AlreadyExists(String),
    #[error("the selected storage target does not support {0}")]
    Unsupported(String),
    #[error("the object list is empty")]
    Empty,
    #[error("object key is outside the confirmed scope: {0}")]
    OutsideScope(String),
    #[error("too many objects for one confirmed plan (limit {limit})")]
    TooManyObjects { limit: usize },
    #[error("the page response was truncated without a continuation token")]
    MissingContinuation,
}

#[derive(Debug, Error)]
pub enum QueueError {
    #[error("{0}")]
    Job(#[from] JobError),
    #[error("a confirmed plan was made for a different scope; rebuild it")]
    StaleScope,
    #[error("the plan was not confirmed")]
    Unconfirmed,
    #[error("the plan has no actionable objects")]
    EmptyPlan,
    #[error("the queue is not accepting work")]
    Closed,
}

#[derive(Debug, Error)]
pub enum SubmitError {
    #[error("{0}")]
    Queue(#[from] QueueError),
    #[error("the plan was not confirmed")]
    Unconfirmed,
    #[error("the plan scope changed after preview; rebuild the plan")]
    StaleScope,
    #[error("the plan has no actionable objects")]
    EmptyPlan,
}
