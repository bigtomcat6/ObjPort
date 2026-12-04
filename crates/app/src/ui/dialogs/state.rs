// SPDX-License-Identifier: Apache-2.0
//! Pure dialog state and validation.
//!
//! This module deliberately contains no GPUI types and performs no I/O. It is
//! the test surface for every decision a dialog makes before it returns a
//! typed value to the shell: which connection test permits Save, how many
//! restore candidates are already running, which objects a class change must
//! skip, what a delete plan's early-storage exposure is, and how a local
//! selection translates into a paper upload estimate.

use std::collections::BTreeSet;
use std::path::Path;

use objport_core::{early_storage_days, RestorePolicy, StorageCapabilities, StorageClass};

use crate::connections::{
    BucketEntry, Connection, ConnectionDraft, ConnectionId, ConnectionsIssue, EndpointMode,
    Provider, WriteMode,
};
use crate::estimate::{
    estimate_costs, CostEstimate, EstimateInputs, UploadPathCounts, STANDARD_PUT_CNY_PER_10K,
};
use crate::jobs::browse::{
    is_archive_class, BrowseCapabilities, BrowseObject, RestoreMode, RestoreState,
};
use crate::jobs::{DeletePlan, FeeEstimate};
use crate::jobs::{DuplicatePolicy, LocalFile, LocalScanResult};
use crate::jobs::{UploadEntry, UploadLifecycle};
use crate::scan::ScannedFile;

/// The jobs planner refuses more than 100,000 planned objects. The download
/// dialog uses the same cap so a typed `DownloadRequest` is plan-able.
pub const DOWNLOAD_MAX_OBJECTS: usize = 100_000;

/// OSS allows at most 10,000 parts per multipart upload.
pub const MAX_UPLOAD_PARTS: u64 = 10_000;

/// Archive restore copies are limited to one week.
pub const ARCHIVE_RESTORE_MAX_DAYS: u32 = 7;
/// Cold and Deep Cold Archive restore copies are limited to one year.
pub const COLD_RESTORE_MAX_DAYS: u32 = 365;

// ---------------------------------------------------------------------------
// Connection form
// ---------------------------------------------------------------------------

/// What credential input the form currently has for an access key ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretState {
    /// A non-empty secret was typed into this dialog.
    Satisfied,
    /// A secret must be typed: create mode, a changed access key ID, or no
    /// known saved secret.
    Required,
    /// Edit mode may leave the secret empty and keep the saved secret.
    SavedSecretAllowed,
}

/// Decide whether the secret field is enough for a test/save. The secret
/// itself is never inspected beyond `secret_entered`; the caller reads the
/// value only when constructing the request.
pub fn secret_state(
    editing: bool,
    original_access_key_id: Option<&str>,
    current_access_key_id: &str,
    secret_entered: bool,
    secret_saved: bool,
) -> SecretState {
    if secret_entered {
        return SecretState::Satisfied;
    }
    if !editing {
        return SecretState::Required;
    }
    if original_access_key_id != Some(current_access_key_id) {
        return SecretState::Required;
    }
    if secret_saved {
        SecretState::SavedSecretAllowed
    } else {
        SecretState::Required
    }
}

/// The result displayed by the connection dialog after its tester answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeState {
    NotTested,
    Testing,
    ProbeUsable {
        buckets: usize,
        truncated: bool,
    },
    ProbeRestricted {
        request_id: Option<String>,
        ec: Option<String>,
        service_code: Option<String>,
        host_id: Option<String>,
    },
    ProbeFailed {
        kind: ProbeFailureKind,
        request_id: Option<String>,
        ec: Option<String>,
        service_code: Option<String>,
        host_id: Option<String>,
        /// Structured wrong-region data; the renderer composes a localized
        /// message instead of using raw adapter prose.
        region: Option<objport_core::browser::RegionMismatchDetails>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeFailureKind {
    InvalidAccessKey,
    SignatureMismatch,
    PermissionDenied,
    Timeout,
    RegionMismatch,
    Network,
    MissingSecret,
    NotFound,
    Unsupported,
    Transient,
    Permanent,
    Configuration,
    Other,
    Unavailable,
}

impl ProbeFailureKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::InvalidAccessKey => "connection.failure.invalidAccessKey",
            Self::SignatureMismatch => "connection.failure.signature",
            Self::PermissionDenied => "connection.failure.permission",
            Self::Timeout => "connection.failure.timeout",
            Self::RegionMismatch => "connection.failure.region",
            Self::Network => "connection.failure.network",
            Self::MissingSecret => "connection.failure.missingSecret",
            Self::NotFound => "connection.failure.notFound",
            Self::Unsupported => "connection.failure.unsupported",
            Self::Transient => "connection.failure.transient",
            Self::Permanent => "connection.failure.permanent",
            Self::Configuration => "connection.failure.configuration",
            Self::Other => "connection.failure.other",
            Self::Unavailable => "connection.failure.unavailable",
        }
    }
}

/// Save is permitted only after a current successful test. A restricted
/// ListBuckets result is usable once at least one bucket was entered manually.
pub fn connection_save_allowed(
    probe: &ProbeState,
    draft_valid: bool,
    secret: SecretState,
    has_manual_bucket: bool,
) -> bool {
    if !draft_valid || secret == SecretState::Required {
        return false;
    }
    match probe {
        ProbeState::ProbeUsable { .. } => true,
        ProbeState::ProbeRestricted { .. } => has_manual_bucket,
        _ => false,
    }
}

/// Which connection-field validation messages the dialog may show.
///
/// A newly opened form starts with no messages, even when every field is
/// still empty. A field becomes visible after it has actually been blurred;
/// the explicit Test and Save actions reveal every field at once so a failed
/// submit explains itself without waiting for a second blur.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldValidation {
    touched: BTreeSet<&'static str>,
    revealed: bool,
}

impl FieldValidation {
    /// Reveal one field after its input emitted `InputEvent::Blur`.
    pub fn blur(&mut self, field: &'static str) {
        self.touched.insert(field);
    }

    /// Reveal every field after an explicit Test or Save.
    pub fn reveal_all(&mut self) {
        self.revealed = true;
    }

    /// Whether an issue for `field` may be rendered.
    pub fn visible(&self, field: &str) -> bool {
        self.revealed || self.touched.contains(field)
    }
}

