mod support;

use std::time::Duration;

use objport_core::engine::{UploadMode, UploadOptions};
use objport_core::{
    AttemptStatus, Checksum, Error, ErrorKind, ObjectStatus, StorageClass, TransitionReason,
};
use support::{pattern, Harness};

fn multi_part_harness(files: &[(&str, &[u8])]) -> Harness {
    Harness::with(files, |config, _| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 2;
        config.max_buffer_bytes = 4 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        config.retry_max_delay = Duration::from_millis(2);
        config.max_retries = 2;
    })
}

#[tokio::test]
async fn upload_verifies_sha_and_part_checksums() {
    let bytes = pattern(300 * 1024);
    let harness = multi_part_harness(&[("a.NEF", &bytes)]);
    let keys = harness.scan(&["nef"], "library/raw");
    assert_eq!(keys.len(), 1);

    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(report.storage_class, Some(StorageClass::Standard));
    assert_eq!(report.parts_total, 3);
    assert_eq!(report.parts_uploaded, 3);
    assert!(report.transition.is_none());

    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Verified);
    assert_eq!(snapshot.parts_uploaded, 3);
    assert_eq!(snapshot.parts_total, 3);
    assert_eq!(snapshot.sha256, Some(Checksum::sha256(&bytes)));

    let remote = harness.fake.object(keys[0].as_str()).unwrap();
    assert_eq!(remote.data, bytes);
    assert_eq!(remote.class, StorageClass::Standard);
    assert_eq!(remote.metadata.sha256, Checksum::sha256(&bytes));
    assert_eq!(
        remote.metadata.attempt_token,
        snapshot.attempt_token.unwrap()
    );
    assert!(remote.identity.usable());
    assert_eq!(harness.fake.counts().complete, 1);
    assert!(
        harness.fake.counts().list >= 2,
        "three parts must be reconciled across paginated ListParts pages"
    );
    assert_eq!(harness.fake.counts().prepare, 1);
}

#[tokio::test]
async fn missing_part_checksum_is_not_success() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.omit_part_checksum_for = Some(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Integrity);
    assert!(!harness.fake.object_exists(keys[0].as_str()));
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_ne!(snapshot.status, ObjectStatus::Verified);
    assert!(snapshot.last_error.is_some());
}

#[tokio::test]
async fn pause_during_parts_keeps_receipts_and_resumes() {
    let bytes = pattern(500 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 1;
        config.max_buffer_bytes = 2 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.part_delay = Duration::from_millis(15);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let worker = {
        let engine = &harness.engine;
        let key = keys[0].clone();
        async move { engine.upload_key(&key).await }
    };
    let pause = async {
        // Wait for an observable part receipt instead of racing a fixed sleep;
        // the upload then pauses at the chunk boundary after the first part.
        loop {
            if harness.fake.part_upload_count(1) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        harness.engine.pause_uploads();
    };
    let (report, ()) = tokio::join!(worker, pause);
    let report = report.unwrap();
    assert_eq!(report.status, ObjectStatus::Paused);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    let uploaded_before = snapshot.parts_uploaded;
    assert!(
        uploaded_before > 0,
        "at least one part should be checkpointed"
    );
    assert!(uploaded_before < snapshot.parts_total);
    assert!(!harness.fake.object_exists(keys[0].as_str()));

    harness.engine.resume_uploads();
    harness
        .fake
        .configure(|fake| fake.part_delay = Duration::ZERO);
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.counts().complete, 1);
    for number in 1..=uploaded_before {
        assert_eq!(
            harness.fake.part_upload_count(number),
            1,
            "part {number} was already durable before pause"
        );
    }
}

#[tokio::test]
async fn pause_during_final_list_parts_prevents_complete_dispatch() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 1;
        config.max_buffer_bytes = 2 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.list_delay_when_parts_present = Some(Duration::from_millis(200));
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let worker = {
        let engine = &harness.engine;
        let key = keys[0].clone();
        async move { engine.upload_key(&key).await }
    };
    let pause = async {
        // The second ListParts call is verify_remote_parts after all uploads.
        loop {
            if harness.fake.counts().list >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        harness.engine.pause_uploads();
    };
    let (report, ()) = tokio::join!(worker, pause);
    let report = report.unwrap();
    assert_eq!(report.status, ObjectStatus::Paused);
    assert_eq!(
        harness.fake.counts().complete,
        0,
        "pausing during the final ListParts must not dispatch Complete"
    );
    assert!(!harness.fake.object_exists(keys[0].as_str()));

    harness.engine.resume_uploads();
    harness
        .fake
        .configure(|fake| fake.list_delay_when_parts_present = None);
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().complete, 1);
    for number in 1..=3 {
        assert_eq!(
            harness.fake.part_upload_count(number),
            1,
            "the paused upload must keep its durable part receipts"
        );
    }
}

