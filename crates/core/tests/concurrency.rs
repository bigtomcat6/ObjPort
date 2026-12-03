mod support;

use std::time::Duration;

use objport_core::ObjectStatus;
use support::{pattern, Harness};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn different_keys_can_upload_concurrently() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes), ("b.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 1;
        config.max_buffer_bytes = 4 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.part_delay = Duration::from_millis(20);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let (first, second) = tokio::join!(
        harness.engine.upload_key(&keys[0]),
        harness.engine.upload_key(&keys[1])
    );
    assert_eq!(first.unwrap().status, ObjectStatus::Verified);
    assert_eq!(second.unwrap().status, ObjectStatus::Verified);
    assert!(
        harness.fake.max_active_parts() >= 2,
        "different keys must not be serialized behind one global lock"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_upload_cap_limits_how_many_keys_run_at_once() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes), ("b.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 1;
        config.max_concurrent_uploads = 1;
        config.max_buffer_bytes = 4 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.part_delay = Duration::from_millis(20);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let (first, second) = tokio::join!(
        harness.engine.upload_key(&keys[0]),
        harness.engine.upload_key(&keys[1])
    );
    assert_eq!(first.unwrap().status, ObjectStatus::Verified);
    assert_eq!(second.unwrap().status, ObjectStatus::Verified);
    assert_eq!(
        harness.fake.max_active_parts(),
        1,
        "global upload cap must keep these keys from running together"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_key_is_never_uploaded_twice() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.max_concurrent_parts = 1;
        config.max_buffer_bytes = 4 * 1024 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.part_delay = Duration::from_millis(20);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let (first, second) = tokio::join!(
        harness.engine.upload_key(&keys[0]),
        harness.engine.upload_key(&keys[0])
    );
    assert_eq!(first.unwrap().status, ObjectStatus::Verified);
    assert_eq!(second.unwrap().status, ObjectStatus::Verified);
    assert_eq!(harness.fake.counts().initiate, 1);
    assert_eq!(harness.fake.counts().complete, 1);
}