/// Key suffix for a connection validation issue, so the rendered error comes
/// from the locale table rather than this module's English diagnostics.
pub fn connection_issue_key(field: &str) -> &'static str {
    match field {
        "label" => "connection.error.label",
        "access_key_id" => "connection.error.accessKeyId",
        "default_region" => "connection.error.region",
        "endpoint" => "connection.error.endpoint",
        "buckets" => "connection.error.bucket",
        "id" => "connection.error.id",
        _ => "connection.error.generic",
    }
}

pub fn first_issue(issues: &[ConnectionsIssue]) -> Option<&ConnectionsIssue> {
    issues.first()
}

/// Validate a bucket name exactly as `connections` does.
pub fn is_valid_bucket_name(name: &str) -> bool {
    (3..=63).contains(&name.len())
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// Validate an OSS region id.
pub fn is_valid_region(region: &str) -> bool {
    !region.is_empty()
        && region.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

/// Normalize and validate a manually entered bucket. Returns `None` when the
/// name or region is malformed; the caller shows a localized field error.
pub fn manual_bucket(name: &str, region: &str) -> Option<BucketEntry> {
    let name = name.trim().to_ascii_lowercase();
    let region = region.trim().to_ascii_lowercase();
    if is_valid_bucket_name(&name) && is_valid_region(&region) {
        Some(BucketEntry { name, region })
    } else {
        None
    }
}

pub fn manual_bucket_valid(name: &str, region: &str) -> bool {
    manual_bucket(name, region).is_some()
}

/// Build the non-secret connection draft from field values. Endpoint text is
/// ignored while automatic endpoint mode is selected.
pub fn connection_draft_from_parts(
    label: String,
    access_key_id: String,
    default_region: String,
    custom_endpoint: Option<String>,
    transfer_acceleration: bool,
    buckets: Vec<BucketEntry>,
) -> ConnectionDraft {
    ConnectionDraft {
        label,
        access_key_id,
        default_region,
        endpoint: match custom_endpoint {
            Some(endpoint) => EndpointMode::Custom { endpoint },
            None => EndpointMode::Auto,
        },
        transfer_acceleration,
        buckets,
    }
}

/// Convert a draft to the resolved connection shape used by the test hook.
/// The provider is fixed to Alibaba OSS in this profile version.
pub fn connection_for_test(id: ConnectionId, draft: &ConnectionDraft) -> Connection {
    let normalized = draft.normalized();
    Connection {
        id,
        label: normalized.label,
        provider: Provider::AlibabaOss,
        access_key_id: normalized.access_key_id,
        default_region: normalized.default_region,
        endpoint: normalized.endpoint,
        transfer_acceleration: normalized.transfer_acceleration,
        buckets: normalized.buckets,
    }
}

/// A short, non-secret access-key preview for the delete confirmation. It is
/// cosmetic only; the dialog never shows the full key in the delete panel.
pub fn masked_access_key(access_key_id: &str) -> String {
    let length = access_key_id.chars().count();
    if length <= 6 {
        return "***".to_owned();
    }
    let prefix: String = access_key_id.chars().take(4).collect();
    let suffix: String = access_key_id
        .chars()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}***{suffix}")
}

// ---------------------------------------------------------------------------
// Upload dialog
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadClassCapability {
    pub class: StorageClass,
    pub direct: bool,
    pub convert_after_verify: bool,
    pub lifecycle: bool,
}

/// Localized, user-facing copy for one storage-class card.
///
/// `description_key` is a flat locale key; `price_cny_per_gb_month` is the
/// example capacity unit price used by the Scheme C design. The values are
/// indicative examples for the China site / East China 1 (Hangzhou), not live
/// quotes: the rendered dialog always follows them with
/// `upload.classPriceCaveat`, and the provider bill remains authoritative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadClassCard {
    pub description_key: &'static str,
    pub price_cny_per_gb_month: Option<&'static str>,
}

/// Plain-language description and indicative Hangzhou unit price for every
/// class the upload dialog can offer. No adapter/implementation wording is
/// exposed here; the copy explains minimum duration and restore cost/time.
pub fn upload_class_card(class: StorageClass) -> UploadClassCard {
    match class {
        StorageClass::Standard => UploadClassCard {
            description_key: "upload.classStandardDesc",
            price_cny_per_gb_month: Some("0.12"),
        },
        StorageClass::Ia => UploadClassCard {
            description_key: "upload.classIaDesc",
            price_cny_per_gb_month: Some("0.08"),
        },
        StorageClass::Archive => UploadClassCard {
            description_key: "upload.classArchiveDesc",
            price_cny_per_gb_month: Some("0.033"),
        },
        StorageClass::ColdArchive => UploadClassCard {
            description_key: "upload.classColdDesc",
            price_cny_per_gb_month: Some("0.015"),
        },
        StorageClass::DeepColdArchive => UploadClassCard {
            description_key: "upload.classDeepColdDesc",
            price_cny_per_gb_month: Some("0.0075"),
        },
    }
}

/// Map the stable class-card ids used by the compatibility renderer back to a
/// storage class. Unknown ids are caller-specific and keep their supplied
/// copy and price.
pub fn upload_class_for_row_id(id: &str) -> Option<StorageClass> {
    match id {
        "standard" => Some(StorageClass::Standard),
        "ia" => Some(StorageClass::Ia),
        "archive" => Some(StorageClass::Archive),
        "cold" => Some(StorageClass::ColdArchive),
        "deep" => Some(StorageClass::DeepColdArchive),
        _ => None,
    }
}

impl UploadClassCapability {
    pub fn standard() -> Self {
        Self {
            class: StorageClass::Standard,
            direct: true,
            convert_after_verify: false,
            lifecycle: false,
        }
    }

    pub fn mode_supported(self, mode: WriteMode) -> bool {
        match mode {
            WriteMode::StandardVerifiedThenConvert => {
                self.class == StorageClass::Standard || self.convert_after_verify
            }
            WriteMode::Direct => self.direct,
            WriteMode::Lifecycle => self.class != StorageClass::Standard && self.lifecycle,
        }
    }
}

