use super::*;
use tempfile::tempdir;

struct Fixture {
    _root: tempfile::TempDir,
    game: PathBuf,
    mod_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let game = root.path().join("game");
        let mod_root = root.path().join("mod");
        fs::create_dir(&game).unwrap();
        fs::create_dir(&mod_root).unwrap();
        fs::write(mod_root.join("source.bin"), b"patch").unwrap();
        Self {
            _root: root,
            game,
            mod_root,
        }
    }

    fn candidate(&self, patch_type: PatchType, target: &str) -> PatchCandidate {
        PatchCandidate {
            patch_type,
            patch: "source.bin".to_owned(),
            to: target.to_owned(),
            mapped_target: target.to_owned(),
            mod_name: "Example".to_owned(),
            mod_id: "example-id".to_owned(),
            mod_root: self.mod_root.clone(),
        }
    }

    fn request(&self, platform: PatchPlatform, patches: Vec<PatchCandidate>) -> PatchPlanRequest {
        PatchPlanRequest {
            game_root: self.game.clone(),
            platform,
            patches,
        }
    }
}

#[test]
fn validates_all_patch_types_and_mapped_targets() {
    let fixture = Fixture::new();
    fs::write(fixture.game.join("merge-a"), b"game").unwrap();
    fs::write(fixture.game.join("merge-b"), b"game").unwrap();
    fs::write(fixture.game.join("game.unx"), b"game").unwrap();
    fs::write(fixture.mod_root.join("script.csx"), b"script").unwrap();
    let mut csx = fixture.candidate(PatchType::Csx, "data.win");
    csx.patch = "script.csx".to_owned();
    csx.mapped_target = "game.unx".to_owned();
    let patches = vec![
        fixture.candidate(PatchType::Override, "direct-a"),
        fixture.candidate(PatchType::Copy, "direct-b"),
        fixture.candidate(PatchType::Xdelta, "merge-a"),
        fixture.candidate(PatchType::G3mPatch, "merge-b"),
        csx,
    ];
    let approval = validate_patch_plan(&fixture.request(PatchPlatform::Linux, patches)).unwrap();
    assert_eq!(approval.operation_count, 5);
    assert_eq!(approval.patch_count, 5);
    assert!(approval.snapshot_count >= 5);
}

#[test]
fn groups_merge_and_csx_operations_without_reordering() {
    let fixture = Fixture::new();
    fs::write(fixture.game.join("merge"), b"game").unwrap();
    fs::write(fixture.game.join("data.win"), b"game").unwrap();
    fs::write(fixture.mod_root.join("script.csx"), b"script").unwrap();
    let mut script_a = fixture.candidate(PatchType::Csx, "data.win");
    script_a.patch = "script.csx".to_owned();
    let script_b = script_a.clone();
    let patches = vec![
        fixture.candidate(PatchType::Xdelta, "merge"),
        fixture.candidate(PatchType::G3mPatch, "merge"),
        script_a,
        script_b,
    ];
    let approval = validate_patch_plan(&fixture.request(PatchPlatform::Linux, patches)).unwrap();
    assert_eq!(approval.operation_count, 2);
}

#[test]
fn selects_windows_case_insensitive_and_posix_sensitive_conflicts() {
    let fixture = Fixture::new();
    let patches = vec![
        fixture.candidate(PatchType::Override, "Data/File"),
        fixture.candidate(PatchType::Copy, "data/file"),
    ];
    assert!(validate_patch_plan(&fixture.request(PatchPlatform::Linux, patches.clone())).is_ok());
    assert!(validate_patch_plan(&fixture.request(PatchPlatform::Darwin, patches.clone())).is_ok());
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Win32, patches))
            .unwrap_err()
            .to_string()
            .contains("modified by both")
    );
}

