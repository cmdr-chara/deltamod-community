use super::*;
use std::io::Write;
use zip::write::SimpleFileOptions;

#[test]
fn lifecycle_path_identity_keys_follow_platform_case_semantics() {
    #[cfg(windows)]
    assert_eq!(
        lifecycle_path_identity_key(r"Example\__deltaID.json"),
        "example/__deltaid.json"
    );

    #[cfg(not(windows))]
    assert_eq!(
        lifecycle_path_identity_key("Example/__deltaID.json"),
        "Example/__deltaID.json"
    );
}

fn state() -> (AppState, PathBuf) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("deltamod-lifecycle-channel-{nonce}"));
    fs::create_dir_all(&root).unwrap();
    let resources = root.join("resources");
    fs::create_dir(&resources).unwrap();
    (
        AppState::initialize(root.join("data"), resources).unwrap(),
        root,
    )
}

#[cfg(unix)]
#[test]
fn package_identity_rejects_hardlinked_manifest_files() {
    let (state, root) = state();
    let package = state.data_root.root.join("mods/package");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("manifest.json"), br#"{"uid":"uid"}"#).unwrap();
    assert!(resolve_package_root(&state, "package", "uid")
        .unwrap()
        .is_some());

    let shared = root.join("shared-manifest.json");
    fs::rename(package.join("manifest.json"), &shared).unwrap();
    fs::hard_link(&shared, package.join("manifest.json")).unwrap();
    assert!(resolve_package_root(&state, "package", "uid").is_err());
    let _ = fs::remove_dir_all(root);
}

fn replacement_archive(root: &Path) -> PathBuf {
    let path = root.join("replacement.zip");
    let file = fs::File::create(&path).unwrap();
    let mut archive = zip::ZipWriter::new(file);
    for (name, bytes) in [
            (
                "meta.toml",
                b"[metadata]\nname='Example'\nversion='2.0'\npackageID='example.mod'\ngame='deltarune'\n"
                    .as_slice(),
            ),
            ("modding.xml", b"<mod version='2'/>".as_slice()),
            ("new.dat", b"new-version".as_slice()),
        ] {
            archive
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            archive.write_all(bytes).unwrap();
        }
    archive.finish().unwrap();
    path
}