#[tokio::test]
async fn pause_during_pre_complete_head_prevents_complete_dispatch() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 1;
        config.max_buffer_bytes = 2 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.head_delay_when_missing = Some(Duration::from_millis(200));
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let worker = {
        let engine = &harness.engine;
        let key = keys[0].clone();
        async move { engine.upload_key(&key).await }
    };
    let pause = async {
        loop {
            if harness.fake.counts().head >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        harness.engine.pause_uploads();
    };
    let (report, ()) = tokio::join!(worker, pause);
    let report = report.unwrap();
    assert_eq!(report.status, ObjectStatus::Paused);
    assert_eq!(
        harness.fake.counts().complete,
        0,
        "pausing during the pre-complete HEAD must not dispatch Complete"
    );
    assert!(!harness.fake.object_exists(keys[0].as_str()));

    harness.engine.resume_uploads();
    harness
        .fake
        .configure(|fake| fake.head_delay_when_missing = None);
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().complete, 1);
    assert_eq!(harness.fake.counts().initiate, 1);
}

#[tokio::test]
async fn transient_part_failures_are_retried_within_the_bound() {
    let bytes = pattern(280 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 2;
        config.retry_base_delay = Duration::from_millis(1);
        config.retry_max_delay = Duration::from_millis(2);
        fake.fail_part.insert(2, 1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.part_upload_count(2), 2);
}

#[tokio::test]
async fn interrupted_upload_resumes_same_attempt_and_reuses_parts() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 0;
        config.retry_base_delay = Duration::from_millis(1);
        fake.fail_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let first = harness.engine.upload_key(&keys[0]).await;
    assert!(first.is_err());
    let upload_id = harness.fake.upload_id_for_key(keys[0].as_str()).unwrap();
    assert_eq!(harness.fake.part_upload_count(1), 1);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Uploading);
    assert_eq!(snapshot.upload_id.as_deref(), Some(upload_id.as_str()));

    harness.fake.configure(|fake| {
        fake.fail_part.clear();
    });
    let second = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(second.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.part_upload_count(1), 1);
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.counts().complete, 1);
}

#[tokio::test]
async fn missing_upload_on_list_parts_keeps_id_out_of_diagnostics() {
    use objport_core::{AbortRequest, Event, Storage, StorageError};

    let harness = Harness::with(&[("a.NEF", b"test data")], |config, fake| {
        config.max_retries = 0;
        fake.fail_part.insert(1, 1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let key = &keys[0];
    assert!(harness
        .engine
        .upload_key(key)
        .await
        .unwrap_err()
        .is_transient());
    let upload_id = harness.fake.latest_upload_id().unwrap();
    // Expire the provider-side upload without changing the local manifest.
    harness
        .fake
        .abort_multipart(AbortRequest {
            key,
            upload_id: &upload_id,
        })
        .await
        .unwrap();

    let mut events = harness.engine.subscribe();
    let error = harness.engine.upload_key(key).await.unwrap_err();
    assert!(matches!(
        error,
        Error::Storage(StorageError::MissingUpload { upload_id: ref missing_id })
            if missing_id == &upload_id
    ));
    let snapshot = harness.engine.snapshot_key(key).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Failed);
    assert_eq!(snapshot.upload_id.as_deref(), Some(upload_id.as_str()));
    assert!(
        !snapshot.last_error.unwrap().contains(&upload_id),
        "persisted diagnostic includes the upload ID"
    );
    let message = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            Event::UploadFailed {
                key: failed_key,
                message,
            } if &failed_key == key => Some(message),
            _ => None,
        })
        .expect("missing UploadFailed event");
    assert!(
        !message.contains(&upload_id),
        "emitted diagnostic includes the upload ID"
    );
}

