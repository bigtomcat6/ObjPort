// SPDX-License-Identifier: Apache-2.0
//! Offline tests for the developer demo. No network, Keychain, or GUI.

use std::sync::Arc;

use futures_util::FutureExt;
use objport_core::browser::RestoreState;
use objport_core::{
    Checksum, CompleteRequest, HeadRequest, InitiateRequest, ObjectKey, PartInfo, PortableMetadata,
    PrepareRequest, StorageClass, UploadPartRequest,
};

use crate::bridge::{
    BatchRequest, BridgeCommand, BridgeEvent, ConnectionMode, ItemPhase, ScopeToken,
};
use crate::credentials::{AccessCredentials, CredentialStore, SecretString};
use crate::scan::ScannedFile;

use super::*;

fn world(scenario: DemoScenario) -> DemoWorld {
    DemoWorld::new(DemoRequest::from_scenario(scenario)).expect("demo world constructs")
}

#[test]
fn scenario_and_view_parsing_is_aliased() {
    assert_eq!(
        DemoRequest::parse("zh light").unwrap().scenario,
        DemoScenario::ZhLight
    );
    assert_eq!(
        DemoRequest::parse("zh-dark").unwrap().theme,
        DemoTheme::Dark
    );
    assert_eq!(
        DemoRequest::parse("empty").unwrap().scenario,
        DemoScenario::Empty
    );
    for alias in [
        "first-run",
        "first run",
        "first_launch",
        "onboarding",
        "zero-connection",
        "no connections",
    ] {
        let request = DemoRequest::parse(alias).unwrap();
        assert_eq!(
            request.scenario,
            DemoScenario::FirstRun,
            "alias {alias:?} must select the zero-connection scenario"
        );
        assert_eq!(request.locale, DemoLocale::En);
        assert_eq!(request.theme, DemoTheme::Light);
        assert_eq!(request.view, DemoView::Main);
    }
    assert!(DemoRequest::parse("en-light").unwrap().locale == DemoLocale::En);
    assert!(DemoRequest::parse("zh-empty").unwrap().locale == DemoLocale::Zh);
    assert!(DemoRequest::parse("neon").is_err());
    assert_eq!(DemoView::parse("upload").unwrap(), DemoView::Upload);
    assert_eq!(DemoView::parse("crumbs").unwrap(), DemoView::Breadcrumb);
    assert!(DemoView::parse("modal").is_err());
}

#[test]
fn cli_arguments_map_to_the_same_request() {
    let parsed = DemoRequest::from_args([
        "objport-app",
        "--demo",
        "--demo-scenario=zh-light",
        "--demo-view=upload",
        "--demo-many",
        "--demo-page-size=40",
    ])
    .unwrap()
    .unwrap();
    assert_eq!(parsed.scenario, DemoScenario::ZhLight);
    assert_eq!(parsed.view, DemoView::Upload);
    assert!(parsed.many_objects);
    assert_eq!(parsed.page_size, 40);
    assert!(DemoRequest::from_args(["objport-app"]).unwrap().is_none());
    assert!(DemoRequest::from_args(["--demo", "--demo-page-size=0"]).is_err());
}

#[test]
fn locales_switch_fixture_and_chrome_labels() {
    let en = world(DemoScenario::EnLight);
    let zh = world(DemoScenario::ZhLight);
    let en_personal = en.catalog.account(PERSONAL_ACCOUNT).unwrap();
    let zh_personal = zh.catalog.account(PERSONAL_ACCOUNT).unwrap();
    assert_eq!(en_personal.name.text(DemoLocale::En), "Personal account");
    assert_eq!(zh_personal.name.text(DemoLocale::Zh), "个人账号");
    assert_eq!(
        en.catalog
            .bucket(PERSONAL_ACCOUNT, PHOTO_ARCHIVE)
            .unwrap()
            .folder("RAW/2024/Tokyo/")
            .unwrap()
            .display
            .text(DemoLocale::En),
        "Tokyo"
    );
    assert!(en
        .catalog
        .bucket(PERSONAL_ACCOUNT, PHOTO_ARCHIVE)
        .unwrap()
        .folder("RAW/2024/东京/")
        .is_none());
    assert_eq!(en.catalog.footer.locale.text(DemoLocale::En), "English");
    assert_eq!(zh.catalog.footer.locale.text(DemoLocale::Zh), "简体中文");
}

