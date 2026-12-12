use super::*;
use tempfile::tempdir;

#[test]
fn copies_and_reports_progress() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    let staging = root.path().join(".destination.importing-test");
    fs::create_dir(&source).unwrap();
    fs::create_dir(source.join("nested")).unwrap();
    fs::write(source.join("nested/file"), b"content").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let mut progress = Vec::new();
    copy_directory_staged(
        &inventory,
        &destination,
        &staging,
        3,
        |completed, relative| {
            progress.push((completed, relative.to_owned()));
            Ok(())
        },
        || Ok(()),
        || false,
    )
    .unwrap();
    assert_eq!(
        fs::read(destination.join("nested/file")).unwrap(),
        b"content"
    );
    assert_eq!(progress.last().unwrap().0, 7);
    assert!(!staging.exists());
}

#[cfg(unix)]
#[test]
fn staged_files_are_private_while_copying() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    let staging = root.path().join(".destination.importing-test");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"content").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let mut observed_modes = Vec::new();

    copy_directory_staged(
        &inventory,
        &destination,
        &staging,
        1,
        |_, relative| {
            observed_modes.push(
                fs::metadata(staging.join(relative))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
            );
            Ok(())
        },
        || Ok(()),
        || false,
    )
    .unwrap();

    assert!(!observed_modes.is_empty());
    assert!(observed_modes.iter().all(|mode| *mode == 0o600));
}

#[test]
fn failed_open_preserves_existing_copy_target() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"content").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let entry = inventory
        .entries
        .iter()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap();
    let target = root.path().join("occupied");
    fs::write(&target, b"preexisting").unwrap();
    let mut buffer = vec![0_u8; 1024];
    let mut progress = |_: u64, _: &str| Ok(());
    let cancelled = || false;

    assert!(matches!(
        copy_one_file(
            &inventory,
            entry,
            &target,
            0,
            &mut progress,
            &cancelled,
            &mut buffer,
        ),
        Err(StagedCopyError::CopyFailed(_))
    ));
    assert_eq!(fs::read(&target).unwrap(), b"preexisting");
}

#[test]
fn failed_copy_removes_output_created_by_the_attempt() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"content").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let entry = inventory
        .entries
        .iter()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap();
    let target = root.path().join("partial");
    let mut buffer = vec![0_u8; 1024];
    let mut progress = |_: u64, _: &str| {
        Err(StagedCopyError::CopyFailed(io::Error::other(
            "injected progress failure",
        )))
    };
    let cancelled = || false;

    assert!(matches!(
        copy_one_file(
            &inventory,
            entry,
            &target,
            0,
            &mut progress,
            &cancelled,
            &mut buffer,
        ),
        Err(StagedCopyError::CopyFailed(_))
    ));
    assert!(!target.exists());
}

#[cfg(unix)]
#[test]
fn copy_retry_classification_matches_node_fallback() {
    for raw in [5, 16, 1, 13] {
        assert!(retryable_copy_error(&StagedCopyError::CopyFailed(
            io::Error::from_raw_os_error(raw)
        )));
    }
    for raw in [2, 17, 28, 22] {
        assert!(!retryable_copy_error(&StagedCopyError::CopyFailed(
            io::Error::from_raw_os_error(raw)
        )));
    }
    assert!(!retryable_copy_error(&StagedCopyError::SourceChanged));
    assert!(!retryable_copy_error(&StagedCopyError::CopyFailed(
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "without an operating-system error"
        )
    )));
}

#[test]
fn rejects_existing_destination_and_staging() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let destination = root.path().join("destination");
    fs::write(&destination, b"existing").unwrap();
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &destination,
            &root.path().join("stage"),
            1,
            |_, _| Ok(()),
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::DestinationExists)
    ));
}

#[test]
fn cancellation_removes_staging() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), vec![1_u8; 1024]).unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let destination = root.path().join("destination");
    let staging = root.path().join("stage");
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &destination,
            &staging,
            1,
            |_, _| Err(StagedCopyError::Cancelled),
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::Cancelled)
    ));
    assert!(!staging.exists());
    assert!(!destination.exists());
}

#[test]
fn detects_source_mutation_after_inventory() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"before").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    fs::write(source.join("file"), b"changed-size").unwrap();
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &root.path().join("destination"),
            &root.path().join("stage"),
            1,
            |_, _| Ok(()),
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::SourceChanged)
    ));
}

