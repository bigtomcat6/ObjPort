// SPDX-License-Identifier: Apache-2.0
//! Integration tests for the production [`crate::EngineBridge`].
//!
//! These tests drive the real `objport_core::Engine` through the same worker
//! thread, runtime and event channel the GPUI app uses. Only the cloud adapter
//! is replaced by [`crate::fake_storage::FakeStorage`]; there is no OSS client,
//! no network socket, no Keychain and no real credential.
//!
//! What is asserted, and why:
//!
//! * a verified upload produces `ItemPhase::Verified` and a truthful summary;
//! * a conflict is reported as a conflict, with the foreign object untouched;
//! * a lost completion response stays uncertain, is never reported as failed or
//!   unapplied, and a later retry resolves it by HEAD;
//! * manual archive is refused without the operator's explicit exclusive-prefix
//!   assertion, and works only for durably verified objects when it is present;
//! * the durable snapshot mapping covers every engine status the UI can show.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_channel::Receiver;
use objport_core::{
    FileFingerprint, ObjectKey, ObjectSnapshot, ObjectStatus, StorageClass, StorageHandle,
    TransitionReason,
};

use crate::bridge::{
    BridgeCommand, BridgeError, BridgeEvent, ItemId, ItemPhase, ScopeToken, TransferBridge,
};
use crate::credentials::{AccessCredentials, SecretString};
use crate::engine_bridge::{EngineBridge, EngineBridgeOptions, StorageFactory};
use crate::fake_storage::FakeStorage;
use crate::scan::ScannedFile;
use crate::settings::AppSettings;

const KEY: &str = "raw/one.jpg";
const WAIT: Duration = Duration::from_secs(4);

fn model_for(settings: &AppSettings, root: &Path) -> crate::AppModel {
    let mut model = crate::AppModel::new(
        Box::new(crate::FileSettingsStore::new(root.join("settings.json"))),
        Arc::new(crate::credentials::memory::MemoryCredentialStore::new()),
    );
    model.settings = settings.clone();
    model.archive_affirmed = settings.exclusive_prefix_enforced;
    model
}

fn unstamped(event: &BridgeEvent) -> &BridgeEvent {
    match event {
        BridgeEvent::Scoped { event, .. } => event,
        event => event,
    }
}

/// Storage factory that hands the bridge an in-memory adapter.
struct FakeFactory {
    storage: Arc<FakeStorage>,
}

impl StorageFactory for FakeFactory {
    fn build(
        &self,
        _settings: &AppSettings,
        _credentials: AccessCredentials,
    ) -> Result<StorageHandle, BridgeError> {
        let handle: StorageHandle = self.storage.clone();
        Ok(handle)
    }
}

struct TestBridge {
    bridge: EngineBridge,
    events: Receiver<BridgeEvent>,
    storage: Arc<FakeStorage>,
    settings: AppSettings,
    /// Receipt ID of the most recently accepted batch, captured from events.
    batch_id: Arc<Mutex<Option<String>>>,
    _temp: tempfile::TempDir,
}

impl TestBridge {
    fn new(configure: impl FnOnce(&mut AppSettings, &FakeStorage)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let storage = FakeStorage::new().handle();
        let mut settings = AppSettings {
            bucket: "objport-test".to_owned(),
            region: "cn-hangzhou".to_owned(),
            prefix: "raw".to_owned(),
            access_key_id: "LTAI-test".to_owned(),
            extensions: vec!["jpg".to_owned()],
            concurrency: 1,
            ..AppSettings::default()
        };
        configure(&mut settings, storage.as_ref());
        let options = EngineBridgeOptions {
            manifest_path: temp.path().join("manifest.sqlite"),
            storage_factory: Arc::new(FakeFactory {
                storage: storage.clone(),
            }),
            archive_class: StorageClass::DeepColdArchive,
        };
        let bridge = EngineBridge::start(options).expect("bridge starts on a dedicated thread");
        let events = bridge.events();
        Self {
            bridge,
            events,
            storage,
            settings,
            batch_id: Arc::new(Mutex::new(None)),
            _temp: temp,
        }
    }

    fn upload(&self, root: &Path, manual_archive: bool) {
        self.upload_files(root, manual_archive, &["one.jpg"]);
    }

