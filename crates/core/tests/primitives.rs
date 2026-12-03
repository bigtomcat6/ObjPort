use objport_core::{Checksum, ChecksumAlgorithm, ObjectKey, StorageClass, Target};

#[test]
fn crc64_xz_matches_the_official_test_vector() {
    let checksum = Checksum::crc64_xz(b"123456789");
    assert_eq!(checksum.algorithm(), ChecksumAlgorithm::Crc64Xz);
    assert_eq!(checksum.value(), "995dc9bbdf1939fa");
}

#[test]
fn sha256_is_lowercase_hex() {
    let checksum = Checksum::sha256(b"abc");
    assert_eq!(
        checksum.value(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn object_keys_reject_path_escape_and_absolute_forms() {
    for key in [
        "",
        "/absolute",
        "../escape",
        "a/../escape",
        "a/./b",
        "dir/",
        "back\\slash",
        "nul\0byte",
    ] {
        assert!(ObjectKey::new(key).is_err(), "{key:?} should be rejected");
    }
    assert_eq!(
        ObjectKey::new("photos/2026/raw.cr3").unwrap().as_str(),
        "photos/2026/raw.cr3"
    );
}

#[test]
fn target_scope_prefers_an_explicit_stable_id() {
    let implicit = Target::new("oss", "bucket", "cn-hangzhou").unwrap();
    assert_eq!(
        implicit.scope(),
        "provider=oss\u{1f}bucket=bucket\u{1f}region=cn-hangzhou"
    );

    let explicit = Target::with_id("local-test", "fs", "base", "local").unwrap();
    assert_eq!(explicit.scope(), "id=local-test");
    assert_ne!(implicit.scope(), explicit.scope());
}

#[test]
fn storage_classes_are_provider_neutral() {
    let classes = [
        StorageClass::Standard,
        StorageClass::Ia,
        StorageClass::Archive,
        StorageClass::ColdArchive,
        StorageClass::DeepColdArchive,
    ];
    assert_eq!(classes[0].as_str(), "Standard");
    assert_eq!(classes[4].as_str(), "DeepColdArchive");
    assert_eq!(
        serde_json::to_string(&classes[4]).unwrap(),
        "\"DeepColdArchive\""
    );
}

#[test]
fn storage_class_serde_uses_provider_names() {
    assert_eq!(serde_json::to_string(&StorageClass::Ia).unwrap(), "\"IA\"");
    assert_eq!(
        serde_json::to_string(&StorageClass::Standard).unwrap(),
        "\"Standard\""
    );
    assert_eq!(
        serde_json::to_string(&StorageClass::ColdArchive).unwrap(),
        "\"ColdArchive\""
    );
}

#[test]
fn public_engine_and_storage_types_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<objport_core::Engine>();
    assert_send_sync::<objport_core::StorageHandle>();
    assert_send_sync::<objport_core::EngineConfig>();
    assert_send_sync::<objport_core::Event>();
}

#[test]
fn object_key_deserialization_preserves_the_validation_invariant() {
    let valid: ObjectKey = serde_json::from_str("\"photos/a.NEF\"").unwrap();
    assert_eq!(valid.as_str(), "photos/a.NEF");
    let invalid = serde_json::from_str::<ObjectKey>("\"../escape\"");
    assert!(invalid.is_err());
    let absolute = serde_json::from_str::<ObjectKey>("\"/abs\"");
    assert!(absolute.is_err());
}

#[test]
fn object_keys_reject_control_characters() {
    for key in ["a\nb", "a\tb", "a\u{7f}b"] {
        assert!(ObjectKey::new(key).is_err(), "{key:?} should be rejected");
    }
}
