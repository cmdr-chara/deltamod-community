use super::*;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[test]
fn remove_operations_omit_backup_and_legacy_null_is_accepted() {
    let operation = Operation {
        kind: "remove".into(),
        target: "data.win".into(),
        backup: None,
        state: "applied".into(),
    };
    let encoded = serde_json::to_value(&operation).unwrap();
    assert!(encoded.get("backup").is_none());

    let missing = serde_json::json!({
        "type": "remove",
        "target": "data.win",
        "state": "applied"
    });
    assert!(serde_json::from_value::<Operation>(missing).is_ok());
    let explicit_null = serde_json::json!({
        "type": "remove",
        "target": "data.win",
        "backup": null,
        "state": "applied"
    });
    assert_eq!(
        serde_json::from_value::<Operation>(explicit_null)
            .unwrap()
            .backup,
        None
    );
}

#[test]
fn written_journals_match_node_pretty_json_shape() {
    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join("journal.json");
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: Some("2025-12-29T09:20:00.299Z".into()),
        completed_at: None,
        operations: vec![Operation {
            kind: "restore".into(),
            target: "data.win".into(),
            backup: Some("data.win".into()),
            state: "applied".into(),
        }],
    };
    write_journal(&journal_path, &journal).unwrap();
    assert_eq!(
        fs::read_to_string(&journal_path).unwrap(),
        concat!(
            "{\n",
            "  \"schemaVersion\": 1,\n",
            "  \"transactionId\": \"1-1\",\n",
            "  \"state\": \"patching\",\n",
            "  \"startedAt\": \"2025-12-29T09:20:00.299Z\",\n",
            "  \"operations\": [\n",
            "    {\n",
            "      \"type\": \"restore\",\n",
            "      \"target\": \"data.win\",\n",
            "      \"backup\": \"data.win\",\n",
            "      \"state\": \"applied\"\n",
            "    }\n",
            "  ]\n",
            "}\n"
        )
    );
}

#[test]
fn transaction_ids_require_digits_on_both_sides() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };
    assert!(validate(&journal, root.path()).is_ok());
    for invalid in ["-", "1-", "-1", "1--1", "a-1", "1-a", "1_1"] {
        journal.transaction_id = invalid.into();
        assert!(
            matches!(
                validate(&journal, root.path()),
                Err(TransactionError::Invalid)
            ),
            "{invalid}"
        );
    }
}

#[test]
fn journal_paths_reject_encoded_and_backslash_traversal() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };
    for target in [
        "../outside",
        r"data\..\outside",
        "%252e%252e%252foutside",
        "/absolute",
        r"\\device",
        "C:drive-relative",
        ".",
    ] {
        journal.operations = vec![Operation {
            kind: "remove".into(),
            target: target.into(),
            backup: None,
            state: "applied".into(),
        }];
        assert!(
            matches!(
                validate(&journal, root.path()),
                Err(TransactionError::Invalid)
            ),
            "{target}"
        );
    }
}

#[cfg(unix)]
#[test]
fn deep_target_and_backup_reject_symlinked_ancestors_that_escape() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let outside = root.path().join("outside");
    fs::create_dir_all(game.join("data")).unwrap();
    fs::create_dir_all(outside.join("nested")).unwrap();
    std::os::unix::fs::symlink(&outside, game.join("linked")).unwrap();

    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: vec![Operation {
            kind: "restore".into(),
            target: "linked/nested/target.txt".into(),
            backup: Some("linked/nested/target.txt".into()),
            state: "pending".into(),
        }],
    };
    assert!(matches!(
        validate(&journal, &game),
        Err(TransactionError::Invalid)
    ));

    let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
    fs::create_dir_all(&backup_root).unwrap();
    std::os::unix::fs::symlink(&outside, backup_root.join("linked")).unwrap();
    let backup_escape = Journal {
        operations: vec![Operation {
            kind: "restore".into(),
            target: "data/target.txt".into(),
            backup: Some("linked/nested/target.txt".into()),
            state: "pending".into(),
        }],
        ..journal
    };
    assert!(matches!(
        validate(&backup_escape, &game),
        Err(TransactionError::Invalid)
    ));
}

#[cfg(unix)]
#[test]
fn deep_target_allows_symlinked_ancestor_that_stays_inside_the_game() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir_all(game.join("real/nested")).unwrap();
    std::os::unix::fs::symlink(game.join("real"), game.join("linked")).unwrap();
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: vec![Operation {
            kind: "restore".into(),
            target: "linked/nested/target.txt".into(),
            backup: Some("linked/nested/target.txt".into()),
            state: "pending".into(),
        }],
    };
    assert!(validate(&journal, &game).is_ok());
}