/// Build the dialog's class rows from the adapter's typed storage
/// capabilities. Direct upload is offered only for advertised classes;
/// conversion and lifecycle are offered for advertised transition classes.
pub fn upload_capabilities_from_storage(
    capabilities: &StorageCapabilities,
) -> Vec<UploadClassCapability> {
    let mut classes = vec![UploadClassCapability::standard()];
    let add = |classes: &mut Vec<UploadClassCapability>, class: StorageClass| {
        if !classes.iter().any(|item| item.class == class) {
            classes.push(UploadClassCapability {
                class,
                direct: false,
                convert_after_verify: false,
                lifecycle: false,
            });
        }
    };
    for class in &capabilities.direct_classes {
        add(&mut classes, *class);
        if let Some(item) = classes.iter_mut().find(|item| item.class == *class) {
            item.direct = true;
        }
    }
    if let Some(transition) = &capabilities.transition {
        for class in &transition.classes {
            if *class == StorageClass::Standard {
                continue;
            }
            add(&mut classes, *class);
            if let Some(item) = classes.iter_mut().find(|item| item.class == *class) {
                item.convert_after_verify = true;
                item.lifecycle = true;
            }
        }
    }
    classes
}

/// Build the dialog's class rows from the jobs browse capabilities. The
/// browse adapter has a flatter capability list but the same class set.
pub fn upload_capabilities_from_browse(
    capabilities: &BrowseCapabilities,
) -> Vec<UploadClassCapability> {
    let mut classes = vec![UploadClassCapability::standard()];
    let add = |classes: &mut Vec<UploadClassCapability>, class: StorageClass| {
        if !classes.iter().any(|item| item.class == class) {
            classes.push(UploadClassCapability {
                class,
                direct: false,
                convert_after_verify: false,
                lifecycle: false,
            });
        }
    };
    for class in &capabilities.direct_classes {
        add(&mut classes, *class);
        if let Some(item) = classes.iter_mut().find(|item| item.class == *class) {
            item.direct = true;
        }
    }
    if capabilities.change_class {
        for class in &capabilities.change_classes {
            if *class == StorageClass::Standard {
                continue;
            }
            add(&mut classes, *class);
            if let Some(item) = classes.iter_mut().find(|item| item.class == *class) {
                item.convert_after_verify = true;
                item.lifecycle = true;
            }
        }
    }
    classes
}

/// Ensure Standard is always present exactly once, and ignore duplicate
/// classes from a caller.
pub fn normalized_class_capabilities(
    classes: &[UploadClassCapability],
) -> Vec<UploadClassCapability> {
    let mut result = Vec::new();
    for capability in classes {
        if !result
            .iter()
            .any(|item: &UploadClassCapability| item.class == capability.class)
        {
            result.push(*capability);
        }
    }
    if !result
        .iter()
        .any(|item| item.class == StorageClass::Standard)
    {
        result.insert(0, UploadClassCapability::standard());
    }
    result
}

/// Classes with at least one supported write path, in caller order.
pub fn selectable_classes(capabilities: &[UploadClassCapability]) -> Vec<UploadClassCapability> {
    normalized_class_capabilities(capabilities)
        .into_iter()
        .filter(|capability| {
            capability.class == StorageClass::Standard
                || capability.direct
                || capability.convert_after_verify
                || capability.lifecycle
        })
        .collect()
}

/// Available write modes for a class. Standard has no conversion choice.
pub fn available_write_modes(capability: UploadClassCapability) -> Vec<WriteMode> {
    if capability.class == StorageClass::Standard {
        return Vec::new();
    }
    WriteMode::ALL
        .into_iter()
        .filter(|mode| capability.mode_supported(*mode))
        .collect()
}

