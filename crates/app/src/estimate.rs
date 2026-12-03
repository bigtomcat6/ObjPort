// SPDX-License-Identifier: Apache-2.0
//! Paper cost estimates and archive gating.
//!
//! Every number here is an arithmetic estimate from the unit prices recorded in
//! `docs/aliyun-oss-reference.md` on 2026-12-02 for the Hangzhou region. It is
//! explicitly not a bill and not a quote: capacity, retrieval, traffic,
//! temporary-copy and acceleration prices are not included. Unknown rates are
//! never guessed; the estimate lists what is excluded and links to the live
//! price page instead.

use crate::scan::ScannedFile;
use crate::settings::ARCHIVE_COPY_MAX_BYTES;

/// Hangzhou Standard PUT price from the project reference document.
pub const STANDARD_PUT_CNY_PER_10K: f64 = 0.01;
/// Hangzhou DeepColdArchive direct PUT price from the project reference document.
pub const DEEP_COLD_ARCHIVE_PUT_CNY_PER_10K: f64 = 3.5;
pub const PRICE_SOURCE_URL: &str = "https://www.aliyun.com/price/product#/oss/detail/oss";
pub const PRICE_SNAPSHOT_DATE: &str = "2026-12-02";

/// Metadata HEAD is a GET-class request but its per-request price is not
/// recorded in the reference document, so its fee is shown as unknown rather
/// than guessed.
pub const HEAD_PRICE_NOTE: &str = "HEAD runs are GET-class requests; the GET rate is not recorded in the local reference, so their fee is not estimated.";
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadPathCounts {
    /// Objects at or below the multipart threshold: one PUT each.
    pub single_put_objects: u64,
    /// Objects above the threshold: one UploadPart per part.
    pub multipart_objects: u64,
    pub upload_parts: u64,
    /// A multipart object initiates and completes exactly one upload.
    pub multipart_initiations: u64,
    pub multipart_completions: u64,
    /// One verification HEAD per verified object, when requested.
    pub verification_heads: u64,
}