#[test]
fn backup_records_normalized_relative_paths() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir_all(game.join("data")).unwrap();
    fs::write(game.join("data/target.txt"), b"original").unwrap();
    let journal_path = game.join(".deltamod-community-patch-journal.json");
    let mut journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };

    backup(&game, &journal_path, &mut journal, "data%2ftarget.txt").unwrap();

    assert_eq!(journal.operations.len(), 1);
    assert_eq!(journal.operations[0].target, "data/target.txt");
    assert_eq!(
        journal.operations[0].backup.as_deref(),
        Some("data/target.txt")
    );
    assert!(!game.join("data/target.txt").exists());
    let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
    assert_eq!(
        fs::read(backup_root.join("data/target.txt")).unwrap(),
        b"original"
    );
    assert!(!game.join("data%2ftarget.txt").exists());

    restore(&game, &journal_path, &mut journal).unwrap();
    assert_eq!(fs::read(game.join("data/target.txt")).unwrap(), b"original");
}

#[test]
fn absent_journal_timestamps_are_omitted_and_legacy_null_is_accepted() {
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };
    let encoded = serde_json::to_value(&journal).unwrap();
    assert!(encoded.get("startedAt").is_none());
    assert!(encoded.get("completedAt").is_none());

    let explicit_null = serde_json::json!({
        "schemaVersion": 1,
        "transactionId": "1-1",
        "state": "patching",
        "startedAt": null,
        "completedAt": null,
        "operations": []
    });
    assert!(serde_json::from_value::<Journal>(explicit_null).is_ok());
}

#[test]
fn backup_creates_missing_target_parents_for_new_files() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir_all(&game).unwrap();
    let journal_path = game.join(".deltamod-community-patch-journal.json");
    let mut journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };

    backup(
        &game,
        &journal_path,
        &mut journal,
        "data/nested/created.txt",
    )
    .unwrap();

    assert!(game.join("data/nested").is_dir());
    assert_eq!(journal.operations.len(), 1);
    assert_eq!(journal.operations[0].kind, "remove");
    assert_eq!(journal.operations[0].target, "data/nested/created.txt");
}

#[cfg(unix)]
#[test]
fn backup_parent_creation_rejects_symlink_escape_before_creating_directories() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let outside = root.path().join("outside");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, game.join("linked")).unwrap();
    let journal_path = game.join(".deltamod-community-patch-journal.json");
    let mut journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };

    assert!(matches!(
        backup(
            &game,
            &journal_path,
            &mut journal,
            "linked/newdir/created.txt",
        ),
        Err(TransactionError::Invalid)
    ));
    assert!(!outside.join("newdir").exists());
    assert!(journal.operations.is_empty());
}

#[test]
fn restore_removes_the_empty_backup_parent() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir_all(&game).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    let journal_path = game.join(".deltamod-community-patch-journal.json");
    let mut journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };

    backup(&game, &journal_path, &mut journal, "data.win").unwrap();
    restore(&game, &journal_path, &mut journal).unwrap();

    assert!(!game.join(".deltamod-community-patch-backups").exists());
}

#[test]
fn missing_primary_recovers_from_backup_and_restores() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path();
    let journal_path = game.join(".deltamod-community-patch-journal.json");
    let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
    fs::create_dir_all(&backup_root).unwrap();
    fs::write(game.join("data.win"), b"patched").unwrap();
    fs::write(backup_root.join("data.win"), b"original").unwrap();

    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patched".into(),
        started_at: None,
        completed_at: None,
        operations: vec![Operation {
            kind: "restore".into(),
            target: "data.win".into(),
            backup: Some("data.win".into()),
            state: "applied".into(),
        }],
    };
    write_journal(&journal_path, &journal).unwrap();

    let fallback = journal_backup_path(&journal_path);
    fs::rename(&journal_path, &fallback).unwrap();
    assert!(!journal_path.exists());
    assert!(fallback.exists());

    let mut recovered = load_journal(&journal_path).unwrap().unwrap();
    assert!(journal_path.exists());
    assert!(!fallback.exists());
    restore(game, &journal_path, &mut recovered).unwrap();

    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
    assert!(!journal_path.exists());
    assert!(!journal_backup_path(&journal_path).exists());
}

