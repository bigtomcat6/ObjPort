mod support;

use std::time::Duration;

use objport_core::{ErrorKind, ObjectStatus};
use support::{pattern, Harness};

#[tokio::test]
async fn missing_sha_capability_fails_before_init() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.sha256_metadata_supported = false;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Capability);
    assert_eq!(harness.fake.counts().initiate, 0);
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Pending
    );
}

#[tokio::test]
async fn failed_upload_can_still_be_aborted_for_cleanup() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.omit_part_checksum_for = Some(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Integrity);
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
}

#[tokio::test]
async fn missing_create_only_capability_fails_before_init() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.create_only = false;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Capability);
    assert_eq!(harness.fake.counts().initiate, 0);
}

#[tokio::test]
async fn prepare_failure_is_not_treated_as_missing() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.prepare_failures = 1;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert_eq!(harness.fake.counts().initiate, 0);
    assert_eq!(harness.fake.counts().complete, 0);
}

#[tokio::test]
async fn transient_head_failure_before_complete_does_not_complete() {
    let bytes = pattern(300 * 1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.part_size = 128 * 1024;
        config.retry_base_delay = Duration::from_millis(1);
        fake.head_failures = 1;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert_eq!(harness.fake.counts().complete, 0);
    assert!(!harness.fake.object_exists(keys[0].as_str()));
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Uploading
    );
}

#[tokio::test]
async fn head_without_sha_never_marks_the_upload_verified() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.head_sha256_on_upload = false;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Ambiguous);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);
    assert_eq!(
        snapshot.storage_class, None,
        "no verification evidence must not be recorded as verified or archived"
    );
    let token = snapshot.attempt_token.clone().unwrap();
    let error = harness.engine.restart_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Manifest);
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.status, ObjectStatus::CompleteUncertain);
    assert_eq!(snapshot.attempt_token.as_deref(), Some(token.as_str()));
}

#[tokio::test]
async fn whole_head_crc_absence_is_covered_by_verified_part_receipts() {
    // This is not a "portable SHA alone" success path. Every UploadPart still
    // returned a CRC64/XZ; the engine compared each one with the locally
    // computed part CRC and stored the durable receipts. Only the post-complete
    // whole-object HEAD omitted its CRC header. Truly absent CRC evidence (for
    // example a part returned without checksum) fails in
    // `missing_part_checksum_is_not_success`; a present-but-wrong whole CRC
    // fails in `post_complete_crc_mismatch_preserves_uncertainty_and_ownership`.
    let bytes = pattern(2048);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.head_crc_on_upload = false;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(report.sha256, Some(objport_core::Checksum::sha256(&bytes)));
    let snapshot = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(snapshot.crc_after_copy, None);
}

#[tokio::test]
async fn adapter_ineligibility_fails_closed_before_init() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.ineligible = Some("bucket denied create".into());
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Capability);
    assert!(error.to_string().contains("bucket denied create"));
    assert_eq!(harness.fake.counts().initiate, 0);
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Pending
    );
}

#[tokio::test]
async fn direct_class_must_be_supported_by_the_adapter() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.upload_class = objport_core::StorageClass::DeepColdArchive;
        config.retry_base_delay = Duration::from_millis(1);
        fake.direct_classes = vec![objport_core::StorageClass::Standard];
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Capability);
    assert_eq!(harness.fake.counts().initiate, 0);
}

#[tokio::test]
async fn restart_can_adopt_a_changed_source_after_failure() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.omit_part_checksum_for = Some(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    assert!(harness.engine.upload_key(&keys[0]).await.is_err());
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Failed
    );
    let replacement = pattern(2048);
    support::write(&harness.root, "a.NEF", &replacement);
    harness
        .fake
        .configure(|fake| fake.omit_part_checksum_for = None);
    assert!(harness.engine.restart_key(&keys[0]).await.unwrap());
    let pending = harness.engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(pending.status, ObjectStatus::Pending);
    assert_eq!(pending.fingerprint.size, replacement.len() as u64);
    let report = harness.engine.upload_key(&keys[0]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(
        harness.fake.object(keys[0].as_str()).unwrap().data,
        replacement
    );
}

#[tokio::test]
async fn permanent_initiate_failure_is_snapshotted_as_failed() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.initiate_permanent_failure = true;
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert_eq!(
        harness
            .engine
            .snapshot_key(&keys[0])
            .unwrap()
            .unwrap()
            .status,
        ObjectStatus::Failed
    );
    assert_eq!(harness.fake.counts().initiate, 1);
}

#[tokio::test]
async fn permanent_part_failure_is_snapshotted_as_failed() {
    let bytes = pattern(1024);
    let harness = Harness::with(&[("a.NEF", &bytes)], |config, fake| {
        config.retry_base_delay = Duration::from_millis(1);
        fake.permanent_part_failure = Some(1);
    });
    let keys = harness.scan(&["nef"], "library/raw");
    let error = harness.engine.upload_key(&keys[0]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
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
