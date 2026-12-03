mod support;

use std::sync::Arc;
use std::time::Duration;

use objport_core::{Engine, EngineConfig, ErrorKind, ObjectStatus, ScanPlanner, StorageHandle};
use support::{pattern, FakeStorage};

fn config(part_size: u64, max_parts: usize, max_uploads: usize, max_buffer: u64) -> EngineConfig {
    EngineConfig {
        part_size,
        max_concurrent_parts: max_parts,
        max_concurrent_uploads: max_uploads,
        max_buffer_bytes: max_buffer,
        max_retries: 0,
        retry_base_delay: Duration::from_millis(1),
        retry_max_delay: Duration::from_millis(2),
        ..EngineConfig::default()
    }
}

#[tokio::test]
async fn persisted_plan_over_budget_is_refused_without_replanning() {
    let bytes = pattern(300 * 1024);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    std::fs::create_dir_all(&root).unwrap();
    support::write(&root, "a.NEF", &bytes);
    let fake = Arc::new(FakeStorage::new());
    fake.configure(|fake| {
        fake.fail_part.insert(2, 100);
    });
    let db = temp.path().join("manifest.sqlite");
    let planner = ScanPlanner::new(["nef"]).unwrap();

    let key = {
        let storage: StorageHandle = fake.clone();
        let engine = Engine::open(storage, &db, config(256 * 1024, 2, 1, 512 * 1024)).unwrap();
        let keys = engine.scan(&planner, &root, "library/raw").unwrap().keys;
        assert_eq!(keys.len(), 1);
        let error = engine.upload_key(&keys[0]).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Storage);
        let snapshot = engine.snapshot_key(&keys[0]).unwrap().unwrap();
        assert_eq!(snapshot.status, ObjectStatus::Uploading);
        assert_eq!(snapshot.parts_uploaded, 1);
        keys[0].clone()
    };
    assert_eq!(fake.counts().initiate, 1);
    assert_eq!(fake.part_upload_count(1), 1);
    assert_eq!(fake.part_upload_count(2), 1);
    fake.configure(|fake| fake.fail_part.clear());

    {
        let storage: StorageHandle = fake.clone();
        // The durable plan has 256 KiB parts. With two in-flight parts this
        // needs 512 KiB, which exceeds this engine's 200 KiB budget.
        let engine = Engine::open(storage, &db, config(100 * 1024, 2, 1, 200 * 1024)).unwrap();
        let error = engine.upload_key(&key).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Capability);
        assert_eq!(
            fake.counts().initiate,
            1,
            "an incompatible persisted plan must not initiate a replacement attempt"
        );
        assert_eq!(fake.counts().complete, 0);
        assert_eq!(fake.part_upload_count(1), 1);
        assert_eq!(
            fake.part_upload_count(2),
            1,
            "validation must happen before part data is allocated and uploaded"
        );
        let snapshot = engine.snapshot_key(&key).unwrap().unwrap();
        assert_eq!(
            snapshot.status,
            ObjectStatus::Uploading,
            "the durable plan stays resumable after a budget refusal"
        );
        assert!(snapshot.attempt_token.is_some());
    }

    {
        let storage: StorageHandle = fake.clone();
        let engine = Engine::open(storage, &db, config(256 * 1024, 2, 1, 1024 * 1024)).unwrap();
        let report = engine.upload_key(&key).await.unwrap();
        assert_eq!(report.status, ObjectStatus::Verified);
        assert_eq!(
            fake.counts().initiate,
            1,
            "resuming after raising the budget reuses the same multipart upload"
        );
        assert_eq!(fake.part_upload_count(1), 1);
        assert_eq!(fake.part_upload_count(2), 2);
        assert_eq!(fake.counts().complete, 1);
        assert_eq!(fake.object(key.as_str()).unwrap().data, bytes);
    }
}
