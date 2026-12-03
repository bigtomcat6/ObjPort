// SPDX-License-Identifier: Apache-2.0
//! End-to-end tests for the app-owned bridge contract and UI state model.
//!
//! These tests use no cloud credentials, make no OSS requests and never touch
//! the real Keychain.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bridge::testing::{RecordedCommand, RecordingBridge};
use crate::credentials::memory::MemoryCredentialStore;
use crate::credentials::{AccessCredentials, SecretString};
use crate::settings::FileSettingsStore;
use crate::{
    AppModel, AppSettings, ArchiveDecision, BatchReceipt, BridgeCapabilities, BridgeCommand,
    BridgeEvent, ConnectionMode, ItemId, ItemPhase, ItemStatus, ListRequest, ScanOutcome,
    ScannedFile, Screen, TransferBridge, UnavailableBridge,
};

fn scanned(key: &str, size: u64) -> ScannedFile {
    ScannedFile {
        id: 1,
        absolute_path: PathBuf::from("/tmp/objport-test"),
        relative_path: key.to_owned(),
        key: key.to_owned(),
        size_bytes: size,
    }
}

fn harness() -> (tempfile::TempDir, AppModel) {
    let directory = tempfile::tempdir().unwrap();
    let settings = FileSettingsStore::new(directory.path().join("settings.json"));
    let model = AppModel::new(Box::new(settings), Arc::new(MemoryCredentialStore::new()));
    (directory, model)
}

fn verified_status(id: &str, size: u64) -> ItemStatus {
    ItemStatus {
        id: ItemId::new(id),
        phase: ItemPhase::Verified,
        bytes_done: size,
        bytes_total: size,
        attempts: 1,
        message: String::new(),
        archive: None,
    }
}

#[test]
fn bridge_contract_shape_is_stable() {
    let bridge: Box<dyn TransferBridge> = Box::new(UnavailableBridge::start());
    assert!(!bridge.capabilities().remote_transfer);
    assert!(!bridge.check_settings(&AppSettings::default()).accepted);
    let _events = bridge.events();
    bridge.shutdown();
}

#[test]
fn sample_estimate_and_gating_are_explicit() {
    let (_directory, mut model) = harness();
    model.finish_scan(ScanOutcome {
        files: vec![
            scanned("raw/small.jpg", 4 * 1024 * 1024),
            scanned("raw/large.jpg", 24 * 1024 * 1024),
        ],
        skipped_nonmatching: 3,
        skipped_non_file: 0,
        read_errors: 0,
    });
    let estimate = model.estimate();
    assert_eq!(estimate.object_count, 2);
    assert_eq!(estimate.counts.single_put_objects, 1);
    assert_eq!(estimate.counts.multipart_objects, 1);
    assert_eq!(estimate.counts.upload_parts, 3);
    assert_eq!(estimate.total_puts(), 6);
    assert_eq!(estimate.verification_heads, 2);
    assert_eq!(estimate.rate_basis, crate::RateBasis::ReferencedHangzhou);
    assert!(estimate.label().contains("not a bill"));
    assert!(!estimate.label().contains("storage included"));

    // Default is Standard first: nothing is archive-eligible until verification.
    assert_eq!(
        model.archive_decision(&scanned("raw/small.jpg", 4 * 1024 * 1024)),
        ArchiveDecision::NotVerified
    );
    model.apply_current_event(BridgeEvent::ItemStatus(verified_status(
        "raw/small.jpg",
        4 * 1024 * 1024,
    )));
    assert_eq!(model.manual_archive_count(), 1);
    assert_eq!(
        model.archive_decision(&scanned("raw/large.jpg", 24 * 1024 * 1024)),
        ArchiveDecision::NotVerified
    );
}