#[tokio::test]
async fn ambiguous_complete_is_reconciled_by_head_without_replay() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.complete_commit_then_fail = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    assert_eq!(harness.fake.counts().complete, 1);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);

    let snapshot = harness.engine.reconcile(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().complete, 1);
}

#[tokio::test]
async fn explicit_missing_after_ambiguous_complete_allows_resume() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.complete_fail_before_commit = 1;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    assert!(!harness.fake.object_exists(keys[0].as_str()));

    let snapshot = harness.engine.reconcile(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Uploading);
    let snapshot = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().complete, 2);
}

#[tokio::test]
async fn foreign_object_after_ambiguous_complete_fails_closed() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.complete_commit_then_fail = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);

    let mut metadata = harness.fake.object(keys[0].as_str()).unwrap().metadata;
    metadata.attempt_token = "foreign-attempt-token".into();
    harness.fake.force_metadata(keys[0].as_str(), metadata);
    let error = harness.engine.reconcile(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);
}

#[tokio::test]
async fn post_complete_crc_mismatch_preserves_uncertainty_and_ownership() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.head_crc_mismatch = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(
        error.kind(),
        ErrorKind::Ambiguous,
        "a committed Complete whose post-HEAD cannot verify is ambiguous, not a terminal failure"
    );
    assert_eq!(harness.fake.counts().complete, 1);

    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);
    assert_eq!(
        snapshot.storage_class, None,
        "no verification evidence means the object is not stored as verified/archived"
    );
    let token = snapshot.attempt_token.clone().unwrap();

    // Restart must not be able to discard the ownership token of an
    // unresolved completion.
    let error = harness.engine.restart_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);
    assert_eq!(snapshot.attempt_token.as_deref(), Some(token.as_str()));

    // A repeated upload may retry reconciliation but must not replace the
    // ambiguous record with an ordinary failure.
    let _ = harness.engine.upload_key(&keys[0]).await;
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);
    assert_eq!(snapshot.attempt_token.as_deref(), Some(token.as_str()));

    // When HEAD can verify again, the same attempt resolves without a second
    // Complete request.
    harness
        .fake
        .configure(|fake| fake.head_crc_mismatch = false);
    let snapshot = harness.engine.reconcile(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Verified);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Standard));
    assert_eq!(snapshot.attempt_token.as_deref(), Some(token.as_str()));
    assert_eq!(harness.fake.counts().complete, 1);
}

#[tokio::test]
async fn direct_deep_cold_archive_upload_is_supported() {
    let bytes = pattern(2048);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.upload_class = StorageClass::DeepColdArchive;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(report.storage_class, Some(StorageClass::DeepColdArchive));
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().class,
        StorageClass::DeepColdArchive
    );
    assert_eq!(harness.fake.counts().copy, 0);
}

#[tokio::test]
async fn pause_and_resume_are_checkpointed() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.retry_base_delay = Duration::from_millis(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.pause_uploads();
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Paused);
    assert!(!harness.fake.object_exists(keys[0].as_str()));

    harness.engine.resume_uploads();
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
}

#[tokio::test]
async fn abort_only_applies_to_incomplete_uploads() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 0;
        fake.fail_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    assert!(harness.engine.upload_key(&keys[0]).await.is_err());
    assert!(harness.engine.abort_key(&keys[0]).await.unwrap());
    assert_eq!(harness.fake.counts().abort, 1);
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Aborted
    );

    harness.fake.configure(|fake| fake.fail_part.clear());
    let verified = {
        let clean = Harness::with(&[("b.NEF", &bytes)], |config, _| {
            config.part_size = 128 * 1024;
        });
        let key = clean.scan(&["nef"], "library/raw")[0].clone();
        clean.engine.upload_key(&key).await.unwrap();
        let error = clean.engine.abort_key(&key).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Manifest);
        assert_eq!(clean.fake.counts().abort, 0);
        true
    };
    assert!(verified);
}

