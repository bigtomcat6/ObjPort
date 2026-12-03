//! Object data workflows: recursive delete with explicit confirmation and
//! restore policy/requests.
//!
//! Delete first pages through the browse contract without mutating anything,
//! then asks the caller's confirmation function, then submits quiet delete
//! batches of at most 1000 keys. Every requested key is accounted for as
//! confirmed, failed, unconfirmed or (after an interrupted batch) unattempted.
//! A later batch failure keeps the receipts already returned by earlier
//! batches; it is never retried and never reported as complete. No provider
//! credential is read here.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::browser::{
    collect_directory, BrowseError, BrowseStorage, DeleteBatchResult, DeleteFailure,
    RestoreOutcome, RestorePriority, RestoreState,
};
use crate::storage::{ObjectKey, StorageClass};

/// Maximum number of keys in one quiet delete request.
pub const DELETE_BATCH_LIMIT: usize = 1000;

/// A confirmable recursive delete plan. The prefix ends in one trailing `/`
/// and every key is at or below it. A real folder marker returned
/// by the listing (`foo/`) is kept as an exact marker key; a marker is never
/// synthesized for a listing that did not return one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletePlan {
    pub prefix: String,
    pub keys: Vec<ObjectKey>,
}

impl DeletePlan {
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// A quiet-delete request that failed before returning per-key receipts.
/// The keys in that batch are retained as unconfirmed because the provider may
/// have applied some or all of them; later batches are retained as unattempted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteBatchInterruption {
    /// Zero-based batch index within the confirmed key set.
    pub batch_index: usize,
    pub batch_size: usize,
    /// The provider error, including any `request_id`/`error_code` diagnostic.
    pub error: BrowseError,
}

/// Aggregated quiet-delete accounting for a whole confirmed key set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeleteReport {
    pub requested: usize,
    pub confirmed: Vec<ObjectKey>,
    pub failed: Vec<DeleteFailure>,
    pub unconfirmed: Vec<ObjectKey>,
    /// Keys after an interrupted batch that were never submitted.
    pub unattempted: Vec<ObjectKey>,
    pub interrupted: Option<DeleteBatchInterruption>,
}

impl DeleteReport {
    /// Counts of confirmed keys, per-key failures and ambiguous keys. Keys in
    /// [`Self::unattempted`] are reported separately.
    pub fn counts(&self) -> (usize, usize, usize) {
        (
            self.confirmed.len(),
            self.failed.len(),
            self.unconfirmed.len(),
        )
    }

    pub fn unattempted_count(&self) -> usize {
        self.unattempted.len()
    }

    /// Every requested key has a receipt and no batch was interrupted. An
    /// unconfirmed receipt still counts as accounted for, but is not a success.
    pub fn is_complete(&self) -> bool {
        self.interrupted.is_none()
            && self.unattempted.is_empty()
            && self.confirmed.len() + self.failed.len() + self.unconfirmed.len() == self.requested
    }
}

/// A completed delete attempt is not necessarily a successful one. Inspect
/// [`DeleteReport::is_complete`], [`DeleteReport::counts`] and
/// [`DeleteReport::interrupted`] before presenting success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecursiveDeleteOutcome {
    Cancelled(DeletePlan),
    Deleted(DeleteReport),
}

/// Page through the prefix without deleting anything. A listing that violates
/// the recursive contract fails closed.
pub async fn plan_recursive_delete(
    storage: &dyn BrowseStorage,
    prefix: &str,
) -> Result<DeletePlan, BrowseError> {
    ObjectKey::folder_marker(prefix).map_err(BrowseError::permanent)?;
    let prefix = prefix.to_owned();
    let page = collect_directory(storage, &prefix, None).await?;
    if !page.prefixes.is_empty() {
        return Err(BrowseError::unsupported(
            "recursive listing returned grouped prefixes instead of every object",
        ));
    }
    let mut keys = Vec::with_capacity(page.objects.len());
    for object in page.objects {
        if !object.key.as_str().starts_with(&prefix) {
            return Err(BrowseError::integrity(format!(
                "recursive listing returned key {} outside prefix {prefix}",
                object.key
            )));
        }
        keys.push(object.key);
    }
    Ok(DeletePlan { prefix, keys })
}