#[test]
fn rejects_absolute_traversal_encoded_and_empty_paths() {
    let fixture = Fixture::new();
    for unsafe_path in [
        "",
        "../outside",
        "%252e%252e%252foutside",
        "/absolute",
        "C:\\absolute",
        "\\\\server\\share",
        "%zz",
    ] {
        let patch = fixture.candidate(PatchType::Override, unsafe_path);
        assert!(validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![patch])).is_err());
    }
}

#[test]
fn rejects_oversized_and_aggregate_patch_sources() {
    let fixture = Fixture::new();
    let source = fixture.mod_root.join("source.bin");
    let file = fs::File::options().write(true).open(&source).unwrap();
    file.set_len(MAX_PATCH_SOURCE_BYTES + 1).unwrap();
    drop(file);
    let patch = fixture.candidate(PatchType::Override, "target");
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![patch]))
            .unwrap_err()
            .to_string()
            .contains("artifact size limits")
    );

    let file = fs::File::options().write(true).open(&source).unwrap();
    file.set_len(MAX_PATCH_SOURCE_BYTES).unwrap();
    drop(file);
    let patches = (0..5)
        .map(|index| fixture.candidate(PatchType::Override, &format!("target-{index}")))
        .collect::<Vec<_>>();
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, patches))
            .unwrap_err()
            .to_string()
            .contains("artifact size limits")
    );
    let patches = (0..4)
        .map(|index| fixture.candidate(PatchType::Override, &format!("target-{index}")))
        .collect::<Vec<_>>();
    assert!(validate_patch_plan(&fixture.request(PatchPlatform::Linux, patches)).is_ok());
}

#[test]
fn rejects_conflicting_patch_kinds_and_missing_merge_targets() {
    let fixture = Fixture::new();
    let direct_merge = vec![
        fixture.candidate(PatchType::Override, "same"),
        fixture.candidate(PatchType::Xdelta, "same"),
    ];
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, direct_merge))
            .unwrap_err()
            .to_string()
            .contains("direct and merge")
    );

    let missing = fixture.candidate(PatchType::G3mPatch, "missing");
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![missing]))
            .unwrap_err()
            .to_string()
            .contains("does not exist")
    );
}

#[test]
fn enforces_csx_extension_target_and_existing_regular_file() {
    let fixture = Fixture::new();
    let wrong_extension = fixture.candidate(PatchType::Csx, "data.win");
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![wrong_extension]))
            .unwrap_err()
            .to_string()
            .contains(".csx extension")
    );

    fs::write(fixture.mod_root.join("script.csx"), b"script").unwrap();
    let mut missing = fixture.candidate(PatchType::Csx, "data.win");
    missing.patch = "script.csx".to_owned();
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![missing.clone()]))
            .unwrap_err()
            .to_string()
            .contains("does not exist")
    );

    fs::write(fixture.game.join("target.txt"), b"game").unwrap();
    missing.to = "target.txt".to_owned();
    missing.mapped_target = "target.txt".to_owned();
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![missing]))
            .unwrap_err()
            .to_string()
            .contains("GameMaker data file")
    );
}

#[test]
fn rejects_source_and_target_hardlinks() {
    let fixture = Fixture::new();
    fs::hard_link(
        fixture.mod_root.join("source.bin"),
        fixture.mod_root.join("second"),
    )
    .unwrap();
    let patch = fixture.candidate(PatchType::Override, "target");
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![patch]))
            .unwrap_err()
            .to_string()
            .contains("hardlink")
    );
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_sources_targets_and_ancestors() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    symlink(
        fixture.mod_root.join("source.bin"),
        fixture.mod_root.join("linked"),
    )
    .unwrap();
    let mut source_link = fixture.candidate(PatchType::Override, "target");
    source_link.patch = "linked".to_owned();
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![source_link])).is_err()
    );

    symlink(
        fixture.mod_root.join("source.bin"),
        fixture.game.join("linked-target"),
    )
    .unwrap();
    let target_link = fixture.candidate(PatchType::Override, "linked-target");
    assert!(
        validate_patch_plan(&fixture.request(PatchPlatform::Linux, vec![target_link])).is_err()
    );
}