#[test]
fn fixture_has_only_synthetic_accounts_buckets_and_ids() {
    let world = world(DemoScenario::EnLight);
    let allowed_buckets = [
        PHOTO_ARCHIVE,
        RAW_2025_SG,
        MISC_BACKUP,
        MANUAL_DEMO,
        EMPTY_DEMO,
        MANY_DEMO,
        CLIENT_DELIVERIES,
        RESTRICTED_MANUAL,
    ];
    for account in &world.catalog.accounts {
        assert!(account.id.starts_with("demo-"));
        assert!(account.access_key_hint.starts_with("LTAI-DEMO-"));
        for bucket in &account.buckets {
            assert!(allowed_buckets.contains(&bucket.name.as_str()));
        }
    }
    for connection in &world.connections.connections {
        assert!(connection.id.as_str().starts_with("demo-"));
        assert!(connection.access_key_id.starts_with("LTAI-DEMO-"));
    }
    world
        .connections
        .validate()
        .expect("synthetic profile is valid");
    assert!(world
        .credentials()
        .load(DEMO_ACCESS_KEY_1)
        .unwrap()
        .is_some());
    assert_eq!(
        world.credentials().backend_name(),
        "Demo memory (no Keychain)"
    );
}

#[test]
fn archive_status_and_sizes_follow_the_design() {
    let world = world(DemoScenario::EnLight);
    let bucket = world
        .catalog
        .bucket(PERSONAL_ACCOUNT, PHOTO_ARCHIVE)
        .unwrap();
    let objects = bucket.objects();
    let find = |name: &str| {
        objects
            .iter()
            .find(|object| object.key.ends_with(name))
            .expect("fixture object exists")
    };
    let unrestored = find("DSC01021.ARW");
    assert_eq!(unrestored.class, StorageClass::DeepColdArchive);
    assert_eq!(unrestored.restore, Some(RestoreState::Unrestored));
    assert_eq!(unrestored.size_bytes, 50_960_384);
    let pending = find("DSC01022.ARW");
    assert!(matches!(pending.restore, Some(RestoreState::Pending)));
    let ready = find("DSC01023.ARW");
    assert!(matches!(ready.restore, Some(RestoreState::Ready { .. })));
    let standard = find("DSC01024.ARW");
    assert_eq!(standard.class, StorageClass::Standard);
    assert!(world
        .catalog
        .transfers
        .iter()
        .any(|transfer| { transfer.phase == DemoTransferPhase::Failed && transfer.attempts == 5 }));
    assert_eq!(world.catalog.fragments.len(), 2);
}

#[test]
fn fake_discovery_paginates_and_denies() {
    let request = DemoRequest {
        page_size: 2,
        ..DemoRequest::from_scenario(DemoScenario::EnLight)
    };
    let world = DemoWorld::new(request).unwrap();
    let discovery = world.discovery(PERSONAL_ACCOUNT).unwrap();
    let first = discovery
        .list_buckets(None)
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(first.buckets.len(), 2);
    assert!(first.next.is_some());
    let second = discovery
        .list_buckets(first.next.as_deref())
        .now_or_never()
        .unwrap()
        .unwrap();
    assert!(!second.buckets.is_empty());
    let denied = world.discovery(RESTRICTED_ACCOUNT).unwrap();
    let error = denied
        .list_buckets(None)
        .now_or_never()
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error.kind(),
        objport_core::browser::BrowseErrorKind::PermissionDenied
    ));
}

#[test]
fn fake_browse_paginates_one_thousand_and_one_objects() {
    let request = DemoRequest {
        many_objects: true,
        page_size: 500,
        ..DemoRequest::from_scenario(DemoScenario::EnLight)
    };
    let world = DemoWorld::new(request).unwrap();
    let browse = world.default_browse(MANY_DEMO).unwrap();
    let root = browse
        .list_dir("", Some("/"), None)
        .now_or_never()
        .unwrap()
        .unwrap();
    assert!(root.prefixes.iter().any(|prefix| prefix == "many/"));
    let mut total = 0;
    let mut cursor = None;
    loop {
        let page = browse
            .list_dir("many/", Some("/"), cursor.as_deref())
            .now_or_never()
            .unwrap()
            .unwrap();
        total += page.objects.len();
        if page.next.is_none() {
            break;
        }
        assert_eq!(page.objects.len(), 500);
        cursor = page.next;
    }
    assert_eq!(total, 1_001);
    let first = browse
        .list_dir("many/", Some("/"), None)
        .now_or_never()
        .unwrap()
        .unwrap();
    let key = first.objects[0].key.clone();
    let details = browse.head_details(&key).now_or_never().unwrap().unwrap();
    assert_eq!(details.storage_class, StorageClass::DeepColdArchive);
}

