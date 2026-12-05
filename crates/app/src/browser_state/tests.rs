// SPDX-License-Identifier: Apache-2.0
//! Offline tests for [`crate::browser_state`].
//!
//! Every input is a provider-neutral `objport_core::browser` value. No test
//! opens a socket, reads credentials or touches the Keychain.

use std::collections::BTreeMap;

use objport_core::browser::{
    BrowseError, BrowseErrorKind, Bucket, BucketPage, DirectoryPage, ObjectDetails, ObjectEntry,
    RestoreState,
};
use objport_core::{Checksum, ChecksumAlgorithm, ObjectKey, StorageClass};

use super::*;

fn connection() -> ConnectionId {
    ConnectionId::new("acct-main")
}

fn bucket() -> BucketId {
    BucketId::new(connection(), "photo-archive", "cn-hangzhou")
}

fn folder(prefix: &str) -> FolderId {
    FolderId::new(bucket(), prefix)
}

fn entry(key: &str, class: StorageClass, etag: &str, restore: Option<RestoreState>) -> ObjectEntry {
    ObjectEntry {
        key: ObjectKey::new(key).expect("test key"),
        size: 10_000,
        last_modified: Some("2026-12-03T10:00:00Z".to_owned()),
        etag: Some(etag.to_owned()),
        storage_class: class,
        restore,
    }
}

fn archive_entry(key: &str, etag: &str) -> ObjectEntry {
    entry(key, StorageClass::DeepColdArchive, etag, None)
}

fn page(objects: Vec<ObjectEntry>, prefixes: &[&str], next: Option<&str>) -> DirectoryPage {
    DirectoryPage {
        objects,
        prefixes: prefixes.iter().map(|prefix| (*prefix).to_owned()).collect(),
        next: next.map(|cursor| cursor.to_owned()),
    }
}

fn details(
    key: &str,
    size: u64,
    class: StorageClass,
    etag: &str,
    restore: Option<RestoreState>,
) -> ObjectDetails {
    ObjectDetails {
        key: ObjectKey::new(key).expect("test key"),
        size,
        etag: Some(etag.to_owned()),
        version_id: None,
        storage_class: class,
        crc64_xz: Some(Checksum::new(
            ChecksumAlgorithm::Crc64Xz,
            "0123456789abcdef",
        )),
        sha256: None,
        last_modified: Some("2026-12-03T10:00:00Z".to_owned()),
        metadata: BTreeMap::new(),
        restore,
    }
}

fn bucket_page(names: &[(&str, &str)], next: Option<&str>) -> BucketPage {
    BucketPage {
        buckets: names
            .iter()
            .map(|(name, region)| Bucket::new(*name, *region).expect("valid bucket"))
            .collect(),
        next: next.map(|cursor| cursor.to_owned()),
    }
}

fn startup() -> BrowserState {
    let mut state = BrowserState::new();
    state.add_connection(connection(), "Personal account");
    state
        .add_saved_bucket(&connection(), "photo-archive", "cn-hangzhou")
        .expect("saved bucket");
    state
}

#[test]
fn startup_restores_buckets_without_requesting_anything() {
    let mut state = startup();
    assert_eq!(state.tree_rows().len(), 1, "connection is collapsed");
    assert!(!state.folder_loaded(&FolderId::root(bucket())));
    assert_eq!(state.active_tab(), None);

    assert!(state.set_connection_expanded(&connection(), true));
    let rows = state.tree_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].kind, TreeRowKind::Connection);
    assert!(rows[0].expanded);
    assert_eq!(rows[1].kind, TreeRowKind::Bucket);
    assert_eq!(rows[1].label, "photo-archive");
    assert_eq!(rows[1].sub.as_deref(), Some("cn-hangzhou"));
    assert!(!rows[1].loading);
    assert!(!state.folder_loaded(&FolderId::root(bucket())));
}