/// Map the dialog's class/mode selection to the jobs upload lifecycle. This
/// returns `None` instead of silently falling back when the adapter did not
/// advertise the requested path.
pub fn upload_lifecycle(
    class: StorageClass,
    mode: WriteMode,
    capability: UploadClassCapability,
) -> Option<UploadLifecycle> {
    if class == StorageClass::Standard {
        return Some(UploadLifecycle::Standard);
    }
    if !capability.mode_supported(mode) {
        return None;
    }
    match mode {
        WriteMode::StandardVerifiedThenConvert => {
            Some(UploadLifecycle::StandardThenConvert { class })
        }
        WriteMode::Direct => Some(UploadLifecycle::Direct { class }),
        WriteMode::Lifecycle => Some(UploadLifecycle::BucketLifecycle { class }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadCostBasis {
    StandardUpload,
    StandardThenConvert,
    DirectDeepColdArchive,
    DirectClassRateUnrecorded,
    BucketLifecycle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UploadCost {
    pub requests: u64,
    pub paper_fee_cny: Option<f64>,
    pub basis: UploadCostBasis,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UploadEstimateView {
    pub object_count: u64,
    pub total_bytes: u64,
    pub counts: UploadPathCounts,
    pub total_puts: u64,
    pub verification_heads: u64,
    pub eligible_archive_objects: u64,
    pub oversized_archive_objects: u64,
    pub cost: UploadCost,
    pub source_url: &'static str,
    pub snapshot_date: &'static str,
}

/// Convert the jobs local-scan rows into the app's estimate/scan shape. IDs
/// are assigned in file order and only describe the dialog's local view.
pub fn scanned_files(files: &[LocalFile]) -> Vec<ScannedFile> {
    files
        .iter()
        .enumerate()
        .map(|(id, file)| ScannedFile {
            id: id as u64,
            absolute_path: file.source_path.clone(),
            relative_path: file.relative_path.clone(),
            key: file.key.as_str().to_owned(),
            size_bytes: file.size_bytes,
        })
        .collect()
}

/// Request-fee arithmetic for the selected upload path. Only the recorded
/// Hangzhou Standard and DeepColdArchive PUT rates are ever used.
pub fn upload_cost(estimate: &CostEstimate, lifecycle: UploadLifecycle) -> UploadCost {
    let total_puts = estimate.total_puts();
    match lifecycle {
        UploadLifecycle::Standard => UploadCost {
            requests: total_puts,
            paper_fee_cny: Some(estimate.standard_upload_cny),
            basis: UploadCostBasis::StandardUpload,
        },
        UploadLifecycle::StandardThenConvert { .. } => UploadCost {
            requests: total_puts.saturating_add(estimate.eligible_archive_objects),
            paper_fee_cny: Some(estimate.standard_upload_cny + estimate.manual_archive_copy_cny),
            basis: UploadCostBasis::StandardThenConvert,
        },
        UploadLifecycle::Direct {
            class: StorageClass::DeepColdArchive,
        } => UploadCost {
            requests: total_puts,
            paper_fee_cny: Some(estimate.direct_deep_cold_archive_cny),
            basis: UploadCostBasis::DirectDeepColdArchive,
        },
        UploadLifecycle::Direct { .. } => UploadCost {
            requests: total_puts,
            paper_fee_cny: None,
            basis: UploadCostBasis::DirectClassRateUnrecorded,
        },
        UploadLifecycle::BucketLifecycle { .. } => UploadCost {
            requests: total_puts,
            paper_fee_cny: Some(estimate.standard_upload_cny),
            basis: UploadCostBasis::BucketLifecycle,
        },
    }
}

pub fn upload_estimate_view(
    files: &[ScannedFile],
    part_size_bytes: u64,
    lifecycle: UploadLifecycle,
) -> UploadEstimateView {
    let estimate = estimate_costs(
        files,
        EstimateInputs {
            part_size_bytes,
            verify_with_head: true,
            paid_retries: 0,
        },
    );
    UploadEstimateView {
        object_count: estimate.object_count,
        total_bytes: estimate.total_bytes,
        counts: estimate.counts,
        total_puts: estimate.total_puts(),
        verification_heads: estimate.verification_heads,
        eligible_archive_objects: estimate.eligible_archive_objects,
        oversized_archive_objects: estimate.oversized_archive_objects,
        cost: upload_cost(&estimate, lifecycle),
        source_url: estimate.source_url,
        snapshot_date: estimate.snapshot_date,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadPartProblem {
    pub key: String,
    pub parts: u64,
}

/// A file that would need more than OSS's 10,000 parts at the configured part
/// size. The shell must not start the batch in that state.
pub fn upload_part_problem(
    files: &[ScannedFile],
    part_size_bytes: u64,
) -> Option<UploadPartProblem> {
    if part_size_bytes == 0 {
        return files.first().map(|file| UploadPartProblem {
            key: file.key.clone(),
            parts: u64::MAX,
        });
    }
    files.iter().find_map(|file| {
        let parts = file.size_bytes.div_ceil(part_size_bytes);
        if parts > MAX_UPLOAD_PARTS {
            Some(UploadPartProblem {
                key: file.key.clone(),
                parts,
            })
        } else {
            None
        }
    })
}

/// Build the jobs upload entries for a confirmed local scan.
pub fn upload_entries(files: &[LocalFile]) -> Vec<UploadEntry> {
    files
        .iter()
        .map(|file| UploadEntry {
            key: file.key.clone(),
            size_bytes: file.size_bytes,
            source_path: Some(file.source_path.clone()),
        })
        .collect()
}

/// The upload dialog can submit only with a selection, a resolvable lifecycle,
/// and a multipart plan within the 10,000-part limit.
pub fn upload_can_submit(
    selection: Option<&LocalScanResult>,
    lifecycle: Option<UploadLifecycle>,
    part_size_bytes: u64,
) -> bool {
    let Some(selection) = selection else {
        return false;
    };
    if selection.files.is_empty() || lifecycle.is_none() {
        return false;
    }
    let files = scanned_files(&selection.files);
    upload_part_problem(&files, part_size_bytes).is_none()
}

// ---------------------------------------------------------------------------
// Restore dialog
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoreSkipCounts {
    pub running: usize,
    pub already_restored: usize,
    pub not_archive: usize,
    pub unsupported: usize,
    pub unknown: usize,
}

impl RestoreSkipCounts {
    pub fn total(self) -> usize {
        self.running + self.already_restored + self.not_archive + self.unsupported + self.unknown
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePreview {
    pub restorable: usize,
    pub folders: usize,
    pub skipped: RestoreSkipCounts,
    pub min_days: u32,
    pub max_days: u32,
    pub high_allowed: bool,
    pub deep_cold: bool,
    pub classes: Vec<StorageClass>,
}

impl RestorePreview {
    pub fn default_days(&self, requested: u32) -> u32 {
        requested.clamp(self.min_days, self.max_days)
    }

    pub fn days_valid(&self, days: u32) -> bool {
        (self.min_days..=self.max_days).contains(&days)
    }

    pub fn can_submit(&self, days: u32, high: bool) -> bool {
        (self.restorable > 0 || self.folders > 0)
            && self.days_valid(days)
            && (!high || self.high_allowed)
    }

    pub fn mode(high: bool) -> RestoreMode {
        if high {
            RestoreMode::Expedited
        } else {
            RestoreMode::Standard
        }
    }

    /// Known restore requests. Folder descendants are not counted until the
    /// planner preflights them.
    pub fn known_requests(&self) -> u64 {
        self.restorable as u64
    }

    pub fn paper_request_fee_cny(&self) -> Option<f64> {
        let requests = self.known_requests();
        if requests == 0 {
            return None;
        }
        Some(requests as f64 / 10_000.0 * STANDARD_PUT_CNY_PER_10K)
    }
}

pub fn restore_preview(
    candidates: &[BrowseObject],
    capabilities: &BrowseCapabilities,
) -> RestorePreview {
    let mut skipped = RestoreSkipCounts::default();
    let mut folders = 0usize;
    let mut restorable = 0usize;
    let mut classes = Vec::<StorageClass>::new();
    for candidate in candidates {
        if candidate.is_folder || candidate.key.ends_with('/') {
            folders += 1;
            continue;
        }
        if !is_archive_class(candidate.class) {
            skipped.not_archive += 1;
            continue;
        }
        if !capabilities.can_restore_class(candidate.class) {
            skipped.unsupported += 1;
            continue;
        }
        match &candidate.restore {
            RestoreState::InProgress { .. } => skipped.running += 1,
            RestoreState::Restored { .. } => skipped.already_restored += 1,
            RestoreState::Unknown(_) => skipped.unknown += 1,
            RestoreState::NotApplicable | RestoreState::NotRestored => {
                restorable += 1;
                if !classes.contains(&candidate.class) {
                    classes.push(candidate.class);
                }
            }
        }
    }

    let mut min_days = 1u32;
    let mut max_days = if classes.is_empty() && folders == 0 {
        ARCHIVE_RESTORE_MAX_DAYS
    } else {
        COLD_RESTORE_MAX_DAYS
    };
    let mut high_allowed = true;
    for class in &classes {
        if let Some(policy) = RestorePolicy::for_class(*class) {
            min_days = min_days.max(policy.min_days);
            max_days = max_days.min(policy.max_days);
            high_allowed &= policy.tiered;
        }
    }
    if classes.is_empty() {
        high_allowed = true;
    }
    let deep_cold = classes.contains(&StorageClass::DeepColdArchive);

    RestorePreview {
        restorable,
        folders,
        skipped,
        min_days,
        max_days,
        high_allowed,
        deep_cold,
        classes,
    }
}

/// Build the typed restore request. `keys` are the original selection keys;
/// folders are expanded by the jobs planner.
pub fn restore_request(
    preview: &RestorePreview,
    candidates: &[BrowseObject],
    days: u32,
    high: bool,
) -> Option<crate::jobs::RestoreRequest> {
    if !preview.can_submit(days, high) {
        return None;
    }
    Some(crate::jobs::RestoreRequest {
        keys: candidates.iter().map(|row| row.key.clone()).collect(),
        recursive_folders: true,
        mode: RestorePreview::mode(high),
        days,
    })
}

// ---------------------------------------------------------------------------
// Change storage class dialog
// ---------------------------------------------------------------------------

/// Target classes the selector may offer. A missing conservative same-key
/// copy limit disables the flow too, because the jobs preflight refuses it.
pub fn available_change_targets(capabilities: &BrowseCapabilities) -> Vec<StorageClass> {
    if !capabilities.change_class || capabilities.max_change_class_bytes.is_none() {
        return Vec::new();
    }
    let mut result = Vec::new();
    for class in &capabilities.change_classes {
        if *class != StorageClass::Standard && !result.contains(class) {
            result.push(*class);
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Delete confirmation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteObjectRow {
    pub key: String,
    pub size: u64,
    pub class: StorageClass,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteClassCount {
    pub class: StorageClass,
    pub objects: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EarlyDeletionGroup {
    pub class: StorageClass,
    pub objects: usize,
    pub minimum_days: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeletePreview {
    pub objects: usize,
    pub total_bytes: u64,
    pub classes: Vec<DeleteClassCount>,
    pub early_groups: Vec<EarlyDeletionGroup>,
    pub missing: usize,
    pub skipped: usize,
    pub fee_requests: u64,
    pub paper_fee_cny: Option<f64>,
}

impl DeletePreview {
    pub fn can_confirm(&self) -> bool {
        self.objects > 0
    }

    pub fn early_objects(&self) -> usize {
        self.early_groups.iter().map(|group| group.objects).sum()
    }
}

pub fn delete_preview_from(
    objects: &[DeleteObjectRow],
    missing: usize,
    skipped: usize,
    fee: &FeeEstimate,
) -> DeletePreview {
    let mut total_bytes = 0u64;
    let mut classes = Vec::<DeleteClassCount>::new();
    for object in objects {
        total_bytes = total_bytes.saturating_add(object.size);
        match classes.iter_mut().find(|count| count.class == object.class) {
            Some(count) => {
                count.objects += 1;
                count.bytes = count.bytes.saturating_add(object.size);
            }
            None => classes.push(DeleteClassCount {
                class: object.class,
                objects: 1,
                bytes: object.size,
            }),
        }
    }
    let mut early_groups = Vec::<EarlyDeletionGroup>::new();
    for count in &classes {
        if let Some(minimum_days) = early_storage_days(count.class) {
            early_groups.push(EarlyDeletionGroup {
                class: count.class,
                objects: count.objects,
                minimum_days,
            });
        }
    }

    DeletePreview {
        objects: objects.len(),
        total_bytes,
        classes,
        early_groups,
        missing,
        skipped,
        fee_requests: fee.requests,
        paper_fee_cny: fee.paper_fee_cny,
    }
}

pub fn delete_preview(plan: &DeletePlan) -> DeletePreview {
    let objects: Vec<DeleteObjectRow> = plan
        .objects()
        .iter()
        .map(|object| DeleteObjectRow {
            key: object.key.clone(),
            size: object.size,
            class: object.class,
        })
        .collect();
    delete_preview_from(
        &objects,
        plan.missing().len(),
        plan.skipped().len(),
        plan.fee(),
    )
}

pub fn delete_object_samples(plan: &DeletePlan, limit: usize) -> Vec<DeleteObjectRow> {
    plan.objects()
        .iter()
        .take(limit)
        .map(|object| DeleteObjectRow {
            key: object.key.clone(),
            size: object.size,
            class: object.class,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Download dialog
// ---------------------------------------------------------------------------

pub fn download_destination_valid(destination: Option<&Path>) -> bool {
    destination.is_some_and(Path::is_dir)
}

pub fn download_can_submit(destination: Option<&Path>, policy: DuplicatePolicy) -> bool {
    download_destination_valid(destination)
        && matches!(policy, DuplicatePolicy::Skip | DuplicatePolicy::Rename)
}

/// Build the typed request; the planner re-checks the directory and computes
/// every entry. Prefix may be empty (bucket root).
pub fn download_request(
    prefix: &str,
    destination: &Path,
    policy: DuplicatePolicy,
) -> Option<crate::jobs::DownloadRequest> {
    if !download_can_submit(Some(destination), policy) {
        return None;
    }
    Some(crate::jobs::DownloadRequest {
        prefix: prefix.to_owned(),
        destination_root: destination.to_path_buf(),
        duplicate_policy: policy,
        max_objects: DOWNLOAD_MAX_OBJECTS,
    })
}

// ---------------------------------------------------------------------------
// Formatting helper
// ---------------------------------------------------------------------------

/// Replace `{name}` placeholders in a localized template. `tr` returns static
/// text; this only expands runtime counts and paths, never source literals.
pub fn fill(template: &'static str, values: &[(&'static str, String)]) -> String {
    let mut rendered = template.to_owned();
    for (key, value) in values {
        rendered = rendered.replace(&format!("{{{key}}}"), value);
    }
    rendered
}

/// Only the recorded Hangzhou Standard and DeepColdArchive request rates are
/// constants here; the view labels its paper fee basis from these.
pub fn paper_rates() -> (f64, f64) {
    (
        STANDARD_PUT_CNY_PER_10K,
        crate::estimate::DEEP_COLD_ARCHIVE_PUT_CNY_PER_10K,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use objport_core::ObjectKey;
    use std::path::PathBuf;

    fn object(key: &str, size: u64, class: StorageClass, restore: RestoreState) -> BrowseObject {
        BrowseObject {
            key: key.to_owned(),
            size,
            class,
            last_modified: None,
            etag: Some("etag".to_owned()),
            restore,
            sha256: None,
            is_folder: false,
        }
    }

    fn folder(key: &str) -> BrowseObject {
        BrowseObject {
            key: key.to_owned(),
            size: 0,
            class: StorageClass::Standard,
            last_modified: None,
            etag: None,
            restore: RestoreState::NotApplicable,
            sha256: None,
            is_folder: true,
        }
    }

    fn capabilities() -> BrowseCapabilities {
        BrowseCapabilities::conservative()
    }

    fn scanned(key: &str, size: u64) -> ScannedFile {
        ScannedFile {
            id: 1,
            absolute_path: PathBuf::from("/tmp/x"),
            relative_path: key.to_owned(),
            key: key.to_owned(),
            size_bytes: size,
        }
    }

    fn local(key: &str, size: u64) -> LocalFile {
        LocalFile {
            source_path: PathBuf::from("/tmp/x"),
            relative_path: key.to_owned(),
            key: ObjectKey::new(key).unwrap(),
            size_bytes: size,
            modified_unix_millis: 0,
        }
    }

    #[test]
    fn create_requires_a_secret_and_edit_may_keep_the_saved_one() {
        assert_eq!(
            secret_state(false, None, "LTAI", false, true),
            SecretState::Required
        );
        assert_eq!(
            secret_state(true, Some("LTAI"), "LTAI", false, true),
            SecretState::SavedSecretAllowed
        );
        assert_eq!(
            secret_state(true, Some("LTAI"), "LTAI", false, false),
            SecretState::Required
        );
        assert_eq!(
            secret_state(true, Some("LTAI-old"), "LTAI-new", false, true),
            SecretState::Required
        );
        assert_eq!(
            secret_state(true, Some("LTAI-old"), "LTAI-new", true, false),
            SecretState::Satisfied
        );
    }

    #[test]
    fn restricted_test_needs_a_manual_bucket_to_save() {
        let restricted = ProbeState::ProbeRestricted {
            request_id: None,
            ec: None,
            service_code: None,
            host_id: None,
        };
        assert!(!connection_save_allowed(
            &restricted,
            true,
            SecretState::Satisfied,
            false
        ));
        assert!(connection_save_allowed(
            &restricted,
            true,
            SecretState::Satisfied,
            true
        ));
        assert!(!connection_save_allowed(
            &ProbeState::NotTested,
            true,
            SecretState::Satisfied,
            true
        ));
        assert!(connection_save_allowed(
            &ProbeState::ProbeUsable {
                buckets: 3,
                truncated: false
            },
            true,
            SecretState::SavedSecretAllowed,
            false
        ));
    }

    #[test]
    fn manual_bucket_names_and_regions_are_normalized_and_validated() {
        assert_eq!(
            manual_bucket(" Photo-Archive ", " CN-Hangzhou "),
            Some(BucketEntry {
                name: "photo-archive".to_owned(),
                region: "cn-hangzhou".to_owned()
            })
        );
        assert!(manual_bucket("ab", "cn-hangzhou").is_none());
        assert!(manual_bucket("-bad", "cn-hangzhou").is_none());
        assert!(manual_bucket("good-name", "CN Hangzhou").is_none());
        assert!(manual_bucket_valid("good-name", "cn-shanghai"));
    }

    #[test]
    fn masked_access_key_never_returns_the_full_key() {
        let masked = masked_access_key("DEMO-ONLY-ACCESS-KEY-0000");
        assert!(masked.starts_with("DEMO"));
        assert!(masked.ends_with("000"));
        assert!(!masked.contains("ONLY-ACCESS-KEY"));
        assert_ne!(masked, "DEMO-ONLY-ACCESS-KEY-0000");
        assert_eq!(masked_access_key("short"), "***");
    }

    #[test]
    fn standard_is_always_offered_and_modes_follow_capabilities() {
        let deep = UploadClassCapability {
            class: StorageClass::DeepColdArchive,
            direct: false,
            convert_after_verify: true,
            lifecycle: true,
        };
        let classes = normalized_class_capabilities(&[deep]);
        assert_eq!(classes.len(), 2);
        assert_eq!(classes[0].class, StorageClass::Standard);
        assert_eq!(
            available_write_modes(deep),
            vec![WriteMode::StandardVerifiedThenConvert, WriteMode::Lifecycle]
        );
        assert_eq!(
            upload_lifecycle(StorageClass::DeepColdArchive, WriteMode::Direct, deep),
            None
        );
        assert_eq!(
            upload_lifecycle(
                StorageClass::DeepColdArchive,
                WriteMode::StandardVerifiedThenConvert,
                deep
            ),
            Some(UploadLifecycle::StandardThenConvert {
                class: StorageClass::DeepColdArchive
            })
        );
        assert_eq!(
            upload_lifecycle(StorageClass::Standard, WriteMode::Direct, deep),
            Some(UploadLifecycle::Standard)
        );
        assert!(selectable_classes(&[])[0].class == StorageClass::Standard);
    }

    #[test]
    fn upload_capabilities_are_built_from_the_adapter_surface() {
        use objport_core::checksum::ChecksumSupport;
        use objport_core::storage::TransitionCapability;
        let storage = StorageCapabilities {
            create_only: true,
            checksums: ChecksumSupport {
                sha256_metadata: true,
                crc64_xz: true,
            },
            direct_classes: vec![StorageClass::Standard],
            transition: Some(TransitionCapability {
                same_key: true,
                classes: vec![
                    StorageClass::Ia,
                    StorageClass::Archive,
                    StorageClass::ColdArchive,
                    StorageClass::DeepColdArchive,
                ],
                max_bytes: Some(1_000_000_000),
            }),
        };
        let rows = upload_capabilities_from_storage(&storage);
        let deep = rows
            .iter()
            .find(|row| row.class == StorageClass::DeepColdArchive)
            .unwrap();
        assert!(deep.convert_after_verify);
        assert!(!deep.direct);
        assert!(deep.lifecycle);
        assert!(
            rows.iter()
                .find(|row| row.class == StorageClass::Standard)
                .unwrap()
                .direct
        );

        let browse = upload_capabilities_from_browse(&capabilities());
        assert!(browse
            .iter()
            .any(|row| row.class == StorageClass::Archive && row.convert_after_verify));
        assert_eq!(selectable_classes(&rows).len(), rows.len());
    }

    #[test]
    fn restore_all_running_has_nothing_to_submit() {
        let candidates = [object(
            "a.bin",
            1,
            StorageClass::ColdArchive,
            RestoreState::InProgress {
                mode: "Standard".to_owned(),
                expires_at: None,
            },
        )];
        let preview = restore_preview(&candidates, &capabilities());
        assert_eq!(preview.restorable, 0);
        assert_eq!(preview.skipped.running, 1);
        assert!(!preview.can_submit(7, false));
    }

    #[test]
    fn upload_submission_needs_a_selection() {
        assert!(!upload_can_submit(
            None,
            Some(UploadLifecycle::Standard),
            8 * 1024 * 1024
        ));
        let empty = LocalScanResult::default();
        assert!(!upload_can_submit(
            Some(&empty),
            Some(UploadLifecycle::Standard),
            8 * 1024 * 1024
        ));
    }

    #[test]
    fn upload_estimate_uses_estimate_rs_and_labels_the_basis() {
        let files = [scanned("a.raw", 8 * 1024 * 1024 + 1), scanned("b.raw", 10)];
        let view = upload_estimate_view(
            &files,
            8 * 1024 * 1024,
            UploadLifecycle::StandardThenConvert {
                class: StorageClass::DeepColdArchive,
            },
        );
        assert_eq!(view.object_count, 2);
        assert_eq!(view.total_bytes, 8 * 1024 * 1024 + 11);
        assert_eq!(view.counts.multipart_objects, 1);
        assert_eq!(view.counts.upload_parts, 2);
        assert_eq!(view.total_puts, 1 + 2 + 1 + 1);
        assert_eq!(view.cost.basis, UploadCostBasis::StandardThenConvert);
        assert_eq!(view.verification_heads, 2);
    }

    #[test]
    fn direct_cold_and_unrecorded_classes_are_distinct() {
        let files = [scanned("a.raw", 10)];
        let cost = upload_estimate_view(
            &files,
            8 * 1024 * 1024,
            UploadLifecycle::Direct {
                class: StorageClass::DeepColdArchive,
            },
        )
        .cost;
        assert_eq!(cost.basis, UploadCostBasis::DirectDeepColdArchive);
        assert!(cost.paper_fee_cny.is_some());

        let other = upload_estimate_view(
            &files,
            8 * 1024 * 1024,
            UploadLifecycle::Direct {
                class: StorageClass::Archive,
            },
        )
        .cost;
        assert_eq!(other.basis, UploadCostBasis::DirectClassRateUnrecorded);
        assert!(other.paper_fee_cny.is_none());
    }

    #[test]
    fn upload_parts_over_ten_thousand_block_submission() {
        let file = local("huge.raw", 100 * 1024 * 1024 * 1000);
        let scanned = scanned_files(std::slice::from_ref(&file));
        let problem = upload_part_problem(&scanned, 100 * 1024).unwrap();
        assert_eq!(problem.parts, 1_024_000);
        assert!(!upload_can_submit(
            Some(&LocalScanResult {
                files: vec![file],
                total_bytes: 100 * 1024 * 1024 * 1000,
                ..LocalScanResult::default()
            }),
            Some(UploadLifecycle::Standard),
            100 * 1024
        ));
    }

    #[test]
    fn restore_preview_limits_days_and_skips_running_restores() {
        let candidates = [
            object("a.bin", 1, StorageClass::Archive, RestoreState::NotRestored),
            object(
                "b.bin",
                1,
                StorageClass::Archive,
                RestoreState::InProgress {
                    mode: "Standard".to_owned(),
                    expires_at: None,
                },
            ),
            object(
                "c.bin",
                1,
                StorageClass::Archive,
                RestoreState::Restored { expires_at: None },
            ),
            object(
                "d.bin",
                1,
                StorageClass::Standard,
                RestoreState::NotApplicable,
            ),
        ];
        let preview = restore_preview(&candidates, &capabilities());
        assert_eq!(preview.restorable, 1);
        assert_eq!(preview.skipped.running, 1);
        assert_eq!(preview.skipped.already_restored, 1);
        assert_eq!(preview.skipped.not_archive, 1);
        assert_eq!(preview.max_days, 7);
        assert!(!preview.high_allowed);
        assert!(preview.days_valid(7));
        assert!(!preview.days_valid(8));
        assert!(preview.can_submit(7, false));
        assert!(!preview.can_submit(7, true));
        assert_eq!(preview.default_days(10), 7);
        assert!(preview.paper_request_fee_cny().is_some());
    }

    #[test]
    fn cold_restore_allows_a_year_and_high_priority() {
        let candidates = [object(
            "deep.bin",
            1,
            StorageClass::DeepColdArchive,
            RestoreState::NotRestored,
        )];
        let preview = restore_preview(&candidates, &capabilities());
        assert_eq!(preview.max_days, 365);
        assert!(preview.high_allowed);
        assert!(preview.deep_cold);
        assert!(preview.can_submit(365, true));
        assert!(!preview.can_submit(366, true));
        let request = restore_request(&preview, &candidates, 365, true).unwrap();
        assert_eq!(request.mode, RestoreMode::Expedited);
        assert_eq!(request.days, 365);
        assert!(request.recursive_folders);
    }

    #[test]
    fn folders_are_pass_through_and_do_not_block_submission() {
        let candidates = [folder("photos/")];
        let preview = restore_preview(&candidates, &capabilities());
        assert_eq!(preview.folders, 1);
        assert_eq!(preview.restorable, 0);
        assert_eq!(preview.max_days, 365);
        assert!(preview.can_submit(7, false));
    }

    #[test]
    fn empty_restore_selection_uses_the_strict_archive_range() {
        let preview = restore_preview(&[], &capabilities());
        assert_eq!(preview.max_days, ARCHIVE_RESTORE_MAX_DAYS);
        assert!(!preview.can_submit(7, false));
    }

    #[test]
    fn change_targets_exclude_standard_and_need_the_copy_limit() {
        assert_eq!(
            available_change_targets(&capabilities()),
            vec![
                StorageClass::Ia,
                StorageClass::Archive,
                StorageClass::ColdArchive,
                StorageClass::DeepColdArchive,
            ]
        );

        let mut no_limit = capabilities();
        no_limit.max_change_class_bytes = None;
        assert!(available_change_targets(&no_limit).is_empty());

        let mut no_transition = capabilities();
        no_transition.change_class = false;
        assert!(available_change_targets(&no_transition).is_empty());

        let mut standard_only = capabilities();
        standard_only.change_classes = vec![StorageClass::Standard];
        assert!(available_change_targets(&standard_only).is_empty());
    }

    #[test]
    fn delete_preview_counts_descendants_classes_and_early_storage() {
        let rows = [
            DeleteObjectRow {
                key: "a.bin".to_owned(),
                size: 10,
                class: StorageClass::DeepColdArchive,
            },
            DeleteObjectRow {
                key: "b.bin".to_owned(),
                size: 20,
                class: StorageClass::DeepColdArchive,
            },
            DeleteObjectRow {
                key: "c.bin".to_owned(),
                size: 30,
                class: StorageClass::Standard,
            },
        ];
        let fee = FeeEstimate {
            requests: 3,
            paper_fee_cny: Some(0.000003),
            basis: "DeleteObject".to_owned(),
        };
        let preview = delete_preview_from(&rows, 2, 4, &fee);
        assert_eq!(preview.objects, 3);
        assert_eq!(preview.total_bytes, 60);
        assert_eq!(preview.classes.len(), 2);
        assert_eq!(preview.early_groups.len(), 1);
        assert_eq!(preview.early_groups[0].minimum_days, 180);
        assert_eq!(preview.early_objects(), 2);
        assert_eq!(preview.missing, 2);
        assert_eq!(preview.skipped, 4);
        assert_eq!(preview.fee_requests, 3);
        assert!(preview.paper_fee_cny.is_some());
        assert!(preview.can_confirm());
        let empty = delete_preview_from(&[], 0, 0, &fee);
        assert!(!empty.can_confirm());
    }

    #[test]
    fn download_needs_an_existing_directory_and_a_non_overwrite_policy() {
        let temp = tempfile::tempdir().unwrap();
        assert!(download_can_submit(
            Some(temp.path()),
            DuplicatePolicy::Skip
        ));
        assert!(!download_can_submit(
            Some(Path::new("/definitely/not/a/directory")),
            DuplicatePolicy::Rename
        ));
        assert!(!download_can_submit(None, DuplicatePolicy::Skip));
        let request = download_request("photos/", temp.path(), DuplicatePolicy::Rename).unwrap();
        assert_eq!(request.max_objects, DOWNLOAD_MAX_OBJECTS);
        assert_eq!(request.duplicate_policy, DuplicatePolicy::Rename);
    }

    #[test]
    fn connection_issue_keys_are_stable() {
        assert_eq!(
            connection_issue_key("access_key_id"),
            "connection.error.accessKeyId"
        );
        assert_eq!(connection_issue_key("nope"), "connection.error.generic");
    }

    #[test]
    fn connection_validation_starts_hidden_and_follows_blur_or_reveal() {
        let mut validation = FieldValidation::default();
        for field in ["label", "access_key_id", "default_region", "endpoint"] {
            assert!(
                !validation.visible(field),
                "a freshly opened form must not show {field}"
            );
        }

        validation.blur("label");
        assert!(validation.visible("label"));
        assert!(!validation.visible("access_key_id"));

        validation.blur("endpoint");
        assert!(validation.visible("endpoint"));

        validation.reveal_all();
        for field in ["label", "access_key_id", "default_region", "endpoint"] {
            assert!(
                validation.visible(field),
                "{field} must be revealed on Save"
            );
        }
    }

    #[test]
    fn upload_class_cards_are_user_facing_and_carry_a_reference_price() {
        let standard = upload_class_card(StorageClass::Standard);
        assert_eq!(standard.description_key, "upload.classStandardDesc");
        assert_eq!(standard.price_cny_per_gb_month, Some("0.12"));

        let deep = upload_class_card(StorageClass::DeepColdArchive);
        assert_eq!(deep.description_key, "upload.classDeepColdDesc");
        assert_eq!(deep.price_cny_per_gb_month, Some("0.0075"));

        for class in [
            StorageClass::Standard,
            StorageClass::Ia,
            StorageClass::Archive,
            StorageClass::ColdArchive,
            StorageClass::DeepColdArchive,
        ] {
            let card = upload_class_card(class);
            assert!(
                card.description_key.starts_with("upload.class"),
                "{class:?} must not reuse developer wording"
            );
            assert!(
                card.price_cny_per_gb_month.is_some(),
                "{class:?} must show the reference price"
            );
            assert_eq!(
                upload_class_for_row_id(card.description_key),
                None,
                "description keys are not row ids"
            );
        }
    }

    #[test]
    fn compatibility_class_ids_map_to_the_five_supported_classes() {
        assert_eq!(
            upload_class_for_row_id("standard"),
            Some(StorageClass::Standard)
        );
        assert_eq!(upload_class_for_row_id("ia"), Some(StorageClass::Ia));
        assert_eq!(
            upload_class_for_row_id("archive"),
            Some(StorageClass::Archive)
        );
        assert_eq!(
            upload_class_for_row_id("cold"),
            Some(StorageClass::ColdArchive)
        );
        assert_eq!(
            upload_class_for_row_id("deep"),
            Some(StorageClass::DeepColdArchive)
        );
        assert_eq!(upload_class_for_row_id("custom"), None);
    }

    #[test]
    fn fill_replaces_named_placeholders_only() {
        let rendered = fill(
            "Found {count} at {percent}",
            &[("count", "3".to_owned()), ("percent", "50%".to_owned())],
        );
        assert_eq!(rendered, "Found 3 at 50%");
        let (standard, cold) = paper_rates();
        assert_eq!(standard, STANDARD_PUT_CNY_PER_10K);
        assert_eq!(cold, crate::estimate::DEEP_COLD_ARCHIVE_PUT_CNY_PER_10K);
    }
}
