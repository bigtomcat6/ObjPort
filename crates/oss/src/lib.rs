// SPDX-License-Identifier: Apache-2.0
//! Alibaba Cloud OSS adapter for ObjPort.
//!
//! [`OssStorage`] implements [`objport_core::Storage`] with `oss-native-sdk`.
//! [`browser::OssBrowseStorage`] implements the read/browse contract and also
//! delegates [`objport_core::Storage`] to the upload adapter; it covers object
//! listing, ranged reads, detailed HEAD, folder markers, delete, restore and
//! multipart fragments. [`browser::OssDiscovery`] covers account-level
//! `ListBuckets` without assuming an owner UID.
//!
//! Create-only uploads go to `Standard` first, and archive transitions use a
//! guarded same-key `CopyObject`.
//!
//! Safety rules encoded here:
//!
//! - Create-only uploads positively require `GetBucketVersioning` to report
//!   `NeverEnabled`, because `x-oss-forbid-overwrite` is ignored on versioned
//!   buckets. Any other versioning state is ineligible, and a completion that is
//!   not `create_only` is refused. Versioning is checked again immediately
//!   before completion, so an ordinary multipart create makes two
//!   `GetBucketVersioning` requests.
//! - `CopyObject` requires an externally enforced exclusive prefix and a
//!   usable expected source ETag. The request carries
//!   `x-oss-copy-source-if-match`; OSS has no destination compare-and-swap, so a
//!   concurrent destination writer remains possible outside that prefix.
//! - Same-key copies explicitly replace user metadata with the portable SHA-256
//!   and attempt token, and preserve server-side encryption only when the source
//!   encryption can be expressed safely on the copy. Otherwise the copy is
//!   refused before a request is sent.
//! - Part CRC64/XZ and object SHA-256/attempt metadata are mapped in both
//!   directions. A missing part CRC or malformed owned metadata is a failure,
//!   never success. Missing object CRC after a copy is reported as absent.
//! - The SDK disables redirects and retries, and this adapter adds no retries of
//!   its own. Credentials are held only by the SDK client and are never stored,
//!   formatted, or logged here.

pub mod browser;
mod config;
mod error;
mod mapping;
mod storage;

pub use browser::{OssBrowseCapabilities, OssBrowseStorage, OssDiscovery, OSS_BROWSE_CAPABILITIES};
pub use config::{
    OssConfig, OssConfigError, UploadPartTimeoutPolicy, ACCELERATED_ENDPOINT,
    COPY_TRANSITION_MAX_BYTES, PROVIDER, UPLOAD_PART_TIMEOUT_BASE,
    UPLOAD_PART_TIMEOUT_BYTES_PER_SECOND,
};
pub use oss_native_sdk::Credentials;
pub use storage::OssStorage;
