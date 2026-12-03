use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use super::{AttemptStatus, Engine, Error, ObjectStatus};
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