#[tokio::test]
async fn stale_source_stops_resume_without_completing() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 0;
        fake.fail_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    assert!(harness.engine.upload_key(&keys[0]).await.is_err());
    support::write(&harness.root, "a.NEF", &pattern(301 * 1024));
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert!(matches!(
        error.kind(),
        ErrorKind::Manifest | ErrorKind::InvalidInput
    ));
    assert!(!harness.fake.object_exists(keys[0].as_str()));
    assert_eq!(harness.fake.counts().complete, 0);
}

#[tokio::test]
async fn extra_remote_part_fails_closed() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 0;
        fake.fail_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    assert!(harness.engine.upload_key(&keys[0]).await.is_err());
    let upload_id = harness.fake.upload_id_for_key(keys[0].as_str()).unwrap();
    harness.fake.inject_extra_part(&upload_id, 99, b"foreign");
    harness.fake.configure(|fake| fake.fail_part.clear());
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert!(matches!(
        error.kind(),
        ErrorKind::Manifest | ErrorKind::Storage
    ));
    assert!(!harness.fake.object_exists(keys[0].as_str()));
}

#[tokio::test]
async fn auto_transition_uses_the_same_verified_workflow() {
    let bytes = pattern(2048);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.auto_transition = Some(StorageClass::Archive);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Archived);
    let transition = report.transition.unwrap();
    assert_eq!(
        transition.outcome,
        objport_core::TransitionOutcome::Archived
    );
    assert_eq!(harness.fake.counts().copy, 1);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().class,
        StorageClass::Archive
    );
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Archived);
    assert_eq!(snapshot.crc_after_copy, Some(true));
}

#[tokio::test]
async fn oversized_transition_keeps_standard_without_retry_loop() {
    let bytes = pattern(4096);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.auto_transition = Some(StorageClass::DeepColdArchive);
        fake.transition_max_bytes = Some(1024);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::TransitionNotEligible);
    assert_eq!(harness.fake.counts().copy, 0);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().class,
        StorageClass::Standard
    );
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.transition_reason, Some(TransitionReason::Oversize));

    let again = harness
        .engine
        .transition_key(&keys[0], StorageClass::DeepColdArchive)
        .await
        .unwrap();
    assert_eq!(
        again.outcome,
        objport_core::TransitionOutcome::NotEligible(TransitionReason::Oversize)
    );
    assert_eq!(harness.fake.counts().copy, 0);
}

#[tokio::test]
async fn manifest_is_durable_and_process_locked() {
    let bytes = pattern(512);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    std::fs::create_dir_all(&root).unwrap();
    support::write(&root, "a.NEF", &bytes);
    let fake = std::sync::Arc::new(support::FakeStorage::new());
    let storage: objport_core::StorageHandle = fake.clone();
    let db = temp.path().join("manifest.sqlite");
    let engine =
        objport_core::Engine::open(storage, &db, objport_core::EngineConfig::default()).unwrap();
    let planner = objport_core::ScanPlanner::new(["nef"]).unwrap();
    let keys = engine.scan(&planner, &root, "library/raw").unwrap().keys;
    engine.upload_key(&keys[0]).await.unwrap();
    let second = objport_core::Engine::open(
        std::sync::Arc::new(support::FakeStorage::new()),
        &db,
        objport_core::EngineConfig::default(),
    );
    assert!(matches!(second, Err(ref error) if error.kind() == ErrorKind::Locked));
    drop(engine);

    let reopened = objport_core::Engine::open(
        std::sync::Arc::new(support::FakeStorage::new()),
        &db,
        objport_core::EngineConfig::default(),
    )
    .unwrap();
    let snapshot = reopened.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Verified);
}

