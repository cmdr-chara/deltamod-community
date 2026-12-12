use super::super::PlatformDefinition;
use super::*;

fn fixture(target: &str, patch_type: &str) -> (tempfile::TempDir, Runtime) {
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let mods = root.path().join("mods");
    let packet = mods.join("one");
    fs::create_dir_all(&game).unwrap();
    fs::create_dir_all(&packet).unwrap();
    if let Some(parent) = Path::new(target).parent() {
        fs::create_dir_all(game.join(parent)).unwrap();
    }
    if patch_type != "override-absent" {
        fs::write(game.join(target), b"original").unwrap();
    }
    let (kind, source) = match patch_type {
        "csx" => ("csx", "script.csx"),
        "g3m" => ("g3mpatch", "patch.bin"),
        _ => ("override", "new.bin"),
    };
    fs::write(packet.join(source), b"patched").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"id"}"#).unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        format!(r#"<root><patch type="{kind}" patch="{source}" to="{target}"/></root>"#),
    )
    .unwrap();
    let runtime = Runtime {
        game_root: game,
        mod_root: mods,
        tools_root: root.path().join("missing-tools"),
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
    (root, runtime)
}

#[test]
fn reference_rename_detection_matches_node_unicode_lowercase() {
    assert!(!target_requires_reference(
        Path::new("chapter1_windows/Ä.WIN"),
        Path::new("chapter1_mac/ä.win")
    ));
    assert!(target_requires_reference(
        Path::new("chapter1_windows/data.win"),
        Path::new("chapter1_mac/game.ios")
    ));
}

#[test]
fn internal_stage_does_not_mutate_game_and_is_deterministic() {
    let (_root, runtime) = fixture("data.win", "override");
    let first = runtime
        .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
        .unwrap();
    assert_eq!(
        fs::read(runtime.game_root.join("data.win")).unwrap(),
        b"original"
    );
    assert!(!runtime.game_root.join(super::super::JOURNAL_NAME).exists());
    let second = runtime
        .stage_patch_outputs(&["id".into()], "stage-2", |_| {}, || false)
        .unwrap();
    assert_eq!(
        first.artifacts()[0].target(),
        second.artifacts()[0].target()
    );
    assert_eq!(
        first.artifacts()[0].sha256(),
        second.artifacts()[0].sha256()
    );
    assert!(first.verify().is_ok());
}

#[test]
fn unavailable_mechanisms_fail_closed_before_reading_patches() {
    for (kind, source, mechanism, code) in [
        (
            "g3m",
            "patch.bin",
            PatchMechanism::G3m,
            StagingErrorCode::ToolUnavailable,
        ),
        (
            "csx",
            "script.csx",
            PatchMechanism::Csx,
            StagingErrorCode::SandboxUnavailable,
        ),
    ] {
        let (_root, runtime) = fixture("data.win", kind);
        fs::remove_file(runtime.mod_root.join("one").join(source)).unwrap();
        let error = runtime
            .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
            .unwrap_err();
        assert_eq!(error.code(), code);
        assert_eq!(error.mechanism(), Some(mechanism));
        assert_eq!(error.diagnostic().unwrap().detail(), code.as_str());
        assert!(!runtime.game_root.join(super::super::JOURNAL_NAME).exists());
    }
}

#[test]
fn csx_readiness_and_staging_explain_the_same_unavailable_capability() {
    let (_root, runtime) = fixture("data.win", "csx");
    let script = runtime.mod_root.join("one/script.csx");
    // A missing script must still produce the capability error, without
    // inspecting script contents or trying to execute the bundled CLI.
    fs::remove_file(&script).unwrap();
    let readiness = runtime.packet_staging_readiness("one").unwrap_err();
    let staging = runtime
        .stage_patch_outputs(&["id".into()], "unsupported-csx", |_| {}, || false)
        .unwrap_err();
    assert_eq!(readiness.code(), StagingErrorCode::SandboxUnavailable);
    assert_eq!(readiness.code(), staging.code());
    assert_eq!(readiness.to_string(), staging.to_string());
    assert!(staging
        .to_string()
        .starts_with("CSX script mods are not supported by this desktop build."));
    assert!(staging
        .to_string()
        .contains("xdelta, G3M, or file-replacement"));
    assert!(staging
        .to_string()
        .ends_with("The mod was not applied and the game was not launched."));
    assert_eq!(
        fs::read(runtime.game_root.join("data.win")).unwrap(),
        b"original"
    );
    assert!(!runtime.game_root.join(super::super::JOURNAL_NAME).exists());
}

