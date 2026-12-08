use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::Connection;

use super::{
    AttemptStatus, Engine, Error, ManualTransitionConfirmation, ObjectStatus,
    TransitionAclKnowledge, TransitionMetadataKnowledge, UploadMode, UploadOptions,
};
use crate::storage::{StorageClass, StorageError};
use crate::test_support::{FakeStorage, Harness};

fn pause_on_complete_write_contention(
    engine: &Arc<Engine>,
    fake: &FakeStorage,
    writer: Connection,
) {
    // Take the SQLite write lock just before the missing HEAD returns. WAL
    // still allows reads, so the Complete checkpoint is the next write to wait.
    let writer = Arc::new(Mutex::new(writer));
    let head_writer = writer.clone();
    *fake.on_missing_head.lock().unwrap() = Some(Box::new(move || {
        head_writer
            .lock()
            .unwrap()
            .execute_batch("BEGIN IMMEDIATE")
            .unwrap();
    }));
    let engine_ref = Arc::downgrade(engine);
    engine
        .manifest
        .set_test_busy_handler(move |retries| {
            if retries != 0 {
                return false;
            }
            engine_ref.upgrade().unwrap().pause_uploads();
            writer.lock().unwrap().execute_batch("ROLLBACK").is_ok()
        })
        .unwrap();
}

#[tokio::test]
async fn pause_during_complete_manifest_write_prevents_dispatch_and_resumes() {
    let harness = Harness::new(&[("a.NEF", b"one durable part")]);
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let engine = Arc::new(harness.engine);
    let writer = Connection::open(harness.temp.path().join("manifest.sqlite")).unwrap();
    pause_on_complete_write_contention(&engine, &harness.fake, writer);

    let report = engine.upload_key(key).await.unwrap();
    assert!(
        engine.is_paused(),
        "the Complete checkpoint must hit the write lock"
    );
    assert_eq!(
        harness.fake.counts().complete,
        0,
        "paused before Complete dispatch"
    );
    assert_eq!(report.status, ObjectStatus::Paused);
    let paused = engine.snapshot_key(key).unwrap().unwrap();
    let token = paused.attempt_token.as_deref().unwrap();
    assert_eq!(paused.status, ObjectStatus::Paused);
    assert!(paused.last_error.is_none());
    assert_eq!(
        paused.upload_id,
        harness.fake.upload_id_for_key(key.as_str())
    );
    assert_eq!(
        engine.manifest.attempt(token).unwrap().unwrap().status,
        AttemptStatus::ReadyToComplete
    );
    assert_eq!(paused.parts_uploaded, 1);

    engine.resume_uploads();
    assert_eq!(
        engine.upload_key(key).await.unwrap().status,
        ObjectStatus::Verified
    );
    assert_eq!(
        engine.snapshot_key(key).unwrap().unwrap().attempt_token,
        paused.attempt_token
    );
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.part_upload_count(1), 1);
    assert_eq!(harness.fake.counts().complete, 1);
}