impl UploadPathCounts {
    pub fn total_puts(&self) -> u64 {
        self.single_put_objects
            + self.upload_parts
            + self.multipart_initiations
            + self.multipart_completions
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EstimateInputs {
    /// Part size used for the multipart arithmetic.
    pub part_size_bytes: u64,
    pub verify_with_head: bool,
    /// Successful retries are billable; these are added as extra PUTs.
    pub paid_retries: u64,
}

impl Default for EstimateInputs {
    fn default() -> Self {
        Self {
            part_size_bytes: crate::settings::DEFAULT_PART_SIZE_BYTES,
            verify_with_head: false,
            paid_retries: 0,
        }
    }
}

impl EstimateInputs {
    pub fn part_size_mib(&self) -> f64 {
        self.part_size_bytes as f64 / (1024.0 * 1024.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateBasis {
    /// The rate is recorded in the local reference for Hangzhou.
    ReferencedHangzhou,
    /// No rate is recorded locally; the estimate shows a count only.
    RateNotRecorded,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CostEstimate {
    pub object_count: u64,
    pub total_bytes: u64,
    pub counts: UploadPathCounts,
    pub paid_retry_puts: u64,
    /// Standard PUT fee for the upload itself, in CNY.
    pub standard_upload_cny: f64,
    /// Direct-to-DeepColdArchive comparison using the same PUT count.
    pub direct_deep_cold_archive_cny: f64,
    /// Standard PUT fee for one manual archive copy per eligible object.
    pub manual_archive_copy_cny: f64,
    pub eligible_archive_objects: u64,
    pub oversized_archive_objects: u64,
    /// HEAD requests whose per-request fee is not recorded locally.
    pub verification_heads: u64,
    pub rate_basis: RateBasis,
    pub excludes: Vec<String>,
    pub source_url: &'static str,
    pub snapshot_date: &'static str,
}

impl CostEstimate {
    pub fn total_puts(&self) -> u64 {
        self.counts.total_puts() + self.paid_retry_puts
    }

    /// One-line label that must accompany every rendered estimate.
    pub fn label(&self) -> String {
        format!(
            "Paper estimate only, not a bill. Uses Hangzhou request rates from {snapshot} \
             (Standard {standard} and DeepColdArchive {dca} CNY per 10,000 requests). \
             Excludes storage, retrieval, temporary copies, internet traffic, transfer acceleration, \
             minimum-storage charges, taxes and any region other than the recorded example.",
            snapshot = self.snapshot_date,
            standard = STANDARD_PUT_CNY_PER_10K,
            dca = DEEP_COLD_ARCHIVE_PUT_CNY_PER_10K,
        )
    }
}

/// Count the upload requests implied by a file list. Objects larger than the
/// part size use multipart; all others use a single PUT.
pub fn count_upload_paths(files: &[ScannedFile], part_size_bytes: u64) -> UploadPathCounts {
    let part_size = part_size_bytes.max(1);
    let mut counts = UploadPathCounts::default();
    for file in files {
        if file.size_bytes <= part_size {
            counts.single_put_objects += 1;
        } else {
            counts.multipart_objects += 1;
            counts.upload_parts += file.size_bytes.div_ceil(part_size);
            counts.multipart_initiations += 1;
            counts.multipart_completions += 1;
        }
    }
    counts
}

pub fn estimate_costs(files: &[ScannedFile], inputs: EstimateInputs) -> CostEstimate {
    let mut counts = count_upload_paths(files, inputs.part_size_bytes);
    counts.verification_heads = if inputs.verify_with_head {
        files.len() as u64
    } else {
        0
    };
    let total_bytes = files.iter().map(|file| file.size_bytes).sum();
    let eligible_archive_objects = files
        .iter()
        .filter(|file| file.size_bytes <= ARCHIVE_COPY_MAX_BYTES)
        .count() as u64;
    let oversized_archive_objects = files.len() as u64 - eligible_archive_objects;
    let paid_retry_puts = inputs.paid_retries;

    let upload_puts = counts.total_puts() as f64 + paid_retry_puts as f64;
    let standard_upload_cny = upload_puts / 10_000.0 * STANDARD_PUT_CNY_PER_10K;
    let direct_deep_cold_archive_cny = upload_puts / 10_000.0 * DEEP_COLD_ARCHIVE_PUT_CNY_PER_10K;
    // Same-key CopyObject is one PUT billed at the source (Standard) class.
    let manual_archive_copy_cny =
        eligible_archive_objects as f64 / 10_000.0 * STANDARD_PUT_CNY_PER_10K;

    let mut excludes = vec![
        "Object storage capacity for any month".to_owned(),
        "Retrieval requests, retrieval capacity and temporary standard-LRS copies".to_owned(),
        "Internet egress and upload ingress (ingress is normally free)".to_owned(),
        "Transfer acceleration (off by default and billed separately)".to_owned(),
        "Minimum-storage-duration top-up charges".to_owned(),
        "GET-class HEAD request fees".to_owned(),
        "Listing request fees and any region other than the recorded Hangzhou example".to_owned(),
        "Taxes, invoices, coupons and exchange rates".to_owned(),
    ];
    excludes.push(HEAD_PRICE_NOTE.to_owned());

    CostEstimate {
        object_count: files.len() as u64,
        total_bytes,
        counts,
        paid_retry_puts,
        standard_upload_cny,
        direct_deep_cold_archive_cny,
        manual_archive_copy_cny,
        eligible_archive_objects,
        oversized_archive_objects,
        verification_heads: counts.verification_heads,
        rate_basis: RateBasis::ReferencedHangzhou,
        excludes,
        source_url: PRICE_SOURCE_URL,
        snapshot_date: PRICE_SNAPSHOT_DATE,
    }
}

/// Why a particular object must stay in Standard after verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveDecision {
    /// Small enough and explicitly selected for a manual archive copy.
    Eligible,
    /// Larger than the conservative same-key CopyObject limit.
    TooLarge,
    /// The optional automatic transition is off; manual action is required.
    AutoDisabled,
    /// Not yet verified, so it must not be archived.
    NotVerified,
}

impl ArchiveDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::Eligible => "Eligible for a manual archive copy",
            Self::TooLarge => "Stays in Standard (over the archive copy limit)",
            Self::AutoDisabled => "Automatic archive is off; use manual batch archive",
            Self::NotVerified => "Not eligible until the upload is verified",
        }
    }

    pub fn is_archivable(self) -> bool {
        matches!(self, Self::Eligible)
    }
}

/// Pure gating used by the UI and by the future bridge adapter.
pub fn archive_decision(
    size_bytes: u64,
    verified: bool,
    manual_batch_chosen: bool,
    auto_archive_enabled: bool,
) -> ArchiveDecision {
    if size_bytes > ARCHIVE_COPY_MAX_BYTES {
        ArchiveDecision::TooLarge
    } else if !verified {
        ArchiveDecision::NotVerified
    } else if manual_batch_chosen || auto_archive_enabled {
        ArchiveDecision::Eligible
    } else {
        ArchiveDecision::AutoDisabled
    }
}

pub fn format_cny(value: f64) -> String {
    if value == 0.0 {
        "CNY 0.00".to_owned()
    } else if value < 0.01 {
        format!("CNY {value:.6}")
    } else {
        format!("CNY {value:.2}")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn format_count(value: u64) -> String {
    let raw = value.to_string();
    let mut rendered = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, character) in raw.chars().enumerate() {
        if index > 0 && (raw.len() - index) % 3 == 0 {
            rendered.push(',');
        }
        rendered.push(character);
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file(id: u64, size_bytes: u64) -> ScannedFile {
        ScannedFile {
            id,
            absolute_path: PathBuf::from(format!("/tmp/{id}.jpg")),
            relative_path: format!("{id}.jpg"),
            key: format!("{id}.jpg"),
            size_bytes,
        }
    }

    #[test]
    fn multipart_counting_matches_reference_formula() {
        // Example B from the reference: 10,000 objects, six 8 MiB parts each.
        let part_size = 8 * 1024 * 1024_u64;
        let files: Vec<ScannedFile> = (0..10_000).map(|id| file(id, part_size * 6)).collect();
        let counts = count_upload_paths(&files, part_size);
        assert_eq!(counts.multipart_objects, 10_000);
        assert_eq!(counts.upload_parts, 60_000);
        assert_eq!(counts.multipart_initiations, 10_000);
        assert_eq!(counts.multipart_completions, 10_000);
        assert_eq!(counts.total_puts(), 80_000);
        assert_eq!(counts.single_put_objects, 0);
    }

    #[test]
    fn exactly_part_size_is_single_put_and_one_byte_more_is_multipart() {
        let part_size = 8 * 1024 * 1024_u64;
        let exact = count_upload_paths(&[file(1, part_size)], part_size);
        assert_eq!(exact.single_put_objects, 1);
        assert_eq!(exact.total_puts(), 1);
        let over = count_upload_paths(&[file(2, part_size + 1)], part_size);
        assert_eq!(over.multipart_objects, 1);
        assert_eq!(over.upload_parts, 2);
        assert_eq!(over.total_puts(), 4);
    }

    #[test]
    fn example_a_matches_reference_arithmetic() {
        // One PUT per object, 10,000 objects at 0.01 CNY / 10,000.
        let files: Vec<ScannedFile> = (0..10_000).map(|id| file(id, 1024)).collect();
        let estimate = estimate_costs(&files, EstimateInputs::default());
        assert_eq!(estimate.total_puts(), 10_000);
        assert!((estimate.standard_upload_cny - 0.01).abs() < 1e-9);
        assert!((estimate.direct_deep_cold_archive_cny - 3.5).abs() < 1e-9);
        assert!((estimate.manual_archive_copy_cny - 0.01).abs() < 1e-9);
    }

    #[test]
    fn retries_are_billable_and_excluded_from_free_errors() {
        let files = [file(1, 10)];
        let estimate = estimate_costs(
            &files,
            EstimateInputs {
                paid_retries: 3,
                ..Default::default()
            },
        );
        assert_eq!(estimate.total_puts(), 4);
        assert!((estimate.standard_upload_cny - 4.0 / 10_000.0 * 0.01).abs() < 1e-12);
    }

    #[test]
    fn archive_gating_is_conservative_and_never_automatic_by_default() {
        assert_eq!(
            archive_decision(ARCHIVE_COPY_MAX_BYTES + 1, true, true, true),
            ArchiveDecision::TooLarge
        );
        assert_eq!(
            archive_decision(100, false, true, true),
            ArchiveDecision::NotVerified
        );
        assert_eq!(
            archive_decision(100, true, false, false),
            ArchiveDecision::AutoDisabled
        );
        assert_eq!(
            archive_decision(100, true, true, false),
            ArchiveDecision::Eligible
        );
        assert_eq!(
            archive_decision(100, true, false, true),
            ArchiveDecision::Eligible
        );
        assert_eq!(
            archive_decision(ARCHIVE_COPY_MAX_BYTES, true, true, false),
            ArchiveDecision::Eligible
        );
    }

    #[test]
    fn estimate_lists_exclusions_and_counts_oversized_objects() {
        let files = [
            file(1, 100),
            file(2, ARCHIVE_COPY_MAX_BYTES),
            file(3, ARCHIVE_COPY_MAX_BYTES + 1),
        ];
        let estimate = estimate_costs(&files, EstimateInputs::default());
        assert_eq!(estimate.eligible_archive_objects, 2);
        assert_eq!(estimate.oversized_archive_objects, 1);
        assert!(estimate.excludes.iter().any(|line| line.contains("egress")));
        assert!(estimate
            .excludes
            .iter()
            .any(|line| line.contains("acceleration")));
        assert!(estimate.excludes.iter().any(|line| line.contains("HEAD")));
        let label = estimate.label();
        assert!(label.contains("not a bill"));
        assert!(label.contains("2026-12-02"));
        assert!(!label.contains("USD"));
    }

    #[test]
    fn verification_heads_are_counted_but_not_priced() {
        let files = [file(1, 10), file(2, 20)];
        let estimate = estimate_costs(
            &files,
            EstimateInputs {
                verify_with_head: true,
                ..Default::default()
            },
        );
        assert_eq!(estimate.verification_heads, 2);
        assert_eq!(estimate.counts.verification_heads, 2);
        assert!((estimate.standard_upload_cny - 2.0 / 10_000.0 * 0.01).abs() < 1e-12);
    }

    #[test]
    fn formatting_is_stable_and_english() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(8 * 1024 * 1024), "8.0 MiB");
        assert_eq!(format_count(80_000), "80,000");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_cny(0.0), "CNY 0.00");
        assert_eq!(format_cny(0.01), "CNY 0.01");
        assert_eq!(format_cny(0.0004), "CNY 0.000400");
    }
}
