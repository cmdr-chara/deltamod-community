use super::*;

#[cfg(unix)]
#[test]
fn atomic_json_replaces_linked_targets_without_writing_through_them() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside.json");
    let target = root.path().join("store.json");
    fs::write(&outside, b"outside").unwrap();
    symlink(&outside, &target).unwrap();

    atomic_json(&target, &serde_json::json!({ "updated": true })).unwrap();

    assert_eq!(fs::read(&outside).unwrap(), b"outside");
    let metadata = fs::symlink_metadata(&target).unwrap();
    assert!(metadata.is_file() && !metadata.file_type().is_symlink());
    let value: Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
    assert_eq!(value["updated"], true);
    assert!(!target.with_extension("json.bak").exists());
}

#[test]
fn startup_recovery_is_a_noop_before_a_game_is_configured() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Runtime {
        game_root: root.path().join("missing-game"),
        mod_root: root.path().join("mods"),
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hashes.json"),
        reference_root: None,
        platform: PatchPlatform::Win32,
        platform_name: "win32".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let lifecycle = LifecycleStorageRoots {
        store: root.path().join("store"),
        workspace: root.path().join("workspace"),
    };
    assert_eq!(runtime.recover_startup_lifecycle(&lifecycle).unwrap(), 0);
    assert!(!lifecycle.store.exists());
    assert!(!lifecycle.workspace.exists());
}