#[tokio::test]
async fn pre_existing_foreign_object_is_skipped_not_failed_and_not_modified() {
    let bytes = pattern(4096);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.retry_base_delay = Duration::from_millis(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.fake.inject_completed_object(
        &keys[0],
        "foreign-attempt-token",
        b"foreign",
        StorageClass::Standard,
    );

    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    let Error::SkippedRemoteExisting { details, .. } = error else {
        panic!("expected remote collision, got {error}");
    };
    assert_eq!(details.size, Some(7));
    assert_eq!(details.storage_class, Some(StorageClass::Standard));
    assert_eq!(
        details.last_modified.as_deref(),
        Some("2024-01-01T00:00:00Z")
    );
    assert_eq!(harness.fake.counts().initiate, 0);
    assert_eq!(harness.fake.counts().complete, 0);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().data,
        b"foreign".to_vec()
    );
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(
        snapshot.status,
        ObjectStatus::SkippedRemoteExisting,
        "a pre-existing foreign object is a terminal skip, never Failed and never Verified"
    );
    assert_ne!(snapshot.status, ObjectStatus::Failed);

    // A repeated attempt does a fresh HEAD and skips again while the foreign
    // object is still present; it must not write or claim it.
    let again = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(again.kind(), ErrorKind::SkippedRemoteExisting);
    assert_eq!(harness.fake.counts().initiate, 0);
    assert_eq!(harness.fake.counts().complete, 0);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().data,
        b"foreign".to_vec()
    );

    // Once the remote key is gone, a fresh attempt uploads and verifies.
    harness.fake.remove_object(keys[0].as_str());
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.counts().complete, 1);
    assert_eq!(harness.fake.object(keys[0].as_str()).unwrap().data, bytes);
}

#[tokio::test]
async fn complete_file_already_exists_is_skipped_and_repeated_attempt_heads_first() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 1;
        config.max_buffer_bytes = 2 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    // The pre-Complete HEAD sees a missing key, then a foreign writer creates
    // it; Complete then gets the explicit FileAlreadyExists answer.
    let fake = harness.fake.clone();
    let key = keys[0].clone();
    let foreign_bytes = pattern(2048);
    let injected = foreign_bytes.clone();
    *harness.fake.on_missing_head.lock().unwrap() = Some(Box::new(move || {
        fake.inject_completed_object(&key, "foreign-attempt", &injected, StorageClass::Standard);
    }));

    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    let Error::SkippedRemoteExisting { details, .. } = error else {
        panic!("expected remote collision, got {error}");
    };
    assert_eq!(details.size, Some(2048));
    assert_eq!(details.storage_class, Some(StorageClass::Standard));
    assert_eq!(
        details.last_modified.as_deref(),
        Some("2024-01-01T00:00:00Z")
    );
    assert_eq!(harness.fake.counts().complete, 1);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::SkippedRemoteExisting);
    assert_ne!(snapshot.status, ObjectStatus::Failed);
    assert_ne!(snapshot.status, ObjectStatus::Verified);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().data,
        foreign_bytes
    );
    // The rejected completion is not left in an unresolved CompleteUncertain
    // state; the object is a terminal skip with the foreign object untouched.
    let token = snapshot.attempt_token.clone().unwrap();

    // Repeated upload while the foreign object exists: skip again, no write.
    let again = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(again.kind(), ErrorKind::SkippedRemoteExisting);
    let counts = harness.fake.counts();
    assert_eq!(counts.complete, 1);
    assert_eq!(counts.initiate, 1);
    assert_eq!(counts.abort, 0);
    assert_eq!(counts.part_uploads.values().sum::<usize>(), 3);

    // Remove it: a fresh attempt re-uploads instead of claiming the old
    // rejected completion. The rejected multipart upload is cleaned up, while
    // its part receipts stay in the manifest as history.
    harness.fake.remove_object(keys[0].as_str());
    let report = harness
        .engine
        .upload_key_with_options(
            &keys[0],
            UploadOptions::new(UploadMode::DirectTarget(StorageClass::Ia)),
        )
        .await
        .unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().initiate, 2);
    assert_eq!(harness.fake.counts().abort, 1);
    assert_eq!(harness.fake.counts().complete, 2);
    assert_eq!(harness.fake.object(keys[0].as_str()).unwrap().data, bytes);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().class,
        StorageClass::Ia
    );
    assert_ne!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .attempt_token,
        Some(token)
    );
}

