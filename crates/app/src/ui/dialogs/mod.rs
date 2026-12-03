// SPDX-License-Identifier: Apache-2.0
//! Native GPUI dialogs for the layout-C shell.
//!
//! The module is presentation only. Every dialog owns its form state and
//! returns one typed value through `async_channel`; no dialog constructs an OSS
//! client, reads a credential, or plans a mutation. Planning and execution
//! remain in [`crate::jobs`], connection persistence in
//! [`crate::connections`], and provider probing behind
//! [`connection::ConnectionTester`].
//!
//! Registration is owned by the shell: `pub mod dialogs;` in
//! `crates/app/src/ui/mod.rs`. The exact call shapes are in the session's
//! `dialogs.md` handoff.

pub mod change_class;
pub(crate) mod common;
pub mod compat;
pub mod connection;
pub mod delete;
pub mod download;
pub mod manual_bucket;
pub mod restore;
pub mod state;
pub mod upload;

#[cfg(test)]
mod tests;

pub use change_class::{
    open_change_class_dialog, ChangeClassDialogOutcome, ChangeClassDialogRequest,
};
pub use compat::{
    connection_dialog, upload_dialog, ConnectionDialogEvent, ConnectionDialogFields,
    ConnectionDialogState, ConnectionProviderRow, DialogFieldIssue, UploadChoiceRow,
    UploadDialogEvent, UploadDialogState, UploadGroupRow,
};
pub use connection::{
    open_connection_dialog, provider_cards, ConnectionDialogMode, ConnectionDialogOutcome,
    ConnectionDialogRequest, ConnectionProbeFailure, ConnectionProbeFailureKind,
    ConnectionProbeResult, ConnectionTestRequest, ConnectionTester, UnavailableConnectionTester,
};
pub use delete::{open_delete_dialog, DeleteDialogOutcome, DeleteDialogRequest};
pub use download::{open_download_dialog, DownloadDialogOutcome, DownloadDialogRequest};
pub use manual_bucket::{
    open_manual_bucket_dialog, ManualBucketDialogOutcome, ManualBucketDialogRequest,
};
pub use restore::{open_restore_dialog, RestoreDialogOutcome, RestoreDialogRequest};
pub use upload::{
    open_upload_dialog, UploadDialogOutcome, UploadDialogRequest, UploadDialogStart, UploadTarget,
};

/// Every dialog delivers exactly one typed outcome on this channel.
pub type DialogOutcome<T> = async_channel::Receiver<T>;

/// The dialog width used by the connection editor.
pub const CONNECTION_DIALOG_WIDTH: f32 = common::WIDE_DIALOG_WIDTH;