#[test]
fn seeded_browser_state_matches_the_design_opening() {
    let en_world = world(DemoScenario::EnLight);
    let state = en_world.seed_browser_state();
    let rows = state.tree_rows();
    let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
    assert!(labels.contains(&"Personal account"));
    assert!(labels.contains(&"photo-archive"));
    assert!(labels.contains(&"RAW"));
    assert!(labels.contains(&"2024"));
    let tabs = state.tabs();
    assert_eq!(tabs.len(), 2);
    assert!(tabs.iter().any(|tab| tab.title.contains("Tokyo")));
    assert!(tabs
        .iter()
        .any(|tab| tab.title.contains("Client deliverables")));
    assert!(
        tabs.iter()
            .find(|tab| tab.title.contains("Tokyo"))
            .unwrap()
            .active
    );
    let breadcrumbs = state.breadcrumbs();
    assert!(breadcrumbs
        .iter()
        .any(|crumb| crumb.label == "Tokyo" && crumb.current));
    let rows = state.rows();
    assert!(rows.iter().any(|row| row.name == "Raw files"));
    for name in ["DSC01021.ARW", "DSC01022.ARW", "DSC01023.ARW"] {
        assert!(
            rows.iter().any(|row| row.name == name),
            "the three archive states must share the opening table: {name}"
        );
    }
    assert_eq!(state.selection_count(), 1);
    // The ready row is the selection, so the inspector shows the restore
    // expiry beside the three archive rows.
    let inspector = state.inspector();
    assert_eq!(inspector.name.as_deref(), Some("DSC01023.ARW"));
    assert!(matches!(
        inspector.restore,
        Some(crate::browser_state::InspectorRestoreState::Restored { .. })
    ));

    let zh = world(DemoScenario::ZhLight).seed_browser_state();
    assert!(zh.tree_rows().iter().any(|row| row.label == "个人账号"));
    assert!(zh.rows().iter().any(|row| row.name == "原片"));
    assert!(zh
        .rows()
        .iter()
        .any(|row| row.name == "DSC01023.ARW" && row.selected));
    assert!(zh.breadcrumbs().iter().any(|crumb| crumb.label == "东京"));
}

#[test]
fn empty_scenario_has_no_objects_or_transfers() {
    let world = world(DemoScenario::Empty);
    assert!(world.catalog.transfers.is_empty());
    assert!(world.catalog.fragments.is_empty());
    assert!(world
        .catalog
        .bucket(PERSONAL_ACCOUNT, EMPTY_DEMO)
        .unwrap()
        .objects()
        .is_empty());
    let state = world.seed_browser_state();
    assert!(state.rows().is_empty());
    assert_eq!(state.selection_count(), 0);
}

#[test]
fn first_run_scenario_has_no_connections_or_fabricated_workspace() {
    let world = world(DemoScenario::FirstRun);
    assert!(world.catalog.accounts.is_empty());
    assert_eq!(world.catalog.buckets().count(), 0);
    assert!(world.connections.connections.is_empty());
    assert!(world.connections.favorites.is_empty());
    assert_eq!(
        world.connections,
        crate::connections::ConnectionsProfile::default()
    );
    assert_eq!(world.settings, crate::settings::AppSettings::default());
    assert!(world.catalog.transfers.is_empty());
    assert!(world.catalog.logs.is_empty());
    assert!(world.catalog.fragments.is_empty());
    assert!(world.catalog.many_objects.is_none());
    assert!(world.catalog.browse.account_id.is_empty());
    assert!(world.catalog.browse.bucket.is_empty());
    assert!(world.catalog.browse.prefix.is_empty());
    assert!(world.catalog.browse.selected_key.is_none());
    assert!(matches!(world.catalog.initial, DemoInitialState::Browse(_)));

    let state = world.seed_browser_state();
    assert!(state.tree_rows().is_empty());
    assert!(state.tabs().is_empty());
    assert!(state.rows().is_empty());
    assert!(state.breadcrumbs().is_empty());
    assert!(state.active_folder().is_none());
    assert_eq!(state.selection_count(), 0);
}

#[test]
fn first_run_has_no_secret_and_does_not_claim_a_connection() {
    let world = world(DemoScenario::FirstRun);
    assert!(world
        .credentials()
        .load(DEMO_ACCESS_KEY_1)
        .unwrap()
        .is_none());
    assert!(world.default_discovery().is_none());
    assert!(world.default_browse(PHOTO_ARCHIVE).is_none());

    let bridge = world.bridge();
    let events = bridge.recent_events();
    assert!(!events.iter().any(|event| matches!(
        event,
        BridgeEvent::ConnectionChanged {
            mode: ConnectionMode::Connected,
            ..
        }
    )));
    let _ = bridge.send(BridgeCommand::Connect {
        settings: world.settings.clone(),
        credentials: AccessCredentials::new(
            DEMO_ACCESS_KEY_1,
            SecretString::new(DEMO_SECRET_SENTINEL),
        ),
        scope: ScopeToken::from_settings(&world.settings, ""),
    });
    assert!(!bridge.recent_events().iter().any(|event| matches!(
        event,
        BridgeEvent::ConnectionChanged {
            mode: ConnectionMode::Connected,
            ..
        }
    )));
}