#[tokio::test]
async fn pause_during_complete_manifest_write_recovers_if_restoration_fails() {
    let harness = Harness::new(&[("a.NEF", b"one durable part")]);
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let engine = Arc::new(harness.engine);
    let writer = Connection::open(harness.temp.path().join("manifest.sqlite")).unwrap();
    writer
        .execute_batch(
            "CREATE TRIGGER reject_complete_pause BEFORE UPDATE ON objects
         WHEN OLD.status = 'complete_uncertain' AND NEW.status = 'paused'
         BEGIN SELECT RAISE(ABORT, 'injected checkpoint failure'); END;",
        )
        .unwrap();
    pause_on_complete_write_contention(&engine, &harness.fake, writer);

    let result = engine.upload_key(key).await;
    assert!(
        engine.is_paused(),
        "the Complete checkpoint must hit the write lock"
    );
    assert_eq!(
        harness.fake.counts().complete,
        0,
        "a failed checkpoint must not dispatch"
    );
    assert!(matches!(result, Err(Error::Database(_))), "{result:?}");
    let uncertain = engine.snapshot_key(key).unwrap().unwrap();
    assert_eq!(uncertain.status, ObjectStatus::CompleteUncertain);
    let token = uncertain.attempt_token.as_deref().unwrap();
    assert_eq!(
        engine.manifest.attempt(token).unwrap().unwrap().status,
        AttemptStatus::CompleteUncertain
    );
    assert_eq!(uncertain.parts_uploaded, 1);

    engine.resume_uploads();
    assert_eq!(
        engine.reconcile(key).await.unwrap().status,
        ObjectStatus::Uploading
    );
    assert_eq!(
        harness.fake.counts().complete,
        0,
        "recovery must be HEAD-only"
    );
    assert_eq!(
        engine.upload_key(key).await.unwrap().status,
        ObjectStatus::Verified
    );
    assert_eq!(
        engine.snapshot_key(key).unwrap().unwrap().attempt_token,
        uncertain.attempt_token
    );
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.part_upload_count(1), 1);
    assert_eq!(harness.fake.counts().complete, 1);
}

#[tokio::test]
async fn direct_target_mode_uploads_and_verifies_in_the_target_class() {
    let harness = Harness::new(&[("a.NEF", b"direct target bytes")]);
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let report = harness
        .engine
        .upload_key_with_mode(key, UploadMode::DirectTarget(StorageClass::DeepColdArchive))
        .await
        .unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(report.storage_class, Some(StorageClass::DeepColdArchive));
    assert_eq!(
        report.sha256,
        Some(crate::Checksum::sha256(b"direct target bytes"))
    );
    assert_eq!(harness.fake.counts().copy, 0, "direct mode never converts");
    let remote = harness.fake.object(key.as_str()).unwrap();
    assert_eq!(remote.class, StorageClass::DeepColdArchive);
}

#[tokio::test]
async fn direct_target_mode_still_requires_adapter_capability() {
    let harness = Harness::with(&[("a.NEF", b"direct target bytes")], |_, fake| {
        fake.direct_classes = vec![StorageClass::Standard];
    });
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let error = harness
        .engine
        .upload_key_with_mode(key, UploadMode::DirectTarget(StorageClass::Archive))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Capability);
    assert_eq!(harness.fake.counts().initiate, 0);
}

#[tokio::test]
async fn direct_target_ambiguity_reconciles_with_the_upload_class() {
    let harness = Harness::with(&[("a.NEF", b"direct ambiguous bytes")], |_, fake| {
        fake.complete_commit_then_fail = true;
    });
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let error = harness
        .engine
        .upload_key_with_mode(key, UploadMode::DirectTarget(StorageClass::Ia))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Ambiguous);
    assert_eq!(
        harness.engine.snapshot_key(key).unwrap().unwrap().status,
        ObjectStatus::CompleteUncertain
    );

    let snapshot = harness
        .engine
        .reconcile_with_upload_class(key, StorageClass::Ia)
        .await
        .unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Verified);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Ia));
}

#[tokio::test]
async fn standard_lifecycle_mode_never_converts_even_when_auto_is_configured() {
    let harness = Harness::with(&[("a.NEF", b"lifecycle bytes")], |config, _| {
        config.auto_transition = Some(StorageClass::Archive);
    });
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let report = harness
        .engine
        .upload_key_with_mode(key, UploadMode::StandardLifecycle)
        .await
        .unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(report.storage_class, Some(StorageClass::Standard));
    assert!(report.transition.is_none());
    assert_eq!(harness.fake.counts().copy, 0);
}

