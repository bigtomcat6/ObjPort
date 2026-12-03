mod support;

use std::time::Duration;

use objport_core::{ErrorKind, ObjectStatus, StorageClass, TransitionOutcome, TransitionReason};
use support::{pattern, Harness};

async fn verified_harness(files: &[(&str, &[u8])]) -> (Harness, objport_core::ObjectKey) {
    let harness = Harness::with(files, |config, _| {
        config.retry_base_delay = Duration::from_millis(1);
        config.retry_max_delay = Duration::from_millis(2);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    (harness, keys[0].clone())
}

#[tokio::test]
async fn manual_transition_requires_verified_owned_object_and_exclusive_prefix() {
    let bytes = pattern(1024);
    let (harness, key) = verified_harness(&[("a.NEF", &bytes)]).await;
    let report = harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(report.outcome, TransitionOutcome::Archived);
    assert_eq!(report.class, StorageClass::Archive);
    assert_eq!(harness.fake.counts().copy, 1);
    let snapshot = harness.engine.snapshot_key(&key).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Archived);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Archive));
    assert_eq!(snapshot.crc_after_copy, Some(true));

    let remote = harness.fake.object(key.as_str()).unwrap();
    assert_eq!(
        remote.metadata.sha256,
        objport_core::Checksum::sha256(&bytes)
    );
    assert_eq!(
        remote.metadata.attempt_token,
        snapshot.attempt_token.unwrap()
    );

    let (unverified, key) = {
        let harness = Harness::with(&[("b.NEF", &bytes)], |config, _| {
            config.retry_base_delay = Duration::from_millis(1);
        });
        let keys = harness.scan(&["nef"], "library/raw");
        (harness, keys[0].clone())
    };
    let error = unverified
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    assert_eq!(unverified.fake.counts().copy, 0);
}

#[tokio::test]
async fn copy_metadata_or_identity_drift_blocks_transition() {
    let bytes = pattern(1024);
    let (harness, key) = verified_harness(&[("a.NEF", &bytes)]).await;

    let mut metadata = harness.fake.object(key.as_str()).unwrap().metadata;
    metadata.attempt_token = "foreign-attempt-token".into();
    harness.fake.force_metadata(key.as_str(), metadata);
    let error = harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap_err();
    assert!(matches!(
        error.kind(),
        ErrorKind::Manifest | ErrorKind::Ambiguous
    ));
    assert_eq!(harness.fake.counts().copy, 0);

    let (harness, key) = verified_harness(&[("b.NEF", &bytes)]).await;
    harness.fake.force_identity(
        key.as_str(),
        objport_core::ObjectIdentity {
            etag: Some("foreign".into()),
            version_id: Some("v-foreign".into()),
        },
    );
    let error = harness
        .engine
        .transition_key(&key, StorageClass::Archive)
        .await
        .unwrap_err();
    assert!(matches!(
        error.kind(),
        ErrorKind::Manifest | ErrorKind::Ambiguous
    ));
    assert_eq!(harness.fake.counts().copy, 0);
}

#[tokio::test]
async fn transition_does_not_require_a_configured_exclusive_prefix() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.exclusive_prefix = None;
        config.retry_base_delay = Duration::from_millis(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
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
async fn copy_ambiguity_is_reconciled_by_post_head_without_replay() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.copy_commit_then_fail = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();
    let error = harness
        .engine
        .transition_key(&keys[0], StorageClass::ColdArchive)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    assert_eq!(harness.fake.counts().copy, 1);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::TransitionUncertain);

    let snapshot = harness.engine.reconcile(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Archived);
    assert_eq!(snapshot.storage_class, Some(StorageClass::ColdArchive));
    assert_eq!(snapshot.crc_after_copy, Some(true));
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn crc_absence_after_copy_is_preserved_distinctly() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.crc_absent_after_copy = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();
    let report = harness
        .engine
        .transition_key(&keys[0], StorageClass::Archive)
        .await
        .unwrap();
    assert_eq!(report.outcome, TransitionOutcome::Archived);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Archived);
    assert_eq!(snapshot.crc_after_copy, Some(false));
}

#[tokio::test]
async fn source_class_after_copy_timeout_stays_uncertain_until_head_shows_target() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.copy_fail_before_commit = 1;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();
    let error = harness
        .engine
        .transition_key(&keys[0], StorageClass::Archive)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    assert_eq!(harness.fake.counts().copy, 1);
    let uncertain = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(uncertain.status, ObjectStatus::TransitionUncertain);
    assert_eq!(uncertain.transition_class, Some(StorageClass::Archive));
    let token = uncertain.attempt_token.clone().unwrap();

    // HEAD still shows the source class. That is not proof that the copy did
    // not apply, so reconcile must not downgrade the uncertainty or enable a
    // replay. Repeating reconcile with the same or another class keeps the
    // unresolved state.
    for _ in 0..2 {
        let error = harness.engine.reconcile(&keys[0]).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Ambiguous);
    }
    for class in [StorageClass::Archive, StorageClass::ColdArchive] {
        let error = harness
            .engine
            .transition_key(&keys[0], class)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Ambiguous);
    }
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::TransitionUncertain);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Standard));
    assert_eq!(snapshot.transition_class, Some(StorageClass::Archive));
    assert_eq!(snapshot.attempt_token.as_deref(), Some(token.as_str()));
    assert_eq!(harness.fake.counts().copy, 1);

    // Only a HEAD that proves the exact owned target class resolves it.
    harness
        .fake
        .force_class(keys[0].as_str(), StorageClass::Archive);
    let snapshot = harness.engine.reconcile(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Archived);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Archive));
    assert_eq!(snapshot.attempt_token.as_deref(), Some(token.as_str()));
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn unsupported_transition_class_is_distinct_and_not_retried() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.transition_classes = vec![StorageClass::Archive];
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
        TransitionOutcome::NotEligible(TransitionReason::UnsupportedClass)
    );
    assert_eq!(harness.fake.counts().copy, 0);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::TransitionNotEligible);
    assert_eq!(
        snapshot.transition_reason,
        Some(TransitionReason::UnsupportedClass)
    );
}