/// Delete a whole folder after paging first and obtaining confirmation.
/// Cancellation is a distinct outcome and performs no mutation.
pub async fn delete_prefix<F>(
    storage: &dyn BrowseStorage,
    prefix: &str,
    confirm: F,
) -> Result<RecursiveDeleteOutcome, BrowseError>
where
    F: FnOnce(&DeletePlan) -> bool,
{
    let plan = plan_recursive_delete(storage, prefix).await?;
    if !confirm(&plan) {
        return Ok(RecursiveDeleteOutcome::Cancelled(plan));
    }
    if plan.is_empty() {
        return Ok(RecursiveDeleteOutcome::Deleted(DeleteReport {
            requested: 0,
            ..DeleteReport::default()
        }));
    }
    execute_delete_plan(storage, &plan)
        .await
        .map(RecursiveDeleteOutcome::Deleted)
}

/// Delete exactly the supplied keys in quiet batches of at most
/// [`DELETE_BATCH_LIMIT`]. The call is scoped to these keys; it never lists a
/// prefix or retries a batch. A batch-level failure stops the operation and is
/// retained in the report with the failing batch as unconfirmed and every
/// later key as unattempted.
pub async fn delete_keys(
    storage: &dyn BrowseStorage,
    keys: &[ObjectKey],
) -> Result<DeleteReport, BrowseError> {
    let mut unique = BTreeSet::new();
    for key in keys {
        if !unique.insert(key.as_str()) {
            return Err(BrowseError::integrity(format!(
                "delete request contains duplicate key: {key}"
            )));
        }
    }

    let mut report = DeleteReport {
        requested: keys.len(),
        ..DeleteReport::default()
    };
    for (batch_index, chunk) in keys.chunks(DELETE_BATCH_LIMIT).enumerate() {
        let batch = match storage.delete_quiet(chunk).await {
            Ok(batch) => batch,
            Err(error) => {
                interrupt_batch(&mut report, keys, batch_index, chunk, error);
                break;
            }
        };
        if let Err(error) = absorb_batch(chunk, batch, &mut report) {
            // The response is ambiguous: do not retry it and do not trust any
            // partial classification. Preserve earlier batches, mark this
            // batch unconfirmed, and stop before submitting anything else.
            interrupt_batch(&mut report, keys, batch_index, chunk, error);
            break;
        }
    }
    Ok(report)
}

async fn execute_delete_plan(
    storage: &dyn BrowseStorage,
    plan: &DeletePlan,
) -> Result<DeleteReport, BrowseError> {
    delete_keys(storage, &plan.keys).await
}

fn interrupt_batch(
    report: &mut DeleteReport,
    keys: &[ObjectKey],
    batch_index: usize,
    batch: &[ObjectKey],
    error: BrowseError,
) {
    report.unconfirmed.extend(batch.iter().cloned());
    let submitted = batch_index * DELETE_BATCH_LIMIT + batch.len();
    report
        .unattempted
        .extend(keys[submitted.min(keys.len())..].iter().cloned());
    report.interrupted = Some(DeleteBatchInterruption {
        batch_index,
        batch_size: batch.len(),
        error,
    });
}