#[test]
fn first_run_view_connection_opens_setup_over_an_empty_workspace() {
    let request = DemoRequest {
        scenario: DemoScenario::FirstRun,
        view: DemoView::Connection,
        ..DemoRequest::from_scenario(DemoScenario::FirstRun)
    };
    let world = DemoWorld::new(request).unwrap();
    assert!(world.catalog.accounts.is_empty());
    assert!(matches!(
        world.catalog.initial,
        DemoInitialState::Connection(DemoConnectionSelection {
            provider: DemoProvider::AliyunOss
        })
    ));
    assert!(world.catalog.initial_browse().account_id.is_empty());
}

#[test]
fn empty_folder_scenario_is_preserved_alongside_first_run() {
    let world = world(DemoScenario::Empty);
    assert_eq!(world.catalog.accounts.len(), 3);
    assert!(!world.connections.connections.is_empty());
    assert!(world.catalog.transfers.is_empty());
    assert!(world.catalog.fragments.is_empty());
    assert!(world
        .catalog
        .bucket(PERSONAL_ACCOUNT, EMPTY_DEMO)
        .unwrap()
        .objects()
        .is_empty());
    let state = world.seed_browser_state();
    assert!(!state.tree_rows().is_empty());
    assert_eq!(state.tabs().len(), 1);
    assert!(state.rows().is_empty());
    assert_eq!(state.selection_count(), 0);
}