#[test]
fn journal_timestamps_match_node_iso8601_shape() {
    assert_eq!(iso8601_millis_utc(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso8601_millis_utc(1), "1970-01-01T00:00:00.001Z");
    assert_eq!(iso8601_millis_utc(999), "1970-01-01T00:00:00.999Z");
    assert_eq!(
        iso8601_millis_utc(1_767_000_000_299),
        "2025-12-29T09:20:00.299Z"
    );
    assert_eq!(
        iso8601_millis_utc(4_102_444_800_000),
        "2100-01-01T00:00:00.000Z"
    );
    let journal = new_journal();
    assert!(journal
        .started_at
        .as_deref()
        .is_some_and(|value| value.len() == 24
            && value.ends_with('Z')
            && value.as_bytes()[10] == b'T'));
}

#[test]
fn checked_relative_matches_shared_path_contract() {
    assert_eq!(
        checked_relative("data%2ftarget.txt").unwrap(),
        PathBuf::from("data/target.txt")
    );
    assert_eq!(
        checked_relative("mods//./data\\file").unwrap(),
        PathBuf::from("mods/data/file")
    );
    for invalid in [
        "../outside",
        "data\\..\\outside",
        "%252e%252e%252foutside",
        "/absolute",
        "C:drive-relative",
        ".",
    ] {
        assert!(checked_relative(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn windows_hash_cache_keys_match_node_unicode_lowercase() {
    assert_eq!(
        normalized_hash_key(Path::new("ÄŒWIN/İΣΣ.WIN"), PatchPlatform::Win32),
        "äœwin/i̇σσ.win"
    );
    assert_eq!(
        normalized_hash_key(Path::new("Data.WIN"), PatchPlatform::Linux),
        "Data.WIN"
    );
}

#[test]
fn platform_mapping_matches_node_contract() {
    let mac = PlatformDefinition {
        data_files: vec!["game.ios".into()],
        patch_layout: "deltarune-mac-resources".into(),
        content_root: Some("DELTARUNE.app/Contents/Resources".into()),
    };
    assert_eq!(
        mac.map_patch_target("chapter1_windows/data.win").unwrap(),
        "DELTARUNE.app/Contents/Resources/chapter1_mac/game.ios"
    );
    assert!(mac.map_patch_target("../outside").is_err());
}

#[cfg(unix)]
#[test]
fn hardlinked_hash_cache_is_ignored() {
    let root = tempfile::tempdir().unwrap();
    let cache_path = root.path().join("hash.json");
    atomic_json(
        &cache_path,
        &serde_json::json!({
            "schemaVersion": 1,
            "entries": {
                "data.win": {
                    "sha256": "0".repeat(64),
                    "size": 4,
                    "mtimeMs": 1,
                    "signature": "sig"
                }
            }
        }),
    )
    .unwrap();
    assert_eq!(load_hash_cache(&cache_path).entries.len(), 1);

    let shared = root.path().join("shared.json");
    fs::rename(&cache_path, &shared).unwrap();
    fs::hard_link(&shared, &cache_path).unwrap();
    assert!(load_hash_cache(&cache_path).entries.is_empty());
}

#[test]
fn hash_cache_accepts_the_node_legacy_suffix() {
    let root = tempfile::tempdir().unwrap();
    let cache_path = root.path().join("hash.json");
    fs::write(
        &cache_path,
        br#"{"schemaVersion":1,"entries":{"data.win":{"signature":"4:1","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}}}
## legacy"#,
    )
    .unwrap();
    assert_eq!(load_hash_cache(&cache_path).entries.len(), 1);
}

#[test]
fn hash_cache_and_progress_preserve_legacy_shape() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir(&game).unwrap();
    fs::write(game.join("data.win"), b"data").unwrap();
    let runtime = Runtime {
        game_root: game,
        mod_root: root.path().join("mods"),
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("_game-hashes.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let mut events = Vec::new();
    assert_eq!(
        runtime
            .precalc_game_hashes("op-1", |e| events.push(e), || false)
            .unwrap()
            .file_count,
        1
    );
    let cache_bytes = fs::read(&runtime.hash_cache_path).unwrap();
    assert!(cache_bytes.ends_with(b"\n"));
    assert!(cache_bytes.starts_with(b"{\n  \"schemaVersion\": 1,"));
    let value: Value = serde_json::from_slice(&cache_bytes).unwrap();
    assert_eq!(value["schemaVersion"], 1);
    assert!(
        value["entries"]["data.win"]["sha256"]
            .as_str()
            .unwrap()
            .len()
            == 64
    );
    assert_eq!(events[0].phase, "hashing");
    assert_eq!(events[0].percent, Some(100.0));
}

#[test]
fn hash_cache_writes_use_the_node_backup_store_shape() {
    let root = tempfile::tempdir().unwrap();
    let cache_path = root.path().join("_game-hashes.json");
    let mut entries = BTreeMap::new();
    entries.insert(
        "data.win".to_owned(),
        HashEntry {
            signature: "4:1".into(),
            sha256: "3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7".into(),
        },
    );
    let first = HashCache {
        schema_version: 1,
        entries,
    };
    atomic_hash_cache_json(&cache_path, &first).unwrap();
    let entries = BTreeMap::new();
    let second = HashCache {
        schema_version: 1,
        entries,
    };
    atomic_hash_cache_json(&cache_path, &second).unwrap();

    let backup_path = PathBuf::from(format!("{}.backup", cache_path.display()));
    let backup: Value = serde_json::from_slice(&fs::read(&backup_path).unwrap()).unwrap();
    assert_eq!(backup["entries"]["data.win"]["signature"], "4:1");
    assert!(!cache_path.with_extension("json.bak").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = root.path().join("outside.json");
        let linked = root.path().join("linked.json");
        fs::write(&outside, b"outside").unwrap();
        symlink(&outside, &linked).unwrap();
        assert!(atomic_hash_cache_json(&linked, &second).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
        assert!(fs::symlink_metadata(&linked)
            .unwrap()
            .file_type()
            .is_symlink());
    }
}

#[test]
fn required_files_reuse_valid_cache_and_rehash_only_stale_entries() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir(&game).unwrap();
    fs::write(game.join("Data.WIN"), b"data").unwrap();
    let runtime = Runtime {
        game_root: game,
        mod_root: root.path().join("mods"),
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Win32,
        platform_name: "win32".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let digest = sha2_digest(b"data");
    let required = vec![(
        "mod".into(),
        vec![RequiredFile {
            file: Some("Data.WIN".into()),
            checksum: Some(digest.clone()),
        }],
    )];
    assert!(!runtime.check_required_files(&required).unwrap()["mod"].is_incompatible);
    let mut cache: Value =
        serde_json::from_slice(&fs::read(&runtime.hash_cache_path).unwrap()).unwrap();
    assert!(cache["entries"].get("data.win").is_some());
    cache["entries"]["data.win"]["sha256"] = Value::String("0".repeat(64));
    atomic_json(&runtime.hash_cache_path, &cache).unwrap();
    let cached_required = vec![(
        "mod".into(),
        vec![RequiredFile {
            file: Some("Data.WIN".into()),
            checksum: Some("0".repeat(64)),
        }],
    )];
    assert!(!runtime.check_required_files(&cached_required).unwrap()["mod"].is_incompatible);
    cache["entries"]["data.win"]["signature"] = Value::String("stale".into());
    atomic_json(&runtime.hash_cache_path, &cache).unwrap();
    assert!(runtime.check_required_files(&cached_required).unwrap()["mod"].is_incompatible);
}

#[test]
fn reference_hash_checks_preserve_native_requirements_and_invalidate_stale_cache() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let resources = "DELTARUNE.app/Contents/Resources";
    let data = format!("{resources}/chapter3_mac/game.ios");
    let native = format!("{resources}/chapter3_mac/music.ogg");
    fs::create_dir_all(game.join(resources).join("chapter3_mac")).unwrap();
    fs::write(game.join(&data), b"mac").unwrap();
    fs::write(game.join(&native), b"native music").unwrap();
    let reference = root.path().join("reference");
    let reference_file = reference.join("chapter3_windows/data.win");
    fs::create_dir_all(reference_file.parent().unwrap()).unwrap();
    fs::write(&reference_file, b"windows").unwrap();
    let packet = root.path().join("mods/packet");
    fs::create_dir_all(&packet).unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"mod"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<patch type="xdelta" patch="mod.xdelta" to="chapter3_windows/data.win"/>"#,
    )
    .unwrap();
    let mut runtime = Runtime {
        game_root: game,
        mod_root: root.path().join("mods"),
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: Some(reference),
        platform: PatchPlatform::Darwin,
        platform_name: "darwin".into(),
        arch: "arm64".into(),
        definition: PlatformDefinition {
            data_files: vec![data.clone()],
            patch_layout: "deltarune-mac-resources".into(),
            content_root: Some(resources.into()),
        },
    };
    let requirements = vec![(
        "mod".into(),
        vec![
            RequiredFile {
                file: Some("chapter3_windows/data.win".into()),
                checksum: Some(sha2_digest(b"windows")),
            },
            RequiredFile {
                file: Some(data.clone()),
                checksum: Some(sha2_digest(b"mac")),
            },
            RequiredFile {
                file: Some(native.clone()),
                checksum: Some(sha2_digest(b"native music")),
            },
        ],
    )];
    // Precalculation contains Mac bytes; the reference check must use a
    // separate entry and never accept the native cache for this target.
    runtime
        .precalc_game_hashes("native-cache", |_| {}, || false)
        .unwrap();
    assert!(!runtime.check_required_files(&requirements).unwrap()["mod"].is_incompatible);
    assert!(!runtime.check_required_files(&requirements).unwrap()["mod"].is_incompatible);
    let cache = load_hash_cache(&runtime.hash_cache_path);
    assert_eq!(cache.entries[&data].sha256, sha2_digest(b"mac"));
    assert!(cache.entries.iter().any(
        |(key, entry)| key.starts_with("reference/") && entry.sha256 == sha2_digest(b"windows")
    ));

    fs::write(&reference_file, b"another version").unwrap();
    assert_eq!(
        runtime.check_required_files(&requirements).unwrap()["mod"].hash_different_files,
        ["chapter3_windows/data.win"]
    );
    fs::write(&reference_file, b"windows").unwrap();
    fs::write(runtime.game_root.join(&native), b"other music").unwrap();
    assert_eq!(
        runtime.check_required_files(&requirements).unwrap()["mod"].hash_different_files,
        [native.as_str()]
    );
    fs::write(runtime.game_root.join(&native), b"native music").unwrap();
    fs::remove_file(&reference_file).unwrap();
    assert!(runtime.check_required_files(&requirements).unwrap()["mod"].is_incompatible);
    runtime.reference_root = None;
    assert!(runtime.check_required_files(&requirements).unwrap()["mod"].is_incompatible);
}

#[cfg(unix)]
#[test]
fn linked_reference_files_are_rejected_before_hashing() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir(&game).unwrap();
    let reference = root.path().join("reference");
    fs::create_dir(&reference).unwrap();
    let outside = root.path().join("outside");
    fs::write(&outside, b"windows").unwrap();
    std::os::unix::fs::symlink(&outside, reference.join("data.win")).unwrap();
    let packet = root.path().join("mods/packet");
    fs::create_dir_all(&packet).unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"mod"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<patch type="xdelta" patch="mod.xdelta" to="data.win"/>"#,
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game,
        mod_root: root.path().join("mods"),
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: Some(reference),
        platform: PatchPlatform::Darwin,
        platform_name: "darwin".into(),
        arch: "arm64".into(),
        definition: PlatformDefinition {
            data_files: vec!["game.ios".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let required = [(
        "mod".into(),
        vec![RequiredFile {
            file: Some("data.win".into()),
            checksum: Some(sha2_digest(b"windows")),
        }],
    )];
    assert!(runtime.check_required_files(&required).unwrap()["mod"].is_incompatible);
    assert!(!runtime.hash_cache_path.exists());
}

#[test]
fn unsafe_required_file_only_marks_its_mod_incompatible() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    fs::create_dir(&game).unwrap();
    fs::write(game.join("data.win"), b"data").unwrap();
    let runtime = Runtime {
        game_root: game,
        mod_root: root.path().join("mods"),
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let checks = vec![
        (
            "good".into(),
            vec![RequiredFile {
                file: Some("data.win".into()),
                checksum: Some(sha2_digest(b"data")),
            }],
        ),
        (
            "bad".into(),
            vec![RequiredFile {
                file: Some("../outside".into()),
                checksum: Some("0".repeat(64)),
            }],
        ),
    ];
    let result = runtime.check_required_files(&checks).unwrap();
    assert!(!result["good"].is_incompatible);
    assert!(result["bad"].is_incompatible);
    assert!(result["bad"].incompatibility_reason.contains("Unsafe"));
}

#[test]
fn legacy_requirements_are_read_from_the_toml_top_level() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("meta.toml"),
        r#"
[[neededFiles]]
file = "data.win"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"

[metadata]
name = "Test"
"#,
    )
    .unwrap();
    let required = read_legacy_required_files(root.path()).unwrap();
    assert_eq!(required.len(), 1);
    assert_eq!(required[0].file.as_deref(), Some("data.win"));
}

#[test]
fn patch_plan_accepts_legacy_xml_fragments() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(game.join("other.win"), b"original").unwrap();
    fs::write(packet.join("one.bin"), b"one").unwrap();
    fs::write(packet.join("two.bin"), b"two").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        concat!(
            r#"<patch type="override" patch="one.bin" to="data.win" />"#,
            r#"<patch type="override" patch="two.bin" to="other.win" />"#
        ),
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game,
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    assert_eq!(runtime.build_plan(&["id".into()]).unwrap().patches.len(), 2);
}

#[test]
fn csx_tree_copy_preserves_verified_resource_shape() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::write(source.join("patch.csx"), b"script").unwrap();
    fs::write(source.join("nested/companion.txt"), b"companion").unwrap();

    copy_tree(&source, &destination).unwrap();

    assert_eq!(fs::read(destination.join("patch.csx")).unwrap(), b"script");
    assert_eq!(
        fs::read(destination.join("nested/companion.txt")).unwrap(),
        b"companion"
    );
    assert_eq!(
        tree_sha256(&source).unwrap(),
        tree_sha256(&destination).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn csx_tree_copy_rejects_hardlinked_resources() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("patch.csx"), b"script").unwrap();
    fs::write(source.join("companion.txt"), b"companion").unwrap();
    fs::hard_link(source.join("companion.txt"), source.join("alias.txt")).unwrap();

    assert!(tree_sha256(&source).is_err());
    assert!(copy_tree(&source, &destination).is_err());
}

#[test]
fn csx_tree_resources_enforce_depth_bounds() {
    let root = tempfile::tempdir().unwrap();
    let mut nested = root.path().join("source");
    fs::create_dir_all(&nested).unwrap();
    for index in 0..33 {
        nested = nested.join(format!("d{index}"));
        fs::create_dir(&nested).unwrap();
    }
    fs::write(nested.join("patch.csx"), b"script").unwrap();

    assert!(tree_sha256(&root.path().join("source")).is_err());
}

#[test]
fn output_budget_rejects_overflow_and_tracks_remaining_bytes() {
    let mut remaining = 16_u64;

    crate::runtime_compatibility::account_output_size(&mut remaining, 7).unwrap();
    assert_eq!(remaining, 9);
    assert!(crate::runtime_compatibility::account_output_size(&mut remaining, 10).is_err());
    assert_eq!(remaining, 9);
    crate::runtime_compatibility::account_output_size(&mut remaining, 9).unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn full_log_append_is_bounded_and_marks_truncation() {
    let mut log = String::new();
    let oversized = "x".repeat(crate::runtime_compatibility::MAX_FULL_LOG_BYTES + 128);

    crate::runtime_compatibility::append_bounded_log(&mut log, &oversized);
    crate::runtime_compatibility::append_bounded_log(&mut log, "additional diagnostics");

    assert!(log.len() <= crate::runtime_compatibility::MAX_FULL_LOG_BYTES);
    assert!(log.ends_with(crate::runtime_compatibility::FULL_LOG_TRUNCATED_NOTICE));
}

#[test]
fn csx_tree_resources_enforce_total_size_bounds() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir_all(&source).unwrap();
    for name in ["one.bin", "two.bin"] {
        let file = File::create(source.join(name)).unwrap();
        file.set_len(20 * 1024 * 1024 * 1024).unwrap();
    }

    assert!(tree_sha256(&source).is_err());
}

#[test]
fn direct_patch_is_journaled_and_restorable() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("new.bin"), b"patched").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(packet.join("new.bin"), fs::Permissions::from_mode(0o4755)).unwrap();
    }
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="override" patch="new.bin" to="data.win"/></root>"#,
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    assert!(
        runtime
            .patch(&["id".into()], "patch-1", |_| {}, || false)
            .unwrap()
            .patched
    );
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"patched");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(game.join("data.win"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
    }
    assert!(game.join(JOURNAL_NAME).is_file());
    runtime.restore().unwrap();
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
}