#[cfg(unix)]
#[test]
fn detects_source_mutation_during_copy() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    let source_file = source.join("file");
    fs::write(&source_file, vec![1_u8; 2 * 1024 * 1024]).unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let destination = root.path().join("destination");
    let staging = root.path().join("stage");
    let mut mutated = false;
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &destination,
            &staging,
            1,
            |_, _| {
                if !mutated {
                    mutated = true;
                    let mut file = OpenOptions::new().append(true).open(&source_file).unwrap();
                    file.write_all(b"changed").unwrap();
                }
                Ok(())
            },
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::SourceChanged)
    ));
    assert!(mutated);
    assert!(!staging.exists());
    assert!(!destination.exists());
}

#[test]
fn detects_source_entry_added_after_inventory() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("first"), b"content").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    fs::write(source.join("added"), b"content").unwrap();
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &root.path().join("destination"),
            &root.path().join("stage"),
            1,
            |_, _| Ok(()),
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::SourceChanged)
    ));
}

#[test]
fn rejects_hardlink_created_after_inventory() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"content").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    fs::hard_link(source.join("file"), root.path().join("outside-link")).unwrap();
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &root.path().join("destination"),
            &root.path().join("stage"),
            1,
            |_, _| Ok(()),
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::SourceChanged)
    ));
}

#[test]
fn rejects_hardlinks() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("one"), b"data").unwrap();
    fs::hard_link(source.join("one"), source.join("two")).unwrap();
    assert!(matches!(
        inspect_source_tree(&source),
        Err(StagedCopyError::SourceLinkBlocked)
    ));
}

#[test]
fn rejects_protocol_count_and_size_overflow() {
    assert!(matches!(
        checked_file_totals(JS_MAX_SAFE_INTEGER, 0, 0),
        Err(StagedCopyError::SourceOverflow)
    ));
    assert!(matches!(
        checked_file_totals(0, JS_MAX_SAFE_INTEGER, 1),
        Err(StagedCopyError::SourceOverflow)
    ));
}

#[cfg(windows)]
#[test]
fn rejects_windows_junction_entries() {
    let source = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let junction = source.path().join("junction");
    let status = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&junction)
        .arg(outside.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(matches!(
        inspect_source_tree(source.path()),
        Err(StagedCopyError::SourceLinkBlocked)
    ));
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_and_dangling_destination_links() {
    use std::os::unix::fs::symlink;
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    symlink(root.path(), source.join("link")).unwrap();
    assert!(matches!(
        inspect_source_tree(&source),
        Err(StagedCopyError::SourceLinkBlocked)
    ));
    fs::remove_file(source.join("link")).unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let destination = root.path().join("destination");
    symlink(root.path().join("missing"), &destination).unwrap();
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &destination,
            &root.path().join("stage"),
            1,
            |_, _| Ok(()),
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::DestinationExists)
    ));
}

#[cfg(unix)]
#[test]
fn rejects_source_root_symlinks() {
    use std::os::unix::fs::symlink;
    let root = tempdir().unwrap();
    let source = root.path().join("source-link");
    symlink(root.path(), &source).unwrap();
    assert!(matches!(
        inspect_source_tree(&source),
        Err(StagedCopyError::SourceNotDirectory)
    ));
}
#[cfg(unix)]
#[test]
fn game_copy_preserves_executable_bits_but_not_privileges() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    let runner = source.join("Game.app/Contents/MacOS/runner");
    fs::create_dir_all(runner.parent().unwrap()).unwrap();
    fs::write(&runner, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o6755)).unwrap();
    fs::write(source.join("data.win"), b"original").unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    let destination = root.path().join("copy");
    copy_directory_staged(
        &inventory,
        &destination,
        &root.path().join("stage"),
        1,
        |_, _| Ok(()),
        || Ok(()),
        || false,
    )
    .unwrap();
    let copied = destination.join("Game.app/Contents/MacOS/runner");
    assert_eq!(
        fs::metadata(&copied).unwrap().permissions().mode() & 0o7777,
        0o711
    );
    assert_eq!(
        fs::metadata(destination.join("data.win"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(std::process::Command::new(copied)
        .status()
        .unwrap()
        .success());
}

#[cfg(unix)]
#[test]
fn changing_executable_permissions_invalidates_the_copy_inventory() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    let runner = source.join("runner");
    fs::write(&runner, b"runner").unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
    let inventory = inspect_source_tree(&source).unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o644)).unwrap();
    let destination = root.path().join("copy");
    assert!(matches!(
        copy_directory_staged(
            &inventory,
            &destination,
            &root.path().join("stage"),
            1,
            |_, _| Ok(()),
            || Ok(()),
            || false
        ),
        Err(StagedCopyError::SourceChanged)
    ));
    assert!(!destination.exists());
}