    fn upload_files(&self, root: &Path, manual_archive: bool, names: &[&str]) {
        let scope = ScopeToken::from_settings(&self.settings, "");
        let request = crate::BatchRequest {
            settings: self.settings.clone(),
            scope,
            credentials: AccessCredentials::new(
                "LTAI-test",
                SecretString::new("super-secret-value"),
            ),
            source_root: Some(root.to_path_buf()),
            files: names
                .iter()
                .map(|name| ScannedFile {
                    id: 1,
                    absolute_path: root.join(name),
                    relative_path: (*name).to_owned(),
                    key: format!("{}/{name}", self.settings.prefix.trim_end_matches('/')),
                    size_bytes: 4096,
                })
                .collect(),
            manual_archive,
            auto_archive: self.settings.auto_archive_after_verify,
        };
        self.bridge
            .send(BridgeCommand::UploadStart(Box::new(request)))
            .expect("bridge accepts the command");
    }

    /// The scope that matches the last accepted batch, including its receipt.
    fn scope(&self) -> ScopeToken {
        ScopeToken::from_settings(
            &self.settings,
            self.batch_id
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
                .unwrap_or_default(),
        )
    }

    fn wait_for(
        &self,
        timeout: Duration,
        mut done: impl FnMut(&BridgeEvent) -> bool,
    ) -> Vec<BridgeEvent> {
        let deadline = Instant::now() + timeout;
        let mut collected = Vec::new();
        while Instant::now() < deadline {
            while let Ok(event) = self.events.try_recv() {
                if let BridgeEvent::BatchAccepted(receipt) = unstamped(&event) {
                    *self
                        .batch_id
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        Some(receipt.batch_id.clone());
                }
                collected.push(event);
                if done(unstamped(collected.last().unwrap())) {
                    return collected;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        collected
    }

    fn wait_for_phase(&self, phase: ItemPhase, timeout: Duration) -> Vec<BridgeEvent> {
        self.wait_for(
            timeout,
            |event| matches!(event, BridgeEvent::ItemStatus(status) if status.phase == phase),
        )
    }

    fn wait_for_finished(&self, timeout: Duration) -> Vec<BridgeEvent> {
        self.wait_for(timeout, |event| {
            matches!(event, BridgeEvent::BatchFinished { .. })
        })
    }

    fn shutdown(self) {
        self.bridge.shutdown();
    }
}

#[test]
fn escalation_changed_raw_is_not_copied_after_verification() {
    let bridge = TestBridge::new(|settings, _| {
        settings.exclusive_prefix = "raw".into();
        settings.exclusive_prefix_enforced = true;
    });
    let root = bridge._temp.path().join("source");
    write_raw(&root);
    bridge.upload(&root, false);
    assert_eq!(
        finished(&bridge.wait_for_finished(WAIT)),
        Some((1, 0, 0, 0))
    );
    let path = root.join("one.jpg");
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::fs::write(&path, vec![2; 4096]).unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    bridge
        .bridge
        .send(BridgeCommand::ArchiveItem {
            item: ItemId::new(KEY),
            scope: bridge.scope(),
        })
        .unwrap();
    let events = bridge.wait_for(WAIT, |event| matches!(event, BridgeEvent::Message { text, .. } if text.contains("Archive finished") || text.contains("Archive did not run")));
    assert!(messages(&events)
        .iter()
        .any(|text| text.contains("Archive finished") || text.contains("Archive did not run")));
    assert_eq!(
        bridge.storage.copy_count(),
        0,
        "the verified RAW was edited before Archive"
    );
    assert_eq!(
        bridge.storage.object_class(KEY),
        Some(StorageClass::Standard)
    );
}

#[test]
fn escalation_new_batch_replaces_rows_and_ignores_delayed_old_events() {
    let bridge = TestBridge::new(|_, _| {});
    let root = bridge._temp.path().join("source");
    write_raw(&root);
    std::fs::write(root.join("two.jpg"), vec![8; 4096]).unwrap();
    let mut model = model_for(&bridge.settings, bridge._temp.path());
    bridge.upload(&root, false);
    let old = bridge.wait_for_finished(WAIT);
    assert_eq!(finished(&old), Some((1, 0, 0, 0)));
    for event in &old {
        model.apply_bridge_event(event.clone());
    }
    assert!(model.batch.items.contains_key(&ItemId::new(KEY)));
    bridge.upload_files(&root, false, &["two.jpg"]);
    let new = bridge.wait_for_finished(WAIT);
    assert_eq!(finished(&new), Some((1, 0, 0, 0)));
    for event in new {
        model.apply_bridge_event(event);
    }
    assert_eq!(
        model.batch.items.keys().cloned().collect::<Vec<_>>(),
        vec![ItemId::new("raw/two.jpg")]
    );
    let receipt = model.batch.receipt.clone();
    for event in old {
        model.apply_bridge_event(event);
    }
    assert_eq!(model.batch.receipt, receipt);
    assert_eq!(
        model.batch.items.keys().cloned().collect::<Vec<_>>(),
        vec![ItemId::new("raw/two.jpg")]
    );
    assert!(bridge.storage.object_exists(KEY));
}

#[test]
fn escalation_reopened_history_reconcile_publishes_verified_with_head_only() {
    let mut bridge =
        TestBridge::new(|_, storage| storage.configure(|b| b.complete_commits_then_fails = true));
    let root = bridge._temp.path().join("source");
    write_raw(&root);
    bridge.upload(&root, false);
    assert_eq!(
        finished(&bridge.wait_for_finished(WAIT)),
        Some((0, 0, 0, 1))
    );
    // Same bucket/region, different prefix and the same ambiguous completion.
    bridge.settings.prefix = "raw-other".into();
    bridge.upload(&root, false);
    assert_eq!(
        finished(&bridge.wait_for_finished(WAIT)),
        Some((0, 0, 0, 1))
    );
    bridge.settings.prefix = "raw".into();
    bridge.bridge.send(BridgeCommand::Disconnect).unwrap();
    let disconnected = bridge.wait_for(WAIT, |event| {
        matches!(
            event,
            BridgeEvent::ConnectionChanged {
                mode: crate::ConnectionMode::NotConnected,
                ..
            }
        )
    });
    assert!(disconnected.iter().any(|event| matches!(
        event,
        BridgeEvent::ConnectionChanged {
            mode: crate::ConnectionMode::NotConnected,
            ..
        }
    )));
    bridge.bridge.shutdown();
    bridge.bridge = EngineBridge::start(EngineBridgeOptions {
        manifest_path: bridge._temp.path().join("manifest.sqlite"),
        storage_factory: Arc::new(FakeFactory {
            storage: bridge.storage.clone(),
        }),
        archive_class: StorageClass::DeepColdArchive,
    })
    .unwrap();
    bridge.events = bridge.bridge.events();
    let mut model = model_for(&bridge.settings, bridge._temp.path());
    let request = model.credential_request().unwrap();
    let store = model.credential_handle();
    store
        .save(&request.access_key_id, &SecretString::new("fake"))
        .unwrap();
    let result = crate::AppModel::load_bound_credentials(store.as_ref(), &request.access_key_id);
    let credentials = model.accept_credentials(&request, result).unwrap();
    let heads_before = bridge.storage.head_count();
    model.connect_history(&bridge.bridge, credentials).unwrap();
    let loaded = bridge.wait_for(WAIT, |event| matches!(event, BridgeEvent::HistoryLoaded(_)));
    for event in loaded {
        model.apply_bridge_event(event);
    }
    assert_eq!(
        bridge.storage.head_count(),
        heads_before,
        "opening history is local only"
    );
    assert_eq!(
        model.batch.items.len(),
        1,
        "history excludes sibling prefixes"
    );
    assert_eq!(
        model.batch.items[&ItemId::new(KEY)].phase,
        ItemPhase::RetryPending
    );
    assert_eq!(model.batch.retryable(), 0);
    model.reconcile_visible(&bridge.bridge).unwrap();
    for event in bridge.wait_for_phase(ItemPhase::Verified, WAIT) {
        model.apply_bridge_event(event);
    }
    assert_eq!(
        model.batch.items[&ItemId::new(KEY)].phase,
        ItemPhase::Verified
    );
    assert_eq!(bridge.storage.head_count(), heads_before + 1);
    assert_eq!(bridge.storage.complete_count(), 2);
    assert_eq!(bridge.storage.copy_count(), 0);
}

#[test]
fn escalation_scope_revoked_during_archive_preflight_prevents_copy() {
    let bridge = TestBridge::new(|settings, _| {
        settings.exclusive_prefix = "raw".into();
        settings.exclusive_prefix_enforced = true;
    });
    let root = bridge._temp.path().join("source");
    write_raw(&root);
    let mut model = model_for(&bridge.settings, bridge._temp.path());
    bridge.upload(&root, false);
    let uploaded = bridge.wait_for_finished(WAIT);
    assert_eq!(finished(&uploaded), Some((1, 0, 0, 0)));
    for event in uploaded {
        model.apply_bridge_event(event);
    }
    let (entered_tx, entered) = async_channel::bounded(1);
    let (release, release_rx) = async_channel::bounded(1);
    bridge
        .storage
        .gate_next_archive_preflight(entered_tx, release_rx);
    bridge
        .bridge
        .send(BridgeCommand::ArchiveItem {
            item: ItemId::new(KEY),
            scope: model.current_scope(),
        })
        .unwrap();
    let deadline = Instant::now() + WAIT;
    while entered.try_recv().is_err() {
        assert!(Instant::now() < deadline, "archive did not reach preflight");
        std::thread::sleep(Duration::from_millis(1));
    }
    model.scope_form_edited(&bridge.bridge);
    release.send_blocking(()).unwrap();
    let events = bridge.wait_for(WAIT, |event| matches!(event, BridgeEvent::Message { text, .. } if text.contains("Archive stopped")));
    assert!(messages(&events)
        .iter()
        .any(|text| text.contains("Archive stopped")));
    assert_eq!(bridge.storage.copy_count(), 0);
    assert_eq!(
        bridge.storage.object_class(KEY),
        Some(StorageClass::Standard)
    );
}

#[test]
fn escalation_unchanged_verified_raw_can_still_auto_archive() {
    let bridge = TestBridge::new(|settings, _| {
        settings.exclusive_prefix = "raw".into();
        settings.exclusive_prefix_enforced = true;
        settings.auto_archive_after_verify = true;
    });
    let root = bridge._temp.path().join("source");
    write_raw(&root);
    bridge.upload(&root, false);
    let events = bridge.wait_for_finished(WAIT);
    assert_eq!(finished(&events), Some((1, 0, 0, 0)));
    assert!(phases(&events).contains(&ItemPhase::Archived));
    assert_eq!(bridge.storage.copy_count(), 1);
}

#[test]
fn escalation_scope_edit_resets_affirmation_and_revokes_later_batch_copies() {
    let bridge = TestBridge::new(|settings, _| {
        settings.exclusive_prefix = "raw".into();
        settings.exclusive_prefix_enforced = true;
    });
    let root = bridge._temp.path().join("source");
    write_raw(&root);
    std::fs::write(root.join("two.jpg"), vec![8; 4096]).unwrap();
    let mut model = model_for(&bridge.settings, bridge._temp.path());
    bridge.upload_files(&root, false, &["one.jpg", "two.jpg"]);
    let uploaded = bridge.wait_for_finished(WAIT);
    assert_eq!(finished(&uploaded), Some((2, 0, 0, 0)));
    for event in uploaded {
        model.apply_bridge_event(event);
    }
    let (entered_tx, entered) = async_channel::bounded(1);
    let (release, release_rx) = async_channel::bounded(1);
    bridge.storage.gate_next_copy(entered_tx, release_rx);
    bridge
        .bridge
        .send(BridgeCommand::ArchiveBatch {
            items: vec![ItemId::new(KEY), ItemId::new("raw/two.jpg")],
            scope: model.current_scope(),
        })
        .unwrap();
    let deadline = Instant::now() + WAIT;
    while entered.try_recv().is_err() {
        assert!(
            Instant::now() < deadline,
            "first copy never reached the adapter"
        );
        std::thread::yield_now();
    }
    let mut edited = model.settings.clone();
    edited.bucket = "other-bucket".into();
    model.scope_form_edited(&bridge.bridge);
    assert!(
        !model.archive_affirmed,
        "the rendered affirmation must reset as soon as the field is edited"
    );
    edited.exclusive_prefix_enforced = model.archive_affirmed;
    model
        .apply_nonsecret_settings(edited, &bridge.bridge)
        .unwrap();
    release.send_blocking(()).unwrap();
    let events = bridge.wait_for(WAIT, |event| matches!(event, BridgeEvent::Message { text, .. } if text.contains("Archive finished") || text.contains("Archive stopped")));
    assert!(messages(&events)
        .iter()
        .any(|text| text.contains("Archive finished") || text.contains("Archive stopped")));
    assert_eq!(
        bridge.storage.copy_count(),
        1,
        "the edit cannot cancel the first copy but must stop the next one"
    );
    assert!(!model.settings.exclusive_prefix_enforced);
    assert_eq!(
        bridge.storage.object_class("raw/two.jpg"),
        Some(StorageClass::Standard)
    );
}

fn write_raw(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("one.jpg"), vec![7_u8; 4096]).unwrap();
}

fn phases(events: &[BridgeEvent]) -> Vec<ItemPhase> {
    events
        .iter()
        .filter_map(|event| match unstamped(event) {
            BridgeEvent::ItemStatus(status) => Some(status.phase),
            _ => None,
        })
        .collect()
}

fn finished(events: &[BridgeEvent]) -> Option<(usize, usize, usize, usize)> {
    events.iter().find_map(|event| match unstamped(event) {
        BridgeEvent::BatchFinished {
            succeeded,
            failed,
            skipped,
            uncertain,
        } => Some((*succeeded, *failed, *skipped, *uncertain)),
        _ => None,
    })
}

fn messages(events: &[BridgeEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match unstamped(event) {
            BridgeEvent::Message { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn verified_upload_reports_success_from_durable_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    write_raw(&root);

    let bridge = TestBridge::new(|_, _| {});
    bridge.upload(&root, false);
    let events = bridge.wait_for_finished(Duration::from_secs(10));

    assert!(
        phases(&events).contains(&ItemPhase::Verified),
        "expected a Verified status, saw {:?}",
        phases(&events)
    );
    assert_eq!(finished(&events), Some((1, 0, 0, 0)));
    assert!(bridge.storage.object_exists(KEY));
    assert_eq!(
        bridge.storage.object_class(KEY),
        Some(StorageClass::Standard)
    );
    assert!(bridge.storage.copy_count() == 0);
    bridge.shutdown();
}

#[test]
fn foreign_object_is_skipped_and_is_never_overwritten() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    write_raw(&root);

    let bridge = TestBridge::new(|_, storage| {
        storage.inject_foreign(KEY, b"existing-foreign-bytes");
    });
    bridge.upload(&root, false);
    let events = bridge.wait_for_finished(Duration::from_secs(10));

    // A pre-existing foreign object is a terminal skip, not a conflict or a
    // failure: nothing was written and nothing will be retried.
    assert!(
        phases(&events).contains(&ItemPhase::Skipped),
        "expected a Skipped status, saw {:?}",
        phases(&events)
    );
    assert!(
        !phases(&events).contains(&ItemPhase::Conflict),
        "a remote-existing skip is not a conflict, saw {:?}",
        phases(&events)
    );
    assert!(
        !phases(&events).contains(&ItemPhase::Failed),
        "a remote-existing skip is not a failure, saw {:?}",
        phases(&events)
    );
    assert_eq!(finished(&events), Some((0, 0, 1, 0)));
    // The foreign object still exists and was not replaced with our bytes.
    assert!(bridge.storage.object_exists(KEY));
    bridge.shutdown();
}

#[test]
fn lost_completion_is_uncertain_then_retry_reconciles_and_verifies() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    write_raw(&root);

    let bridge = TestBridge::new(|_, storage| {
        storage.configure(|behavior| behavior.complete_commits_then_fails = true);
    });
    bridge.upload(&root, false);
    let events = bridge.wait_for_finished(Duration::from_secs(10));

    assert!(
        phases(&events).contains(&ItemPhase::RetryPending),
        "expected RetryPending, saw {:?}",
        phases(&events)
    );
    assert!(
        !phases(&events).contains(&ItemPhase::Failed),
        "an uncertain completion must never be reported as a failure"
    );
    assert_eq!(finished(&events), Some((0, 0, 0, 1)));

    // Retry must resolve with HEAD, not by replaying Complete blindly.
    let before = bridge.storage.complete_count();
    bridge
        .bridge
        .send(BridgeCommand::Retry {
            item: ItemId::new(KEY),
            scope: bridge.scope(),
        })
        .unwrap();
    let retried = bridge.wait_for_finished(Duration::from_secs(10));
    assert!(
        phases(&retried).contains(&ItemPhase::Verified),
        "retry should reconcile the uncertain completion, saw {:?}",
        phases(&retried)
    );
    assert_eq!(
        bridge.storage.complete_count(),
        before,
        "reconcile must not dispatch another Complete"
    );
    bridge.shutdown();
}

#[test]
fn manual_archive_is_refused_without_the_explicit_prefix_assertion() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    write_raw(&root);

    let bridge = TestBridge::new(|_, _| {});
    bridge.upload(&root, false);
    let events = bridge.wait_for_finished(Duration::from_secs(10));
    assert!(phases(&events).contains(&ItemPhase::Verified));

    bridge
        .bridge
        .send(BridgeCommand::ArchiveBatch {
            items: vec![ItemId::new(KEY)],
            scope: bridge.scope(),
        })
        .unwrap();
    let after = bridge.wait_for(Duration::from_secs(2), |event| {
        matches!(event, BridgeEvent::Message { .. })
    });
    let text = messages(&after).join(" ");
    assert!(
        text.contains("Archive was not attempted"),
        "expected an explicit refusal message, saw {:?}",
        messages(&after)
    );
    assert_eq!(bridge.storage.copy_count(), 0);
    assert_eq!(
        bridge.storage.object_class(KEY),
        Some(StorageClass::Standard)
    );
    bridge.shutdown();
}

#[test]
fn manual_archive_copies_only_verified_objects_when_asserted() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    write_raw(&root);

    let bridge = TestBridge::new(|settings, _| {
        settings.exclusive_prefix = "raw".to_owned();
        settings.exclusive_prefix_enforced = true;
    });
    bridge.upload(&root, false);
    let events = bridge.wait_for_finished(Duration::from_secs(10));
    assert!(phases(&events).contains(&ItemPhase::Verified));

    bridge
        .bridge
        .send(BridgeCommand::ArchiveBatch {
            items: vec![ItemId::new(KEY)],
            scope: bridge.scope(),
        })
        .unwrap();
    let archived = bridge.wait_for_phase(ItemPhase::Archived, Duration::from_secs(10));
    assert!(
        phases(&archived).contains(&ItemPhase::Archived),
        "expected Archived after the manual copy, saw {:?}",
        phases(&archived)
    );
    assert_eq!(bridge.storage.copy_count(), 1);
    assert_eq!(
        bridge.storage.object_class(KEY),
        Some(StorageClass::DeepColdArchive)
    );
    bridge.shutdown();
}

#[test]
fn archive_command_skips_items_that_are_not_durably_verified() {
    let bridge = TestBridge::new(|settings, _| {
        settings.exclusive_prefix = "raw".to_owned();
        settings.exclusive_prefix_enforced = true;
    });

    // No upload and no manifest entry: this must be refused without a copy.
    bridge
        .bridge
        .send(BridgeCommand::ArchiveBatch {
            items: vec![ItemId::new(KEY)],
            scope: bridge.scope(),
        })
        .unwrap();
    let events = bridge.wait_for(Duration::from_secs(2), |event| {
        matches!(event, BridgeEvent::Message { .. })
    });
    assert_eq!(bridge.storage.copy_count(), 0);
    let text = messages(&events).join(" ");
    assert!(
        text.contains("not in the durable manifest")
            || text.contains("No engine is connected")
            || text.contains("durably verified"),
        "unexpected refusal text: {text:?}"
    );
    bridge.shutdown();
}

#[test]
fn remote_listing_is_reported_unsupported_not_faked() {
    let bridge = TestBridge::new(|_, _| {});
    assert!(!bridge.bridge.capabilities().remote_listing);
    bridge.shutdown();
}

// ---------------------------------------------------------------------------
// Snapshot translation (what the UI shows when broadcast events were missed)
// ---------------------------------------------------------------------------

fn snapshot(status: ObjectStatus, last_error: Option<&str>) -> ObjectSnapshot {
    ObjectSnapshot {
        key: ObjectKey::new(KEY).unwrap(),
        source_path: PathBuf::from("/source/one.jpg"),
        fingerprint: FileFingerprint {
            size: 4096,
            modified_unix_millis: 0,
        },
        status,
        desired_class: StorageClass::Standard,
        storage_class: Some(StorageClass::Standard),
        sha256: None,
        attempt_token: Some("attempt".to_owned()),
        upload_id: None,
        identity: None,
        parts_uploaded: 1,
        parts_total: 1,
        crc_after_copy: None,
        transition_class: Some(StorageClass::DeepColdArchive),
        transition_reason: None,
        last_error: last_error.map(str::to_owned),
        updated_at_millis: 0,
    }
}

#[test]
fn snapshot_mapping_keeps_uncertain_states_out_of_failed() {
    let cases = [
        (ObjectStatus::Pending, ItemPhase::Pending),
        (ObjectStatus::Uploading, ItemPhase::Uploading),
        (ObjectStatus::Paused, ItemPhase::Paused),
        (ObjectStatus::CompleteUncertain, ItemPhase::RetryPending),
        (ObjectStatus::Verified, ItemPhase::Verified),
        (ObjectStatus::TransitionPending, ItemPhase::ArchivePending),
        (ObjectStatus::TransitionUncertain, ItemPhase::ArchivePending),
        (ObjectStatus::Archived, ItemPhase::Archived),
        (
            ObjectStatus::TransitionNotEligible,
            ItemPhase::ArchiveSkipped,
        ),
        (ObjectStatus::Failed, ItemPhase::Failed),
        (ObjectStatus::Aborted, ItemPhase::Skipped),
        (ObjectStatus::SkippedRemoteExisting, ItemPhase::Skipped),
    ];
    for (status, expected) in cases {
        let mapped = crate::engine_bridge::tests_support::status_from_snapshot(
            &snapshot(status, None),
            1024,
        );
        assert_eq!(mapped.phase, expected, "status {status:?} mapped wrong");
    }
}

#[test]
fn snapshot_failed_with_conflict_text_maps_to_conflict() {
    let mapped = crate::engine_bridge::tests_support::status_from_snapshot(
        &snapshot(
            ObjectStatus::Failed,
            Some("target object already exists and is not owned by this attempt"),
        ),
        1024,
    );
    assert_eq!(mapped.phase, ItemPhase::Conflict);
    assert!(mapped.message.contains("Nothing was overwritten"));
}

#[test]
fn transition_reason_mapping_is_explicit() {
    let reasons = [
        TransitionReason::Oversize,
        TransitionReason::UnsupportedClass,
        TransitionReason::SameKeyUnsupported,
        TransitionReason::MissingCapability,
    ];
    for reason in reasons {
        let text = crate::engine_bridge::tests_support::reason_label(reason);
        assert!(!text.is_empty());
    }
}

#[test]
fn ambiguous_error_maps_to_retry_pending_not_failed() {
    let key = ObjectKey::new(KEY).unwrap();
    let error = objport_core::Error::Ambiguous("completion outcome is ambiguous".to_owned());
    let status = crate::engine_bridge::tests_support::status_from_error(&key, &error, 4096);
    assert_eq!(status.phase, ItemPhase::RetryPending);
    assert!(status.message.contains("not a failed"));
}

#[test]
fn summary_counts_uncertain_separately_from_failed() {
    let summary = crate::engine_bridge::tests_support::summarize_phases(&[
        ItemPhase::Verified,
        ItemPhase::Failed,
        ItemPhase::RetryPending,
    ]);
    assert_eq!(summary.0, 1);
    assert_eq!(summary.1, 1);
    assert_eq!(summary.3, 1);
}
