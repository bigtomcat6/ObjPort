mod support;

use std::time::Duration;

use objport_core::{ErrorKind, ObjectStatus, StorageClass, TransitionOutcome};
use support::{pattern, Harness};

async fn verified_harness(files: &[(&str, &[u8])]) -> (Harness, objport_core::ObjectKey) {
    let harness = Harness::with(files, |config, _| {
        config.retry_base_delay = Duration::from_millis(1);
        config.retry_max_delay = Duration::from_millis(2);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();
    (harness, keys[0].clone())
}

#[tokio::test]
async fn repeated_transition_to_the_same_class_is_idempotent() {
    let bytes = pattern(1024);
    let (harness, key) = verified_harness(&[("a.NEF", &bytes)]).await;
    let first = harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(first.outcome, TransitionOutcome::Archived);
    let second = harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(second.outcome, TransitionOutcome::AlreadyArchived);
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn already_archived_transition_still_rechecks_remote_head() {
    let bytes = pattern(1024);
    let (harness, key) = verified_harness(&[("a.NEF", &bytes)]).await;
    harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap();
    harness.fake.remove_object(key.as_str());
    let error = harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    assert_eq!(
        harness.engine.snapshot_key(&key).unwrap().unwrap().status,
        ObjectStatus::Failed
    );
}

#[tokio::test]
async fn manual_transition_accepts_an_app_owned_key_outside_the_legacy_prefix() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.retry_base_delay = Duration::from_millis(1);
    });
    let keys = harness.scan(&["nef"], "outside/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();
    let report = harness
        .engine
        .transition_key(&keys[0], StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(report.outcome, TransitionOutcome::Archived);
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn archived_record_is_rechecked_against_remote_head() {
    let bytes = pattern(1024);
    let (harness, key) = verified_harness(&[("a.NEF", &bytes)]).await;
    harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap();
    harness.fake.remove_object(key.as_str());
    let error = harness.engine.upload_key(&key).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    assert_eq!(
        harness.engine.snapshot_key(&key).unwrap().unwrap().status,
        ObjectStatus::Failed
    );
}

#[tokio::test]
async fn auto_transition_without_exclusive_prefix_runs_after_verification() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.exclusive_prefix = None;
        config.auto_transition = Some(StorageClass::Archive);
        config.retry_base_delay = Duration::from_millis(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Archived);
    assert_eq!(
        report.transition.unwrap().outcome,
        TransitionOutcome::Archived
    );
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn explicit_reconcile_never_dispatches_auto_transition() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.auto_transition = Some(StorageClass::Archive);
        config.retry_base_delay = Duration::from_millis(1);
        fake.complete_commit_then_fail = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    assert_eq!(harness.fake.counts().copy, 0);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);
    let token = snapshot.attempt_token.clone().unwrap();

    let snapshot = harness.engine.reconcile(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Verified);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Standard));
    assert_eq!(snapshot.attempt_token.as_deref(), Some(token.as_str()));
    assert_eq!(
        harness.fake.counts().copy,
        0,
        "explicit reconcile is HEAD-only and must not trigger an automatic copy"
    );

    let report = harness
        .engine
        .transition_key(&keys[0], StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(report.outcome, TransitionOutcome::Archived);
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn upload_recovery_still_dispatches_configured_auto_transition() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.auto_transition = Some(StorageClass::Archive);
        config.retry_base_delay = Duration::from_millis(1);
        fake.complete_commit_then_fail = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);

    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Archived);
    assert_eq!(harness.fake.counts().complete, 1);
    assert_eq!(
        harness.fake.counts().copy,
        1,
        "the upload workflow may complete the auto transition it already intended"
    );
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Archived);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Archive));
}

#[tokio::test]
async fn same_key_unsupported_is_distinct_and_does_not_copy() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.transition_same_key = false;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();
    let report = harness
        .engine
        .transition_key(&keys[0], StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(
        report.outcome,
        TransitionOutcome::NotEligible(objport_core::TransitionReason::SameKeyUnsupported)
    );
    assert_eq!(harness.fake.counts().copy, 0);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(
        snapshot.transition_reason,
        Some(objport_core::TransitionReason::SameKeyUnsupported)
    );
}

#[tokio::test]
async fn definitive_provider_unsupported_is_skipped_with_detail_not_archived() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.copy_unsupported = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();
    let report = harness
        .engine
        .transition_key(&keys[0], StorageClass::DeepColdArchive)
        .await
        .unwrap();
    assert_eq!(
        report.outcome,
        TransitionOutcome::NotEligible(objport_core::TransitionReason::MissingCapability)
    );
    assert!(report
        .detail
        .as_deref()
        .is_some_and(|detail| detail.contains("unsupported class/redundancy")));
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::TransitionNotEligible);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Standard));
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn create_ineligibility_does_not_block_transition() {
    let bytes = pattern(1024);
    let (harness, key) = verified_harness(&[("a.NEF", &bytes)]).await;
    harness.fake.configure(|fake| {
        fake.ineligible = Some("object already exists; create is ineligible".into());
    });
    let report = harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(report.outcome, TransitionOutcome::Archived);
    assert_eq!(harness.fake.counts().copy, 1);
}