#[tokio::test]
async fn standard_verify_mode_can_override_the_config_auto_transition() {
    let harness = Harness::new(&[("a.NEF", b"auto bytes")]);
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let report = harness
        .engine
        .upload_key_with_options(
            key,
            UploadOptions {
                mode: UploadMode::StandardVerify,
                auto_transition: Some(StorageClass::Archive),
            },
        )
        .await
        .unwrap();
    assert_eq!(report.status, ObjectStatus::Archived);
    assert_eq!(
        report.transition.unwrap().outcome,
        super::TransitionOutcome::Archived
    );
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn automatic_transition_without_a_prefix_still_runs_after_verification() {
    let harness = Harness::with(&[("a.NEF", b"auto no prefix")], |config, _| {
        config.exclusive_prefix = None;
        config.auto_transition = Some(StorageClass::Archive);
    });
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let report = harness.engine.upload_key(key).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Archived);
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn automatic_transition_skips_oversize_and_keeps_the_object_verified() {
    let harness = Harness::with(&[("a.NEF", b"oversize auto bytes")], |config, fake| {
        config.auto_transition = Some(StorageClass::Archive);
        fake.transition_max_bytes = Some(1);
    });
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let report = harness.engine.upload_key(key).await.unwrap();
    assert_eq!(harness.fake.counts().copy, 0);
    let transition = report.transition.unwrap();
    assert_eq!(
        transition.outcome,
        super::TransitionOutcome::NotEligible(crate::TransitionReason::Oversize)
    );
    let snapshot = harness.engine.snapshot_key(key).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::TransitionNotEligible);
    assert_eq!(snapshot.storage_class, Some(StorageClass::Standard));
}

#[tokio::test]
async fn whole_head_crc_absence_uses_durable_part_crc_receipts() {
    let harness = Harness::with(&[("a.NEF", b"missing head crc bytes")], |_, fake| {
        fake.head_crc_on_upload = false;
    });
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let report = harness.engine.upload_key(key).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(
        report.storage_class,
        Some(StorageClass::Standard),
        "per-part server-echoed CRC + durable complete receipts cover the absent whole HEAD CRC"
    );
    let snapshot = harness.engine.snapshot_key(key).unwrap().unwrap();
    let parts = harness
        .engine
        .manifest
        .parts(&snapshot.attempt_token.unwrap())
        .unwrap();
    assert!(
        parts
            .iter()
            .all(|part| part.uploaded() && part.crc64_xz.is_some()),
        "acceptance of an absent whole HEAD CRC requires every part to retain a server-echoed CRC receipt"
    );
}

#[tokio::test]
async fn missing_part_crc_is_never_upload_success() {
    let harness = Harness::with(&[("a.NEF", b"missing part crc bytes")], |_, fake| {
        fake.omit_part_checksum_for = Some(1);
    });
    let key = &harness.scan(&["nef"], "library/raw")[0];
    let error = harness.engine.upload_key(key).await.unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Integrity);
    let snapshot = harness.engine.snapshot_key(key).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::Failed);
    assert_eq!(snapshot.storage_class, None);
}

#[tokio::test]
async fn absent_head_crc_without_part_receipts_fails_closed() {
    let harness = Harness::new(&[("a.NEF", b"crc receipt bytes")]);
    let key = &harness.scan(&["nef"], "library/raw")[0];
    harness.engine.upload_key(key).await.unwrap();
    let snapshot = harness.engine.snapshot_key(key).unwrap().unwrap();
    let token = snapshot.attempt_token.clone().unwrap();

    // Simulate a later HEAD that has no whole-object CRC while the durable part
    // receipts also lost their checksum. There is no remaining CRC evidence, so
    // re-verification must fail rather than report the stale Verified row.
    harness.fake.force_crc(key.as_str(), None);
    let writer = Connection::open(harness.temp.path().join("manifest.sqlite")).unwrap();
    writer
        .execute("UPDATE parts SET crc64 = NULL WHERE token = ?1", [&token])
        .unwrap();
    let error = harness.engine.upload_key(key).await.unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Integrity);
}