/// A native executable exercises Linux's pinned /proc/self/fd launch path,
/// which cannot execute a CLOEXEC shebang script.
#[cfg(unix)]
fn install_fake_g3m(runtime: &Runtime) {
    let tool = runtime.tools_root.join("g3mtool/linux-x64/G3MTool");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    let source = tool.with_extension("rs");
    fs::write(
        &source,
        r#"fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    assert_eq!(args[0], "patch");
    let (parts, out) = if args[1] == "apply" {
        (&args[3..4], &args[4])
    } else {
        assert_eq!(args[args.len() - 2], "-a");
        (&args[3..args.len() - 2], &args[args.len() - 1])
    };
    let mut bytes = std::fs::read(&args[2]).unwrap();
    for part in parts {
        let patch = std::fs::read(part).unwrap();
        if patch.windows(3).any(|window| window == b"bad") {
            eprintln!("checksum mismatch");
            std::process::exit(1);
        }
        bytes.extend(patch);
    }
    std::fs::write(out, bytes).unwrap();
}"#,
    )
    .unwrap();
    let output = std::process::Command::new("rustc")
        .args(["--crate-name", "fake_g3m", "--edition=2021"])
        .arg(&source)
        .arg("-o")
        .arg(&tool)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
fn add_packet(runtime: &Runtime, id: &str, patch: &[u8], to: &str) {
    let packet = runtime.mod_root.join(id);
    fs::create_dir_all(&packet).unwrap();
    fs::write(packet.join("mod.xdelta"), patch).unwrap();
    fs::write(
        packet.join("__deltaID.json"),
        format!(r#"{{"uniqueId":"{id}"}}"#),
    )
    .unwrap();
    fs::write(packet.join("meta.toml"), "[metadata]\nname='Test'\n").unwrap();
    fs::write(
        packet.join("modding.xml"),
        format!(r#"<root><patch type="xdelta" patch="mod.xdelta" to="{to}"/></root>"#),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn g3m_patches_are_applied_and_merged_on_a_private_copy() {
    let (_root, runtime) = fixture("data.win", "override");
    fs::remove_dir_all(runtime.mod_root.join("one")).unwrap();
    install_fake_g3m(&runtime);
    add_packet(&runtime, "a", b"+a", "data.win");
    let single = runtime
        .stage_patch_outputs(&["a".into()], "stage-1", |_| {}, || false)
        .unwrap();
    assert_eq!(single.artifacts().len(), 1);
    assert_eq!(single.artifacts()[0].target().relative_path(), "data.win");
    assert_eq!(
        fs::read(single.artifacts()[0].path()).unwrap(),
        b"original+a"
    );
    single.discard_verified().unwrap();

    add_packet(&runtime, "b", b"+b", "data.win");
    let merged = runtime
        .stage_patch_outputs(&["a".into(), "b".into()], "stage-2", |_| {}, || false)
        .unwrap();
    assert_eq!(merged.artifacts().len(), 1);
    assert_eq!(
        fs::read(merged.artifacts()[0].path()).unwrap(),
        b"original+a+b"
    );
    assert!(merged.verify().is_ok());
    assert_eq!(
        fs::read(runtime.game_root.join("data.win")).unwrap(),
        b"original"
    );
}

#[cfg(unix)]
#[test]
fn mixed_case_merge_targets_follow_the_platform_and_keep_selection_order() {
    for (platform, expected_count) in [(PatchPlatform::Win32, 1), (PatchPlatform::Linux, 2)] {
        let (_root, mut runtime) = fixture("data.win", "override");
        fs::remove_dir_all(runtime.mod_root.join("one")).unwrap();
        // Two real files let a Linux host exercise both plan policies. A
        // Windows filesystem naturally resolves the spellings to one file.
        fs::write(runtime.game_root.join("DATA.WIN"), b"original").unwrap();
        install_fake_g3m(&runtime);
        runtime.platform = platform;
        add_packet(&runtime, "a", b"+a", "data.win");
        add_packet(&runtime, "b", b"+b", "DATA.WIN");
        let staged = runtime
            .stage_patch_outputs(&["b".into(), "a".into()], "mixed-case", |_| {}, || false)
            .unwrap();
        assert_eq!(staged.artifacts().len(), expected_count);
        if platform == PatchPlatform::Win32 {
            assert_eq!(staged.artifacts()[0].target().relative_path(), "DATA.WIN");
            assert_eq!(
                fs::read(staged.artifacts()[0].path()).unwrap(),
                b"original+b+a"
            );
        }
        staged.verify().unwrap();
        assert_eq!(
            fs::read(runtime.game_root.join("data.win")).unwrap(),
            b"original"
        );
        staged.discard_verified().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn g3m_failures_name_the_target_without_tool_output() {
    let (_root, mut runtime) = fixture("data.win", "override");
    fs::remove_dir_all(runtime.mod_root.join("one")).unwrap();
    install_fake_g3m(&runtime);
    add_packet(&runtime, "a", b"bad", "data.win");
    let error = runtime
        .stage_patch_outputs(&["a".into()], "stage-1", |_| {}, || false)
        .unwrap_err();
    assert_eq!(error.code(), StagingErrorCode::ToolFailed);
    let message = error.to_string();
    assert!(message.contains("\"data.win\""), "{message}");
    assert!(!message.contains("checksum"), "{message}");
    runtime.tools_root = runtime.tools_root.join("elsewhere");
    assert_eq!(
        runtime.packet_staging_readiness("a").unwrap_err().code(),
        StagingErrorCode::ToolUnavailable
    );
}

#[cfg(unix)]
#[test]
fn mac_data_file_patches_use_the_windows_reference_copy() {
    let (root, mut runtime) = fixture("data.win", "override");
    fs::remove_dir_all(runtime.mod_root.join("one")).unwrap();
    install_fake_g3m(&runtime);
    let resources = "DELTARUNE.app/Contents/Resources";
    fs::create_dir_all(runtime.game_root.join(resources).join("chapter3_mac")).unwrap();
    fs::write(
        runtime
            .game_root
            .join(resources)
            .join("chapter3_mac/game.ios"),
        b"mac",
    )
    .unwrap();
    runtime.platform = PatchPlatform::Darwin;
    runtime.definition = PlatformDefinition {
        data_files: vec![format!("{resources}/game.ios")],
        patch_layout: "deltarune-mac-resources".into(),
        content_root: Some(resources.into()),
    };
    add_packet(&runtime, "a", b"+a", "./chapter3_windows/data.win");

    let error = runtime.packet_staging_readiness("a").unwrap_err();
    assert_eq!(error.code(), StagingErrorCode::ReferenceUnavailable);
    assert!(error.to_string().contains("chapter3_windows/data.win"));

    let reference = root.path().join("reference");
    fs::create_dir_all(reference.join("chapter3_windows")).unwrap();
    fs::write(reference.join("chapter3_windows/data.win"), b"windows").unwrap();
    runtime.reference_root = Some(reference);
    fs::write(runtime.mod_root.join("a/meta.toml"), format!(
            "[[neededFiles]]\nfile='chapter3_windows/data.win'\nchecksum='{}'\n[metadata]\nname='Test'\n",
            super::super::sha2_digest(b"windows"),
        )).unwrap();
    runtime.check_selected_legacy_mods(&["a".into()]).unwrap();
    runtime.packet_staging_readiness("a").unwrap();
    let staged = runtime
        .stage_patch_outputs(&["a".into()], "stage-1", |_| {}, || false)
        .unwrap();
    let artifact = &staged.artifacts()[0];
    assert_eq!(
        artifact.target().relative_path(),
        format!("{resources}/chapter3_mac/game.ios")
    );
    assert_eq!(fs::read(artifact.path()).unwrap(), b"windows+a");
    assert_eq!(
        fs::read(
            runtime
                .game_root
                .join(resources)
                .join("chapter3_mac/game.ios")
        )
        .unwrap(),
        b"mac"
    );
}

#[cfg(unix)]
#[test]
fn mac_g3mpatches_apply_to_the_native_data_file_without_references() {
    let (_root, mut runtime) = fixture("data.win", "override");
    fs::remove_dir_all(runtime.mod_root.join("one")).unwrap();
    install_fake_g3m(&runtime);
    let resources = "DELTARUNE.app/Contents/Resources";
    fs::create_dir_all(runtime.game_root.join(resources).join("chapter3_mac")).unwrap();
    fs::write(
        runtime
            .game_root
            .join(resources)
            .join("chapter3_mac/game.ios"),
        b"mac",
    )
    .unwrap();
    runtime.platform = PatchPlatform::Darwin;
    runtime.definition = PlatformDefinition {
        data_files: vec![format!("{resources}/game.ios")],
        patch_layout: "deltarune-mac-resources".into(),
        content_root: Some(resources.into()),
    };
    let packet = runtime.mod_root.join("a");
    fs::create_dir_all(&packet).unwrap();
    fs::write(packet.join("mod.g3mpatch"), b"+a").unwrap();
    fs::write(packet.join("__deltaID.json"), r#"{"uniqueId":"a"}"#).unwrap();
    fs::write(
            packet.join("modding.xml"),
            r#"<root><patch type="g3mpatch" patch="mod.g3mpatch" to="./chapter3_windows/data.win"/></root>"#,
        )
        .unwrap();

    // The checksum was declared for the Windows bytes; with no reference
    // copy it cannot be verified, but it must not block a g3mpatch.
    fs::write(
            packet.join("meta.toml"),
            format!(
                "[[neededFiles]]\nfile='chapter3_windows/data.win'\nchecksum='{}'\n[metadata]\nname='Test'\n",
                super::super::sha2_digest(b"windows"),
            ),
        )
        .unwrap();
    runtime.check_selected_legacy_mods(&["a".into()]).unwrap();
    runtime.packet_staging_readiness("a").unwrap();
    let staged = runtime
        .stage_patch_outputs(&["a".into()], "stage-1", |_| {}, || false)
        .unwrap();
    let artifact = &staged.artifacts()[0];
    assert_eq!(
        artifact.target().relative_path(),
        format!("{resources}/chapter3_mac/game.ios")
    );
    assert_eq!(fs::read(artifact.path()).unwrap(), b"mac+a");
    assert_eq!(
        fs::read(
            runtime
                .game_root
                .join(resources)
                .join("chapter3_mac/game.ios")
        )
        .unwrap(),
        b"mac"
    );

    // A stored reference copy stays the preferred base, since declared
    // checksums verify those exact bytes.
    let reference = runtime.game_root.parent().unwrap().join("reference");
    fs::create_dir_all(reference.join("chapter3_windows")).unwrap();
    fs::write(reference.join("chapter3_windows/data.win"), b"windows").unwrap();
    runtime.reference_root = Some(reference);
    runtime.check_selected_legacy_mods(&["a".into()]).unwrap();
    let staged = runtime
        .stage_patch_outputs(&["a".into()], "stage-2", |_| {}, || false)
        .unwrap();
    assert_eq!(
        fs::read(staged.artifacts()[0].path()).unwrap(),
        b"windows+a"
    );
}

#[test]
fn verify_rejects_same_content_output_and_target_replacements() {
    let (_root, runtime) = fixture("data.win", "override");
    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
        .unwrap();
    let output = staged.artifacts()[0].path().to_owned();
    let replacement = output.with_file_name("swapped-output.bin");
    fs::write(&replacement, b"patched").unwrap();
    fs::remove_file(&output).unwrap();
    fs::rename(&replacement, &output).unwrap();
    assert_eq!(
        staged.verify().unwrap_err().code(),
        StagingErrorCode::InvalidOutput
    );

    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-2", |_| {}, || false)
        .unwrap();
    let target = runtime.game_root.join("data.win");
    let replacement = target.with_file_name("swapped-target.bin");
    fs::write(&replacement, b"original").unwrap();
    fs::remove_file(&target).unwrap();
    fs::rename(&replacement, &target).unwrap();
    assert_eq!(
        staged.verify().unwrap_err().code(),
        StagingErrorCode::TargetChanged
    );
}

#[test]
fn verify_rejects_created_absent_target_and_replaced_ancestor() {
    let (_root, runtime) = fixture("new/path.bin", "override-absent");
    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
        .unwrap();
    fs::write(runtime.game_root.join("new/path.bin"), b"surprise").unwrap();
    assert_eq!(
        staged.verify().unwrap_err().code(),
        StagingErrorCode::TargetChanged
    );

    let (_root, runtime) = fixture("nested/data.win", "override");
    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-2", |_| {}, || false)
        .unwrap();
    let nested = runtime.game_root.join("nested");
    let moved = runtime.game_root.join("nested-old");
    fs::rename(&nested, &moved).unwrap();
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("data.win"), b"original").unwrap();
    assert_eq!(
        staged.verify().unwrap_err().code(),
        StagingErrorCode::TargetChanged
    );
}

#[test]
fn verify_rejects_replaced_game_root_identity() {
    let (root, runtime) = fixture("data.win", "override");
    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
        .unwrap();
    let moved = root.path().join("game-old");
    fs::rename(&runtime.game_root, &moved).unwrap();
    fs::create_dir(&runtime.game_root).unwrap();
    fs::write(runtime.game_root.join("data.win"), b"original").unwrap();
    assert_eq!(
        staged.verify().unwrap_err().code(),
        StagingErrorCode::TargetChanged
    );
}

#[test]
fn verify_rejects_target_precondition_outside_private_game_root() {
    let (root, runtime) = fixture("data.win", "override");
    let mut staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
        .unwrap();
    staged.artifacts[0].target_precondition.path = root.path().join("outside.bin");
    assert_eq!(
        staged.verify().unwrap_err().code(),
        StagingErrorCode::TargetChanged
    );
}

#[test]
fn drop_retains_workspace_for_parent_owned_safe_cleanup() {
    let parent = tempfile::tempdir().unwrap();
    let workspace = OwnedWorkspace::create_in(parent.path()).unwrap();
    let original = workspace.path().to_owned();
    fs::write(original.join("owned"), b"retain").unwrap();
    drop(workspace);
    assert_eq!(fs::read(original.join("owned")).unwrap(), b"retain");

    let parent = tempfile::tempdir().unwrap();
    let workspace = OwnedWorkspace::create_in(parent.path()).unwrap();
    let original = workspace.path().to_owned();
    let moved = parent.path().join("moved-workspace");
    fs::rename(&original, &moved).unwrap();
    fs::create_dir(&original).unwrap();
    fs::write(original.join("sentinel"), b"keep").unwrap();
    drop(workspace);
    assert_eq!(fs::read(original.join("sentinel")).unwrap(), b"keep");
}

#[test]
fn verified_discard_removes_only_the_owned_empty_workspace() {
    let (_root, runtime) = fixture("data.win", "override");
    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
        .unwrap();
    let workspace = staged.workspace_path().to_owned();
    staged.discard_verified().unwrap();
    assert!(!workspace.exists());

    let (_root, runtime) = fixture("data.win", "override");
    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-2", |_| {}, || false)
        .unwrap();
    let workspace = staged.workspace_path().to_owned();
    fs::write(workspace.join("unexpected"), b"retain").unwrap();
    assert_eq!(
        staged.discard_verified().unwrap_err().code(),
        StagingErrorCode::Io
    );
    assert_eq!(fs::read(workspace.join("unexpected")).unwrap(), b"retain");
}

#[test]
fn target_keys_follow_windows_case_semantics() {
    assert_eq!(
        target_key("Folder/Data.WIN", PatchPlatform::Win32),
        target_key("folder/data.win", PatchPlatform::Win32)
    );
    assert_ne!(
        target_key("Folder/Data.WIN", PatchPlatform::Linux),
        target_key("folder/data.win", PatchPlatform::Linux)
    );
}

#[test]
fn staged_output_hardlinks_are_rejected() {
    let (_root, runtime) = fixture("data.win", "override");
    let staged = runtime
        .stage_patch_outputs(&["id".into()], "stage-1", |_| {}, || false)
        .unwrap();
    let artifact = staged.artifacts()[0].path();
    let alias = staged.workspace_path().join("alias");
    match fs::hard_link(artifact, &alias) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
            ) =>
        {
            return;
        }
        Err(error) => panic!("hard-link setup failed unexpectedly: {error}"),
    }
    assert_eq!(
        staged.verify().unwrap_err().code(),
        StagingErrorCode::InvalidOutput
    );
}

#[test]
fn public_diagnostics_are_stable_classifications_only() {
    let error = StagingError::new(
        StagingErrorCode::SandboxUnavailable,
        Some(PatchMechanism::Csx),
    );
    assert_eq!(
        error.diagnostic().unwrap().detail(),
        "PATCH_STAGING_SANDBOX_UNAVAILABLE"
    );
    assert!(!error.to_string().contains(['\\', '/']));
    assert!(error
        .to_string()
        .contains("The mod was not applied and the game was not launched."));
}
