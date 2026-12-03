use std::fs;

use objport_core::ScanPlanner;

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
