use std::time::Duration;

use objport_core::{
    AbortRequest, AmbiguousStage, Checksum, ChecksumAlgorithm, ChecksumSupport, CompleteRequest,
    CompletedMultipart, CreateEligibility, Engine, EngineConfig, Event, ExistingObject,
    FileFingerprint, HeadObject, HeadRequest, InitiateRequest, InitiateResult, ListPartsPage,
    ListPartsRequest, Manifest, ObjectIdentity, ObjectKey, ObjectRecord, ObjectSnapshot,
    ObjectStatus, PartInfo, PartRecord, PartStatus, PortableMetadata, PrepareRequest,
    PreparedCreate, ScanEntry, ScanPersist, ScanPlan, ScanPlanner, Storage, StorageCapabilities,
    StorageClass, StorageError, StorageHandle, Target, TransitionCapability, TransitionOutcome,
    TransitionReason, TransitionReport, TransitionRequest, TransitionResult, UploadAttempt,
    UploadPartRequest, UploadReport, UploadedPart,
};

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn core_public_surface_is_available_to_integrators() {
    assert_send_sync::<Engine>();
    assert_send_sync::<StorageHandle>();
    assert_send_sync::<Manifest>();
    assert_send_sync::<EngineConfig>();
    assert_send_sync::<Event>();
    assert_send_sync::<ObjectKey>();
    assert_send_sync::<Target>();
    assert_send_sync::<ObjectSnapshot>();
    assert_send_sync::<ObjectRecord>();
    assert_send_sync::<UploadAttempt>();
    assert_send_sync::<PartRecord>();
    assert_send_sync::<UploadReport>();
    assert_send_sync::<TransitionReport>();
    assert_send_sync::<ScanReportAlias>();
    assert_send_sync::<ScanPlan>();
    assert_send_sync::<ScanEntry>();
    assert_send_sync::<ScanPersist>();
}

type ScanReportAlias = objport_core::ScanReport;

#[test]
fn engine_config_has_sane_defaults_and_is_cloneable() {
    let config = EngineConfig::default();
    assert_eq!(config.upload_class, StorageClass::Standard);
    assert_eq!(config.auto_transition, None);
    assert_eq!(config.exclusive_prefix, None);
    assert!(config.part_size >= 100 * 1024);
    assert!(config.max_concurrent_parts >= 1);
    assert!(config.retry_base_delay <= config.retry_max_delay);
    let cloned = config.clone();
    assert_eq!(cloned.part_size, config.part_size);
    assert_eq!(Duration::from_millis(1), Duration::from_millis(1));
}

#[test]
fn request_and_response_types_are_constructible_without_provider_types() {
    let key = ObjectKey::new("library/a.NEF").unwrap();
    let identity = ObjectIdentity {
        etag: Some("etag".into()),
        version_id: Some("v1".into()),
    };
    let metadata = PortableMetadata {
        sha256: Checksum::sha256(b"data"),
        attempt_token: "token".into(),
    };
    let parts = vec![PartInfo {
        number: 1,
        size: 4,
        checksum: Some(Checksum::crc64_xz(b"data")),
        opaque: Some("etag".into()),
    }];
    let prepare = PrepareRequest {
        key: &key,
        size: 4,
        class: StorageClass::Standard,
    };
    let initiate = InitiateRequest {
        key: &key,
        class: StorageClass::Standard,
        metadata: &metadata,
    };
    let upload_part = UploadPartRequest {
        key: &key,
        upload_id: "u",
        number: 1,
        data: b"data",
    };
    let list = ListPartsRequest {
        key: &key,
        upload_id: "u",
        marker: None,
    };
    let complete = CompleteRequest {
        key: &key,
        upload_id: "u",
        parts: &parts,
        create_only: true,
    };
    let abort = AbortRequest {
        key: &key,
        upload_id: "u",
    };
    let head = HeadRequest { key: &key };
    let transition = TransitionRequest {
        key: &key,
        class: StorageClass::Archive,
        expected: &identity,
        metadata: &metadata,
    };
    assert!(prepare.key.as_str().ends_with("a.NEF"));
    assert_eq!(initiate.class, StorageClass::Standard);
    assert_eq!(upload_part.number, 1);
    assert!(list.marker.is_none());
    assert!(complete.create_only);
    assert_eq!(abort.upload_id, "u");
    assert_eq!(head.key, &key);
    assert_eq!(transition.expected, &identity);

    let capabilities = StorageCapabilities {
        create_only: true,
        checksums: ChecksumSupport {
            sha256_metadata: true,
            crc64_xz: true,
        },
        direct_classes: vec![StorageClass::Standard],
        transition: Some(TransitionCapability {
            same_key: true,
            classes: vec![StorageClass::Archive],
            max_bytes: Some(1024),
        }),
    };
    let prepared = PreparedCreate {
        existing: ExistingObject::Missing,
        capabilities,
        eligibility: CreateEligibility::Eligible,
    };
    assert!(matches!(prepared.existing, ExistingObject::Missing));
    let _ = InitiateResult {
        upload_id: "u".into(),
    };
    let _ = ListPartsPage {
        parts,
        next_marker: None,
    };
    let _ = CompletedMultipart {
        identity: identity.clone(),
    };
    let _ = TransitionResult {
        identity: identity.clone(),
    };
    let _ = HeadObject {
        key: key.clone(),
        size: 4,
        class: StorageClass::Standard,
        identity,
        sha256: Some(metadata.sha256.clone()),
        crc64_xz: Some(Checksum::crc64_xz(b"data")),
        attempt_token: Some(metadata.attempt_token.clone()),
        last_modified: None,
    };
    let _ = UploadedPart {
        number: 1,
        size: 4,
        checksum: Some(Checksum::crc64_xz(b"data")),
        opaque: None,
    };
}

