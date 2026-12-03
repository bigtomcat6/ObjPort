mod support;

use std::collections::BTreeMap;
use std::fs;

use objport_core::{ErrorKind, ScanPlanner};

fn touch(root: &std::path::Path, relative: &str, contents: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn two_raw_files_mapping_to_one_key_fail_closed() {
    use objport_core::{FileFingerprint, ObjectKey, ScanEntry, ScanPlan};

    let planner = ScanPlanner::new(["nef"]).unwrap();
    let key = ObjectKey::new("raw/a.NEF").unwrap();
    let plan = ScanPlan {
        root: "/tmp".into(),
        prefix: "raw".into(),
        entries: vec![
            ScanEntry {
                absolute_path: "/tmp/x/a.NEF".into(),
                relative_path: "x/a.NEF".into(),
                key: key.clone(),
                fingerprint: FileFingerprint {
                    size: 1,
                    modified_unix_millis: 1,
                },
            },
            ScanEntry {
                absolute_path: "/tmp/y/a.NEF".into(),
                relative_path: "y/a.NEF".into(),
                key,
                fingerprint: FileFingerprint {
                    size: 1,
                    modified_unix_millis: 1,
                },
            },
        ],
        skipped_non_file: 0,
        skipped_non_raw: 0,
    };
    let error = planner.unique_by_key(&plan).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
}

#[tokio::test]
async fn rescan_refreshes_pending_sources_but_not_verified_ones() {
    use objport_core::ObjectStatus;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("source");
    fs::create_dir_all(&root).unwrap();
    touch(&root, "a.NEF", b"one");
    touch(&root, "b.NEF", b"two");
    let fake = std::sync::Arc::new(support::FakeStorage::new());
    let storage: objport_core::StorageHandle = fake.clone();
    let engine = objport_core::Engine::open(
        storage,
        dir.path().join("m.sqlite"),
        objport_core::EngineConfig::default(),
    )
    .unwrap();
    let planner = ScanPlanner::new(["nef"]).unwrap();
    let keys = engine.scan(&planner, &root, "raw").unwrap().keys;
    assert_eq!(keys.len(), 2);

    engine.upload_key(&keys[0]).await.unwrap();
    let verified_before = engine.snapshot_key(&keys[0]).unwrap().unwrap();

    // Both files change, but only the pending one may adopt the new identity.
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    for name in ["a.NEF", "b.NEF"] {
        let path = root.join(name);
        fs::write(&path, format!("changed-{name}")).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(later)).unwrap();
    }
    let report = engine.scan(&planner, &root, "raw").unwrap();
    assert!(report.keys.is_empty());
    assert_eq!(report.refreshed, 1);

    let verified_after = engine.snapshot_key(&keys[0]).unwrap().unwrap();
    assert_eq!(verified_after.status, ObjectStatus::Verified);
    assert_eq!(verified_after.fingerprint, verified_before.fingerprint);
    let pending = engine.snapshot_key(&keys[1]).unwrap().unwrap();
    assert_eq!(pending.status, ObjectStatus::Pending);
    assert_eq!(pending.fingerprint.size, "changed-b.NEF".len() as u64);

    let report = engine.upload_key(&keys[1]).await.unwrap();
    assert_eq!(report.status, ObjectStatus::Verified);
    assert_eq!(
        fake.object(keys[1].as_str()).unwrap().data,
        b"changed-b.NEF".to_vec()
    );
}

#[test]
fn emitted_maps_are_sorted_by_key() {
    let dir = tempfile::tempdir().unwrap();
    touch(dir.path(), "z.NEF", b"z");
    touch(dir.path(), "a.NEF", b"a");
    touch(dir.path(), "m/b.NEF", b"b");
    let planner = ScanPlanner::new(["nef"]).unwrap();
    let plan = planner.scan(dir.path(), "raw").unwrap();
    let keys: Vec<_> = plan
        .entries
        .iter()
        .map(|entry| entry.key.to_string())
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    let map: BTreeMap<_, _> = planner.unique_by_key(&plan).unwrap();
    assert_eq!(map.len(), 3);
}