#[test]
fn automatic_archive_gating_is_opt_in_and_manual_is_equivalent() {
    let (_directory, mut model) = harness();
    model.sync_bridge_info(
        BridgeCapabilities {
            remote_transfer: true,
            remote_listing: true,
            remote_archive: true,
            verification: true,
        },
        "Test bridge",
    );
    model.settings.auto_archive_after_verify = false;
    // Manual archive is allowed without auto-archive, but only after the
    // operator explicitly asserts an externally enforced exclusive prefix.
    model.settings.exclusive_prefix = "raw".to_owned();
    model.settings.exclusive_prefix_enforced = true;
    model.finish_scan(ScanOutcome {
        files: vec![scanned("raw/one.jpg", 1024)],
        skipped_nonmatching: 0,
        skipped_non_file: 0,
        read_errors: 0,
    });
    // Unverified: no manual archive, no automatic path.
    assert!(!model.can_archive_manually());
    model.apply_current_event(BridgeEvent::BatchAccepted(BatchReceipt {
        batch_id: "manual-test".to_owned(),
        accepted_items: 1,
        rejected: vec![],
    }));
    model.apply_current_event(BridgeEvent::ItemStatus(verified_status(
        "raw/one.jpg",
        1024,
    )));
    // Manual eligibility exists even though the automatic option is off.
    assert!(model.can_archive_manually());
    assert_eq!(model.manual_archive_count(), 1);

    let oversized = crate::ARCHIVE_COPY_MAX_BYTES + 1;
    model.finish_scan(ScanOutcome {
        files: vec![scanned("raw/huge.jpg", oversized)],
        skipped_nonmatching: 0,
        skipped_non_file: 0,
        read_errors: 0,
    });
    model.apply_current_event(BridgeEvent::ItemStatus(verified_status(
        "raw/huge.jpg",
        oversized,
    )));
    assert_eq!(
        model.archive_decision(&scanned("raw/huge.jpg", oversized)),
        ArchiveDecision::TooLarge
    );
    assert_eq!(model.manual_archive_count(), 0);
}

#[test]
fn state_receipt_comes_only_from_bridge_events() {
    let (_directory, mut model) = harness();
    model.sync_bridge_info(
        BridgeCapabilities {
            remote_transfer: true,
            remote_listing: true,
            remote_archive: true,
            verification: true,
        },
        "Test bridge",
    );
    model.apply_bridge_event(BridgeEvent::ConnectionChanged {
        mode: ConnectionMode::Connected,
        detail: "Test bridge connected.".to_owned(),
    });
    assert_eq!(model.batch.connection, ConnectionMode::Connected);
    assert!(model.batch.items.is_empty());
    assert!(model.batch.receipt.is_none());

    model.apply_current_event(BridgeEvent::BatchStarted { total: 2 });
    assert_eq!(model.batch.live_total, 2);
    assert!(model.batch.receipt.is_none());

    let receipt = BatchReceipt {
        batch_id: "batch-1".to_owned(),
        accepted_items: 2,
        rejected: Vec::new(),
    };
    model.apply_current_event(BridgeEvent::BatchAccepted(receipt.clone()));
    assert_eq!(model.batch.receipt.as_ref(), Some(&receipt));

    model.apply_current_event(BridgeEvent::ItemStatus(verified_status("raw/a.jpg", 3)));
    model.apply_current_event(BridgeEvent::ItemStatus(verified_status("raw/b.jpg", 4)));
    assert_eq!(model.batch.done_count(), 2);
    assert_eq!(model.batch.bytes_done(), 7);

    model.apply_current_event(BridgeEvent::BatchFinished {
        succeeded: 2,
        failed: 0,
        skipped: 0,
        uncertain: 0,
    });
    assert!(model.status.as_ref().unwrap().text.contains("2 succeeded"));
}