fn absorb_batch(
    expected: &[ObjectKey],
    batch: DeleteBatchResult,
    report: &mut DeleteReport,
) -> Result<(), BrowseError> {
    let expected: BTreeMap<&str, &ObjectKey> =
        expected.iter().map(|key| (key.as_str(), key)).collect();
    let mut seen = BTreeSet::new();
    let mut confirmed = Vec::new();
    let mut failed = Vec::new();
    let mut unconfirmed = Vec::new();

    for key in batch.confirmed {
        classify(&expected, &mut seen, key.as_str())?;
        confirmed.push(key);
    }
    for failure in batch.failed {
        classify(&expected, &mut seen, failure.key.as_str())?;
        failed.push(failure);
    }
    for key in batch.unconfirmed {
        classify(&expected, &mut seen, key.as_str())?;
        unconfirmed.push(key);
    }

    // A quiet provider may omit a key from every list. Never silently drop it:
    // the caller must see that the outcome is unconfirmed. Keep the original
    // key so a folder marker keeps its exact trailing slash.
    for (name, key) in &expected {
        if !seen.contains(*name) {
            unconfirmed.push((*key).clone());
        }
    }

    report.confirmed.extend(confirmed);
    report.failed.extend(failed);
    report.unconfirmed.extend(unconfirmed);
    Ok(())
}

fn classify<'a>(
    expected: &BTreeMap<&'a str, &'a ObjectKey>,
    seen: &mut BTreeSet<&'a str>,
    key: &str,
) -> Result<(), BrowseError> {
    let expected_key = expected.get(key).copied().ok_or_else(|| {
        BrowseError::integrity(format!("quiet delete returned unexpected key {key}"))
    })?;
    if !seen.insert(expected_key.as_str()) {
        return Err(BrowseError::integrity(format!(
            "quiet delete classified key {key} more than once"
        )));
    }
    Ok(())
}

/// Restore limits for one storage class. Archive has no tier selection; cold
/// archive classes offer Standard/High. `early_storage_days` is the minimum
/// storage duration prompt data (DeepColdArchive = 180 days).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePolicy {
    pub class: StorageClass,
    pub min_days: u32,
    pub max_days: u32,
    pub tiered: bool,
    pub early_storage_days: Option<u32>,
}

impl RestorePolicy {
    pub const fn for_class(class: StorageClass) -> Option<Self> {
        match class {
            StorageClass::Standard | StorageClass::Ia => None,
            StorageClass::Archive => Some(Self {
                class,
                min_days: 1,
                max_days: 7,
                tiered: false,
                early_storage_days: early_storage_days(class),
            }),
            StorageClass::ColdArchive | StorageClass::DeepColdArchive => Some(Self {
                class,
                min_days: 1,
                max_days: 365,
                tiered: true,
                early_storage_days: early_storage_days(class),
            }),
        }
    }

    pub fn validate(&self, days: u32, priority: RestorePriority) -> Result<(), BrowseError> {
        if !(self.min_days..=self.max_days).contains(&days) {
            return Err(BrowseError::unsupported(format!(
                "{} restore days must be between {} and {}, got {days}",
                self.class, self.min_days, self.max_days
            )));
        }
        let priority_allowed = if self.tiered {
            matches!(priority, RestorePriority::Standard | RestorePriority::High)
        } else {
            priority == RestorePriority::Standard
        };
        if !priority_allowed {
            let allowed = if self.tiered {
                "Standard or High"
            } else {
                "no tier (Standard)"
            };
            return Err(BrowseError::unsupported(format!(
                "{} restore priority must be {allowed}, got {priority}",
                self.class
            )));
        }
        Ok(())
    }
}

/// Minimum storage duration prompt data for early deletion/transition. These
/// are provider policy facts, not a billing calculation; no prices are asserted.
pub const fn early_storage_days(class: StorageClass) -> Option<u32> {
    match class {
        StorageClass::Standard => None,
        StorageClass::Ia => Some(30),
        StorageClass::Archive => Some(60),
        StorageClass::ColdArchive | StorageClass::DeepColdArchive => Some(180),
    }
}