fn imported_profile_packet(state: &AppState, root: &Path) -> PathBuf {
    let games = root.join("resources/games");
    fs::create_dir_all(&games).unwrap();
    fs::write(
        games.join("fixture.json"),
        r#"{"id":"test.game","name":"Fixture","exeName":"GAME.exe","availableFeatures":[]}"#,
    )
    .unwrap();
    fs::create_dir_all(state.game_store_path.parent().unwrap()).unwrap();
    fs::write(&state.game_store_path, r#"{"gamePid":"test.game"}"#).unwrap();
    deltamod_archive_import_runtime::import_archive_with_source(
        &replacement_archive(root),
        &state.data_root.root.join("packets"),
        ArchiveLimits::default(),
        None,
        || false,
        |_| deltamod_archive_import_runtime::DuplicateDecision::Cancel,
    )
    .unwrap()
    .destination
}

// Reproduce the pre-fix adapter's adoption plan so the persisted manifest and
// subsequently captured lock retain the historical v2 fingerprint.
fn persist_legacy_adoption(state: &AppState, packet: &Path) -> String {
    let records = super::super::runtime::mod_list(state, "lifecycle:getInstalledMods").unwrap();
    let record = &records[0];
    let uid = record["uid"].as_str().unwrap();
    let library = state.data_root.root.join("packets");
    let entries = package_files(&library, packet).unwrap();
    let snapshot = ensure_package_snapshot(state, &library, &entries).unwrap();
    let files = entries
        .into_iter()
        .map(|entry| InstallFilePlan {
            path_identity_key: lifecycle_path_identity_key(entry.relative.as_str()),
            path: entry.relative.clone(),
            sha256: entry.sha256.clone(),
            size_bytes: entry.size,
            expected_previous_sha256: Some(entry.sha256),
            source: StagingSource::ArtifactTree {
                source_id: snapshot.source_id.clone(),
                source_path: entry.relative,
            },
        })
        .collect::<Vec<_>>();
    let fingerprint = file_plan_fingerprint(&files);
    let provider = provider_ref(record, uid).unwrap();
    let request = OperationRequest::new(
        "legacy-adoption",
        "legacy-adoption",
        OperationIntent {
            installation_id: PACKETS_INSTALLATION.into(),
            kind: LifecycleOperationKind::Install,
            mod_instance_id: Some(uid.into()),
            provider: Some(provider.clone()),
            archive_sha256: Some(snapshot.sha256.clone()),
            file_plan_fingerprint: Some(fingerprint.clone()),
            profile_id: None,
        },
    )
    .unwrap();
    let plan = ValidatedInstallPlan::new(
        request,
        InstallMetadata {
            instance_id: uid.into(),
            mod_id: "example.mod".into(),
            display_name: record["name"].as_str().unwrap().into(),
            version: Some(record["version"].as_str().unwrap().into()),
            provider,
            archive_sha256: Some(snapshot.sha256),
        },
        files,
    )
    .unwrap();
    let workspace_root = library_workspace_root(state, PACKETS_INSTALLATION);
    fs::create_dir_all(&workspace_root).unwrap();
    let mut workspace = OsLifecycleWorkspace::open(library, workspace_root).unwrap();
    workspace
        .register_artifact_tree_source(&snapshot.source_id, &snapshot.root)
        .unwrap();
    require_success(ReleaseARuntime::new(open_store(state).unwrap()).install(
        plan,
        identity("legacy-adoption"),
        &mut workspace,
    ))
    .unwrap();
    fingerprint
}

fn captured_profile(state: &AppState, profile_id: &str) -> ProfileLockfile {
    let value = dispatch(
        state,
        "lifecycle:createProfileFromCurrent",
        &[json!(profile_id), json!(PACKETS_INSTALLATION)],
    )
    .unwrap()
    .unwrap();
    serde_json::from_value(value["profile"].clone()).unwrap()
}

fn assert_profile_restored(state: &AppState, profile: &ProfileLockfile, packet: &Path) {
    let result = dispatch(
        state,
        "lifecycle:switchProfile",
        &[json!(profile.profile_id), json!("restore-captured")],
    )
    .unwrap()
    .unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(fs::read(packet.join("new.dat")).unwrap(), b"new-version");
    let catalog = authoritative_catalog(state).unwrap();
    assert_eq!(catalog["errors"], json!([]));
    assert_eq!(catalog["installedMods"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["verificationResults"][0]["state"], "healthy");
    assert_eq!(catalog["gameHealthReports"][0]["state"], "healthy");
    assert_eq!(
        catalog["installedMods"][0]["filePlanFingerprint"],
        profile.mods[0].file_plan_fingerprint
    );
    let status = operation_status(state, "restore-captured").unwrap();
    assert_eq!(status["operation"]["state"], "succeeded");
    let active = open_store(state)
        .unwrap()
        .active_profile(PACKETS_INSTALLATION)
        .unwrap()
        .unwrap();
    assert_eq!(active.profile_id(), profile.profile_id);
    assert_eq!(active.lock_fingerprint(), profile.fingerprint().unwrap());
}

#[test]
fn captured_imported_profile_restores_after_uninstall_with_and_without_repair() {
    for repair in [false, true] {
        let (state, root) = state();
        let packet = imported_profile_packet(&state, &root);
        let catalog = authoritative_catalog(&state).unwrap();
        assert_eq!(catalog["verificationResults"][0]["state"], "healthy");
        let uid = catalog["installedMods"][0]["instanceId"].as_str().unwrap();
        if repair {
            fs::remove_file(packet.join("new.dat")).unwrap();
            let result = repair_mod(&state, PACKETS_INSTALLATION, uid, "repair-missing").unwrap();
            assert_eq!(result["repaired"], true);
            assert_eq!(fs::read(packet.join("new.dat")).unwrap(), b"new-version");
        }
        let profile = captured_profile(&state, "captured");
        let current =
            switch_profile(&state, &[json!("captured"), json!("activate-current")]).unwrap();
        assert_eq!(current["ok"], true);
        let before_noop = open_store(&state)
            .unwrap()
            .manifest(PACKETS_INSTALLATION)
            .unwrap();
        switch_profile(
            &state,
            &[json!("captured"), json!("activate-current-again")],
        )
        .unwrap();
        assert_eq!(
            open_store(&state)
                .unwrap()
                .manifest(PACKETS_INSTALLATION)
                .unwrap(),
            before_noop
        );
        uninstall_mod(&state, PACKETS_INSTALLATION, uid, "remove-current").unwrap();
        assert!(!packet.exists());
        assert_profile_restored(&state, &profile, &packet);
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn persisted_legacy_adoption_and_profile_restore_without_rewriting_lock() {
    let (state, root) = state();
    let packet = imported_profile_packet(&state, &root);
    let legacy_fingerprint = persist_legacy_adoption(&state, &packet);
    let catalog = authoritative_catalog(&state).unwrap();
    assert_eq!(
        catalog["installedMods"][0]["filePlanFingerprint"],
        legacy_fingerprint
    );
    let profile = captured_profile(&state, "legacy-captured");
    assert_eq!(profile.mods[0].file_plan_fingerprint, legacy_fingerprint);
    let canonical_lock = profile.to_canonical_json().unwrap();
    drop(state);

    let state = AppState::initialize(root.join("data"), root.join("resources")).unwrap();
    let persisted = state
        .profile_registry
        .lock()
        .unwrap()
        .get("legacy-captured")
        .unwrap();
    assert_eq!(persisted.to_canonical_json().unwrap(), canonical_lock);
    assert_eq!(
        open_store(&state)
            .unwrap()
            .manifest(PACKETS_INSTALLATION)
            .unwrap()
            .unwrap()
            .records[0]
            .file_plan_fingerprint,
        legacy_fingerprint
    );
    switch_profile(
        &state,
        &[json!("legacy-captured"), json!("activate-legacy")],
    )
    .unwrap();
    uninstall_mod(
        &state,
        PACKETS_INSTALLATION,
        &profile.mods[0].instance_id,
        "uninstall-legacy",
    )
    .unwrap();
    assert!(!packet.exists());
    drop(state);

    let state = AppState::initialize(root.join("data"), root.join("resources")).unwrap();
    assert_profile_restored(&state, &persisted, &packet);
    assert_eq!(
        state
            .profile_registry
            .lock()
            .unwrap()
            .get("legacy-captured")
            .unwrap()
            .to_canonical_json()
            .unwrap(),
        canonical_lock
    );
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn profile_restore_rejects_changed_cache_and_unclaimed_files_including_failed_replay() {
    for legacy in [false, true] {
        let (state, root) = state();
        let packet = imported_profile_packet(&state, &root);
        if legacy {
            persist_legacy_adoption(&state, &packet);
        }
        authoritative_catalog(&state).unwrap();
        let profile = captured_profile(&state, "protected");
        uninstall_mod(
            &state,
            PACKETS_INSTALLATION,
            &profile.mods[0].instance_id,
            "remove-protected",
        )
        .unwrap();
        let cached_payload = state
            .data_root
            .root
            .join(ARTIFACT_CACHE_DIRECTORY)
            .join(&profile.mods[0].archive_sha256)
            .join("example.mod/new.dat");
        fs::write(&cached_payload, b"changed-cache").unwrap();
        assert_eq!(
            switch_profile(&state, &[json!("protected"), json!("reject-cache")]),
            Err("PROFILE_SOURCE_UNAVAILABLE:file_plan_mismatch".into())
        );
        assert!(!packet.exists());
        fs::write(&cached_payload, b"new-version").unwrap();

        // Even identical unclaimed bytes require explicit adoption consent.
        // Accepting a historical source identity must not grant that consent.
        fs::create_dir_all(&packet).unwrap();
        fs::write(packet.join("new.dat"), b"new-version").unwrap();
        for _ in 0..2 {
            assert_eq!(
                switch_profile(&state, &[json!("protected"), json!("reject-unclaimed")]),
                Err("external_modification".into())
            );
            assert_eq!(fs::read(packet.join("new.dat")).unwrap(), b"new-version");
            assert!(!packet.join("meta.toml").exists());
            assert!(open_store(&state)
                .unwrap()
                .active_profile(PACKETS_INSTALLATION)
                .unwrap()
                .is_none());
        }
        assert_eq!(
            operation_status(&state, "reject-unclaimed").unwrap()["operation"]["state"],
            "failed"
        );
        fs::remove_file(packet.join("new.dat")).unwrap();
        fs::remove_dir(&packet).unwrap();
        assert_profile_restored(&state, &profile, &packet);
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn existing_operation_only_acknowledges_terminal_success() {
    use deltamod_product_contracts::{fixtures, OperationRecord, OperationState};

    for (state, expected) in [
        (OperationState::Succeeded, Ok(())),
        (OperationState::Queued, Err("installation_busy".into())),
        (OperationState::Running, Err("installation_busy".into())),
        (OperationState::Cancelling, Err("installation_busy".into())),
        (
            OperationState::RecoveryRequired,
            Err("recovery_required".into()),
        ),
        (OperationState::Recovered, Err("recovery_required".into())),
        (OperationState::Cancelled, Err("cancelled".into())),
        (OperationState::Failed, Err("internal".into())),
    ] {
        let mut payload = fixtures::operation_record().into_payload();
        payload.state = state;
        payload.phase = if state.terminal() {
            OperationPhase::Complete
        } else {
            OperationPhase::Applying
        };
        let operation = OperationRecord::new(payload).unwrap();
        assert_eq!(
            require_success(LifecycleOutcome::Existing {
                operation: Box::new(operation),
            }),
            expected,
            "replayed state: {state:?}"
        );
    }
    let mut payload = fixtures::operation_record().into_payload();
    payload.state = OperationState::Failed;
    let error = fixtures::product_error();
    let expected = error.code.as_str().to_owned();
    payload.error = Some(error);
    assert_eq!(
        require_success(LifecycleOutcome::Existing {
            operation: Box::new(OperationRecord::new(payload).unwrap()),
        }),
        Err(expected)
    );
}

#[test]
fn legacy_packet_is_adopted_verified_and_uninstalled_transactionally() {
    let (state, root) = state();
    let packet = state.data_root.root.join("packets").join("example.mod");
    fs::create_dir_all(&packet).unwrap();
    fs::write(
        packet.join("__deltaID.json"),
        r#"{"uniqueId":"packet-uid"}"#,
    )
    .unwrap();
    let metadata = b"[metadata]\nname='Example'\nversion='1.0'\npackageID='example.mod'\n";
    fs::write(packet.join("meta.toml"), metadata).unwrap();
    fs::write(packet.join("modding.xml"), "<mod/>").unwrap();

    let catalog = dispatch(&state, "lifecycle:getInstalledMods", &[])
        .unwrap()
        .unwrap();
    assert_eq!(
        catalog["installedMods"].as_array().unwrap().len(),
        1,
        "legacy adoption catalog: {catalog}"
    );
    assert_eq!(catalog["installedMods"][0]["instanceId"], "packet-uid");
    assert_eq!(
        catalog["installedMods"][0]["archiveSha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    assert_eq!(catalog["verificationResults"][0]["state"], "healthy");
    assert_eq!(catalog["foldersByInstanceId"]["packet-uid"], "example.mod");

    fs::remove_file(packet.join("modding.xml")).unwrap();
    let repair = dispatch(
        &state,
        "lifecycle:repairMod",
        &[
            json!(PACKETS_INSTALLATION),
            json!("packet-uid"),
            json!("repair-missing"),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(repair["repaired"], true);
    assert_eq!(repair["verificationResult"]["state"], "healthy");
    assert_eq!(
        fs::read_to_string(packet.join("modding.xml")).unwrap(),
        "<mod/>"
    );

    let update = execute_archive_update(
        &state,
        PACKETS_INSTALLATION,
        "packet-uid",
        "update-v2",
        &replacement_archive(&root),
    )
    .unwrap();
    assert_eq!(update["verificationResult"]["state"], "healthy");
    assert!(fs::read_to_string(packet.join("meta.toml"))
        .unwrap()
        .contains("version='2.0'"));
    assert_eq!(fs::read(packet.join("new.dat")).unwrap(), b"new-version");
    assert_eq!(
        fs::read_to_string(packet.join("modding.xml")).unwrap(),
        "<mod version='2'/>"
    );

    let restored = dispatch(
        &state,
        "lifecycle:restoreLastWorkingState",
        &[json!(PACKETS_INSTALLATION), json!("restore-v1")],
    )
    .unwrap()
    .unwrap();
    assert_eq!(restored["ok"], true);
    assert_eq!(
        fs::read_to_string(packet.join("modding.xml")).unwrap(),
        "<mod/>"
    );
    assert!(!packet.join("new.dat").exists());

    fs::write(packet.join("meta.toml"), b"externally changed").unwrap();
    let verified = dispatch(
        &state,
        "lifecycle:verifyMod",
        &[json!(PACKETS_INSTALLATION), json!("packet-uid")],
    )
    .unwrap()
    .unwrap();
    assert_eq!(verified["verificationResult"]["state"], "hash_mismatch");
    assert!(dispatch(
        &state,
        "lifecycle:uninstallMod",
        &[
            json!(PACKETS_INSTALLATION),
            json!("packet-uid"),
            json!("uninstall-blocked")
        ],
    )
    .is_err());
    assert!(packet.is_dir());

    fs::write(packet.join("meta.toml"), metadata).unwrap();
    let result = dispatch(
        &state,
        "lifecycle:uninstallMod",
        &[
            json!(PACKETS_INSTALLATION),
            json!("packet-uid"),
            json!("uninstall-success"),
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(result["ok"], true);
    assert!(!packet.exists());
    let _ = fs::remove_dir_all(root);
}