#[tokio::test]
async fn complete_collision_is_durable_before_bounded_metadata_head() {
    let harness = Harness::new(&[("a.NEF", b"local bytes")]);
    let key = harness.scan(&["nef"], "library/raw").remove(0);
    let fake = harness.fake.clone();
    let collision_key = key.clone();
    *harness.fake.on_missing_head.lock().unwrap() = Some(Box::new(move || {
        fake.inject_completed_object(&collision_key, "foreign", b"foreign", StorageClass::Ia);
    }));
    let (entered, head_started) = tokio::sync::oneshot::channel();
    *harness.fake.stall_present_head.lock().unwrap() = Some(entered);
    let mut upload = std::pin::pin!(harness.engine.upload_key(&key));
    tokio::select! {
        result = &mut upload => panic!("returned before the metadata HEAD: {result:?}"),
        started = head_started => started.unwrap(),
    }

    // An independent connection must observe the committed skip and receipts
    // while the writer holds the manifest lock and is still waiting on HEAD.
    let db = rusqlite::Connection::open_with_flags(
        harness.temp.path().join("manifest.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (status, attempt, upload_id): (String, String, Option<String>) = db
        .query_row(
            "SELECT objects.status, attempts.status, attempts.upload_id
         FROM objects JOIN attempts ON attempt_token = token WHERE objects.key = ?1",
            [key.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, ObjectStatus::SkippedRemoteExisting.as_str());
    assert_eq!(attempt, AttemptStatus::ReadyToComplete.as_str());
    assert!(upload_id.is_some());
    assert_eq!(
        harness
            .engine
            .snapshot_key(&key)
            .unwrap()
            .unwrap()
            .parts_uploaded,
        1
    );

    let error = tokio::time::timeout(Duration::from_secs(5), &mut upload)
        .await
        .expect("a stalled metadata HEAD must not hold up the skip")
        .unwrap_err();
    let Error::SkippedRemoteExisting { details, .. } = error else {
        panic!("expected remote collision, got {error}");
    };
    assert_eq!(details.size, None);
    assert_eq!(details.storage_class, None);
    assert_eq!(details.last_modified, None);
    assert_eq!(harness.fake.counts().head, 2);
}

#[tokio::test]
async fn old_failed_record_fresh_heads_and_skips_instead_of_failing() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.omit_part_checksum_for = Some(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Integrity);
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Failed
    );

    // A foreign object appears while the row is Failed. An explicit restart
    // adopts the local identity; the next upload's fresh HEAD must skip, not
    // fail and not write anything.
    harness.fake.inject_completed_object(
        &keys[0],
        "foreign-after-failed",
        b"foreign",
        StorageClass::Standard,
    );
    assert!(harness.engine.restart_key(&keys[0]).await.unwrap());
    harness
        .fake
        .configure(|fake| fake.omit_part_checksum_for = None);
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SkippedRemoteExisting);
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::SkippedRemoteExisting
    );
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().data,
        b"foreign".to_vec()
    );
}

#[tokio::test]
async fn owned_remote_object_before_complete_is_verified_without_replay() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 0;
        config.retry_base_delay = Duration::from_millis(1);
        fake.fail_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    assert!(harness.engine.upload_key(&keys[0]).await.is_err());
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    let token = snapshot.attempt_token.unwrap();
    harness
        .fake
        .inject_completed_object(&keys[0], &token, &bytes, StorageClass::Standard);
    harness.fake.configure(|fake| fake.fail_part.clear());

    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().complete, 0);
    assert_eq!(harness.fake.counts().initiate, 1);
}