#[tokio::test]
async fn manual_transition_requires_an_explicit_safe_confirmation() {
    let harness = Harness::new(&[("a.NEF", b"manual bytes")]);
    let key = &harness.scan(&["nef"], "library/raw")[0];
    harness.engine.upload_key(key).await.unwrap();

    let error = harness
        .engine
        .transition_key_confirmed(
            key,
            StorageClass::Archive,
            ManualTransitionConfirmation::new(
                false,
                TransitionAclKnowledge::KnownInheritedBucketDefault,
                TransitionMetadataKnowledge::PortableMetadataPreserved,
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Capability);
    assert_eq!(harness.fake.counts().copy, 0);

    let error = harness
        .engine
        .transition_key_confirmed(
            key,
            StorageClass::Archive,
            ManualTransitionConfirmation::new(
                true,
                TransitionAclKnowledge::Unknown,
                TransitionMetadataKnowledge::PortableMetadataPreserved,
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Capability);
    assert_eq!(harness.fake.counts().copy, 0);

    let report = harness
        .engine
        .transition_key_confirmed(
            key,
            StorageClass::Archive,
            ManualTransitionConfirmation::app_owned_confirmed(),
        )
        .await
        .unwrap();
    assert_eq!(report.outcome, super::TransitionOutcome::Archived);
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn manual_transition_accepts_an_app_owned_key_outside_the_legacy_prefix() {
    let harness = Harness::with(&[("a.NEF", b"outside prefix bytes")], |config, _| {
        config.exclusive_prefix = Some("library".into());
    });
    let key = &harness.scan(&["nef"], "outside/raw")[0];
    harness.engine.upload_key(key).await.unwrap();
    let report = harness
        .engine
        .transition_key_confirmed(
            key,
            StorageClass::Archive,
            ManualTransitionConfirmation::app_owned_confirmed(),
        )
        .await
        .unwrap();
    assert_eq!(report.outcome, super::TransitionOutcome::Archived);
    assert_eq!(harness.fake.counts().copy, 1);
}

#[tokio::test]
async fn shared_part_admission_halves_across_files_and_recovers_to_ceiling() {
    let one = crate::test_support::pattern(128 * 1024);
    let four = crate::test_support::pattern(4 * 128 * 1024);
    let harness = Harness::with(
        &[("a.NEF", &one), ("b.NEF", &four), ("c.NEF", &four)],
        |config, fake| {
            config.part_size = 128 * 1024;
            config.max_concurrent_parts = 4;
            config.max_concurrent_uploads = 1;
            config.max_buffer_bytes = 4 * 1024 * 1024;
            config.max_retries = 2;
            config.retry_base_delay = Duration::from_millis(1);
            config.retry_max_delay = Duration::from_millis(2);
            fake.timeout_part.insert(1, 1);
            fake.part_lane_barrier_timeout = Duration::from_millis(100);
        },
    );
    assert_eq!(harness.engine.part_admission.ceiling, 4);
    let keys = harness.scan(&["nef"], "library/raw");

    // A's first part times out in the initial generation: the shared cap is
    // halved (4 -> 2) while that send drains, and the retry is admitted under
    // the lower cap.
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.engine.part_admission.cap(), 2);
    harness.fake.reset_part_pressure();

    // B is a different file, but the halved engine-wide cap still applies: its
    // four-part chunk runs at most two sends at once. The two-active barrier
    // makes the overlap observable without racing a wall-clock sleep.
    harness.fake.configure(|fake| fake.part_lane_barrier = 2);
    let report = harness.engine.upload_key(&keys[1]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(
        harness.fake.max_active_parts(),
        2,
        "a timeout in one file must reduce admission for later files"
    );
    // Four clean sends raise the cap by one (2 -> 3).
    assert_eq!(harness.engine.part_admission.cap(), 3);
    harness.fake.reset_part_pressure();

    // C now runs under the recovered cap of three; three overlapping sends are
    // observable, and four more clean sends reach the configured ceiling.
    harness.fake.configure(|fake| fake.part_lane_barrier = 3);
    let report = harness.engine.upload_key(&keys[2]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.max_active_parts(), 3);
    assert_eq!(harness.engine.part_admission.cap(), 4);
}

#[tokio::test]
async fn final_timeout_retry_runs_alone_and_succeeds_with_low_retry_budget() {
    let bytes = crate::test_support::pattern(4 * 128 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 4;
        config.max_concurrent_uploads = 1;
        config.max_buffer_bytes = 4 * 1024 * 1024;
        config.max_retries = 1;
        config.retry_base_delay = Duration::from_millis(1);
        config.retry_max_delay = Duration::from_millis(2);
        fake.part_delay = Duration::from_millis(2);
        fake.part_deadline = Some(Duration::from_millis(3));
        fake.part_lane_barrier = 4;
        fake.part_lane_barrier_timeout = Duration::from_millis(100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.counts().complete, 1);

    let activity = harness.fake.part_activity();
    assert!(
        activity.iter().any(|(_, active)| *active > 1),
        "the initial sends must share the simulated one-lane congestion: {activity:?}"
    );
    let mut attempts = std::collections::HashMap::new();
    for (number, active) in &activity {
        let attempt = attempts.entry(*number).or_insert(0_u32);
        *attempt += 1;
        if *attempt == 2 {
            assert_eq!(
                *active, 1,
                "the final timeout retry of part {number} must run with exclusive admission: {activity:?}"
            );
        }
    }
    for number in 1..=4 {
        assert_eq!(harness.fake.part_upload_count(number), 2, "part {number}");
    }
    assert_eq!(harness.fake.part_timeout_count(), 4);
}

#[tokio::test]
async fn any_timeout_reserves_the_last_retry_exclusive_after_later_transients() {
    use crate::test_support::FakePartFault;
    use std::collections::VecDeque;

    let bytes = crate::test_support::pattern(2 * 128 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 2;
        config.max_concurrent_uploads = 2;
        config.max_buffer_bytes = 2 * 1024 * 1024;
        config.max_retries = 3;
        config.retry_base_delay = Duration::from_millis(1);
        config.retry_max_delay = Duration::from_millis(2);
        // Part 1 stays active long enough to overlap part 2's retry sequence.
        fake.part_delay = Duration::from_millis(200);
        fake.part_lane_barrier = 2;
        fake.part_lane_barrier_timeout = Duration::from_millis(50);
        fake.part_faults.insert(
            2,
            VecDeque::from([
                FakePartFault::Timeout,
                FakePartFault::Transient,
                FakePartFault::Transient,
            ]),
        );
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().complete, 1);

    let activity = harness.fake.part_activity();
    let part_two: Vec<_> = activity
        .iter()
        .filter(|(number, _)| *number == 2)
        .copied()
        .collect();
    assert_eq!(part_two.len(), 4, "{activity:?}");
    assert_eq!(
        part_two[3].1, 1,
        "the last send must be exclusive because this part timed out earlier, even though the two failures immediately before it were transient: {activity:?}"
    );
    assert_eq!(harness.fake.part_upload_count(1), 1);
    assert_eq!(harness.fake.part_upload_count(2), 4);
    assert_eq!(harness.fake.part_timeout_count(), 1);
}

#[tokio::test]
async fn exhausted_timeout_retries_stay_resumable_and_keep_valid_receipts_only() {
    let bytes = crate::test_support::pattern(2 * 128 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 2;
        config.max_concurrent_uploads = 1;
        config.max_buffer_bytes = 2 * 1024 * 1024;
        config.max_retries = 1;
        config.retry_base_delay = Duration::from_millis(1);
        config.retry_max_delay = Duration::from_millis(2);
        fake.timeout_part.insert(2, 100);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert!(
        matches!(
            error,
            Error::Storage(StorageError::UploadPartTimeout {
                number: 2,
                may_have_applied: true,
                ..
            })
        ),
        "{error:?}"
    );
    assert!(error.is_transient());
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(
        snapshot.status,
        ObjectStatus::Uploading,
        "an exhausted timeout budget is resumable, not a terminal Failed row"
    );
    assert_eq!(snapshot.parts_uploaded, 1);
    assert!(snapshot.last_error.is_none());
    assert!(!harness.fake.object_exists(keys[0].as_str()));
    assert!(snapshot.upload_id.is_some());
    assert_eq!(
        harness.fake.part_upload_count(2),
        2,
        "one attempt plus one retry; no invalid receipt was recorded"
    );

    // Clearing the timeout resumes the same attempt and upload id. The part
    // with a valid durable receipt is not sent again.
    harness.fake.configure(|fake| fake.timeout_part.clear());
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.counts().complete, 1);
    assert_eq!(harness.fake.part_upload_count(1), 1);
    assert_eq!(harness.fake.part_upload_count(2), 3);
}

#[tokio::test]
async fn stale_admission_outcomes_do_not_halve_or_count_as_recovery() {
    let admission = Arc::new(super::PartAdmission::new(4));
    let old = admission.acquire().await;
    admission.record_failure(old.timeout_epoch(), old.success_generation(), true);
    assert_eq!(admission.cap(), 2);
    for _ in 0..8 {
        admission.record_failure(old.timeout_epoch(), old.success_generation(), true);
        admission.record_success(old.success_generation());
    }
    assert_eq!(
        admission.cap(),
        2,
        "stale outcomes must neither halve again nor count as recovery"
    );

    let current = admission.acquire().await;
    assert!(current.timeout_epoch() > old.timeout_epoch());
    assert!(current.success_generation() > old.success_generation());
    for _ in 0..4 {
        admission.record_success(current.success_generation());
    }
    assert_eq!(
        admission.cap(),
        3,
        "four consecutive current-generation successes recover one slot"
    );

    let floor = Arc::new(super::PartAdmission::new(1));
    let permit = floor.acquire().await;
    floor.record_failure(permit.timeout_epoch(), permit.success_generation(), true);
    assert_eq!(floor.cap(), 1, "the cap never falls below one");
}

#[tokio::test]
async fn recovery_does_not_mask_an_in_flight_timeout_or_over_recover() {
    let admission = Arc::new(super::PartAdmission::new(8));
    let before_timeout = admission.acquire().await;
    admission.record_failure(
        before_timeout.timeout_epoch(),
        before_timeout.success_generation(),
        true,
    );
    assert_eq!(admission.cap(), 4);

    // Admitted under the post-timeout epoch, before the recovery window moves.
    let long_send = admission.acquire().await;
    let short_send = admission.acquire().await;
    for _ in 0..4 {
        admission.record_success(short_send.success_generation());
    }
    assert_eq!(admission.cap(), 5, "four clean sends recover one slot");

    // A success from before that cap increase belongs to the old recovery
    // window and must not count toward another increase.
    admission.record_success(long_send.success_generation());
    assert_eq!(admission.cap(), 5);

    // The long send was admitted before the increase but its timeout epoch is
    // still current: it must not lose its congestion signal.
    admission.record_failure(
        long_send.timeout_epoch(),
        long_send.success_generation(),
        true,
    );
    assert_eq!(
        admission.cap(),
        2,
        "an in-flight timeout after recovery still halves the cap"
    );

    // That was the first timeout of the epoch; a second old-epoch report is
    // stale and must not halve again.
    admission.record_failure(
        long_send.timeout_epoch(),
        long_send.success_generation(),
        true,
    );
    assert_eq!(admission.cap(), 2);
}

#[tokio::test]
async fn cancelled_exclusive_waiter_releases_the_drain_barrier() {
    let admission = Arc::new(super::PartAdmission::new(2));
    let held = admission.acquire().await;
    let waiter = {
        let admission = Arc::clone(&admission);
        tokio::spawn(async move {
            let _permit = admission.acquire_exclusive().await;
        })
    };
    for _ in 0..100 {
        if admission.state.lock().unwrap().exclusive_waiters == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(admission.state.lock().unwrap().exclusive_waiters, 1);
    waiter.abort();
    let _ = waiter.await;
    assert_eq!(
        admission.state.lock().unwrap().exclusive_waiters,
        0,
        "dropping a final retry future must release its exclusive wait"
    );
    drop(held);
    let permit = tokio::time::timeout(Duration::from_millis(200), admission.acquire())
        .await
        .expect("a cancelled exclusive waiter must not keep ordinary admissions blocked");
    drop(permit);
}