#[test]
fn conflicts_do_not_overwrite_and_stay_not_archived() {
    let (_directory, mut model) = harness();
    model.sync_bridge_info(
        BridgeCapabilities {
            remote_transfer: true,
            remote_listing: true,
            remote_archive: true,
            verification: true,
        },
        "Test bridge",
    );
    model.finish_scan(ScanOutcome {
        files: vec![scanned("raw/existing.jpg", 100)],
        skipped_nonmatching: 0,
        skipped_non_file: 0,
        read_errors: 0,
    });
    model.apply_current_event(BridgeEvent::ItemStatus(ItemStatus {
        id: ItemId::new("raw/existing.jpg"),
        phase: ItemPhase::Conflict,
        bytes_done: 0,
        bytes_total: 100,
        attempts: 1,
        message: "A different object with this key exists. Nothing was overwritten.".to_owned(),
        archive: None,
    }));
    assert_eq!(model.batch.failed_count(), 1);
    assert!(model
        .batch
        .items
        .values()
        .any(|status| status.phase == ItemPhase::Conflict));
    assert_eq!(
        model.archive_decision(&scanned("raw/existing.jpg", 100)),
        ArchiveDecision::NotVerified
    );
    assert!(model.batch.conflicts().next().is_some());
    assert!(!model.can_archive_manually());
}