#[test]
fn denied_discovery_enables_manual_bucket_insertion() {
    let mut state = startup();
    let job = state.request_discovery(&connection()).expect("first job");
    assert!(matches!(
        state.discovery_status(&connection()),
        Some(DiscoveryStatus::Loading)
    ));
    assert_eq!(state.request_discovery(&connection()), None);

    assert!(state.apply_bucket_page(&job, Err(BrowseError::permission_denied())));
    assert!(matches!(
        state.discovery_status(&connection()),
        Some(DiscoveryStatus::Denied(_))
    ));
    assert!(state.manual_bucket_allowed(&connection()));
    assert!(state.tree_rows()[0].error.is_some());

    let manual = state
        .add_manual_bucket(&connection(), "raw-2025-sg", "ap-southeast-1")
        .expect("manual bucket");
    assert_eq!(manual.name(), "raw-2025-sg");
    state.set_connection_expanded(&connection(), true);
    let rows = state.tree_rows();
    let bucket_row = rows
        .iter()
        .find(|row| matches!(&row.id, TreeNodeId::Bucket(id) if id == &manual))
        .expect("manual bucket row");
    assert!(bucket_row.manual);

    assert!(matches!(
        state.add_manual_bucket(&connection(), "raw-2025-sg", "ap-southeast-1"),
        Err(BrowserError::DuplicateBucket(_))
    ));
    assert!(matches!(
        state.add_manual_bucket(&connection(), " ", "ap-southeast-1"),
        Err(BrowserError::InvalidBucket(_))
    ));
}

#[test]
fn denied_manual_bucket_listing_keeps_typed_service_diagnostics() {
    let mut state = startup();
    let manual = state
        .add_manual_bucket(&connection(), "raw-2025-sg", "ap-southeast-1")
        .expect("manual bucket");
    state.set_connection_expanded(&connection(), true);
    let opened = state.open_folder(FolderId::root(manual.clone()));
    let job = opened.list.expect("root list job");

    let error = BrowseError::permission_denied()
        .with_request_id("request-9")
        .with_error_code("ec-9")
        .with_service_diagnostics(Some("AccessDenied".to_owned()), Some("host-9".to_owned()));
    assert!(state.apply_list_page(&job, Err(error)));

    // The tree row retains the typed listing failure, not English adapter text.
    let row = state
        .tree_rows()
        .into_iter()
        .find(|row| matches!(&row.id, TreeNodeId::Bucket(id) if id == &manual))
        .expect("manual bucket tree row");
    match row.error {
        Some(TreeRowError::Listing(failure)) => {
            assert_eq!(failure.kind, BrowseErrorKind::PermissionDenied);
            assert_eq!(failure.request_id.as_deref(), Some("request-9"));
            assert_eq!(failure.error_code.as_deref(), Some("ec-9"));
            assert_eq!(failure.service_code.as_deref(), Some("AccessDenied"));
            assert_eq!(failure.host_id.as_deref(), Some("host-9"));
            assert!(failure.message.is_none());
        }
        other => panic!("expected a typed listing failure, got {other:?}"),
    }

    // The open tab exposes the same typed failure for its localized error view.
    let tab = state
        .tabs()
        .into_iter()
        .find(|tab| tab.id == opened.tab)
        .expect("open tab");
    let failure = tab.error.expect("tab listing failure");
    assert_eq!(failure.kind, BrowseErrorKind::PermissionDenied);
    assert_eq!(failure.service_code.as_deref(), Some("AccessDenied"));
    assert_eq!(failure.host_id.as_deref(), Some("host-9"));
}

#[test]
fn denied_discovery_keeps_typed_diagnostics_for_localized_rendering() {
    let mut state = startup();
    let job = state.request_discovery(&connection()).expect("first job");
    let error = BrowseError::permission_denied()
        .with_request_id("request-1")
        .with_error_code("ec-1");
    assert!(state.apply_bucket_page(&job, Err(error)));

    let row = &state.tree_rows()[0];
    match &row.error {
        Some(TreeRowError::Discovery(failure)) => {
            assert_eq!(failure.kind, BrowseErrorKind::PermissionDenied);
            assert_eq!(failure.request_id.as_deref(), Some("request-1"));
            assert_eq!(failure.error_code.as_deref(), Some("ec-1"));
            assert!(failure.message.is_none());
        }
        other => panic!("expected a typed discovery failure, got {other:?}"),
    }
}