#[test]
fn durable_statuses_cover_the_documented_state_machine() {
    let expected = [
        (ObjectStatus::Pending, "pending"),
        (ObjectStatus::Uploading, "uploading"),
        (ObjectStatus::Paused, "paused"),
        (ObjectStatus::CompleteUncertain, "complete_uncertain"),
        (ObjectStatus::Verified, "verified"),
        (ObjectStatus::TransitionPending, "transition_pending"),
        (ObjectStatus::TransitionUncertain, "transition_uncertain"),
        (ObjectStatus::Archived, "archived"),
        (
            ObjectStatus::TransitionNotEligible,
            "transition_not_eligible",
        ),
        (ObjectStatus::Failed, "failed"),
        (ObjectStatus::Aborted, "aborted"),
    ];
    for (status, text) in expected {
        assert_eq!(status.as_str(), text);
    }
    assert!(ObjectStatus::Pending.is_incomplete_upload());
    assert!(ObjectStatus::Uploading.is_incomplete_upload());
    assert!(ObjectStatus::Paused.is_incomplete_upload());
    assert!(!ObjectStatus::Verified.is_incomplete_upload());
    assert!(!ObjectStatus::CompleteUncertain.is_incomplete_upload());
}

#[test]
fn reason_and_outcome_types_are_distinct() {
    assert_eq!(TransitionReason::Oversize.as_str(), "oversize");
    assert_ne!(
        TransitionOutcome::Archived,
        TransitionOutcome::NotEligible(TransitionReason::Oversize)
    );
    assert_ne!(AmbiguousStage::Complete, AmbiguousStage::Transition);
    let error = StorageError::Transient {
        message: "x".into(),
    };
    assert!(error.is_transient());
    let timeout = StorageError::UploadPartTimeout {
        number: 3,
        size: 1024,
        deadline: Duration::from_secs(30),
        http_status: Some(504),
        may_have_applied: true,
    };
    assert!(timeout.is_transient());
    assert!(!timeout.is_conflict());
    assert!(!timeout.is_missing_object());
    assert!(StorageError::MissingObject { key: "k".into() }.is_missing_object());
    assert!(StorageError::AlreadyExists { key: "k".into() }.is_conflict());
    assert_eq!(ChecksumAlgorithm::Crc64Xz.as_str(), "crc64-xz");
    let _ = PartRecord {
        number: 1,
        offset: 0,
        size: 1,
        sha256: None,
        crc64_xz: None,
        opaque: None,
        status: PartStatus::Planned,
    };
    let _ = FileFingerprint {
        size: 1,
        modified_unix_millis: 1,
    };
    let _ = ScanPlanner::new(["nef"]).unwrap();
}

#[test]
fn storage_trait_object_is_usable() {
    fn accepts(_: &dyn Storage) {}
    let fake: std::sync::Arc<support::FakeStorage> =
        std::sync::Arc::new(support::FakeStorage::new());
    accepts(fake.as_ref());
    let _: StorageHandle = fake;
}

mod support;
