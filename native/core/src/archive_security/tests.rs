use super::*;
use std::fs;
use std::path::PathBuf;

fn entry(name: &str, size: i128, attributes: &str) -> ArchiveEntry {
    ArchiveEntry::new(name, size, attributes)
}

#[test]
fn accepts_a_bounded_inventory() {
    let inventory = validate_archive_entries(
        &[
            entry("mod/meta.toml", 100, "A"),
            entry("mod/data/file.bin", 900, "A"),
        ],
        ArchiveLimits::default(),
    )
    .unwrap();
    assert_eq!(
        inventory,
        ArchiveInventory {
            file_count: 2,
            expanded_bytes: 1000
        }
    );
}

#[test]
fn returns_stable_codes_for_inventory_failures() {
    let cases = [
        (vec![], UnsafeArchiveError::Empty),
        (
            vec![entry("../outside", 1, "A")],
            UnsafeArchiveError::UnsafePath,
        ),
        (
            vec![entry("linked", 1, "lrwxrwxrwx")],
            UnsafeArchiveError::LinkBlocked,
        ),
        (
            vec![entry("linked", 1, "symbolic link")],
            UnsafeArchiveError::LinkBlocked,
        ),
        (
            vec![entry("linked", 1, "HARD LINK")],
            UnsafeArchiveError::LinkBlocked,
        ),
        (
            vec![entry("linked", 1, "reparse point")],
            UnsafeArchiveError::LinkBlocked,
        ),
        (vec![entry("bad", -1, "A")], UnsafeArchiveError::InvalidSize),
        (
            vec![entry("bad", i128::MAX, "A")],
            UnsafeArchiveError::InvalidSize,
        ),
    ];
    for (entries, expected) in cases {
        let error = validate_archive_entries(&entries, ArchiveLimits::default()).unwrap_err();
        assert_eq!(error, expected);
        assert!(error.code().starts_with("ARCHIVE_"));
    }
}

#[test]
fn enforces_file_size_and_depth_limits() {
    let mut limits = ArchiveLimits {
        max_files: 1,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_archive_entries(&[entry("one", 1, "A"), entry("two", 1, "A")], limits),
        Err(UnsafeArchiveError::FileLimit)
    );
    limits = ArchiveLimits {
        max_expanded_bytes: 10,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_archive_entries(&[entry("large", 11, "A")], limits),
        Err(UnsafeArchiveError::SizeLimit)
    );
    limits = ArchiveLimits {
        max_expanded_bytes: u64::MAX,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_archive_entries(
            &[
                entry("one", i128::from(u64::MAX), "A"),
                entry("two", 1, "A")
            ],
            limits
        ),
        Err(UnsafeArchiveError::InvalidSize)
    );
    limits = ArchiveLimits {
        max_depth: 2,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_archive_entries(&[entry("one/two/three", 1, "A")], limits),
        Err(UnsafeArchiveError::NestingLimit)
    );
    limits = ArchiveLimits {
        max_files: 0,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_archive_entries(&[entry("one", 1, "A")], limits),
        Err(UnsafeArchiveError::FileLimit)
    );
}

#[test]
fn rejects_invalid_signed_limits_before_validation() {
    assert_eq!(
        ArchiveLimits::try_from_signed(-1, 1, 1, 1),
        Err(UnsafeArchiveError::InvalidLimit)
    );
    assert_eq!(
        ArchiveLimits::try_from_signed(1, i128::MAX, 1, 1),
        Err(UnsafeArchiveError::InvalidLimit)
    );
    assert_eq!(
        UnsafeArchiveError::InvalidLimit.code(),
        "ARCHIVE_INVALID_LIMIT"
    );
}

