mod support;

use std::fs;

use objport_core::{
    Engine, EngineConfig, ErrorKind, ObjectKey, ObjectStatus, ScanPlanner, SelectedFile,
    StorageHandle,
};

fn touch(root: &std::path::Path, relative: &str, contents: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn scans_only_configured_raw_extensions_and_builds_relative_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    touch(root, "a/shot.CR3", b"one");
    touch(root, "a/shot.txt", b"skip");
    touch(root, "b/nested/deep.NEF", b"two");
    touch(root, "b/nested/._sidecar.dng", b"skip");

    let planner = ScanPlanner::new(["cr3", "nef"]).unwrap();
    let plan = planner.scan(root, "library/raw").unwrap();

    let keys: Vec<_> = plan
        .entries
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    assert_eq!(
        keys,
        vec!["library/raw/a/shot.CR3", "library/raw/b/nested/deep.NEF"]
    );
    assert_eq!(plan.skipped_non_raw, 2);
    assert!(plan.entries.iter().all(|entry| entry.fingerprint.size > 0));
}

#[test]
fn empty_prefix_leaves_keys_root_relative() {
    let dir = tempfile::tempdir().unwrap();
    touch(dir.path(), "one/x.NEF", b"bytes");
    let planner = ScanPlanner::new(["NEF"]).unwrap();
    let plan = planner.scan(dir.path(), "").unwrap();
    assert_eq!(plan.entries[0].key.as_str(), "one/x.NEF");
}

#[test]
fn prefix_escape_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    touch(dir.path(), "x.NEF", b"bytes");
    let planner = ScanPlanner::new(["nef"]).unwrap();
    for prefix in ["../escape", "/absolute", "a/../b", "a//b"] {
        assert!(
            planner.scan(dir.path(), prefix).is_err(),
            "prefix {prefix:?}"
        );
    }
}

#[test]
fn symlinks_are_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    touch(root, "real.NEF", b"bytes");
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("real.NEF"), root.join("link.NEF")).unwrap();

    let planner = ScanPlanner::new(["nef"]).unwrap();
    let plan = planner.scan(root, "").unwrap();
    #[cfg(unix)]
    {
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].relative_path, "real.NEF");
        assert_eq!(plan.skipped_non_file, 1);
    }
    #[cfg(not(unix))]
    assert_eq!(plan.entries.len(), 2);
}

#[test]
fn invalid_extension_configuration_is_rejected() {
    assert!(ScanPlanner::new(Vec::<String>::new()).is_err());
    assert!(ScanPlanner::new(["c/r"]).is_err());
    assert!(ScanPlanner::new([""]).is_err());
    assert!(ScanPlanner::new(["dng"])
        .unwrap()
        .is_raw(std::path::Path::new("x.DNG")));
}

#[test]
fn missing_or_bad_roots_fail_closed() {
    let planner = ScanPlanner::new(["nef"]).unwrap();
    assert!(planner.scan("/definitely/not/here", "").is_err());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("regular.nef");
    fs::write(&file, b"x").unwrap();
    assert!(planner.scan(&file, "").is_err());
}

fn selected(root: &std::path::Path, relative: &str) -> SelectedFile {
    selected_named(root, relative, relative)
}

fn selected_named(root: &std::path::Path, relative: &str, destination: &str) -> SelectedFile {
    SelectedFile {
        absolute_path: root.join(relative),
        relative_path: destination.to_owned(),
    }
}

fn selected_engine(dir: &std::path::Path) -> (Engine, std::sync::Arc<support::FakeStorage>) {
    let fake = std::sync::Arc::new(support::FakeStorage::new());
    let storage: StorageHandle = fake.clone();
    let engine = Engine::open(
        storage,
        dir.join("manifest.sqlite"),
        EngineConfig::default(),
    )
    .unwrap();
    (engine, fake)
}

