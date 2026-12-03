mod support;

use std::time::Duration;

use objport_core::{ErrorKind, ObjectStatus};
use support::{pattern, Harness};

#[tokio::test]
async fn rescan_registers_new_keys_without_resetting_existing_ones() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, _| {
        config.retry_base_delay = Duration::from_millis(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    harness.engine.upload_key(&keys[0]).await.unwrap();

    support::write(&harness.root, "b.NEF", &bytes);
    let second = harness.scan(&["nef"], "library/raw");
    assert_eq!(second.len(), 1);
    assert_ne!(second[0], keys[0]);
    let snapshots = harness.engine.snapshot().unwrap();
    assert_eq!(snapshots.len(), 2);
    let verified = snapshots
        .iter()
        .find(|snapshot| snapshot.key == keys[0])
        .unwrap();
    assert_eq!(verified.status, ObjectStatus::Verified);
    let pending = snapshots
        .iter()
        .find(|snapshot| snapshot.key == second[0])
        .unwrap();
    assert_eq!(pending.status, ObjectStatus::Pending);
}

#[tokio::test]
async fn two_providers_sharing_a_manifest_stay_isolated() {
    use std::sync::Arc;

    let bytes = pattern(1024);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    std::fs::create_dir_all(&root).unwrap();
    support::write(&root, "a.NEF", &bytes);
    let db = temp.path().join("manifest.sqlite");

    let first_target =
        objport_core::Target::with_id("provider-a", "fake", "bucket", "region").unwrap();
    let second_target =
        objport_core::Target::with_id("provider-b", "fake", "bucket", "region").unwrap();
    let first_fake = Arc::new(support::FakeStorage::with_target(first_target));
    let second_fake = Arc::new(support::FakeStorage::with_target(second_target));

    let storage: objport_core::StorageHandle = first_fake.clone();
    let engine_a =
        objport_core::Engine::open(storage, &db, objport_core::EngineConfig::default()).unwrap();
    let planner = objport_core::ScanPlanner::new(["nef"]).unwrap();
    let keys = engine_a.scan(&planner, &root, "library/raw").unwrap().keys;
    engine_a.upload_key(&keys[0]).await.unwrap();
    let snapshots_a = engine_a.snapshot().unwrap();
    assert_eq!(snapshots_a.len(), 1);
    drop(engine_a);

    let storage: objport_core::StorageHandle = second_fake.clone();
    let engine_b =
        objport_core::Engine::open(storage, &db, objport_core::EngineConfig::default()).unwrap();
    assert!(engine_b.snapshot().unwrap().is_empty());
    let keys = engine_b.scan(&planner, &root, "library/raw").unwrap().keys;
    assert_eq!(keys.len(), 1);
    let error = engine_b
        .transition_key(&keys[0], objport_core::StorageClass::Archive)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    assert_eq!(second_fake.counts().copy, 0);
}

#[test]
fn target_scope_is_stable_for_the_same_inputs() {
    let one = objport_core::Target::new("oss", "b", "r").unwrap();
    let two = objport_core::Target::new("oss", "b", "r").unwrap();
    assert_eq!(one.scope(), two.scope());
    let other = objport_core::Target::new("oss", "b", "r2").unwrap();
    assert_ne!(one.scope(), other.scope());
}
