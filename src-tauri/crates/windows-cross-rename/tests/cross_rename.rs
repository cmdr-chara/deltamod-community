#![cfg(windows)]

use deltamod_windows_cross_rename::rename_across_directories_noreplace;
use std::{ffi::OsStr, fs, path::PathBuf};

fn scratch() -> PathBuf {
    let unique = format!(
        "deltamod-cross-rename-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let path = std::env::temp_dir().join(unique);
    fs::create_dir(&path).unwrap();
    path
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> (Scratch, PathBuf) {
    let path = scratch();
    (Scratch(path.clone()), path)
}

#[test]
fn moves_a_regular_file_across_directories() {
    let (_cleanup, dir_path) = tempdir();
    let dir = dir_path.as_path();
    let source = dir.join("source");
    let target = dir.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("work"), b"payload").unwrap();
    rename_across_directories_noreplace(
        &source,
        OsStr::new("work"),
        &target,
        OsStr::new("moved"),
        Some(false),
    )
    .unwrap();
    assert!(!source.join("work").exists());
    assert_eq!(fs::read(target.join("moved")).unwrap(), b"payload");
}

#[test]
fn moves_a_directory_across_directories() {
    let (_cleanup, dir_path) = tempdir();
    let dir = dir_path.as_path();
    let source = dir.join("source");
    let target = dir.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::create_dir(source.join("tree")).unwrap();
    fs::write(source.join("tree/nested"), b"payload").unwrap();
    rename_across_directories_noreplace(
        &source,
        OsStr::new("tree"),
        &target,
        OsStr::new("tree"),
        Some(true),
    )
    .unwrap();
    assert!(!source.join("tree").exists());
    assert_eq!(fs::read(target.join("tree/nested")).unwrap(), b"payload");
}

#[test]
fn never_replaces_an_existing_destination() {
    let (_cleanup, dir_path) = tempdir();
    let dir = dir_path.as_path();
    let source = dir.join("source");
    let target = dir.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("work"), b"incoming").unwrap();
    fs::write(target.join("work"), b"preserved").unwrap();
    assert!(rename_across_directories_noreplace(
        &source,
        OsStr::new("work"),
        &target,
        OsStr::new("work"),
        Some(false),
    )
    .is_err());
    assert_eq!(fs::read(target.join("work")).unwrap(), b"preserved");
    assert_eq!(fs::read(source.join("work")).unwrap(), b"incoming");
}

#[test]
fn refuses_reparse_points_fail_closed() {
    let (_cleanup, dir_path) = tempdir();
    let dir = dir_path.as_path();
    let source = dir.join("source");
    let target = dir.join("target");
    let outside = dir.join("outside");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::create_dir(&outside).unwrap();
    // Symlink creation can require privileges; skip the assertion when the
    // environment cannot create one rather than weakening the check.
    if std::os::windows::fs::symlink_dir(&outside, source.join("link")).is_ok() {
        assert!(rename_across_directories_noreplace(
            &source,
            OsStr::new("link"),
            &target,
            OsStr::new("link"),
            None,
        )
        .is_err());
        assert!(source.join("link").exists());
    }
}

#[test]
fn refuses_reserved_or_escaping_names() {
    let (_cleanup, dir_path) = tempdir();
    let dir = dir_path.as_path();
    let source = dir.join("source");
    let target = dir.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("work"), b"payload").unwrap();
    for name in ["..", ".", "a\\b", "a/b", "a:b"] {
        assert!(rename_across_directories_noreplace(
            &source,
            OsStr::new("work"),
            &target,
            OsStr::new(name),
            Some(false),
        )
        .is_err());
    }
    assert!(source.join("work").exists());
}

#[test]
fn fails_closed_when_source_is_missing() {
    let (_cleanup, dir_path) = tempdir();
    let dir = dir_path.as_path();
    let source = dir.join("source");
    let target = dir.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    assert!(rename_across_directories_noreplace(
        &source,
        OsStr::new("missing"),
        &target,
        OsStr::new("moved"),
        None,
    )
    .is_err());
}
