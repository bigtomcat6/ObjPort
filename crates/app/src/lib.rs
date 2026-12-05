// SPDX-License-Identifier: Apache-2.0
//! ObjPort front-end crate.
//!
//! The crate is split into a testable, GPUI-free core (settings, credentials,
//! scanning, estimates, bridge contract and the UI state model) and a thin GPUI
//! presentation layer under [`ui`]. Keeping the model separate is what lets the
//! project validate meaningful behavior in CI without launching a GUI.
//!
//! The public surface is documented at the module level; individual fields
//! follow their type documentation.
#![allow(missing_docs)]
// A dropped listing request leaves its folder loading forever; see
// `BrowserState::open_tree_node`.
#![deny(unused_must_use)]

// The developer demo is compiled only in debug builds. Enabling the feature in
// a release profile is a configuration error rather than a silently shipped
// surface.
#[cfg(all(feature = "demo", not(debug_assertions)))]
compile_error!("the `demo` feature is developer-only and must not be enabled in release builds");

pub mod bridge;
pub mod browser_state;
pub mod connections;
pub mod credentials;
#[cfg(all(feature = "demo", debug_assertions))]
pub mod demo;
pub mod engine_bridge;
pub mod estimate;
pub mod i18n;
pub mod jobs;
pub mod model;
pub mod provider;
pub mod scan;
pub mod settings;
pub mod ui;

#[cfg(test)]
mod engine_bridge_tests;
#[cfg(test)]
mod fake_storage;
#[cfg(test)]
mod tests;

pub use bridge::{
    BatchReceipt, BatchRequest, BridgeCapabilities, BridgeCommand, BridgeError, BridgeEvent,
    ConnectionMode, DescribedBridge, ItemId, ItemPhase, ItemStatus, ListRequest, MessageLevel,
    Rejection, RemoteObject, SettingsCheck, TransferBridge, UnavailableBridge,
};
pub use credentials::{AccessCredentials, CredentialError, CredentialStore, SecretString};
pub use engine_bridge::{EngineBridge, EngineBridgeOptions, OssStorageFactory, StorageFactory};
pub use estimate::{
    archive_decision, count_upload_paths, estimate_costs, format_bytes, format_cny, format_count,
    ArchiveDecision, CostEstimate, EstimateInputs, RateBasis, UploadPathCounts, PRICE_SOURCE_URL,
};
pub use i18n::{set_component_locale, tr, Locale, MISSING_TRANSLATION};
pub use model::{
    run_scan, AppModel, BatchState, BrowseState, LibraryState, ScanPhase, Screen,
    SettingsFieldError, StatusMessage,
};
pub use scan::{scan_folder, ScanError, ScanOutcome, ScanProgress, ScanRequest, ScannedFile};
pub use settings::{
    default_settings_path, AppSettings, FileSettingsStore, SettingsIssue, SettingsStore,
    SettingsStoreError, ARCHIVE_COPY_MAX_BYTES, DEFAULT_CONCURRENCY, DEFAULT_EXTENSIONS,
    DEFAULT_PART_SIZE_BYTES, DEFAULT_REGION, MAX_CONCURRENCY, MIN_PART_SIZE_BYTES,
};
pub use ui::{launch, launch_with, ObjPortApp};