#[test]
fn encoded_patch_target_uses_the_shared_normalized_path_end_to_end() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    fs::create_dir_all(game.join("data")).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::write(game.join("data/target.txt"), b"original").unwrap();
    fs::write(packet.join("new.bin"), b"patched").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(
        packet.join("meta.toml"),
        "[metadata]
name='Test'
",
    )
    .unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="override" patch="new.bin" to="data%2ftarget.txt"/></root>"#,
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };

    assert!(
        runtime
            .patch(&["id".into()], "patch-encoded", |_| {}, || false)
            .unwrap()
            .patched
    );
    assert_eq!(fs::read(game.join("data/target.txt")).unwrap(), b"patched");
    assert!(!game.join("data%2ftarget.txt").exists());
    runtime.restore().unwrap();
    assert_eq!(fs::read(game.join("data/target.txt")).unwrap(), b"original");
}

#[cfg(unix)]
#[test]
fn legacy_g3m_output_is_produced_in_scratch_before_publication() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    let tools = root.path().join("tools");
    let tool_dir = tools.join("g3mtool/linux-x64");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::create_dir_all(&tool_dir).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("patch.xdelta"), b"patch").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(
        packet.join("meta.toml"),
        "[metadata]
name='Test'
",
    )
    .unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="xdelta" patch="patch.xdelta" to="data.win"/></root>"#,
    )
    .unwrap();
    let args_log = root.path().join("g3m-args.log");
    let tool = tool_dir.join("G3MTool");
    let fake_source = root.path().join("fake-g3m.rs");
    fs::write(
        &fake_source,
        format!(
            r#"use std::{{env, fs}};
fn main() {{
    let args = env::args().skip(1).collect::<Vec<_>>();
    fs::write(r"{}", args.join("\n")).unwrap();
    fs::write(args.last().unwrap(), b"patched").unwrap();
}}
"#,
            args_log.display()
        ),
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compilation = std::process::Command::new(rustc)
        .arg(&fake_source)
        .arg("-o")
        .arg(&tool)
        .output()
        .unwrap();
    assert!(
        compilation.status.success(),
        "{}",
        String::from_utf8_lossy(&compilation.stderr)
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: tools,
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    assert!(
        runtime
            .patch(&["id".into()], "patch-g3m", |_| {}, || false)
            .unwrap()
            .patched
    );
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"patched");

    let args = fs::read_to_string(args_log).unwrap();
    let lines = args.lines().collect::<Vec<_>>();
    assert_eq!(lines[0], "patch");
    assert_eq!(lines[1], "apply");
    assert!(lines[2].contains("deltamod-g3m-"));
    assert!(lines[3].contains("deltamod-g3m-"));
    assert!(lines[4].contains("deltamod-g3m-"));
    assert_ne!(lines[4], game.join("data.win").to_string_lossy());
}

#[cfg(unix)]
#[test]
fn legacy_xdelta_uses_reference_base_for_renamed_platform_targets() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let target = game.join("DELTARUNE.app/Contents/Resources/chapter1_mac/game.ios");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    let tools = root.path().join("tools");
    let tool_dir = tools.join("g3mtool/linux-x64");
    let reference = root.path().join("reference");
    let reference_file = reference.join("chapter1_windows/data.win");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::create_dir_all(&tool_dir).unwrap();
    fs::create_dir_all(reference_file.parent().unwrap()).unwrap();
    fs::write(&target, b"mac-native").unwrap();
    fs::write(&reference_file, b"windows-reference").unwrap();
    fs::write(packet.join("patch.xdelta"), b"patch").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(
        packet.join("meta.toml"),
        "[metadata]
name='Test'
",
    )
    .unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="xdelta" patch="patch.xdelta" to="chapter1_windows/data.win"/></root>"#,
    )
    .unwrap();
    let tool = tool_dir.join("G3MTool");
    let fake_source = root.path().join("copy-base-g3m.rs");
    fs::write(
        &fake_source,
        r#"use std::{env, fs};
fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    fs::copy(&args[2], args.last().unwrap()).unwrap();
}
"#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compilation = std::process::Command::new(rustc)
        .arg(&fake_source)
        .arg("-o")
        .arg(&tool)
        .output()
        .unwrap();
    assert!(
        compilation.status.success(),
        "{}",
        String::from_utf8_lossy(&compilation.stderr)
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: tools,
        hash_cache_path: root.path().join("hash.json"),
        reference_root: Some(reference),
        platform: PatchPlatform::Darwin,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["game.ios".into()],
            patch_layout: "deltarune-mac-resources".into(),
            content_root: Some("DELTARUNE.app/Contents/Resources".into()),
        },
    };
    assert!(
        runtime
            .patch(&["id".into()], "patch-reference", |_| {}, || false)
            .unwrap()
            .patched
    );
    assert_eq!(fs::read(&target).unwrap(), b"windows-reference");
}