#[test]
fn duplicate_case_behavior_is_selectable() {
    let entries = [entry("Mod/File", 1, "A"), entry("mod/file", 1, "A")];
    assert!(validate_archive_entries_with_case(
        &entries,
        ArchiveLimits::default(),
        CaseSensitivity::Sensitive
    )
    .is_ok());
    assert_eq!(
        validate_archive_entries_with_case(
            &entries,
            ArchiveLimits::default(),
            CaseSensitivity::Insensitive
        ),
        Err(UnsafeArchiveError::DuplicatePath)
    );
    let aliases = [entry("mod//file", 1, "A"), entry("mod/./file", 1, "A")];
    assert_eq!(
        validate_archive_entries_with_case(
            &aliases,
            ArchiveLimits::default(),
            CaseSensitivity::Sensitive
        ),
        Err(UnsafeArchiveError::DuplicatePath)
    );
    let trailing_separator = [entry("mod/file", 1, "A"), entry("mod/file/", 1, "A")];
    assert_eq!(
        validate_archive_entries_with_case(
            &trailing_separator,
            ArchiveLimits::default(),
            CaseSensitivity::Sensitive
        ),
        Err(UnsafeArchiveError::DuplicatePath)
    );
}

#[test]
fn rejects_root_and_encoded_paths() {
    for name in [
        ".",
        "./",
        "/",
        "C:\\outside",
        "\\\\server\\share",
        "%252e%252e%252foutside",
        "%zz",
    ] {
        assert_eq!(
            validate_archive_entries(&[entry(name, 1, "A")], ArchiveLimits::default()),
            Err(UnsafeArchiveError::UnsafePath),
            "{name:?}"
        );
    }
}

#[test]
fn validates_an_extracted_tree_and_enforces_limits() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("nested")).unwrap();
    fs::write(directory.path().join("one"), b"123").unwrap();
    fs::write(directory.path().join("nested/two"), b"4567").unwrap();
    assert_eq!(
        validate_extracted_tree(directory.path(), ArchiveLimits::default()).unwrap(),
        ArchiveInventory {
            file_count: 2,
            expanded_bytes: 7,
        }
    );

    let limits = ArchiveLimits {
        max_files: 1,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_extracted_tree(directory.path(), limits)
            .unwrap_err()
            .code(),
        "ARCHIVE_FILE_LIMIT"
    );
    let limits = ArchiveLimits {
        max_expanded_bytes: 6,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_extracted_tree(directory.path(), limits)
            .unwrap_err()
            .code(),
        "ARCHIVE_SIZE_LIMIT"
    );
    let limits = ArchiveLimits {
        max_depth: 0,
        ..ArchiveLimits::default()
    };
    assert_eq!(
        validate_extracted_tree(directory.path(), limits)
            .unwrap_err()
            .code(),
        "ARCHIVE_NESTING_LIMIT"
    );
}

#[test]
fn rejects_hard_links_and_non_directories() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    fs::write(&source, b"data").unwrap();
    fs::hard_link(&source, directory.path().join("second")).unwrap();
    assert_eq!(
        validate_extracted_tree(directory.path(), ArchiveLimits::default())
            .unwrap_err()
            .code(),
        "ARCHIVE_LINK_BLOCKED"
    );
    assert_eq!(
        validate_extracted_tree(&source, ArchiveLimits::default())
            .unwrap_err()
            .code(),
        "ARCHIVE_ENTRY_TYPE"
    );
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_and_unsupported_entries() {
    use std::os::unix::fs::{symlink, FileTypeExt};

    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), directory.path().join("escape")).unwrap();
    assert_eq!(
        validate_extracted_tree(directory.path(), ArchiveLimits::default())
            .unwrap_err()
            .code(),
        "ARCHIVE_LINK_BLOCKED"
    );
    fs::remove_file(directory.path().join("escape")).unwrap();

    let fifo = directory.path().join("fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    assert_eq!(
        validate_extracted_tree(directory.path(), ArchiveLimits::default())
            .unwrap_err()
            .code(),
        "ARCHIVE_ENTRY_TYPE"
    );
}

#[cfg(windows)]
#[test]
fn rejects_windows_junctions() {
    let directory = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let junction = directory.path().join("junction");
    let status = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&junction)
        .arg(outside.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        validate_extracted_tree(directory.path(), ArchiveLimits::default())
            .unwrap_err()
            .code(),
        "ARCHIVE_LINK_BLOCKED"
    );
}

#[test]
fn distinguishes_io_failures() {
    let missing = PathBuf::from("definitely-missing-extracted-tree");
    assert_eq!(
        validate_extracted_tree(&missing, ArchiveLimits::default())
            .unwrap_err()
            .code(),
        "ARCHIVE_IO_ERROR"
    );
}