#[cfg(unix)]
#[test]
fn pending_linked_backup_is_invalid_not_missing() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path();
    let journal_path = game.join(".deltamod-community-patch-journal.json");
    let backup_root = game.join(".deltamod-community-patch-backups").join("1-1");
    fs::create_dir_all(&backup_root).unwrap();
    std::os::unix::fs::symlink(game.join("missing-target"), backup_root.join("data.win")).unwrap();

    let mut journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: vec![Operation {
            kind: "restore".into(),
            target: "data.win".into(),
            backup: Some("data.win".into()),
            state: "pending".into(),
        }],
    };

    let error = restore(game, &journal_path, &mut journal).unwrap_err();
    assert!(matches!(error, TransactionError::Invalid));
    assert_eq!(journal.operations.len(), 1);
    assert!(fs::symlink_metadata(backup_root.join("data.win"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[cfg(unix)]
#[test]
fn linked_journal_files_are_not_promoted_or_replaced_during_write() {
    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join(".deltamod-community-patch-journal.json");
    let backup = journal_backup_path(&journal_path);
    let outside = root.path().join("outside.json");
    fs::write(&outside, b"outside").unwrap();
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };

    std::os::unix::fs::symlink(&outside, &backup).unwrap();
    assert!(matches!(
        write_journal(&journal_path, &journal),
        Err(TransactionError::Invalid)
    ));
    assert!(fs::symlink_metadata(&backup)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!journal_path.exists());
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
    fs::remove_file(&backup).unwrap();
    fs::remove_file(journal_path.with_extension("json.tmp")).unwrap();

    std::os::unix::fs::symlink(&outside, &journal_path).unwrap();
    assert!(matches!(
        write_journal(&journal_path, &journal),
        Err(TransactionError::Invalid)
    ));
    assert!(fs::symlink_metadata(&journal_path)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
}

#[test]
fn preexisting_journal_temporary_is_not_overwritten() {
    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join(".deltamod-community-patch-journal.json");
    let temporary = journal_path.with_extension("json.tmp");
    fs::write(&temporary, b"do not replace").unwrap();
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };

    assert!(write_journal(&journal_path, &journal).is_err());
    assert_eq!(fs::read(&temporary).unwrap(), b"do not replace");
    assert!(!journal_path.exists());
}

#[cfg(unix)]
#[test]
fn hardlinked_primary_journal_is_invalid() {
    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join(".deltamod-community-patch-journal.json");
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };
    write_journal(&journal_path, &journal).unwrap();
    assert!(load_journal(&journal_path).unwrap().is_some());

    let shared = root.path().join("shared-journal.json");
    fs::rename(&journal_path, &shared).unwrap();
    fs::hard_link(&shared, &journal_path).unwrap();
    let error = load_journal(&journal_path).unwrap_err();
    assert!(matches!(error, TransactionError::Invalid));
}

#[cfg(unix)]
#[test]
fn hardlinked_backup_journal_is_invalid_not_promoted() {
    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join(".deltamod-community-patch-journal.json");
    let backup = journal_backup_path(&journal_path);
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };
    write_journal(&journal_path, &journal).unwrap();

    let shared = root.path().join("shared-journal.json");
    fs::rename(&journal_path, &shared).unwrap();
    fs::hard_link(&shared, &backup).unwrap();
    let error = load_journal(&journal_path).unwrap_err();
    assert!(matches!(error, TransactionError::Invalid));
    assert!(!journal_path.exists());
    assert_eq!(fs::metadata(&backup).unwrap().nlink(), 2);
    assert!(shared.exists());
}

#[cfg(unix)]
#[test]
fn linked_primary_journal_is_invalid_not_missing() {
    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join(".deltamod-community-patch-journal.json");
    std::os::unix::fs::symlink(root.path().join("missing-journal"), &journal_path).unwrap();

    let error = load_journal(&journal_path).unwrap_err();
    assert!(matches!(error, TransactionError::Invalid));
}

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
#[cfg(unix)]
#[test]
fn written_journals_are_private_on_unix() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let journal_path = root.path().join("journal.json");
    let journal = Journal {
        schema_version: 1,
        transaction_id: "1-2".into(),
        state: "patching".into(),
        started_at: None,
        completed_at: None,
        operations: Vec::new(),
    };
    write_journal(&journal_path, &journal).unwrap();
    assert_eq!(
        fs::metadata(&journal_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn journal_renames_never_replace_existing_target() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let target = root.path().join("target");
    fs::write(&source, b"source").unwrap();
    fs::write(&target, b"target").unwrap();

    assert!(rename_noreplace_same_parent(&source, &target).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"target");
    assert_eq!(fs::read(&source).unwrap(), b"source");
    fs::remove_file(&target).unwrap();
    rename_noreplace_same_parent(&source, &target).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"source");
}

#[test]
fn transaction_renames_never_replace_existing_target() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("backup/nested")).unwrap();
    fs::create_dir_all(root.path().join("game/nested")).unwrap();
    let source = root.path().join("backup/nested/data.win");
    let target = root.path().join("game/nested/data.win");
    fs::write(&source, b"backup").unwrap();
    fs::write(&target, b"target").unwrap();

    assert!(rename_noreplace_in_root(root.path(), &source, &target).is_err());
    assert_eq!(fs::read(&source).unwrap(), b"backup");
    assert_eq!(fs::read(&target).unwrap(), b"target");

    fs::remove_file(&target).unwrap();
    rename_noreplace_in_root(root.path(), &source, &target).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&target).unwrap(), b"backup");
}

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
#[test]
fn transaction_renames_still_support_internal_linked_ancestors() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("real")).unwrap();
    fs::create_dir_all(root.path().join("target-parent")).unwrap();
    std::os::unix::fs::symlink(root.path().join("real"), root.path().join("linked")).unwrap();
    let source = root.path().join("linked/data.win");
    let target = root.path().join("target-parent/data.win");
    fs::write(&source, b"backup").unwrap();

    rename_noreplace_in_root(root.path(), &source, &target).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&target).unwrap(), b"backup");
}