#[cfg(unix)]
#[test]
fn legacy_oversized_utmt_output_stops_before_later_script_groups() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    let tools = root.path().join("tools");
    let tool_dir = tools.join("undertale-mod-tool/linux-x64");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::create_dir_all(&tool_dir).unwrap();
    fs::write(game.join("data.win"), b"first-original").unwrap();
    fs::write(game.join("game.unx"), b"second-original").unwrap();
    fs::write(packet.join("patch.csx"), b"script").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="csx" patch="patch.csx" to="data.win"/><patch type="csx" patch="patch.csx" to="game.unx"/></root>"#,
    )
    .unwrap();

    let invocations = root.path().join("utmt-invocations.log");
    let tool = tool_dir.join("UndertaleModCli");
    let fake_source = root.path().join("fake-utmt.rs");
    fs::write(
        &fake_source,
        format!(
            r#"use std::{{env, fs}};
fn main() {{
    let args = env::args().skip(1).collect::<Vec<_>>();
    fs::write(r"{}", args.join("\n")).unwrap();
    let output = args.iter().position(|arg| arg == "--output").map(|index| &args[index + 1]).unwrap();
    fs::File::create(output)
        .unwrap()
        .set_len(8 * 1024 * 1024 * 1024 + 1)
        .unwrap();
}}
"#,
            invocations.display()
        ),
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compilation = std::process::Command::new(rustc)
        .arg(&fake_source)
        .arg("-o")
        .arg(&tool)
        .output()
        .unwrap();
    assert!(
        compilation.status.success(),
        "{}",
        String::from_utf8_lossy(&compilation.stderr)
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: tools,
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into(), "game.unx".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let result = runtime.patch(&["id".into()], "patch-csx", |_| {}, || false);

    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(invocations)
            .unwrap()
            .matches("load")
            .count(),
        1
    );
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"first-original");
    assert_eq!(fs::read(game.join("game.unx")).unwrap(), b"second-original");
}

#[cfg(unix)]
#[test]
fn legacy_utmt_output_is_preserved_in_the_result_log() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    let tool_dir = root.path().join("tools/undertale-mod-tool/linux-x64");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::create_dir_all(&tool_dir).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("patch.csx"), b"script").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="csx" patch="patch.csx" to="data.win"/></root>"#,
    )
    .unwrap();

    let tool = tool_dir.join("UndertaleModCli");
    let fake_source = root.path().join("fake-utmt.rs");
    fs::write(
        &fake_source,
        r#"use std::{env, fs};
fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let output = args.iter().position(|arg| arg == "--output").map(|index| &args[index + 1]).unwrap();
    fs::copy(&args[1], output).unwrap();
    println!("utmt-success-marker");
}
"#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compilation = std::process::Command::new(rustc)
        .arg(&fake_source)
        .arg("-o")
        .arg(&tool)
        .output()
        .unwrap();
    assert!(
        compilation.status.success(),
        "{}",
        String::from_utf8_lossy(&compilation.stderr)
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let result = runtime
        .patch(&["id".into()], "patch-csx-log", |_| {}, || false)
        .unwrap();

    assert!(result.patched);
    assert!(result.full_log.contains("utmt-success-marker"));
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
}

#[test]
fn legacy_mixed_merge_group_with_xdelta_requires_a_reference_base() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let target = game.join("DELTARUNE.app/Contents/Resources/chapter1_mac/game.ios");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    let tool_dir = root.path().join("tools/g3mtool/linux-x64");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::create_dir_all(&tool_dir).unwrap();
    fs::write(&target, b"mac-native").unwrap();
    fs::write(packet.join("patch.g3mpatch"), b"resource patch").unwrap();
    fs::write(packet.join("patch.xdelta"), b"binary patch").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(
        packet.join("meta.toml"),
        "[metadata]
name='Test'
",
    )
    .unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="g3mpatch" patch="patch.g3mpatch" to="chapter1_windows/data.win"/><patch type="xdelta" patch="patch.xdelta" to="chapter1_windows/data.win"/></root>"#,
    )
    .unwrap();
    fs::write(tool_dir.join("G3MTool"), b"not executed").unwrap();

    let runtime = Runtime {
        game_root: game,
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Darwin,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["game.ios".into()],
            patch_layout: "deltarune-mac-resources".into(),
            content_root: Some("DELTARUNE.app/Contents/Resources".into()),
        },
    };
    let error = runtime
        .patch(&["id".into()], "patch-mixed", |_| {}, || false)
        .unwrap_err();
    assert!(matches!(error, Error::Staging(_)));
    assert_eq!(fs::read(&target).unwrap(), b"mac-native");
}

#[test]
fn tauri_compatibility_path_publishes_only_verified_staged_output() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("new.bin"), b"patched").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="override" patch="new.bin" to="data.win"/></root>"#,
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let mut events = Vec::new();
    assert!(
        runtime
            .patch_staged_compatibility(
                &["id".into()],
                "patch-stage-1",
                |event| events.push(event),
                || false,
            )
            .unwrap()
            .patched
    );
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"patched");
    assert_eq!(events.last().unwrap().phase, "patching");
    runtime.restore().unwrap();
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
}

#[cfg(any(unix, windows))]
#[test]
fn tauri_lifecycle_path_publishes_and_restores_without_legacy_journal() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    let lifecycle_store = root.path().join("lifecycle-store");
    let lifecycle_workspaces = root.path().join("lifecycle-workspaces");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("new.bin"), b"patched").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="override" patch="new.bin" to="data.win"/></root>"#,
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Win32,
        platform_name: "win32".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };

    assert!(
        runtime
            .patch_staged_lifecycle(
                &["id".into()],
                "patch-lifecycle-1",
                &lifecycle_store,
                &lifecycle_workspaces,
                |_| {},
                || false,
            )
            .unwrap()
            .patched
    );
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"patched");
    assert!(!game.join(JOURNAL_NAME).exists());

    // A second delivery simulates a process restart with a patch still
    // active: startup recovery must restore the baseline before applying
    // the new session, without ever invoking the compatibility publisher.
    runtime
        .uninstall_active_patch_set(
            "simulated-startup-recovery",
            &lifecycle_store,
            &lifecycle_workspaces,
        )
        .unwrap();
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
    runtime
        .patch_staged_lifecycle(
            &["id".into()],
            "patch-lifecycle-2",
            &lifecycle_store,
            &lifecycle_workspaces,
            |_| {},
            || false,
        )
        .unwrap();
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"patched");
    assert!(!game.join(JOURNAL_NAME).exists());

    runtime
        .uninstall_active_patch_set("patch-lifecycle-2", &lifecycle_store, &lifecycle_workspaces)
        .unwrap();
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
    assert!(!game.join(JOURNAL_NAME).exists());
}

#[cfg(any(unix, windows))]
struct LifecyclePatchFixture {
    root: tempfile::TempDir,
    lifecycle: LifecycleStorageRoots,
}