/// Read HEAD, validate the class/day/tier policy, and skip a second request
/// when a restore is already pending or a temporary copy is already ready.
pub async fn request_restore(
    storage: &dyn BrowseStorage,
    key: &ObjectKey,
    days: u32,
    priority: RestorePriority,
) -> Result<RestoreOutcome, BrowseError> {
    let details = storage.head_details(key).await?;
    if details.key != *key {
        return Err(BrowseError::integrity(
            "HEAD returned a different object key",
        ));
    }
    let policy = RestorePolicy::for_class(details.storage_class).ok_or_else(|| {
        BrowseError::unsupported(format!(
            "{} is {} and does not use restore",
            details.key, details.storage_class
        ))
    })?;
    policy.validate(days, priority)?;
    match details.restore {
        Some(RestoreState::Pending) => Ok(RestoreOutcome::SkippedOngoing),
        Some(RestoreState::Ready { expiry }) => Ok(RestoreOutcome::AlreadyRestored { expiry }),
        Some(RestoreState::Unrestored) | None => storage.restore(key, days, priority).await,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{
        absorb_batch, delete_keys, delete_prefix, early_storage_days, plan_recursive_delete,
        request_restore, DeleteReport, RecursiveDeleteOutcome, RestorePolicy,
    };
    use crate::browser::test_support::FakeBrowseStorage;
    use crate::browser::{
        BrowseError, BrowseErrorKind, DeleteBatchResult, RestoreOutcome, RestorePriority,
        RestoreState,
    };
    use crate::storage::{ObjectKey, StorageClass};

    #[test]
    fn folder_marker_key_is_narrowly_validated_and_round_trips() {
        let marker = ObjectKey::folder_marker("album/empty/").unwrap();
        assert_eq!(marker.as_str(), "album/empty/");
        assert!(marker.is_folder_marker());
        assert_eq!(marker.to_string(), "album/empty/");
        assert!(ObjectKey::new("album/empty/").is_err());
        for bad in ["album/empty", "/", "album//", "album/../empty/", "a\\b/"] {
            assert!(
                ObjectKey::folder_marker(bad).is_err(),
                "accepted invalid folder marker {bad:?}"
            );
        }

        let json = serde_json::to_string(&marker).unwrap();
        assert_eq!(json, "\"album/empty/\"");
        let decoded: ObjectKey = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, marker);
        assert!(decoded.is_folder_marker());
    }

    #[tokio::test]
    async fn recursive_delete_pages_before_confirming_then_deletes() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.page_size = 2);
        for name in ["a", "b", "c", "d"] {
            fake.insert(&format!("album/{name}.bin"), name.as_bytes());
        }
        fake.insert("other/keep.bin", b"keep");

        let seen = RefCell::new(None);
        let outcome = delete_prefix(&fake, "album/", |plan| {
            *seen.borrow_mut() = Some(plan.clone());
            true
        })
        .await
        .unwrap();
        let plan = seen.into_inner().expect("confirmation saw the plan");
        assert_eq!(
            plan.keys.iter().map(|key| key.as_str()).collect::<Vec<_>>(),
            vec!["album/a.bin", "album/b.bin", "album/c.bin", "album/d.bin"]
        );
        assert_eq!(plan.prefix, "album/");
        let report = match outcome {
            RecursiveDeleteOutcome::Deleted(report) => report,
            other => panic!("expected delete, got {other:?}"),
        };
        assert_eq!(report.requested, 4);
        assert_eq!(report.counts(), (4, 0, 0));
        assert!(report.is_complete());
        assert_eq!(fake.deleted_batches(), vec![4]);
        for name in ["a", "b", "c", "d"] {
            assert!(!fake.object_exists(&format!("album/{name}.bin")));
        }
        assert!(fake.object_exists("other/keep.bin"));

        let events = fake.events();
        let first_delete = events
            .iter()
            .position(|event| event.starts_with("delete_quiet"))
            .expect("delete event exists");
        let last_list = events
            .iter()
            .rposition(|event| event.starts_with("list "))
            .expect("list event exists");
        assert!(
            last_list < first_delete,
            "all listing pages must happen before the first delete: {events:?}"
        );
    }

    #[tokio::test]
    async fn cancelled_delete_never_mutates_storage() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.page_size = 1);
        fake.insert("album/a.bin", b"a");
        fake.insert("album/b.bin", b"b");

        let outcome = delete_prefix(&fake, "album/", |_| false).await.unwrap();
        match outcome {
            RecursiveDeleteOutcome::Cancelled(plan) => {
                assert_eq!(plan.len(), 2);
            }
            RecursiveDeleteOutcome::Deleted(_) => panic!("delete must not run"),
        }
        assert_eq!(fake.delete_calls(), 0);
        assert!(fake.object_exists("album/a.bin"));
        assert!(fake.object_exists("album/b.bin"));
    }

    #[tokio::test]
    async fn quiet_delete_batches_are_capped_at_one_thousand_keys() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.page_size = 250);
        for index in 0..1001 {
            fake.insert(&format!("album/{index:04}.bin"), b"x");
        }

        let outcome = delete_prefix(&fake, "album/", |plan| {
            assert_eq!(plan.len(), 1001);
            true
        })
        .await
        .unwrap();
        let report = match outcome {
            RecursiveDeleteOutcome::Deleted(report) => report,
            other => panic!("expected delete, got {other:?}"),
        };
        assert_eq!(report.requested, 1001);
        assert_eq!(report.counts(), (1001, 0, 0));
        assert_eq!(fake.deleted_batches(), vec![1000, 1]);
    }

    #[tokio::test]
    async fn failed_and_unconfirmed_keys_are_explicit() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.page_size = 1);
        for name in ["a", "b", "c", "d"] {
            fake.insert(&format!("album/{name}.bin"), name.as_bytes());
        }
        fake.fail_delete("album/a.bin");
        fake.leave_delete_unconfirmed("album/b.bin");

        let outcome = delete_prefix(&fake, "album/", |_| true).await.unwrap();
        let report = match outcome {
            RecursiveDeleteOutcome::Deleted(report) => report,
            other => panic!("expected delete, got {other:?}"),
        };
        assert_eq!(report.requested, 4);
        assert_eq!(report.counts(), (2, 1, 1));
        assert_eq!(
            report
                .confirmed
                .iter()
                .map(|key| key.as_str())
                .collect::<Vec<_>>(),
            vec!["album/c.bin", "album/d.bin"]
        );
        assert_eq!(report.failed[0].key.as_str(), "album/a.bin");
        assert_eq!(report.unconfirmed[0].as_str(), "album/b.bin");
        assert!(fake.object_exists("album/a.bin"));
        assert!(fake.object_exists("album/b.bin"));
        assert!(!fake.object_exists("album/c.bin"));
    }

    #[tokio::test]
    async fn selected_folder_includes_an_existing_marker_only_folder() {
        let fake = FakeBrowseStorage::new();
        fake.insert("album/empty/", b"");
        fake.insert("album/keep.bin", b"keep");

        let seen = RefCell::new(None);
        let outcome = delete_prefix(&fake, "album/empty/", |plan| {
            *seen.borrow_mut() = Some(plan.clone());
            true
        })
        .await
        .unwrap();
        let plan = seen.into_inner().expect("confirmation saw the plan");
        assert_eq!(plan.keys.len(), 1);
        assert_eq!(plan.keys[0].as_str(), "album/empty/");
        assert!(plan.keys[0].is_folder_marker());

        let report = match outcome {
            RecursiveDeleteOutcome::Deleted(report) => report,
            other => panic!("expected delete, got {other:?}"),
        };
        assert_eq!(report.requested, 1);
        assert_eq!(report.counts(), (1, 0, 0));
        assert!(report.is_complete());
        assert!(report.unattempted.is_empty());
        assert!(report.interrupted.is_none());
        assert_eq!(report.confirmed[0].as_str(), "album/empty/");
        assert!(!fake.object_exists("album/empty/"));
        assert!(fake.object_exists("album/keep.bin"));
        assert_eq!(fake.deleted_batches(), vec![1]);
    }

    #[tokio::test]
    async fn selected_folder_never_invents_a_missing_marker() {
        let fake = FakeBrowseStorage::new();
        fake.insert("album/filled/a.bin", b"a");
        fake.insert("album/filled/b.bin", b"b");

        let plan = plan_recursive_delete(&fake, "album/filled/").await.unwrap();
        assert_eq!(
            plan.keys.iter().map(|key| key.as_str()).collect::<Vec<_>>(),
            vec!["album/filled/a.bin", "album/filled/b.bin"]
        );
        assert!(plan.keys.iter().all(|key| !key.is_folder_marker()));
        assert!(!plan.keys.iter().any(|key| key.as_str() == "album/filled/"));
    }

    #[tokio::test]
    async fn omitted_marker_key_is_unconfirmed_without_losing_its_trailing_slash() {
        let fake = FakeBrowseStorage::new();
        fake.insert("album/marker/", b"");
        fake.leave_delete_unconfirmed("album/marker/");

        let outcome = delete_prefix(&fake, "album/marker/", |_| true)
            .await
            .unwrap();
        let report = match outcome {
            RecursiveDeleteOutcome::Deleted(report) => report,
            other => panic!("expected delete, got {other:?}"),
        };
        assert_eq!(report.requested, 1);
        assert_eq!(report.counts(), (0, 0, 1));
        assert_eq!(report.unconfirmed[0].as_str(), "album/marker/");
        assert!(report.unconfirmed[0].is_folder_marker());
        assert!(report.is_complete());
        assert!(fake.object_exists("album/marker/"));
    }

    #[test]
    fn ambiguous_batch_response_is_not_trusted_or_retried() {
        let keys = vec![
            ObjectKey::folder_marker("album/").unwrap(),
            ObjectKey::new("album/a.bin").unwrap(),
        ];
        let mut report = DeleteReport {
            requested: keys.len(),
            ..DeleteReport::default()
        };
        // The batch confirms one key and incorrectly confirms an unrelated one;
        // the whole response is ambiguous, so no partial list may be adopted.
        let batch = DeleteBatchResult {
            confirmed: vec![keys[0].clone(), ObjectKey::new("other/leak.bin").unwrap()],
            ..DeleteBatchResult::default()
        };
        let error = absorb_batch(&keys, batch, &mut report).unwrap_err();
        assert_eq!(error.kind(), &BrowseErrorKind::Integrity);
        assert!(report.confirmed.is_empty());
        assert!(report.failed.is_empty());
        assert!(report.unconfirmed.is_empty());
        assert!(report.unattempted.is_empty());
        assert!(report.interrupted.is_none());
        assert!(!report.is_complete());
    }

    #[tokio::test]
    async fn later_batch_failure_preserves_earlier_receipts_and_unattempted_keys() {
        let fake = FakeBrowseStorage::new();
        fake.configure(|config| config.page_size = 500);
        for index in 0..2001 {
            fake.insert(&format!("album/{index:04}.bin"), b"x");
        }
        fake.fail_delete("album/0001.bin");
        fake.leave_delete_unconfirmed("album/0002.bin");
        fake.fail_delete_batch(
            2,
            BrowseError::transient("injected second batch failure")
                .with_request_id("req-batch-2")
                .with_error_code("InternalError"),
        );

        let outcome = delete_prefix(&fake, "album/", |plan| {
            assert_eq!(plan.len(), 2001);
            true
        })
        .await
        .unwrap();
        let report = match outcome {
            RecursiveDeleteOutcome::Deleted(report) => report,
            other => panic!("expected delete, got {other:?}"),
        };

        assert_eq!(report.requested, 2001);
        assert_eq!(report.confirmed.len(), 998);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].key.as_str(), "album/0001.bin");
        assert_eq!(report.unconfirmed.len(), 1001);
        assert_eq!(report.unconfirmed[0].as_str(), "album/0002.bin");
        assert!(report
            .unconfirmed
            .iter()
            .any(|key| key.as_str() == "album/1000.bin"));
        assert_eq!(report.unattempted_count(), 1);
        assert_eq!(report.unattempted[0].as_str(), "album/2000.bin");
        assert!(!report.is_complete());
        let interruption = report
            .interrupted
            .as_ref()
            .expect("batch failure is reported");
        assert_eq!(interruption.batch_index, 1);
        assert_eq!(interruption.batch_size, 1000);
        assert_eq!(
            interruption.error.request_id.as_deref(),
            Some("req-batch-2")
        );
        assert_eq!(
            interruption.error.error_code.as_deref(),
            Some("InternalError")
        );

        // The failing batch is not retried and no later batch is submitted.
        assert_eq!(fake.deleted_batches(), vec![1000, 1000]);
        assert_eq!(fake.delete_calls(), 2);
        assert!(!fake.object_exists("album/0000.bin"));
        assert!(fake.object_exists("album/0001.bin"));
        assert!(fake.object_exists("album/0002.bin"));
        assert!(fake.object_exists("album/1000.bin"));
        assert!(fake.object_exists("album/2000.bin"));
    }

    #[tokio::test]
    async fn delete_keys_is_scoped_to_the_exact_supplied_keys() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("album/a.bin", b"a");
        fake.insert("album/b.bin", b"b");

        let report = delete_keys(&fake, std::slice::from_ref(&key))
            .await
            .unwrap();
        assert_eq!(report.requested, 1);
        assert_eq!(report.confirmed, vec![key]);
        assert!(report.is_complete());
        assert_eq!(fake.list_calls(), 0);
        assert_eq!(fake.deleted_batches(), vec![1]);
        assert!(!fake.object_exists("album/a.bin"));
        assert!(fake.object_exists("album/b.bin"));
    }

    #[tokio::test]
    async fn unsafe_prefixes_are_rejected_before_listing() {
        let fake = FakeBrowseStorage::new();
        for prefix in [
            "",
            "/",
            "album",
            "/album/",
            "album//",
            "a//b/",
            "../escape",
            "a/../b",
        ] {
            let error = plan_recursive_delete(&fake, prefix).await.unwrap_err();
            assert_eq!(error.kind(), &BrowseErrorKind::Permanent);
        }
        assert_eq!(fake.list_calls(), 0);
    }

    #[tokio::test]
    async fn recursive_delete_preserves_exact_folder_prefix() {
        let fake = FakeBrowseStorage::new();
        fake.insert("album/a.bin", b"a");
        fake.insert(" album/a.bin", b"b");
        fake.insert("album /a.bin", b"c");
        let plan = plan_recursive_delete(&fake, " album/").await.unwrap();
        assert_eq!(plan.prefix, " album/");
        assert_eq!(plan.keys, [ObjectKey::new(" album/a.bin").unwrap()]);
        assert_eq!(
            plan_recursive_delete(&fake, "album /")
                .await
                .unwrap()
                .prefix,
            "album /"
        );
    }

    #[test]
    fn archive_restore_policy_is_one_to_seven_days_without_tier() {
        let policy = RestorePolicy::for_class(StorageClass::Archive).unwrap();
        assert!(!policy.tiered);
        assert_eq!(policy.min_days, 1);
        assert_eq!(policy.max_days, 7);
        assert!(policy.validate(1, RestorePriority::Standard).is_ok());
        assert!(policy.validate(7, RestorePriority::Standard).is_ok());
        assert!(policy.validate(0, RestorePriority::Standard).is_err());
        assert!(policy.validate(8, RestorePriority::Standard).is_err());
        assert!(policy.validate(1, RestorePriority::High).is_err());
        assert!(policy.validate(1, RestorePriority::Bulk).is_err());
    }

    #[test]
    fn cold_archive_restore_policy_is_one_to_365_days_standard_or_high() {
        for class in [StorageClass::ColdArchive, StorageClass::DeepColdArchive] {
            let policy = RestorePolicy::for_class(class).unwrap();
            assert!(policy.tiered);
            assert_eq!(policy.min_days, 1);
            assert_eq!(policy.max_days, 365);
            assert!(policy.validate(1, RestorePriority::Standard).is_ok());
            assert!(policy.validate(365, RestorePriority::High).is_ok());
            assert!(policy.validate(0, RestorePriority::Standard).is_err());
            assert!(policy.validate(366, RestorePriority::High).is_err());
            assert!(policy.validate(1, RestorePriority::Bulk).is_err());
        }
    }

    #[test]
    fn early_storage_prompt_data_includes_deep_cold_180_days() {
        assert_eq!(early_storage_days(StorageClass::Standard), None);
        assert_eq!(early_storage_days(StorageClass::Ia), Some(30));
        assert_eq!(early_storage_days(StorageClass::Archive), Some(60));
        assert_eq!(early_storage_days(StorageClass::ColdArchive), Some(180));
        assert_eq!(early_storage_days(StorageClass::DeepColdArchive), Some(180));
        assert_eq!(
            RestorePolicy::for_class(StorageClass::DeepColdArchive)
                .unwrap()
                .early_storage_days,
            Some(180)
        );
    }

    #[test]
    fn standard_and_ia_have_no_restore_policy() {
        assert!(RestorePolicy::for_class(StorageClass::Standard).is_none());
        assert!(RestorePolicy::for_class(StorageClass::Ia).is_none());
    }

    #[tokio::test]
    async fn restore_skips_an_ongoing_request_without_calling_storage() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("cold.bin", b"x");
        fake.update_object("cold.bin", |object| {
            object.class = StorageClass::Archive;
            object.restore = Some(RestoreState::Pending);
        });

        let outcome = request_restore(&fake, &key, 7, RestorePriority::Standard)
            .await
            .unwrap();
        assert_eq!(outcome, RestoreOutcome::SkippedOngoing);
        assert!(fake.restore_calls().is_empty());
    }

    #[tokio::test]
    async fn restore_returns_an_existing_expiry_without_repeating() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("cold.bin", b"x");
        fake.update_object("cold.bin", |object| {
            object.class = StorageClass::Archive;
            object.restore = Some(RestoreState::Ready {
                expiry: "2026-12-10".into(),
            });
        });

        let outcome = request_restore(&fake, &key, 7, RestorePriority::Standard)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            RestoreOutcome::AlreadyRestored {
                expiry: "2026-12-10".into()
            }
        );
        assert!(fake.restore_calls().is_empty());
    }

    #[tokio::test]
    async fn restore_initiates_and_records_the_policy() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("cold.bin", b"x");
        fake.update_object("cold.bin", |object| {
            object.class = StorageClass::Archive;
            object.restore = Some(RestoreState::Unrestored);
        });

        let outcome = request_restore(&fake, &key, 7, RestorePriority::Standard)
            .await
            .unwrap();
        assert_eq!(outcome, RestoreOutcome::Initiated);
        assert_eq!(
            fake.restore_calls(),
            vec![("cold.bin".into(), 7, RestorePriority::Standard)]
        );
    }

    #[tokio::test]
    async fn deep_cold_restore_accepts_high_priority() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("deep.bin", b"x");
        fake.update_object("deep.bin", |object| {
            object.class = StorageClass::DeepColdArchive;
            object.restore = None;
        });

        let outcome = request_restore(&fake, &key, 30, RestorePriority::High)
            .await
            .unwrap();
        assert_eq!(outcome, RestoreOutcome::Initiated);
        assert_eq!(
            fake.restore_calls(),
            vec![("deep.bin".into(), 30, RestorePriority::High)]
        );
    }

    #[tokio::test]
    async fn invalid_restore_limits_never_dispatch() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("cold.bin", b"x");
        fake.update_object("cold.bin", |object| object.class = StorageClass::Archive);

        assert!(request_restore(&fake, &key, 8, RestorePriority::Standard)
            .await
            .is_err());
        assert!(request_restore(&fake, &key, 1, RestorePriority::High)
            .await
            .is_err());
        assert!(fake.restore_calls().is_empty());
    }

    #[tokio::test]
    async fn standard_objects_are_not_restorable() {
        let fake = FakeBrowseStorage::new();
        let key = fake.insert("hot.bin", b"x");
        let error = request_restore(&fake, &key, 1, RestorePriority::Standard)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), &BrowseErrorKind::Unsupported);
        assert!(fake.restore_calls().is_empty());
    }
}