#[test]
fn discovery_pages_dedup_and_advance() {
    let mut state = startup();
    let job = state.request_discovery(&connection()).expect("first job");
    let page = bucket_page(
        &[
            ("photo-archive", "cn-hangzhou"),
            ("misc-backup", "cn-beijing"),
        ],
        Some("next-1"),
    );
    assert!(state.apply_bucket_page(&job, Ok(page)));
    assert!(matches!(
        state.discovery_status(&connection()),
        Some(DiscoveryStatus::Loaded)
    ));
    assert!(!state.apply_bucket_page(&job, Ok(BucketPage::default())));

    let more = state
        .request_more_buckets(&connection())
        .expect("second job");
    let page = bucket_page(
        &[
            ("photo-archive", "cn-hangzhou"),
            ("misc-backup", "cn-beijing"),
            ("studio-2026", "ap-southeast-1"),
        ],
        None,
    );
    assert!(state.apply_bucket_page(&more, Ok(page)));
    assert_eq!(state.request_more_buckets(&connection()), None);

    state.set_connection_expanded(&connection(), true);
    let bucket_rows: Vec<_> = state
        .tree_rows()
        .into_iter()
        .filter(|row| row.kind == TreeRowKind::Bucket)
        .collect();
    assert_eq!(bucket_rows.len(), 3);
    assert_eq!(bucket_rows[2].label, "studio-2026");
}

#[test]
fn tree_is_lazy_and_folder_pages_dedup_over_a_thousand() {
    let mut state = startup();
    state.set_connection_expanded(&connection(), true);
    let root_job = state
        .set_bucket_expanded(&bucket(), true)
        .expect("root listing");
    assert!(state.tree_rows()[1].loading);
    assert!(state.apply_list_page(&root_job, Ok(page(vec![], &["RAW/", "export/"], None))));

    let raw = folder("RAW/");
    let export = folder("export/");
    assert!(!state.folder_loaded(&raw));
    assert!(!state.folder_loaded(&export));

    let raw_job = state.set_folder_expanded(&raw, true).expect("raw listing");
    assert!(!state.folder_loading(&export));
    let mut raw_objects = Vec::new();
    for index in 0..1000 {
        raw_objects.push(archive_entry(
            &format!("RAW/IMG_{index:04}.ARW"),
            &format!("etag-{index}"),
        ));
    }
    assert!(state.apply_list_page(
        &raw_job,
        Ok(page(
            raw_objects,
            &["RAW/2022/", "RAW/2023/"],
            Some("cursor-2")
        ))
    ));
    assert_eq!(state.folder_error(&raw), None);
    assert_eq!(state.tree_rows().len(), 6, "root children and raw children");
    assert!(!state.folder_loaded(&export));

    let open = state.open_folder(raw.clone());
    assert_eq!(
        state
            .tabs()
            .iter()
            .find(|tab| tab.id == open.tab)
            .expect("tab")
            .row_count,
        1002,
        "1000 objects plus two folder rows"
    );

    let more = state.load_more(&raw).expect("next page");
    assert!(more.append);
    assert_eq!(more.cursor.as_deref(), Some("cursor-2"));
    let mut second = Vec::new();
    for index in 997..1000 {
        second.push(archive_entry(
            &format!("RAW/IMG_{index:04}.ARW"),
            &format!("etag-{index}"),
        ));
    }
    for index in 1000..1500 {
        second.push(archive_entry(
            &format!("RAW/IMG_{index:04}.ARW"),
            &format!("etag-{index}"),
        ));
    }
    assert!(state.apply_list_page(&more, Ok(page(second, &["RAW/2024/"], None))));
    assert_eq!(state.rows().len(), 1503);
    assert!(!state.folder_has_more(&raw));
    assert_eq!(state.load_more(&raw), None);
}

#[test]
fn refresh_invalidates_stale_pages() {
    let mut state = startup();
    let root = FolderId::root(bucket());
    let first = state.ensure_folder_listing(&root).expect("first");
    let stale = state.refresh_folder(&root).expect("fresh");
    assert_ne!(stale.token, first.token);
    assert!(!state.apply_list_page(&first, Ok(page(vec![], &["old/"], None))));
    assert!(state.apply_list_page(&stale, Ok(page(vec![], &["new/"], None))));
    assert_eq!(state.rows(), Vec::new(), "no tab is open");
    assert!(!state.folder_has_more(&root));

    let failed = state.ensure_folder_listing(&FolderId::new(bucket(), "broken/"));
    let job = failed.expect("job");
    assert!(state.apply_list_page(&job, Err(BrowseError::timeout())));
    let failure = state
        .folder_error(&FolderId::new(bucket(), "broken/"))
        .expect("listing failure");
    assert_eq!(failure.kind, BrowseErrorKind::Timeout);
    assert!(failure.request_id.is_none());
    assert!(failure.error_code.is_none());
    assert!(failure.service_code.is_none());
    assert!(failure.host_id.is_none());
    assert!(failure.message.is_none());
}