#[cfg(any(unix, windows))]
impl LifecyclePatchFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("game")).unwrap();
        fs::create_dir(root.path().join("mods")).unwrap();
        fs::write(root.path().join("game/data.win"), b"original game").unwrap();
        fs::write(root.path().join("game/options.ini"), b"original options").unwrap();
        let lifecycle = LifecycleStorageRoots {
            store: root.path().join("lifecycle-store"),
            workspace: root.path().join("lifecycle-workspaces"),
        };
        Self { root, lifecycle }
    }

    fn runtime(&self) -> Runtime {
        Runtime {
            game_root: self.root.path().join("game"),
            mod_root: self.root.path().join("mods"),
            tools_root: self.root.path().join("tools"),
            hash_cache_path: self.root.path().join("hash.json"),
            reference_root: None,
            platform: PatchPlatform::Win32,
            platform_name: "win32".into(),
            arch: "x64".into(),
            definition: PlatformDefinition {
                data_files: vec!["data.win".into()],
                patch_layout: "windows-root".into(),
                content_root: None,
            },
        }
    }

    fn add_mod(&self, id: &str, target: &str, bytes: &[u8]) {
        let packet = self.root.path().join("mods").join(id);
        fs::create_dir_all(&packet).unwrap();
        fs::write(packet.join("payload.bin"), bytes).unwrap();
        fs::write(
            packet.join("__deltaID.json"),
            serde_json::to_vec(&serde_json::json!({"uniqueId": id})).unwrap(),
        )
        .unwrap();
        fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
        fs::write(
            packet.join("modding.xml"),
            format!(
                "<root><patch type=\"override\" patch=\"payload.bin\" to=\"{target}\"/></root>"
            ),
        )
        .unwrap();
    }

    // Every call constructs a new adapter and reopens its durable store.
    fn apply(&self, ids: &[&str], operation: &str) -> Result<PatchResult, Error> {
        self.runtime().patch_staged_lifecycle(
            &ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>(),
            operation,
            &self.lifecycle.store,
            &self.lifecycle.workspace,
            |_| {},
            || false,
        )
    }

    fn restore(&self, operation: &str) -> Result<(), Error> {
        self.runtime().uninstall_active_patch_set(
            operation,
            &self.lifecycle.store,
            &self.lifecycle.workspace,
        )
    }

    fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.root.path().join("game").join(path)).unwrap()
    }

    fn assert_originals(&self) {
        assert_eq!(self.read("data.win"), b"original game");
        assert_eq!(self.read("options.ini"), b"original options");
    }

    fn assert_absent(&self, path: &str) {
        assert!(!self.root.path().join("game").join(path).exists());
    }
}

#[cfg(any(unix, windows))]
#[test]
fn vanilla_launch_restores_tracked_files_before_direct_or_steam_launch() {
    for legacy in [false, true] {
        for steam in [false, true] {
            let fixture = LifecyclePatchFixture::new();
            fixture.add_mod("data", "data.win", b"modded game");
            fixture.add_mod("marker", "marker.txt", b"temporary marker");
            if legacy {
                fixture
                    .runtime()
                    .patch(
                        &["data".into(), "marker".into()],
                        "legacy-session",
                        |_| {},
                        || false,
                    )
                    .unwrap();
            } else {
                fixture
                    .apply(&["data", "marker"], "modded-session")
                    .unwrap();
            }
            assert_eq!(fixture.read("data.win"), b"modded game");
            let (game, launches, game_store) = vanilla_launch_probe(&fixture, steam);
            let stored_choices = fs::read(&game_store).unwrap();
            let reservation = game.reserve_launch().unwrap();
            assert!(fixture
                .runtime()
                .patch_and_run(
                    &[],
                    "competing-vanilla",
                    &fixture.lifecycle,
                    &game,
                    |_| {},
                    || false,
                )
                .is_err());
            assert_eq!(fixture.read("data.win"), b"modded game");
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
            drop(reservation);
            fixture
                .runtime()
                .patch_and_run(
                    &[],
                    "vanilla-session",
                    &fixture.lifecycle,
                    &game,
                    |_| {},
                    || false,
                )
                .unwrap();
            fixture.assert_originals();
            fixture.assert_absent("marker.txt");
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(fs::read(game_store).unwrap(), stored_choices);
        }
    }
}

#[cfg(any(unix, windows))]
#[test]
fn vanilla_launch_stops_when_recovery_cannot_verify_current_files() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("data", "data.win", b"modded game");
    fixture.apply(&["data"], "modded-session").unwrap();
    fs::write(fixture.root.path().join("game/data.win"), b"external edit").unwrap();
    let (game, launches, _) = vanilla_launch_probe(&fixture, false);
    assert!(fixture
        .runtime()
        .patch_and_run(
            &[],
            "blocked-vanilla",
            &fixture.lifecycle,
            &game,
            |_| {},
            || false,
        )
        .is_err());
    assert_eq!(fixture.read("data.win"), b"external edit");
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(game.reserve_launch().is_ok());
}

#[cfg(any(unix, windows))]
fn vanilla_launch_probe(
    fixture: &LifecyclePatchFixture,
    steam: bool,
) -> (
    GameRuntime,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    PathBuf,
) {
    use deltamod_updater_launch_runtime::{
        ChildProcess, GameRuntimeConfig, HostPlatform, LaunchError, LaunchSpec, NoopGameLifecycle,
        ProcessSpawner, SteamError, SteamOpener, SteamUri,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    struct FinishedChild;
    impl ChildProcess for FinishedChild {
        fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
            #[cfg(unix)]
            use std::os::unix::process::ExitStatusExt;
            #[cfg(windows)]
            use std::os::windows::process::ExitStatusExt;
            Ok(std::process::ExitStatus::from_raw(0))
        }
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    struct Probe {
        game_root: PathBuf,
        launches: Arc<AtomicUsize>,
        steam: bool,
    }
    impl Probe {
        fn inspect(&self) {
            assert_eq!(
                fs::read(self.game_root.join("data.win")).unwrap(),
                b"original game"
            );
            assert!(!self.game_root.join("marker.txt").exists());
            self.launches.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl ProcessSpawner for Probe {
        fn spawn(&self, _: &LaunchSpec) -> Result<Box<dyn ChildProcess>, LaunchError> {
            assert!(!self.steam);
            self.inspect();
            Ok(Box::new(FinishedChild))
        }
    }
    impl SteamOpener for Probe {
        fn open(&self, _: &SteamUri) -> Result<(), SteamError> {
            assert!(self.steam);
            self.inspect();
            Ok(())
        }
    }
    let game_root = fixture.root.path().join("game");
    fs::write(game_root.join("runner.exe"), b"fixture runner").unwrap();
    let games = fixture.root.path().join("games");
    fs::create_dir(&games).unwrap();
    fs::write(games.join("game.json"), serde_json::to_vec(&serde_json::json!({
        "id":"test.game", "platforms":{"win32":{"executable":"runner.exe","dataFiles":["data.win"]}}
    })).unwrap()).unwrap();
    let game_store = fixture.root.path().join("game-store.json");
    fs::write(
        &game_store,
        serde_json::to_vec(&serde_json::json!({
            "gamePid":"test.game", "gamePath":game_root, "gamePlatform":"win32",
            "isSteam":steam, "steamAppId":"391540", "enabledMods":["data", "marker"]
        }))
        .unwrap(),
    )
    .unwrap();
    let launches = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(Probe {
        game_root,
        launches: launches.clone(),
        steam,
    });
    let game = GameRuntime::with_adapters(
        GameRuntimeConfig::new(games, &game_store, HostPlatform::Win32),
        probe.clone(),
        probe,
        Arc::new(NoopGameLifecycle),
    );
    (game, launches, game_store)
}

#[cfg(any(unix, windows))]
#[test]
fn lifecycle_changing_targets_preserves_originals_after_reopen() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("options", "options.ini", b"modded options");
    fixture.add_mod("data", "data.win", b"modded game");
    fixture.add_mod("marker", "marker.txt", b"temporary marker");
    fixture.add_mod("second-marker", "second.txt", b"second temporary marker");

    fixture
        .apply(&["options", "marker"], "first-session")
        .unwrap();
    assert_eq!(fixture.read("options.ini"), b"modded options");
    assert_eq!(fixture.read("data.win"), b"original game");
    assert_eq!(fixture.read("marker.txt"), b"temporary marker");
    fixture.restore("first-exit").unwrap();
    fixture.assert_originals();
    fixture.assert_absent("marker.txt");

    fixture
        .apply(&["data", "second-marker"], "second-session")
        .unwrap();
    assert_eq!(fixture.read("data.win"), b"modded game");
    assert_eq!(fixture.read("options.ini"), b"original options");
    assert_eq!(fixture.read("second.txt"), b"second temporary marker");
    fixture.assert_absent("marker.txt");
    fixture.restore("second-exit").unwrap();
    fixture.assert_originals();
    fixture.assert_absent("marker.txt");
    fixture.assert_absent("second.txt");

    fixture.apply(&["marker"], "third-session").unwrap();
    fixture.assert_originals();
    assert_eq!(fixture.read("marker.txt"), b"temporary marker");
    fixture.restore("third-exit").unwrap();
    fixture.assert_originals();
    fixture.assert_absent("marker.txt");
    fixture.assert_absent("second.txt");
}

#[cfg(any(unix, windows))]
#[test]
fn lifecycle_new_file_session_keeps_unselected_original() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("options", "options.ini", b"modded options");
    fixture.add_mod("marker", "marker.txt", b"temporary marker");
    fixture.apply(&["options"], "original-session").unwrap();
    fixture.restore("original-exit").unwrap();
    fixture.apply(&["marker"], "new-file-session").unwrap();
    fixture.assert_originals();
    fixture.restore("new-file-exit").unwrap();
    fixture.assert_originals();
    fixture.assert_absent("marker.txt");
}

#[cfg(any(unix, windows))]
#[test]
fn lifecycle_repeated_startup_recovery_cleans_each_session() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("options", "options.ini", b"modded options");
    fixture.add_mod("marker", "marker.txt", b"temporary marker");
    for operation in ["before-first-restart", "before-second-restart"] {
        fixture.apply(&["options", "marker"], operation).unwrap();
        assert_eq!(fixture.read("options.ini"), b"modded options");
        assert_eq!(fixture.read("marker.txt"), b"temporary marker");
        fixture
            .runtime()
            .recover_startup_lifecycle(&fixture.lifecycle)
            .unwrap();
        fixture.assert_originals();
        fixture.assert_absent("marker.txt");
    }
    let recoveries = DurableLifecycleStore::open(&fixture.lifecycle.store)
        .unwrap()
        .operations()
        .unwrap()
        .into_iter()
        .filter(|operation| operation.request.intent().kind == LifecycleOperationKind::Recover)
        .collect::<Vec<_>>();
    assert_eq!(recoveries.len(), 2);
    assert!(recoveries
        .iter()
        .all(|operation| operation.state == OperationState::Succeeded));
    assert_ne!(
        recoveries[0].request.operation_id(),
        recoveries[1].request.operation_id()
    );
    assert!(recoveries
        .iter()
        .all(|operation| operation.request.operation_id().len() <= 128));
}