#[tokio::test]
async fn selected_files_register_extensionless_and_dotfiles_without_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("picked");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("README"), b"extensionless").unwrap();
    fs::write(root.join(".env"), b"dotfile").unwrap();
    fs::write(root.join("sibling.NEF"), b"not selected").unwrap();

    let (engine, fake) = selected_engine(dir.path());
    let files = vec![selected(&root, "README"), selected(&root, ".env")];
    let report = engine.scan_selected("library/raw", &files).unwrap();

    assert_eq!(report.discovered, 2);
    assert_eq!(report.registered, 2);
    assert_eq!(
        report
            .keys
            .iter()
            .map(|key| key.as_str())
            .collect::<Vec<_>>(),
        vec!["library/raw/.env", "library/raw/README"]
    );
    let sibling = ObjectKey::new("library/raw/sibling.NEF").unwrap();
    assert!(
        engine.snapshot_key(&sibling).unwrap().is_none(),
        "selecting one file must not register its siblings"
    );

    for (name, bytes) in [
        ("README", b"extensionless".as_slice()),
        (".env", b"dotfile"),
    ] {
        let key = ObjectKey::new(format!("library/raw/{name}")).unwrap();
        let snapshot = engine.snapshot_key(&key).unwrap().unwrap();
        assert_eq!(snapshot.status, ObjectStatus::Pending);
        assert_eq!(snapshot.source_path, root.join(name));
        assert_eq!(snapshot.fingerprint.size, bytes.len() as u64);

        let uploaded = engine.upload_key(&key).await.unwrap();
        assert_eq!(uploaded.status, ObjectStatus::Verified);
        assert_eq!(uploaded.sha256, Some(objport_core::Checksum::sha256(bytes)));
        let remote = fake.object(key.as_str()).unwrap();
        assert_eq!(remote.data, bytes);
        assert_eq!(
            remote.metadata.sha256,
            objport_core::Checksum::sha256(bytes)
        );
        assert!(remote.crc64_xz.is_some());
    }
}

#[cfg(unix)]
#[test]
fn selected_symlinks_are_rejected_and_never_registered() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("picked");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("real.bin"), b"bytes").unwrap();
    std::os::unix::fs::symlink(root.join("real.bin"), root.join("link.bin")).unwrap();

    let (engine, _) = selected_engine(dir.path());
    let error = engine
        .scan_selected("library/raw", &[selected(&root, "link.bin")])
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert!(error.to_string().contains("symlink"));
    assert!(engine
        .snapshot_key(&ObjectKey::new("library/raw/link.bin").unwrap())
        .unwrap()
        .is_none());
}

#[test]
fn selected_registration_rejects_duplicate_destinations_and_unsafe_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("picked");
    fs::create_dir_all(root.join("one")).unwrap();
    fs::create_dir_all(root.join("two")).unwrap();
    fs::write(root.join("one/a.bin"), b"one").unwrap();
    fs::write(root.join("two/b.bin"), b"two").unwrap();
    let (engine, _) = selected_engine(dir.path());

    let duplicate = vec![
        selected_named(&root.join("one"), "a.bin", "same.bin"),
        selected_named(&root.join("two"), "b.bin", "same.bin"),
    ];
    assert_eq!(
        engine
            .scan_selected("library", &duplicate)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(engine
        .snapshot_key(&ObjectKey::new("library/same.bin").unwrap())
        .unwrap()
        .is_none());

    let unsafe_path = SelectedFile {
        absolute_path: root.join("one/a.bin"),
        relative_path: "../escape.bin".into(),
    };
    assert_eq!(
        engine
            .scan_selected("library", &[unsafe_path])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
}

#[tokio::test]
async fn selected_extensionless_upload_skips_an_existing_foreign_object() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("picked");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("README"), b"new bytes").unwrap();

    let (engine, fake) = selected_engine(dir.path());
    let key = ObjectKey::new("library/raw/README").unwrap();
    engine
        .scan_selected("library/raw", &[selected(&root, "README")])
        .unwrap();
    fake.inject_completed_object(
        &key,
        "foreign-attempt",
        b"existing bytes",
        objport_core::StorageClass::Standard,
    );

    let error = engine.upload_key(&key).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SkippedRemoteExisting);
    assert_eq!(fake.object(key.as_str()).unwrap().data, b"existing bytes");
    assert_eq!(
        engine.snapshot_key(&key).unwrap().unwrap().status,
        objport_core::ObjectStatus::SkippedRemoteExisting,
        "a selected file whose remote key exists is skipped, never Failed"
    );
}