#[test]
fn tabs_breadcrumbs_and_sibling_pages() {
    let mut state = startup();
    state.set_connection_expanded(&connection(), true);
    let root_job = state
        .set_bucket_expanded(&bucket(), true)
        .expect("root job");
    assert!(state.apply_list_page(&root_job, Ok(page(vec![], &["RAW/", "export/"], None))));

    let raw = folder("RAW/");
    let raw_job = state.set_folder_expanded(&raw, true).expect("raw job");
    assert!(state.apply_list_page(
        &raw_job,
        Ok(page(vec![], &["RAW/2022/", "RAW/2023/"], Some("raw-next")))
    ));

    let raws = state.open_folder(folder("RAW/2022/"));
    let export = state.open_folder(folder("export/"));
    assert_eq!(state.tabs().len(), 2);
    assert_eq!(state.tabs()[1].title, "export");
    assert_eq!(state.tabs()[1].path, "photo-archive/export/");
    assert_eq!(state.active_tab(), Some(export.tab));
    assert!(state.focus_tab(raws.tab));
    assert_eq!(state.active_folder(), Some(&folder("RAW/2022/")));

    let crumbs = state.breadcrumbs();
    assert_eq!(crumbs.len(), 3);
    assert_eq!(crumbs[0].label, "photo-archive");
    assert_eq!(crumbs[1].label, "RAW");
    assert_eq!(crumbs[2].label, "2022");
    assert!(crumbs[2].current);

    let siblings = state.crumb_siblings(2);
    assert_eq!(siblings.len(), 2);
    assert_eq!(siblings[0].label, "2022");
    assert!(siblings[0].current);
    assert_eq!(siblings[1].label, "2023");
    assert!(state.crumb_has_more(2));
    let more = state.load_crumb_more(2).expect("sibling page");
    assert!(more.append);
    assert!(state.apply_list_page(&more, Ok(page(vec![], &["RAW/2024/"], None))));
    assert_eq!(state.crumb_siblings(2).len(), 3);
    assert!(!state.crumb_has_more(2));

    let bucket_siblings = state.crumb_siblings(0);
    assert_eq!(bucket_siblings.len(), 1);
    assert!(bucket_siblings[0].current);
    assert!(!state.crumb_has_more(0));
    assert_eq!(state.load_crumb_more(0), None);

    let next = state.close_tab(raws.tab);
    assert_eq!(next, Some(export.tab));
    assert_eq!(state.close_tab(export.tab), None);
    assert_eq!(state.active_tab(), None);
    assert!(state.breadcrumbs().is_empty());
    assert!(!state.focus_tab(export.tab));
}

#[test]
fn tabs_keep_independent_selection_and_filter() {
    let mut state = startup();
    let root = FolderId::root(bucket());
    let root_job = state.ensure_folder_listing(&root).expect("root job");
    assert!(state.apply_list_page(&root_job, Ok(page(vec![], &["A/", "B/"], None))));
    for (name, key) in [("A/", "A/file.bin"), ("B/", "B/file.bin")] {
        let folder = FolderId::new(bucket(), name);
        let job = state.ensure_folder_listing(&folder).expect("folder job");
        assert!(state.apply_list_page(
            &job,
            Ok(page(
                vec![entry(key, StorageClass::Standard, "e", None)],
                &[],
                None
            ))
        ));
    }

    let a = state.open_folder(folder("A/"));
    state.select_row(&RowId::Object("A/file.bin".to_owned()), SelectMode::Replace);
    assert_eq!(state.selection_count(), 1);
    state.set_filter("file");
    assert_eq!(state.filter(), "file");
    assert_eq!(state.rows().len(), 1);

    let _ = state.open_folder(folder("B/"));
    assert_eq!(state.selection_count(), 0);
    state.select_row(&RowId::Object("B/file.bin".to_owned()), SelectMode::Toggle);
    assert_eq!(state.selection_count(), 1);
    state.focus_tab(a.tab);
    assert_eq!(state.selection_count(), 1, "A kept its own selection");
}