#[cfg(any(unix, windows))]
#[test]
fn lifecycle_owned_original_change_is_not_readopted() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("options", "options.ini", b"modded options");
    fixture.add_mod("data", "data.win", b"modded game");
    fixture
        .apply(&["options"], "before-external-change")
        .unwrap();
    fixture.restore("exit-before-external-change").unwrap();
    fs::write(
        fixture.root.path().join("game/options.ini"),
        b"external edit",
    )
    .unwrap();
    assert!(fixture.apply(&["data"], "after-external-change").is_err());
    assert_eq!(fixture.read("options.ini"), b"external edit");
    assert_eq!(fixture.read("data.win"), b"original game");
}

#[cfg(any(unix, windows))]
#[test]
fn lifecycle_first_touch_change_after_staging_is_rejected() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("data", "data.win", b"modded game");
    let runtime = fixture.runtime();
    let result = runtime.patch_staged_lifecycle(
        &["data".into()],
        "changed-during-staging",
        &fixture.lifecycle.store,
        &fixture.lifecycle.workspace,
        |progress| {
            if progress.phase == "staging" {
                fs::write(runtime.game_root.join("data.win"), b"external edit").unwrap();
            }
        },
        || false,
    );
    assert!(result.is_err());
    assert_eq!(fixture.read("data.win"), b"external edit");
    assert_eq!(fixture.read("options.ini"), b"original options");
}

#[cfg(any(unix, windows))]
#[test]
fn lifecycle_failed_restore_replay_remains_an_error() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("marker", "marker.txt", b"temporary marker");
    fixture.apply(&["marker"], "marker-session").unwrap();
    fs::write(
        fixture.root.path().join("game/marker.txt"),
        b"external edit",
    )
    .unwrap();
    assert!(fixture.restore("marker-exit").is_err());
    assert!(fixture.restore("marker-exit").is_err());
    assert_eq!(fixture.read("marker.txt"), b"external edit");
    fixture.assert_originals();
}

#[cfg(any(unix, windows))]
#[test]
fn lifecycle_previous_added_target_is_not_adopted_as_an_original() {
    let fixture = LifecyclePatchFixture::new();
    fixture.add_mod("marker", "marker.txt", b"temporary marker");
    fixture
        .apply(&["marker"], "first-added-file-session")
        .unwrap();
    fixture.restore("first-added-file-exit").unwrap();
    fixture.assert_absent("marker.txt");
    fs::write(
        fixture.root.path().join("game/marker.txt"),
        b"unclaimed leftover",
    )
    .unwrap();
    assert!(fixture
        .apply(&["marker"], "later-added-file-session")
        .is_err());
    assert_eq!(fixture.read("marker.txt"), b"unclaimed leftover");
    fixture.assert_originals();
}

#[cfg(unix)]
fn legacy_mac_recovery_fixture() -> (tempfile::TempDir, Runtime, LifecycleStorageRoots, String) {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let packet = root.path().join("mods/one");
    fs::create_dir(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("new.bin"), b"patched").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<patch type="override" patch="new.bin" to="data.win"/>"#,
    )
    .unwrap();
    let mut runtime = Runtime {
        game_root: game,
        mod_root: root.path().join("mods"),
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let lifecycle = LifecycleStorageRoots {
        store: root.path().join("store"),
        workspace: root.path().join("workspace"),
    };
    let legacy_id = lifecycle_installation_id(&runtime.game_root, PatchPlatform::Linux);
    // The Linux policy uses the old path + device + inode identity on Unix.
    // This seeds real generations under that hash before switching policy.
    runtime
        .patch_staged_lifecycle(
            &["id".into()],
            "legacy-session",
            &lifecycle.store,
            &lifecycle.workspace,
            |_| {},
            || false,
        )
        .unwrap();
    runtime.platform = PatchPlatform::Darwin;
    (root, runtime, lifecycle, legacy_id)
}

#[cfg(unix)]
#[test]
fn legacy_mac_identity_is_used_for_startup_restore_and_subsequent_patches() {
    for startup in [false, true] {
        let (_root, runtime, lifecycle, legacy_id) = legacy_mac_recovery_fixture();
        assert_ne!(
            legacy_id,
            lifecycle_installation_id(&runtime.game_root, runtime.platform)
        );
        let (_, _, resolved) = runtime
            .open_lifecycle_context(&lifecycle.store, &lifecycle.workspace)
            .unwrap();
        assert_eq!(resolved, legacy_id);
        if startup {
            runtime.recover_startup_lifecycle(&lifecycle).unwrap();
            assert_eq!(
                fs::read(runtime.game_root.join("data.win")).unwrap(),
                b"original"
            );
        }
        runtime
            .patch_staged_lifecycle(
                &["id".into()],
                "new-session",
                &lifecycle.store,
                &lifecycle.workspace,
                |_| {},
                || false,
            )
            .unwrap();
        assert_eq!(
            fs::read(runtime.game_root.join("data.win")).unwrap(),
            b"patched"
        );
        runtime
            .uninstall_active_patch_set(
                "restore-new-session",
                &lifecycle.store,
                &lifecycle.workspace,
            )
            .unwrap();
        assert_eq!(
            fs::read(runtime.game_root.join("data.win")).unwrap(),
            b"original"
        );
        let store = DurableLifecycleStore::open(&lifecycle.store).unwrap();
        assert!(store.manifest(&legacy_id).unwrap().is_some());
        assert!(store
            .manifest(&lifecycle_installation_id(
                &runtime.game_root,
                runtime.platform
            ))
            .unwrap()
            .is_none());
    }
}