#[test]
fn settings_are_written_only_under_the_process_temp_directory() {
    let world = world(DemoScenario::EnLight);
    let path = world.seed_settings().unwrap();
    assert!(path.starts_with(std::env::temp_dir()));
    assert!(path.to_string_lossy().contains("objport-demo"));
    let store = crate::settings::FileSettingsStore::new(path.clone());
    let loaded = crate::settings::SettingsStore::load(&store)
        .unwrap()
        .expect("seeded settings load");
    assert_eq!(loaded.bucket, PHOTO_ARCHIVE);
    assert_eq!(loaded.access_key_id, DEMO_ACCESS_KEY_1);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn bridge_emits_synthetic_progress_and_listing() {
    let world = world(DemoScenario::EnLight);
    let bridge = world.bridge();
    assert!(bridge.capabilities().remote_transfer);
    assert!(bridge.capabilities().remote_listing);
    let _ = bridge.send(BridgeCommand::Connect {
        settings: world.settings.clone(),
        credentials: AccessCredentials::new(
            DEMO_ACCESS_KEY_1,
            SecretString::new(DEMO_SECRET_SENTINEL),
        ),
        scope: ScopeToken::from_settings(&world.settings, ""),
    });
    let file = ScannedFile {
        id: 1,
        absolute_path: std::path::PathBuf::from("/demo/DSC02001.ARW"),
        relative_path: "DSC02001.ARW".to_owned(),
        key: "RAW/2024/Tokyo/DSC02001.ARW".to_owned(),
        size_bytes: 50_000_000,
    };
    let request = BatchRequest {
        settings: world.settings.clone(),
        scope: ScopeToken::from_settings(&world.settings, ""),
        credentials: AccessCredentials::new(
            DEMO_ACCESS_KEY_1,
            SecretString::new(DEMO_SECRET_SENTINEL),
        ),
        source_root: None,
        files: vec![file],
        manual_archive: false,
        auto_archive: false,
    };
    bridge
        .send(BridgeCommand::UploadStart(Box::new(request)))
        .unwrap();
    let mut saw_accepted = false;
    let mut saw_finished = false;
    let mut saw_item = false;
    while let Ok(event) = bridge.events().try_recv() {
        match event {
            BridgeEvent::ConnectionChanged { .. } => {}
            BridgeEvent::BatchAccepted(_) => saw_accepted = true,
            BridgeEvent::ItemStatus(status) => {
                saw_item = true;
                assert!(matches!(
                    status.phase,
                    ItemPhase::Uploading
                        | ItemPhase::Verifying
                        | ItemPhase::Pending
                        | ItemPhase::Verified
                ));
            }
            BridgeEvent::BatchFinished { .. } => saw_finished = true,
            _ => {}
        }
    }
    assert!(saw_accepted && saw_item && saw_finished);

    let list = crate::bridge::ListRequest {
        settings: world.settings.clone(),
        credentials: AccessCredentials::new(
            DEMO_ACCESS_KEY_1,
            SecretString::new(DEMO_SECRET_SENTINEL),
        ),
        continuation_token: None,
        max_keys: 10,
    };
    bridge.send(BridgeCommand::ListRefresh(list)).unwrap();
    let mut listed = false;
    while let Ok(event) = bridge.events().try_recv() {
        if let BridgeEvent::ListingLoaded { objects, .. } = event {
            listed = true;
            assert!(!objects.is_empty());
        }
    }
    assert!(listed);
}

#[test]
fn fake_storage_completes_a_synthetic_multipart_upload() {
    let world = world(DemoScenario::EnLight);
    let storage = world.storage(PERSONAL_ACCOUNT, PHOTO_ARCHIVE).unwrap();
    let key = ObjectKey::new("RAW/2024/Tokyo/DSC09999.ARW").unwrap();
    let data = vec![7_u8; 1024];
    let prepared = storage
        .prepare_create(PrepareRequest {
            key: &key,
            size: data.len() as u64,
            class: StorageClass::Standard,
        })
        .now_or_never()
        .unwrap()
        .unwrap();
    assert!(matches!(
        prepared.existing,
        objport_core::ExistingObject::Missing
    ));
    let metadata = PortableMetadata {
        sha256: Checksum::sha256(&data),
        attempt_token: "demo-attempt".to_owned(),
    };
    let upload = storage
        .initiate_multipart(InitiateRequest {
            key: &key,
            class: StorageClass::Standard,
            metadata: &metadata,
        })
        .now_or_never()
        .unwrap()
        .unwrap();
    let part = storage
        .upload_part(UploadPartRequest {
            key: &key,
            upload_id: &upload.upload_id,
            number: 1,
            data: &data,
        })
        .now_or_never()
        .unwrap()
        .unwrap();
    assert!(part.checksum.is_some());
    let parts = [PartInfo {
        number: part.number,
        size: part.size,
        checksum: part.checksum.clone(),
        opaque: part.opaque.clone(),
    }];
    let completed = storage
        .complete_multipart(CompleteRequest {
            key: &key,
            upload_id: &upload.upload_id,
            parts: &parts,
            create_only: true,
        })
        .now_or_never()
        .unwrap()
        .unwrap();
    assert!(completed.identity.etag.is_some());
    let head = storage
        .head_object(HeadRequest { key: &key })
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(head.size, data.len() as u64);
    assert_eq!(head.class, StorageClass::Standard);
}

#[test]
fn creds_are_in_memory_and_delete_is_local() {
    let store = Arc::new(DemoCredentialStore::new());
    assert_eq!(store.backend_name(), "Demo memory (no Keychain)");
    assert!(store.is_available());
    let secret = SecretString::new("local-only");
    store.save(DEMO_ACCESS_KEY_2, &secret).unwrap();
    assert_eq!(
        store
            .load(DEMO_ACCESS_KEY_2)
            .unwrap()
            .unwrap()
            .expose_secret(),
        "local-only"
    );
    assert!(store.delete(DEMO_ACCESS_KEY_2).unwrap());
    assert!(store.load(DEMO_ACCESS_KEY_2).unwrap().is_none());
}

#[test]
fn bridge_uses_the_same_restore_status_as_the_catalog() {
    let world = world(DemoScenario::EnLight);
    let browse = world.default_browse(PHOTO_ARCHIVE).unwrap();
    let key = ObjectKey::new("RAW/2024/Tokyo/DSC01022.ARW").unwrap();
    let details = browse.head_details(&key).now_or_never().unwrap().unwrap();
    assert_eq!(details.restore, Some(RestoreState::Pending));
    let error = browse
        .get_range(&key, 0, "wrong-etag")
        .now_or_never()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("ETag"));
}

#[test]
fn bootstrap_seeds_settings_and_returns_a_bridge() {
    let bootstrap = DemoBootstrap::new(DemoRequest::from_scenario(DemoScenario::Dark)).unwrap();
    assert!(bootstrap.theme().is_dark());
    assert!(bootstrap.settings_path().starts_with(std::env::temp_dir()));
    assert!(bootstrap.settings_path().exists());
    assert_eq!(bootstrap.locale(), DemoLocale::En);
    let _ = bootstrap.bridge.capabilities();
    let _ = std::fs::remove_dir_all(bootstrap.settings_path().parent().unwrap());
}