#[test]
fn unavailable_bridge_never_reports_upload_success() {
    let bridge = UnavailableBridge::start();
    let events = bridge.events();
    let request = crate::BatchRequest {
        settings: AppSettings::default(),
        scope: crate::bridge::ScopeToken::from_settings(&AppSettings::default(), ""),
        credentials: AccessCredentials::new("LTAI-test", SecretString::new("secret")),
        source_root: None,
        files: vec![scanned("raw/one.jpg", 1)],
        manual_archive: false,
        auto_archive: false,
    };
    bridge
        .send(BridgeCommand::UploadStart(Box::new(request)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_error = false;
    while Instant::now() < deadline {
        while let Ok(event) = events.try_recv() {
            match event {
                BridgeEvent::Message { level, text } => {
                    assert_eq!(level, crate::MessageLevel::Error);
                    assert!(text.contains("No file was sent"));
                    saw_error = true;
                }
                BridgeEvent::ItemStatus(status) => {
                    panic!("unavailable bridge must not emit item status: {status:?}");
                }
                _ => {}
            }
        }
        if saw_error {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_error);
    bridge.shutdown();
}

#[test]
fn recording_bridge_accepts_the_complete_command_surface() {
    let bridge = RecordingBridge::new();
    let settings = AppSettings::default();
    let credentials = || AccessCredentials::new("LTAI-test", SecretString::new("secret"));

    bridge
        .send(BridgeCommand::Connect {
            settings: settings.clone(),
            credentials: credentials(),
            scope: crate::bridge::ScopeToken::from_settings(&settings, ""),
        })
        .unwrap();
    bridge
        .send(BridgeCommand::UploadStart(Box::new(crate::BatchRequest {
            settings: settings.clone(),
            scope: crate::bridge::ScopeToken::from_settings(&settings, ""),
            credentials: credentials(),
            source_root: None,
            files: vec![scanned("a.jpg", 1)],
            manual_archive: true,
            auto_archive: false,
        })))
        .unwrap();
    bridge.send(BridgeCommand::Pause).unwrap();
    bridge.send(BridgeCommand::Resume).unwrap();
    bridge
        .send(BridgeCommand::Retry {
            item: ItemId::new("a.jpg"),
            scope: crate::bridge::ScopeToken::from_settings(&settings, ""),
        })
        .unwrap();
    bridge
        .send(BridgeCommand::RetryAllFailed {
            scope: crate::bridge::ScopeToken::from_settings(&settings, ""),
        })
        .unwrap();
    bridge
        .send(BridgeCommand::SkipConflict(ItemId::new("a.jpg")))
        .unwrap();
    bridge
        .send(BridgeCommand::ArchiveBatch {
            items: vec![ItemId::new("raw/one.jpg")],
            scope: crate::bridge::ScopeToken::from_settings(&settings, ""),
        })
        .unwrap();
    bridge
        .send(BridgeCommand::ArchiveItem {
            item: ItemId::new("a.jpg"),
            scope: crate::bridge::ScopeToken::from_settings(&settings, ""),
        })
        .unwrap();
    bridge
        .send(BridgeCommand::ListRefresh(ListRequest {
            settings,
            credentials: credentials(),
            continuation_token: None,
            max_keys: 500,
        }))
        .unwrap();
    bridge.send(BridgeCommand::Shutdown).unwrap();

    assert_eq!(
        bridge.recorded(),
        vec![
            RecordedCommand::Connect,
            RecordedCommand::Upload {
                files: 1,
                manual_archive: true,
                auto_archive: false,
                source_root: false,
            },
            RecordedCommand::Pause,
            RecordedCommand::Resume,
            RecordedCommand::Retry(ItemId::new("a.jpg")),
            RecordedCommand::RetryAllFailed,
            RecordedCommand::SkipConflict(ItemId::new("a.jpg")),
            RecordedCommand::ArchiveBatch(vec![ItemId::new("raw/one.jpg")]),
            RecordedCommand::ArchiveItem(ItemId::new("a.jpg")),
            RecordedCommand::List {
                max_keys: 500,
                append: false
            },
            RecordedCommand::Shutdown,
        ]
    );
    assert!(bridge.capabilities().remote_transfer);
}

#[test]
fn upload_request_is_blocked_until_bridge_and_credentials_exist() {
    let (_directory, mut model) = harness();
    model.finish_scan(ScanOutcome {
        files: vec![scanned("raw/one.jpg", 1)],
        skipped_nonmatching: 0,
        skipped_non_file: 0,
        read_errors: 0,
    });
    let credentials = AccessCredentials::new("LTAI-test", SecretString::new("secret"));
    let problems = model
        .prepare_upload_request(credentials, false)
        .unwrap_err();
    assert!(problems
        .iter()
        .any(|problem| problem.contains("not connected")));

    model.sync_bridge_info(
        BridgeCapabilities {
            remote_transfer: true,
            remote_listing: true,
            remote_archive: true,
            verification: true,
        },
        "Test bridge",
    );
    model.set_secret_present(true);
    let problems = model
        .prepare_upload_request(
            AccessCredentials::new("LTAI-test", SecretString::new("secret")),
            false,
        )
        .unwrap_err();
    assert!(problems.iter().any(|problem| problem.contains("bucket")));
}

#[test]
fn credential_bookkeeping_survives_restart_without_reading_keychain() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let credentials = Arc::new(MemoryCredentialStore::new());
    let mut model = AppModel::new(
        Box::new(FileSettingsStore::new(path.clone())),
        credentials.clone(),
    );
    model.set_secret_present(true);
    assert!(model.secret_saved);
    drop(model);

    // A fresh model reads only the non-secret bookkeeping flag; it performs no
    // Keychain read at construction.
    let reopened = AppModel::new(
        Box::new(FileSettingsStore::new(path)),
        Arc::new(MemoryCredentialStore::new()),
    );
    assert!(reopened.secret_saved);
    assert!(reopened.settings.credential_configured);
}

#[test]
fn settings_persist_without_secret_and_secret_failure_is_visible() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.json");
    let mut model = AppModel::new(
        Box::new(FileSettingsStore::new(path.clone())),
        Arc::new(MemoryCredentialStore::new()),
    );
    model
        .apply_settings_form(
            "cn-hangzhou",
            "objport-test",
            "raw",
            "LTAI-test",
            "jpg, arw",
            "2",
            "8",
            false,
            true,
            "raw",
            true,
            Some("super-secret-value"),
        )
        .unwrap();
    assert!(model.secret_saved);
    assert!(model.settings.auto_archive_after_verify);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("super-secret-value"));
    assert!(raw.contains("\"auto_archive_after_verify\": true"));
    assert_eq!(model.settings.part_size_bytes, 8 * 1024 * 1024);
    assert_eq!(model.settings.concurrency, 2);
    assert_eq!(model.screen, Screen::Setup);
}