#[cfg(unix)]
#[test]
fn legacy_mac_identity_never_matches_a_different_game_root() {
    let (root, mut runtime, lifecycle, legacy_id) = legacy_mac_recovery_fixture();
    let original_game = runtime.game_root.clone();
    runtime.game_root = root.path().join("other-game");
    fs::create_dir(&runtime.game_root).unwrap();
    fs::write(runtime.game_root.join("data.win"), b"other-original").unwrap();
    let (_, _, resolved) = runtime
        .open_lifecycle_context(&lifecycle.store, &lifecycle.workspace)
        .unwrap();
    assert_ne!(resolved, legacy_id);
    assert_eq!(
        resolved,
        lifecycle_installation_id(&runtime.game_root, runtime.platform)
    );
    runtime.recover_startup_lifecycle(&lifecycle).unwrap();
    assert_eq!(
        fs::read(runtime.game_root.join("data.win")).unwrap(),
        b"other-original"
    );
    assert_eq!(
        fs::read(original_game.join("data.win")).unwrap(),
        b"patched"
    );
}

#[cfg(unix)]
#[test]
fn conflicting_mac_recovery_identities_block_baseline_adoption() {
    let (_root, runtime, lifecycle, legacy_id) = legacy_mac_recovery_fixture();
    let (store, mut workspace, _) = runtime
        .open_lifecycle_context(&lifecycle.store, &lifecycle.workspace)
        .unwrap();
    workspace
        .register_artifact_source("current-baseline", &runtime.game_root.join("data.win"))
        .unwrap();
    let files = vec![InstallFilePlan {
        path: ValidatedRelativePath::parse("data.win").unwrap(),
        path_identity_key: "data.win".into(),
        sha256: sha2_digest(b"patched"),
        size_bytes: 7,
        expected_previous_sha256: Some(sha2_digest(b"patched")),
        source: StagingSource::Artifact {
            source_id: "current-baseline".into(),
        },
    }];
    let current_id = lifecycle_installation_id(&runtime.game_root, runtime.platform);
    let request = OperationRequest::new(
        "conflicting-id",
        "conflicting-id",
        OperationIntent {
            installation_id: current_id.clone(),
            kind: LifecycleOperationKind::Install,
            mod_instance_id: Some("active-patch-set".into()),
            provider: Some(local_patch_provider().unwrap()),
            archive_sha256: None,
            file_plan_fingerprint: Some(file_plan_fingerprint(&files)),
            profile_id: None,
        },
    )
    .unwrap();
    let plan = ValidatedInstallPlan::new(
        request,
        InstallMetadata {
            instance_id: "active-patch-set".into(),
            mod_id: "active-patch-set".into(),
            display_name: "Conflicting baseline".into(),
            version: Some("baseline".into()),
            provider: local_patch_provider().unwrap(),
            archive_sha256: None,
        },
        files,
    )
    .unwrap();
    let mut publisher = ReleaseARuntime::new(store);
    require_lifecycle_success(publisher.install(
        plan,
        lifecycle_identity("conflicting-id", "adopt"),
        &mut workspace,
    ))
    .unwrap();
    assert!(runtime.recover_startup_lifecycle(&lifecycle).is_err());
    assert!(runtime
        .patch_staged_lifecycle(
            &["id".into()],
            "blocked-session",
            &lifecycle.store,
            &lifecycle.workspace,
            |_| {},
            || false
        )
        .is_err());
    assert_eq!(
        fs::read(runtime.game_root.join("data.win")).unwrap(),
        b"patched"
    );
    let store = DurableLifecycleStore::open(&lifecycle.store).unwrap();
    assert!(store.manifest(&legacy_id).unwrap().is_some());
    assert!(store.manifest(&current_id).unwrap().is_some());
    assert!(store.operation_by_id("blocked-session").unwrap().is_none());
}

#[test]
fn tauri_compatibility_path_fails_closed_for_external_patch_tools() {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("patch.bin"), b"external").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="g3mpatch" patch="patch.bin" to="data.win"/></root>"#,
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: root.path().join("tools"),
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let error = runtime
        .patch_staged_compatibility(&["id".into()], "patch-stage-2", |_| {}, || false)
        .unwrap_err();
    assert!(matches!(error, Error::Staging(_)));
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
    assert!(!game.join(JOURNAL_NAME).exists());
}
#[cfg(target_os = "macos")]
#[test]
fn steam_handoff_keeps_native_mac_patches_until_explicit_startup_recovery() {
    use deltamod_updater_launch_runtime::{
        ChildProcess, GameRuntimeConfig, HostPlatform, LaunchError, LaunchSpec, NoopGameLifecycle,
        ProcessSpawner, SteamError, SteamOpener, SteamUri,
    };
    use std::sync::Arc;
    struct NoChild;
    impl ProcessSpawner for NoChild {
        fn spawn(&self, _: &LaunchSpec) -> Result<Box<dyn ChildProcess>, LaunchError> {
            panic!("Steam must not spawn a direct game child");
        }
    }
    struct InspectSteam {
        target: PathBuf,
        fail: bool,
    }
    impl SteamOpener for InspectSteam {
        fn open(&self, _: &SteamUri) -> Result<(), SteamError> {
            assert_eq!(fs::read(&self.target).unwrap(), b"patched");
            if self.fail {
                Err(SteamError::InvalidUri)
            } else {
                Ok(())
            }
        }
    }
    for fail in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let game_root = root.path().join("game");
        let data = "Game.app/Contents/Resources/game.ios";
        let runner = "Game.app/Contents/MacOS/runner";
        let target = game_root.join(data);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::create_dir_all(game_root.join(runner).parent().unwrap()).unwrap();
        fs::write(&target, b"original").unwrap();
        fs::write(game_root.join(runner), b"fixture").unwrap();
        let games = root.path().join("games");
        fs::create_dir(&games).unwrap();
        fs::write(games.join("game.json"), serde_json::to_vec(&serde_json::json!({
            "id":"test.game", "platforms":{"darwin":{"executable":runner,"dataFiles":[data],"bundle":"Game.app"}}
        })).unwrap()).unwrap();
        let store = root.path().join("store.json");
        fs::write(&store, serde_json::to_vec(&serde_json::json!({
            "gamePid":"test.game","gamePath":game_root,"gamePlatform":"darwin","isSteam":true,"steamAppId":"391540"
        })).unwrap()).unwrap();
        let game = GameRuntime::with_adapters(
            GameRuntimeConfig::new(games, store, HostPlatform::Darwin),
            Arc::new(NoChild),
            Arc::new(InspectSteam {
                target: target.clone(),
                fail,
            }),
            Arc::new(NoopGameLifecycle),
        );
        let mods = root.path().join("mods");
        let packet = mods.join("one");
        fs::create_dir_all(&packet).unwrap();
        fs::write(packet.join("new.bin"), b"patched").unwrap();
        fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
        fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
        fs::write(
            packet.join("modding.xml"),
            r#"<root><patch type="override" patch="new.bin" to="data.win"/></root>"#,
        )
        .unwrap();
        let runtime = Runtime {
            game_root,
            mod_root: mods,
            tools_root: root.path().join("tools"),
            hash_cache_path: root.path().join("hash.json"),
            reference_root: None,
            platform: PatchPlatform::Darwin,
            platform_name: "darwin".into(),
            arch: "arm64".into(),
            definition: PlatformDefinition {
                data_files: vec![data.into()],
                patch_layout: "gamemaker-mac-resources".into(),
                content_root: Some("Game.app/Contents/Resources".into()),
            },
        };
        let lifecycle = LifecycleStorageRoots {
            store: root.path().join("lifecycle"),
            workspace: root.path().join("workspace"),
        };
        let result = runtime.patch_and_run(
            &["id".into()],
            "test-steam",
            &lifecycle,
            &game,
            |_| {},
            || false,
        );
        if fail {
            assert!(matches!(result, Err(Error::Launch(_))));
            assert_eq!(fs::read(&target).unwrap(), b"original");
            assert!(game.reserve_launch().is_ok());
        } else {
            assert!(result.unwrap().patched);
            assert_eq!(fs::read(&target).unwrap(), b"patched");
            // A second patch request must fail before touching the first session.
            assert!(runtime
                .patch_and_run(
                    &["id".into()],
                    "second-steam",
                    &lifecycle,
                    &game,
                    |_| {},
                    || false
                )
                .is_err());
            assert_eq!(fs::read(&target).unwrap(), b"patched");
            runtime.recover_startup_lifecycle(&lifecycle).unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"original");
        }
    }
}