#[test]
fn filter_and_cmd_shift_selection_follow_visible_order() {
    let mut state = startup();
    let root = FolderId::root(bucket());
    let root_job = state.ensure_folder_listing(&root).expect("root job");
    let mut objects = Vec::new();
    for index in 0..8 {
        objects.push(entry(
            &format!("IMG_{index:03}.ARW"),
            StorageClass::Standard,
            &format!("e{index}"),
            None,
        ));
    }
    assert!(state.apply_list_page(&root_job, Ok(page(objects, &["folder/"], None))));
    let open = state.open_folder(root.clone());
    assert!(open.list.is_none(), "already loaded");
    assert_eq!(state.rows().len(), 9);
    assert!(!state.rows()[0].is_folder() || state.rows()[0].name == "folder");

    let visible = state.visible_row_ids();
    assert!(state.select_row(&visible[1], SelectMode::Replace));
    assert!(state.select_row(&visible[4], SelectMode::Extend));
    assert_eq!(state.selection_count(), 4);
    assert_eq!(state.selected_rows(), visible[1..=4].to_vec());
    assert!(state.select_row(&visible[2], SelectMode::Toggle));
    assert_eq!(state.selection_count(), 3);

    assert!(state.select_row(&visible[0], SelectMode::Replace));
    assert_eq!(state.inspector().kind, InspectorKind::Folder);
    assert_eq!(state.inspector().action, InspectorAction::OpenFolder);

    state.set_filter("img_"); // case-insensitive prefix
    assert_eq!(state.rows().len(), 8);
    state.set_filter("IMG_006");
    assert_eq!(state.rows().len(), 1);
    assert_eq!(state.selection_count(), 0, "hidden selection is pruned");
    state.set_filter("");
    assert_eq!(state.rows().len(), 9);
}

#[test]
fn inspector_covers_standard_unrestored_in_progress_and_restored() {
    let mut state = startup();
    let root = FolderId::root(bucket());
    let root_job = state.ensure_folder_listing(&root).expect("job");
    let objects = vec![
        entry("IMG_1.ARW", StorageClass::Standard, "e1", None),
        entry("IMG_2.ARW", StorageClass::DeepColdArchive, "e2", None),
        entry(
            "IMG_3.ARW",
            StorageClass::ColdArchive,
            "e3",
            Some(RestoreState::Pending),
        ),
        entry(
            "IMG_4.ARW",
            StorageClass::Archive,
            "e4",
            Some(RestoreState::Ready {
                expiry: "2026-12-09T00:00:00Z".to_owned(),
            }),
        ),
    ];
    assert!(state.apply_list_page(&root_job, Ok(page(objects, &[], None))));
    let tab = state.open_folder(root);

    let select = |state: &mut BrowserState, name: &str| {
        state.select_row(&RowId::Object(name.to_owned()), SelectMode::Replace);
    };

    select(&mut state, "IMG_1.ARW");
    let inspector = state.inspector();
    assert_eq!(inspector.kind, InspectorKind::Object);
    assert_eq!(inspector.restore, Some(InspectorRestoreState::Standard));
    assert_eq!(inspector.action, InspectorAction::Download);
    assert_eq!(inspector.details_source, DetailsSource::Listing);
    assert!(!inspector.head_loading);

    select(&mut state, "IMG_2.ARW");
    let inspector = state.inspector();
    assert_eq!(inspector.restore, Some(InspectorRestoreState::Unrestored));
    assert_eq!(inspector.action, InspectorAction::Restore);

    select(&mut state, "IMG_3.ARW");
    let inspector = state.inspector();
    assert_eq!(inspector.restore, Some(InspectorRestoreState::InProgress));
    assert_eq!(inspector.action, InspectorAction::RestoreInProgress);

    select(&mut state, "IMG_4.ARW");
    let inspector = state.inspector();
    assert!(matches!(
        inspector.restore,
        Some(InspectorRestoreState::Restored { ref expiry })
            if expiry == "2026-12-09T00:00:00Z"
    ));
    assert_eq!(inspector.action, InspectorAction::Download);

    assert_eq!(tab.tab, state.active_tab().expect("active"));
}

