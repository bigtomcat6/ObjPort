use std::sync::Arc;
use std::time::Duration;

use objport_core::{Engine, EngineConfig, StorageClass, StorageHandle};

mod support;

fn open(config: EngineConfig) -> objport_core::Result<(tempfile::TempDir, Engine)> {
    let temp = tempfile::tempdir().unwrap();
    let storage: StorageHandle = Arc::new(support::FakeStorage::new());
    let engine = Engine::open(storage, temp.path().join("m.sqlite"), config)?;
    Ok((temp, engine))
}

#[test]
fn defaults_are_standard_with_manual_transition() {
    let (_temp, engine) = open(EngineConfig::default()).unwrap();
    assert_eq!(engine.config().upload_class, StorageClass::Standard);
    assert_eq!(engine.config().auto_transition, None);
    assert!(!engine.is_paused());
}

#[test]
fn buffer_budget_must_cover_part_concurrency() {
    let config = EngineConfig {
        part_size: 8 * 1024 * 1024,
        max_concurrent_parts: 4,
        max_buffer_bytes: 16 * 1024 * 1024,
        ..EngineConfig::default()
    };
    let temp = tempfile::tempdir().unwrap();
    let storage: StorageHandle = Arc::new(support::FakeStorage::new());
    let error = Engine::open(storage, temp.path().join("m.sqlite"), config)
        .err()
        .unwrap();
    assert_eq!(error.kind(), objport_core::ErrorKind::InvalidInput);
}

#[test]
fn part_size_and_retry_bounds_are_validated() {
    let temp = tempfile::tempdir().unwrap();
    for config in [
        EngineConfig {
            part_size: 1024,
            ..EngineConfig::default()
        },
        EngineConfig {
            part_size: 6 * 1024 * 1024 * 1024,
            ..EngineConfig::default()
        },
        EngineConfig {
            max_concurrent_parts: 0,
            ..EngineConfig::default()
        },
        EngineConfig {
            max_concurrent_uploads: 0,
            ..EngineConfig::default()
        },
        EngineConfig {
            retry_base_delay: Duration::from_secs(10),
            retry_max_delay: Duration::from_secs(1),
            ..EngineConfig::default()
        },
        EngineConfig {
            auto_transition: Some(StorageClass::Standard),
            ..EngineConfig::default()
        },
    ] {
        let storage: StorageHandle = Arc::new(support::FakeStorage::new());
        let error = Engine::open(storage, temp.path().join("m.sqlite"), config)
            .err()
            .unwrap();
        assert_eq!(error.kind(), objport_core::ErrorKind::InvalidInput);
    }
}

#[test]
fn exclusive_prefix_is_normalized_or_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let storage: StorageHandle = Arc::new(support::FakeStorage::new());
    let engine = Engine::open(
        storage,
        temp.path().join("m.sqlite"),
        EngineConfig {
            exclusive_prefix: Some("/library/raw/".into()),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        engine.config().exclusive_prefix.as_deref(),
        Some("library/raw")
    );

    for prefix in ["../escape", "a//b", "a/../b"] {
        let storage: StorageHandle = Arc::new(support::FakeStorage::new());
        let error = Engine::open(
            storage,
            temp.path().join("other.sqlite"),
            EngineConfig {
                exclusive_prefix: Some(prefix.into()),
                ..EngineConfig::default()
            },
        )
        .err()
        .unwrap();
        assert_eq!(
            error.kind(),
            objport_core::ErrorKind::InvalidInput,
            "{prefix}"
        );
    }

    let storage: StorageHandle = Arc::new(support::FakeStorage::new());
    let engine = Engine::open(
        storage,
        temp.path().join("blank.sqlite"),
        EngineConfig {
            exclusive_prefix: Some("///".into()),
            ..EngineConfig::default()
        },
    )
    .unwrap();
    assert_eq!(engine.config().exclusive_prefix, None);
}

#[test]
fn total_memory_budget_includes_concurrent_keys() {
    let temp = tempfile::tempdir().unwrap();
    let config = EngineConfig {
        part_size: 8 * 1024 * 1024,
        max_concurrent_parts: 2,
        max_concurrent_uploads: 2,
        max_buffer_bytes: 16 * 1024 * 1024,
        ..EngineConfig::default()
    };
    let storage: StorageHandle = Arc::new(support::FakeStorage::new());
    let error = Engine::open(storage, temp.path().join("m.sqlite"), config)
        .err()
        .unwrap();
    assert_eq!(error.kind(), objport_core::ErrorKind::InvalidInput);
}