#[tokio::test]
async fn remote_part_token_drift_is_reuploaded_not_adopted() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 0;
        config.retry_base_delay = Duration::from_millis(1);
        fake.fail_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    assert!(harness.engine.upload_key(&keys[0]).await.is_err());
    let upload_id = harness.fake.upload_id_for_key(keys[0].as_str()).unwrap();
    let tampered = pattern(128 * 1024);
    harness.fake.set_upload_part_data(&upload_id, 1, &tampered);
    harness.fake.configure(|fake| fake.fail_part.clear());

    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.part_upload_count(1), 2);
    assert_eq!(harness.fake.counts().complete, 1);
    assert_eq!(harness.fake.object(keys[0].as_str()).unwrap().data, bytes);
}

#[tokio::test]
async fn stale_content_with_restored_mtime_blocks_complete() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.complete_fail_before_commit = 1;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    let snapshot = harness.engine.reconcile(&keys[0]).await.unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Uploading);
    let path = harness.root.join("a.NEF");
    let metadata = std::fs::metadata(&path).unwrap();
    let mtime = filetime::FileTime::from_last_modification_time(&metadata);
    let mut replacement = bytes.clone();
    replacement[0] ^= 0xff;
    std::fs::write(&path, &replacement).unwrap();
    filetime::set_file_mtime(&path, mtime).unwrap();

    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    assert!(!harness.fake.object_exists(keys[0].as_str()));
    assert_eq!(harness.fake.counts().complete, 1);
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Failed
    );
}

#[tokio::test]
async fn failed_integrity_requires_explicit_restart_then_verifies() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.omit_part_checksum_for = Some(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Integrity);
    let before = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(before.status, ObjectStatus::Failed);
    assert_eq!(before.parts_uploaded, 0);
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    assert_eq!(
        harness.fake.counts().initiate,
        1,
        "failed uploads must not retry implicitly"
    );

    harness
        .fake
        .configure(|fake| fake.omit_part_checksum_for = None);
    assert!(harness.engine.restart_key(&keys[0]).await.unwrap());
    let pending = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(pending.status, ObjectStatus::Pending);
    assert_eq!(pending.attempt_token, None);
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().initiate, 2);
}

#[tokio::test]
async fn abort_then_explicit_restart_starts_a_fresh_attempt() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_retries = 0;
        config.retry_base_delay = Duration::from_millis(1);
        fake.fail_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    assert!(harness.engine.upload_key(&keys[0]).await.is_err());
    let old_token = harness
        .engine
        .snapshot_key(&keys[0])
        .unwrap()
        .unwrap()
        .attempt_token
        .unwrap();
    assert!(harness.engine.abort_key(&keys[0]).await.unwrap());
    let aborted = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(aborted.status, ObjectStatus::Aborted);
    assert!(harness.engine.restart_key(&keys[0]).await.unwrap());
    harness.fake.configure(|fake| fake.fail_part.clear());
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    let new_token = harness
        .engine
        .snapshot_key(&keys[0])
        .unwrap()
        .unwrap()
        .attempt_token
        .unwrap();
    assert_ne!(old_token, new_token);
    assert_eq!(harness.fake.counts().initiate, 2);
    assert_eq!(harness.fake.counts().abort, 1);
}

#[tokio::test]
async fn upload_events_are_observable_through_the_integrator_channel() {
    use objport_core::Event;

    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.part_size = 128 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
    });
    let mut events = harness.engine.subscribe();
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);

    let mut saw_started = false;
    let mut saw_part = false;
    let mut saw_verified = false;
    while let Ok(event) = events.try_recv() {
        match event {
            Event::UploadStarted { key, .. } if key == keys[0] => saw_started = true,
            Event::PartUploaded { key, .. } if key == keys[0] => saw_part = true,
            Event::ObjectVerified { key, .. } if key == keys[0] => saw_verified = true,
            _ => {}
        }
    }
    assert!(saw_started);
    assert!(saw_part);
    assert!(saw_verified);
}