#[test]
fn visible_archive_heads_are_bounded_cached_and_skipped_when_list_has_restore() {
    let mut state = BrowserState::new().with_head_concurrency(2);
    state.add_connection(connection(), "Personal account");
    state
        .add_saved_bucket(&connection(), "photo-archive", "cn-hangzhou")
        .expect("bucket");
    let root = FolderId::root(bucket());
    let root_job = state.ensure_folder_listing(&root).expect("job");
    let objects = vec![
        entry("IMG_1.ARW", StorageClass::Standard, "e1", None),
        entry("IMG_2.ARW", StorageClass::DeepColdArchive, "e2", None),
        entry("IMG_3.ARW", StorageClass::DeepColdArchive, "e3", None),
        entry("IMG_4.ARW", StorageClass::DeepColdArchive, "e4", None),
        entry("IMG_5.ARW", StorageClass::Archive, "e5", None),
        entry(
            "IMG_6.ARW",
            StorageClass::ColdArchive,
            "e6",
            Some(RestoreState::Pending),
        ),
        entry(
            "IMG_7.ARW",
            StorageClass::Archive,
            "e7",
            Some(RestoreState::Ready {
                expiry: "2026-12-10T00:00:00Z".to_owned(),
            }),
        ),
    ];
    assert!(state.apply_list_page(&root_job, Ok(page(objects, &[], None))));
    let _ = state.open_folder(root);

    state.schedule_visible_archive_heads(0..7);
    let first = state.take_head_jobs();
    assert_eq!(first.len(), 2, "bounded by head_concurrency");
    assert_eq!(first[0].key.as_str(), "IMG_2.ARW");
    assert_eq!(first[1].key.as_str(), "IMG_3.ARW");
    assert!(state.take_head_jobs().is_empty());

    assert!(state.apply_head(
        &first[0],
        Ok(details(
            "IMG_2.ARW",
            2_000,
            StorageClass::DeepColdArchive,
            "e2",
            Some(RestoreState::Pending),
        ))
    ));
    let third = state.take_head_jobs();
    assert_eq!(third.len(), 1, "one slot freed");
    assert_eq!(third[0].key.as_str(), "IMG_4.ARW");

    assert!(state.apply_head(&first[1], Err(BrowseError::timeout())));
    assert_eq!(
        state.head_error(&bucket(), &ObjectKey::new("IMG_3.ARW").unwrap(), Some("e3")),
        Some("request timed out")
    );
    let fourth = state.take_head_jobs();
    assert_eq!(fourth.len(), 1, "the other slot freed");
    assert_eq!(fourth[0].key.as_str(), "IMG_5.ARW");

    for job in [&third[0], &fourth[0]] {
        let class = if job.key.as_str() == "IMG_5.ARW" {
            StorageClass::Archive
        } else {
            StorageClass::DeepColdArchive
        };
        assert!(state.apply_head(
            job,
            Ok(details(
                job.key.as_str(),
                1_000,
                class,
                job.etag.as_deref().unwrap(),
                None,
            ))
        ));
    }

    // All four list entries that lacked restore state are cached, and the
    // two entries that supplied restore state were never HEADed.
    state.schedule_visible_archive_heads(0..7);
    assert!(state.take_head_jobs().is_empty());
    assert!(state
        .head_details(&bucket(), &ObjectKey::new("IMG_2.ARW").unwrap(), Some("e2"))
        .is_some());
    assert!(state
        .head_details(&bucket(), &ObjectKey::new("IMG_6.ARW").unwrap(), None)
        .is_none());
    assert!(state
        .head_details(&bucket(), &ObjectKey::new("IMG_7.ARW").unwrap(), None)
        .is_none());
}