#[test]
fn required_file_checks_use_the_same_native_mapping_as_patch_publication() {
    for (layout, content, data, platform) in [
        (
            "gamemaker-mac-resources",
            "Game.app/Contents/Resources",
            "Game.app/Contents/Resources/game.ios",
            PatchPlatform::Darwin,
        ),
        (
            "gamemaker-linux-assets",
            "assets",
            "assets/game.unx",
            PatchPlatform::Linux,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(game.join(content)).unwrap();
        fs::write(game.join(data), b"native game data").unwrap();
        let runtime = Runtime {
            game_root: game,
            mod_root: root.path().join("mods"),
            tools_root: root.path().join("tools"),
            hash_cache_path: root.path().join("hash.json"),
            reference_root: None,
            platform,
            platform_name: "unused".into(),
            arch: "unused".into(),
            definition: PlatformDefinition {
                data_files: vec![data.into()],
                patch_layout: layout.into(),
                content_root: Some(content.into()),
            },
        };
        assert_eq!(runtime.definition.map_patch_target(data).unwrap(), data);
        let required = vec![
            (
                "match".into(),
                vec![RequiredFile {
                    file: Some("data.win".into()),
                    checksum: Some(sha2_digest(b"native game data")),
                }],
            ),
            (
                "wrong-version".into(),
                vec![RequiredFile {
                    file: Some("data.win".into()),
                    checksum: Some(sha2_digest(b"other version")),
                }],
            ),
        ];
        let result = runtime.check_required_files(&required).unwrap();
        assert!(!result["match"].is_incompatible);
        assert!(result["wrong-version"].is_incompatible);
    }
    let unsafe_definition = PlatformDefinition {
        data_files: vec!["../outside".into()],
        patch_layout: "windows-root".into(),
        content_root: None,
    };
    assert!(unsafe_definition.map_patch_target("data.win").is_err());
}

#[test]
fn tool_output_prefixed_log_matches_node_chunk_format() {
    let output = ToolOutput {
        chunks: vec![
            (false, "first stdout".into()),
            (true, "first stderr".into()),
            (false, "second stdout".into()),
        ],
    };
    assert_eq!(
        output.prefixed_log("[G3MTOOL] ", "[G3MTOOL/STDERR] "),
        "[G3MTOOL] first stdout\n[G3MTOOL/STDERR] first stderr\n[G3MTOOL] second stdout\n"
    );
    assert_eq!(output.combined(), "first stdoutfirst stderrsecond stdout");
    assert!(ToolOutput { chunks: vec![] }
        .prefixed_log("[G3MTOOL] ", "[G3MTOOL/STDERR] ")
        .is_empty());
}

#[cfg(unix)]
#[test]
fn legacy_g3m_log_is_stream_ordered_with_node_prefixes() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    let tools = root.path().join("tools");
    let tool_dir = tools.join("g3mtool/linux-x64");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    fs::create_dir_all(&tool_dir).unwrap();
    fs::write(game.join("data.win"), b"original").unwrap();
    fs::write(packet.join("patch.xdelta"), b"patch").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(
        packet.join("meta.toml"),
        "[metadata]
name='Test'
",
    )
    .unwrap();
    fs::write(
        packet.join("modding.xml"),
        r#"<root><patch type="xdelta" patch="patch.xdelta" to="data.win"/></root>"#,
    )
    .unwrap();
    let tool = tool_dir.join("G3MTool");
    let fake_source = root.path().join("fake-g3m-log.rs");
    fs::write(
        &fake_source,
        r#"use std::{env, fs, io::{self, Write as _}, thread, time::Duration};
fn main() {
    thread::sleep(Duration::from_millis(200));
    io::stdout().write_all(b"g3m-out-one\n").unwrap();
    io::stdout().flush().unwrap();
    thread::sleep(Duration::from_millis(150));
    io::stderr().write_all(b"g3m-err-one\n").unwrap();
    io::stderr().flush().unwrap();
    thread::sleep(Duration::from_millis(150));
    io::stdout().write_all(b"g3m-out-two\n").unwrap();
    io::stdout().flush().unwrap();
    let args = env::args().skip(1).collect::<Vec<_>>();
    fs::write(args.last().unwrap(), b"patched").unwrap();
}
"#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compilation = std::process::Command::new(rustc)
        .arg(&fake_source)
        .arg("-o")
        .arg(&tool)
        .output()
        .unwrap();
    assert!(
        compilation.status.success(),
        "{}",
        String::from_utf8_lossy(&compilation.stderr)
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

    let runtime = Runtime {
        game_root: game.clone(),
        mod_root: mods,
        tools_root: tools,
        hash_cache_path: root.path().join("hash.json"),
        reference_root: None,
        platform: PatchPlatform::Linux,
        platform_name: "linux".into(),
        arch: "x64".into(),
        definition: PlatformDefinition {
            data_files: vec!["data.win".into()],
            patch_layout: "windows-root".into(),
            content_root: None,
        },
    };
    let events = std::cell::RefCell::new(Vec::new());
    let result = runtime
        .patch(
            &["id".into()],
            "patch-g3m-log",
            |progress| events.borrow_mut().push(progress),
            || false,
        )
        .unwrap();

    assert!(result.patched, "patch must succeed: {result:?}");
    let log = result.full_log;
    let out_pos = log.find("[G3MTOOL] g3m-out-one");
    let err_pos = log.find("[G3MTOOL/STDERR] g3m-err-one");
    let out_two_pos = log.find("g3m-out-two");
    assert!(
        out_pos.is_some() && err_pos.is_some() && out_two_pos.is_some(),
        "full_log must carry prefixed stdout/stderr chunks: {log:?}"
    );
    assert!(
        out_pos.unwrap() < err_pos.unwrap() && err_pos.unwrap() < out_two_pos.unwrap(),
        "chunks must appear in emission order: {log:?}"
    );
    let event_logs: Vec<String> = events
        .borrow()
        .iter()
        .filter_map(|progress| progress.log.clone())
        .collect();
    assert!(
        event_logs
            .iter()
            .any(|entry| entry.starts_with("[G3MTOOL] ")
                && entry.contains("g3m-out-one")
                && entry.contains("g3m-err-one")),
        "one progress event must carry the combined tool output: {event_logs:?}"
    );
}
