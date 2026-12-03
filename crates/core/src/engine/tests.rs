use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use super::{
    AttemptStatus, Engine, Error, ManualTransitionConfirmation, ObjectStatus,
    TransitionAclKnowledge, TransitionMetadataKnowledge, UploadMode, UploadOptions,
};
use crate::storage::StorageClass;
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