#[test]
fn selection_details_head_and_mutation_invalidation() {
    let mut state = startup();
    let root = FolderId::root(bucket());
    let root_job = state.ensure_folder_listing(&root).expect("job");
    let object = archive_entry("IMG_2.ARW", "e2");
    let key = object.key.clone();
    assert!(state.apply_list_page(&root_job, Ok(page(vec![object], &[], None))));
    let _ = state.open_folder(root.clone());
    state.select_row(&RowId::Object("IMG_2.ARW".to_owned()), SelectMode::Replace);

    assert!(
        state.request_selection_details(),
        "selection HEAD is allowed"
    );
    let job = state.take_head_jobs();
    assert_eq!(job.len(), 1);
    assert_eq!(job[0].reason, HeadReason::SelectionDetails);
    assert!(state.inspector().head_loading);

    assert!(state.apply_head(
        &job[0],
        Ok(details(
            "IMG_2.ARW",
            99_000,
            StorageClass::DeepColdArchive,
            "e2",
            Some(RestoreState::Unrestored),
        ))
    ));
    let inspector = state.inspector();
    assert_eq!(inspector.details_source, DetailsSource::Head);
    assert_eq!(inspector.crc64_xz.as_deref(), Some("0123456789abcdef"));
    assert_eq!(inspector.size, Some(99_000));
    assert_eq!(inspector.restore, Some(InspectorRestoreState::Unrestored));
    state.set_manifest_hint(
        &bucket(),
        &key,
        Some(ManifestHint {
            label: "Uploaded and verified".to_owned(),
        }),
    );
    assert_eq!(
        state.inspector().manifest_hint.expect("hint").label,
        "Uploaded and verified"
    );
    assert!(!state.request_selection_details(), "cached head is reused");

    state.invalidate_object(&bucket(), &key);
    assert!(state.head_details(&bucket(), &key, Some("e2")).is_none());
    assert!(state.request_selection_details());
    let refreshed = state.take_head_jobs();
    assert_eq!(refreshed.len(), 1);
    assert!(refreshed[0].reason == HeadReason::SelectionDetails);

    state.invalidate_folder(&root);
    assert!(!state.folder_loaded(&root));
    assert!(!state.apply_head(
        &refreshed[0],
        Ok(details(
            "IMG_2.ARW",
            1,
            StorageClass::DeepColdArchive,
            "e2",
            None
        ))
    ));
    let job = state.ensure_folder_listing(&root).expect("reload");
    assert!(state.apply_list_page(&job, Ok(page(vec![], &[], None))));
}

fn tree_row(state: &BrowserState, id: &TreeNodeId) -> TreeRow {
    state
        .tree_rows()
        .into_iter()
        .find(|row| &row.id == id)
        .expect("tree row")
}

/// Regression: clicking a collapsed bucket's label used to expand it (which
/// starts the root listing), drop that request, and then find nothing left to
/// send, so the bucket showed "Loading objects…" forever.
#[test]
fn clicking_a_bucket_label_returns_the_listing_it_starts() {
    let mut state = startup();
    state.set_connection_expanded(&connection(), true);
    let root = FolderId::root(bucket());
    let bucket_id = TreeNodeId::Bucket(bucket());
    assert!(state
        .open_tree_node(&tree_row(&state, &TreeNodeId::Connection(connection())))
        .is_none());

    let open = state
        .open_tree_node(&tree_row(&state, &bucket_id))
        .expect("bucket row opens a tab");
    let job = open.list.expect("the only root listing request");
    assert_eq!(job.folder, root);
    assert_eq!(state.active_folder(), Some(&root));
    assert!(tree_row(&state, &bucket_id).expanded);
    assert!(state.folder_loading(&root));

    assert!(state.apply_list_page(
        &job,
        Ok(page(vec![archive_entry("a.ARW", "e1")], &["RAW/"], None))
    ));
    assert!(!state.folder_loading(&root));
    assert!(!tree_row(&state, &bucket_id).loading);
    assert_eq!(state.rows().len(), 2);

    // A loaded bucket: a second click collapses it and needs no new request.
    let again = state
        .open_tree_node(&tree_row(&state, &bucket_id))
        .expect("bucket row opens a tab");
    assert_eq!(again.list, None);
    assert_eq!(again.tab, open.tab);
    assert!(!tree_row(&state, &bucket_id).expanded);
    assert!(!state.folder_loading(&root));
}

#[test]
fn clicking_a_folder_label_returns_the_listing_it_starts() {
    let mut state = startup();
    state.set_connection_expanded(&connection(), true);
    let root_job = state
        .set_bucket_expanded(&bucket(), true)
        .expect("root listing");
    assert!(state.apply_list_page(&root_job, Ok(page(vec![], &["RAW/"], None))));
    let raw = folder("RAW/");

    let open = state
        .open_tree_node(&tree_row(&state, &TreeNodeId::Folder(raw.clone())))
        .expect("folder row opens a tab");
    let job = open.list.expect("the only folder listing request");
    assert_eq!(job.folder, raw);
    assert_eq!(state.active_folder(), Some(&raw));
    assert!(state.folder_loading(&raw));

    assert!(state.apply_list_page(
        &job,
        Ok(page(vec![archive_entry("RAW/b.ARW", "e2")], &[], None))
    ));
    assert!(!state.folder_loading(&raw));
    assert_eq!(state.rows().len(), 1);
}
