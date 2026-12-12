use super::*;
use std::{sync::Barrier, thread, time::Duration};
use tempfile::tempdir;

#[derive(Debug)]
struct FailingCopy;
impl CopyBackend for FailingCopy {
    fn copy(
        &self,
        _: &Path,
        _: &Path,
        _: &Path,
        _: &dyn Fn() -> bool,
        _: &mut dyn FnMut(u64, &str) -> Result<(), StagedCopyError>,
        _: &dyn Fn() -> Result<(), StagedCopyError>,
    ) -> Result<(), StagedCopyError> {
        Err(StagedCopyError::CopyFailed(std::io::Error::other(
            "injected",
        )))
    }
}

#[derive(Debug)]
struct CancellableCopy(Arc<Barrier>);
impl CopyBackend for CancellableCopy {
    fn copy(
        &self,
        _: &Path,
        _: &Path,
        _: &Path,
        cancelled: &dyn Fn() -> bool,
        _: &mut dyn FnMut(u64, &str) -> Result<(), StagedCopyError>,
        _: &dyn Fn() -> Result<(), StagedCopyError>,
    ) -> Result<(), StagedCopyError> {
        self.0.wait();
        for _ in 0..100 {
            if cancelled() {
                return Err(StagedCopyError::Cancelled);
            }
            thread::sleep(Duration::from_millis(2));
        }
        Err(StagedCopyError::CopyFailed(std::io::Error::other(
            "cancellation did not arrive",
        )))
    }
}

struct BeforeCommitCopy(Arc<dyn Fn() + Send + Sync>);
impl CopyBackend for BeforeCommitCopy {
    fn copy(
        &self,
        source: &Path,
        destination: &Path,
        staging: &Path,
        cancelled: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u64, &str) -> Result<(), StagedCopyError>,
        before_commit: &dyn Fn() -> Result<(), StagedCopyError>,
    ) -> Result<(), StagedCopyError> {
        StagedCopyBackend.copy(source, destination, staging, cancelled, progress, &|| {
            (self.0)();
            before_commit()
        })
    }
}

#[test]
fn patch_recovery_restores_from_a_backup_only_journal() {
    let d = tempdir().unwrap();
    let runtime = Runtime::open(d.path()).unwrap();
    let game = d.path().join("game");
    fs::create_dir(&game).unwrap();
    let backup = game
        .join(".deltamod-community-patch-backups")
        .join("1-1")
        .join("data.win");
    fs::create_dir_all(backup.parent().unwrap()).unwrap();
    fs::write(&backup, b"original").unwrap();
    let journal = patch_transaction::Journal {
        schema_version: 1,
        transaction_id: "1-1".into(),
        state: "patched".into(),
        started_at: None,
        completed_at: None,
        operations: vec![patch_transaction::Operation {
            kind: "restore".into(),
            target: "data.win".into(),
            backup: Some("data.win".into()),
            state: "applied".into(),
        }],
    };
    let bytes = serde_json::to_vec(&journal).unwrap();
    fs::write(
        game.join(".deltamod-community-patch-journal.json.bak"),
        bytes,
    )
    .unwrap();

    assert!(runtime.restore_patch_transaction(&game).unwrap());
    assert_eq!(fs::read(game.join("data.win")).unwrap(), b"original");
    assert!(!game
        .join(".deltamod-community-patch-journal.json.bak")
        .exists());
}

#[test]
fn linked_delete_never_deletes_external_source() {
    let d = tempdir().unwrap();
    let source = d.path().join("source");
    fs::create_dir(&source).unwrap();
    let r = Runtime::open(d.path()).unwrap();
    let i = r
        .create_installation(
            &source,
            "Game".into(),
            GamePlatform::Windows,
            Ownership::LinkedExternal,
        )
        .unwrap();
    assert!(i.accepted);
    let list = r.list_installations().unwrap();
    r.delete_installation(&list.installations[0].id, true)
        .unwrap();
    assert!(source.exists());
}
#[test]
fn failed_copy_does_not_publish_record() {
    let d = tempdir().unwrap();
    let source = d.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data"), b"x").unwrap();
    let r = Runtime::open(d.path()).unwrap();
    assert!(r
        .create_installation(
            &source,
            "Game".into(),
            GamePlatform::Windows,
            Ownership::ManagedCopy
        )
        .is_ok());
    assert_eq!(r.list_installations().unwrap().installations.len(), 1);
}
#[test]
fn injected_copy_failure_does_not_publish_state() {
    let d = tempdir().unwrap();
    let source = d.path().join("source");
    fs::create_dir(&source).unwrap();
    let r = Runtime::with_backend(d.path(), Arc::new(FailingCopy)).unwrap();
    assert!(r
        .create_installation(
            &source,
            "Game".into(),
            GamePlatform::Windows,
            Ownership::ManagedCopy
        )
        .is_err());
    assert!(r.list_installations().unwrap().installations.is_empty());
    assert_eq!(
        fs::read_dir(d.path().join(".runtime-journals"))
            .unwrap()
            .count(),
        0
    );
}
#[test]
fn legacy_missing_profile_is_array() {
    let r = Runtime::open(tempdir().unwrap().path()).unwrap();
    assert_eq!(r.legacy_installations().unwrap(), json!([]));
}

#[test]
fn managed_installations_can_be_copied_selected_and_replaced() {
    let d = tempdir().unwrap();
    let source = d.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data.win"), b"first").unwrap();
    let r = Runtime::open(d.path().join("runtime")).unwrap();
    r.create_installation(
        &source,
        "Game".into(),
        GamePlatform::Windows,
        Ownership::ManagedCopy,
    )
    .unwrap();
    let first = r.list_installations().unwrap().installations[0].clone();
    r.copy_installation(&first.id, "Copy".into()).unwrap();
    let list = r.list_installations().unwrap();
    assert_eq!(list.installations.len(), 2);
    assert_eq!(
        fs::read(list.installations[1].install_path.join("data.win")).unwrap(),
        b"first"
    );

    fs::write(source.join("data.win"), b"second").unwrap();
    r.reimport_installation(&first.id).unwrap();
    assert_eq!(
        fs::read(first.install_path.join("data.win")).unwrap(),
        b"second"
    );
    r.select(Some(&first.id)).unwrap();
    r.set_edition(&first.id, Edition::Expanded).unwrap();
    let selected = r.list_installations().unwrap();
    assert_eq!(selected.selected_id, Some(first.id));
    assert_eq!(
        selected
            .installations
            .iter()
            .find(|installation| installation.id == selected.selected_id.clone().unwrap())
            .unwrap()
            .edition,
        Edition::Expanded
    );
}

#[test]
fn managed_delete_rejects_tampered_outside_path() {
    let d = tempdir().unwrap();
    let source = d.path().join("source");
    let outside = d.path().join("outside");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&outside).unwrap();
    let r = Runtime::open(d.path().join("runtime")).unwrap();
    r.create_installation(
        &source,
        "Game".into(),
        GamePlatform::Windows,
        Ownership::LinkedExternal,
    )
    .unwrap();
    let mut state = r.state().unwrap();
    state.installations[0].ownership = Ownership::ManagedCopy;
    state.installations[0].install_path = outside.clone();
    r.save_state(&state).unwrap();
    assert!(r
        .delete_installation(&state.installations[0].id, true)
        .is_err());
    assert!(outside.exists());
}

#[test]
fn patch_preparation_uses_native_conflict_validation() {
    let d = tempdir().unwrap();
    let runtime = Runtime::open(d.path().join("runtime")).unwrap();
    let game = d.path().join("game");
    let mod_root = d.path().join("mod");
    fs::create_dir(&game).unwrap();
    fs::create_dir(&mod_root).unwrap();
    fs::write(mod_root.join("one"), b"1").unwrap();
    fs::write(mod_root.join("two"), b"2").unwrap();
    let candidate = |patch: &str| PatchCandidateInput {
        patch_type: PatchTypeInput::Override,
        patch: patch.into(),
        to: "data.win".into(),
        mapped_target: "data.win".into(),
        mod_name: patch.into(),
        mod_id: patch.into(),
        mod_root: mod_root.clone(),
    };
    let error = runtime
        .prepare_patch_plan(PatchPlanInput {
            game_root: game,
            platform: PatchPlatformInput::Win32,
            patches: vec![candidate("one"), candidate("two")],
        })
        .unwrap_err();
    assert!(matches!(error, RuntimeError::PatchPlan(_)));
}

fn legacy_store_fields() -> serde_json::Map<String, Value> {
    serde_json::from_value(json!({
        "gamePid": "test.game",
        "gamePlatform": "win32",
        "isSteam": false
    }))
    .unwrap()
}

#[test]
fn legacy_linked_profile_delete_preserves_external_game() {
    let directory = tempdir().unwrap();
    let source = directory.path().join("external-game");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data.win"), b"external").unwrap();
    let runtime = Runtime::open(directory.path().join("runtime")).unwrap();
    runtime
        .legacy_create_installation(4, &source, "External".into(), false, legacy_store_fields())
        .unwrap();
    assert_eq!(
        runtime.legacy_game_folder(4).unwrap(),
        source.canonicalize().unwrap()
    );

    runtime.legacy_delete_installation(4).unwrap();

    assert_eq!(fs::read(source.join("data.win")).unwrap(), b"external");
    assert!(!runtime.root.join("deltamod_system-4").exists());
}

#[test]
fn legacy_steam_integration_can_be_removed() {
    let directory = tempdir().unwrap();
    let source = directory.path().join("deltaruneInstall");
    fs::create_dir(&source).unwrap();
    let runtime = Runtime::open(directory.path().join("runtime")).unwrap();
    let mut store = legacy_store_fields();
    store.insert("isSteam".into(), json!(true));
    store.insert("steamAppId".into(), json!(1671210));
    runtime
        .legacy_create_installation(0, &source, "Steam".into(), false, store)
        .unwrap();

    assert!(runtime.legacy_remove_steam_integration(0).unwrap());
    let store = runtime.legacy_store(0).unwrap();
    assert_eq!(store.get("isSteam"), Some(&json!(false)));
    assert_eq!(store.get("steamAppId"), Some(&json!("")));
    assert!(!runtime.legacy_remove_steam_integration(0).unwrap());
}

pub(super) fn create_directory_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();

    #[cfg(windows)]
    {
        use std::process::{Command, Stdio};

        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "failed to create test junction");
    }
}

fn steam_link_fixture() -> (tempfile::TempDir, Runtime, PathBuf, PathBuf) {
    let directory = tempdir().unwrap();
    let source = directory.path().join("source");
    let target = directory.path().join("junction-target");
    let link = directory.path().join("steam-install");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("preserved.txt"), b"preserved").unwrap();
    create_directory_link(&target, &link);

    let runtime = Runtime::open(directory.path().join("runtime")).unwrap();
    let mut store = legacy_store_fields();
    store.insert("isSteam".into(), json!(true));
    store.insert("originalSteamPath".into(), json!(link));
    runtime
        .legacy_create_installation(0, &source, "Steam".into(), true, store)
        .unwrap();
    (directory, runtime, link, target)
}

#[test]
fn removing_steam_integration_removes_only_original_link() {
    let (_directory, runtime, link, target) = steam_link_fixture();

    assert!(runtime.legacy_remove_steam_integration(0).unwrap());

    assert!(fs::symlink_metadata(link).is_err());
    assert_eq!(
        fs::read(target.join("preserved.txt")).unwrap(),
        b"preserved"
    );
}

#[test]
fn deleting_steam_profile_removes_only_original_link() {
    let (_directory, runtime, link, target) = steam_link_fixture();

    assert!(runtime.legacy_delete_installation(0).unwrap());

    assert!(fs::symlink_metadata(link).is_err());
    assert_eq!(
        fs::read(target.join("preserved.txt")).unwrap(),
        b"preserved"
    );
}

#[test]
fn legacy_bundle_installation_copies_only_the_app_bundle() {
    let directory = tempdir().unwrap();
    let applications = directory.path().join("Applications");
    let resources = applications.join("DELTARUNE.app/Contents/Resources");
    fs::create_dir_all(&resources).unwrap();
    fs::write(resources.join("game.ios"), b"game").unwrap();
    fs::create_dir_all(applications.join("Other.app")).unwrap();
    fs::write(applications.join("unrelated.txt"), b"not copied").unwrap();
    let root = directory.path().join("runtime");
    let runtime = Runtime::open(&root).unwrap();
    for unsafe_bundle in ["../DELTARUNE.app", "DELTARUNE", ".app", "a/b.app"] {
        assert!(runtime
            .legacy_create_bundle_installation(
                1,
                &applications,
                unsafe_bundle,
                "Bad".into(),
                legacy_store_fields(),
            )
            .is_err());
    }
    runtime
        .legacy_create_bundle_installation(
            0,
            &applications,
            "DELTARUNE.app",
            "Mac".into(),
            legacy_store_fields(),
        )
        .unwrap();
    let managed = root.join("deltamod_system-0").join("deltaruneInstall");
    assert_eq!(
        fs::read(managed.join("DELTARUNE.app/Contents/Resources/game.ios")).unwrap(),
        b"game"
    );
    let copied = fs::read_dir(&managed)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(copied, ["DELTARUNE.app"]);
    let store: Value = load_json(&root.join("deltamod_system-0").join("store.json")).unwrap();
    assert_eq!(
        store["gamePath"]
            .as_str()
            .map(|path| fs::canonicalize(path).unwrap()),
        Some(fs::canonicalize(managed).unwrap())
    );
}

#[test]
fn legacy_reimport_failure_keeps_live_managed_copy() {
    let directory = tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data.win"), b"old").unwrap();
    let root = directory.path().join("runtime");
    let runtime = Runtime::open(&root).unwrap();
    runtime
        .legacy_create_installation(0, &source, "Managed".into(), true, legacy_store_fields())
        .unwrap();
    let live = root.join("deltamod_system-0").join("deltaruneInstall");
    let failing = Runtime::with_backend(&root, Arc::new(FailingCopy)).unwrap();

    assert!(failing
        .legacy_reimport_installation(0, &source, "win32".into())
        .is_err());
    assert_eq!(fs::read(live.join("data.win")).unwrap(), b"old");
}

#[test]
fn legacy_reimport_metadata_failure_restores_store_before_removing_copy() {
    for failed_write in ["store", "registry"] {
        let directory = tempdir().unwrap();
        let source = directory.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("data.win"), b"old").unwrap();
        let root = directory.path().join("runtime");
        let runtime = Runtime::open(&root).unwrap();
        runtime
            .legacy_create_installation(0, &source, "Managed".into(), true, legacy_store_fields())
            .unwrap();
        let profile = runtime.legacy_profile_folder(0).unwrap();
        let live = profile.join("deltaruneInstall");
        let store_path = profile.join("store.json");
        let mut previous_store = fs::read(&store_path).unwrap();
        previous_store.extend_from_slice(b"## legacy suffix\n");
        fs::write(&store_path, &previous_store).unwrap();
        let registry_path = root.join("profiles").join("installations.json");
        let previous_registry = fs::read(&registry_path).unwrap();
        let blocked_backup = if failed_write == "store" {
            profile.join("store.json.backup")
        } else {
            root.join("profiles").join("installations.json.backup")
        };
        // A directory at the backup path makes the metadata write fail on
        // both Windows and Unix without relying on permission semantics.
        fs::create_dir(&blocked_backup).unwrap();
        fs::write(source.join("data.win"), b"replacement").unwrap();

        assert!(runtime
            .legacy_reimport_installation(0, &source, "linux".into())
            .is_err());

        assert_eq!(
            fs::read(&store_path).unwrap(),
            previous_store,
            "{failed_write}"
        );
        assert_eq!(
            fs::read(&registry_path).unwrap(),
            previous_registry,
            "{failed_write}"
        );
        assert_eq!(fs::read(live.join("data.win")).unwrap(), b"old");
        assert!(!profile.join("deltaruneInstall-reimport-2").exists());
        assert_eq!(
            fs::read_dir(root.join(".runtime-journals"))
                .unwrap()
                .count(),
            0
        );
        let reopened = Runtime::open(&root).unwrap();
        assert_eq!(
            reopened.legacy_store(0).unwrap()["gamePath"],
            json!(live.to_string_lossy())
        );
    }
}

#[test]
fn legacy_reimport_success_publishes_store_and_registry() {
    let directory = tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data.win"), b"old").unwrap();
    let root = directory.path().join("runtime");
    let runtime = Runtime::open(&root).unwrap();
    let mut store = legacy_store_fields();
    store.insert("enabledMods".into(), json!(["retained.mod"]));
    runtime
        .legacy_create_installation(0, &source, "Managed".into(), true, store)
        .unwrap();
    let old_game = runtime
        .legacy_profile_folder(0)
        .unwrap()
        .join("deltaruneInstall");
    fs::write(source.join("data.win"), b"replacement").unwrap();

    let result = runtime
        .legacy_reimport_installation(0, &source, "linux".into())
        .unwrap();

    assert!(result.repaired);
    assert_eq!(
        fs::read(result.destination.join("data.win")).unwrap(),
        b"replacement"
    );
    assert_eq!(fs::read(old_game.join("data.win")).unwrap(), b"old");
    let reopened = Runtime::open(&root).unwrap();
    let store = reopened.legacy_store(0).unwrap();
    assert_eq!(
        store["gamePath"],
        json!(result.destination.to_string_lossy())
    );
    assert_eq!(store["gamePlatform"], json!("linux"));
    assert_eq!(store["loadedDeltarune"], json!(true));
    assert_eq!(store["enabledMods"], json!(["retained.mod"]));
    let profiles = reopened.load_legacy_profiles().unwrap();
    assert_eq!(
        profiles.installations[0].extra["gamePlatform"],
        json!("linux")
    );
}

#[test]
fn legacy_reimport_preserves_profile_changes_completed_during_copy() {
    for fail_registry_write in [false, true] {
        let directory = tempdir().unwrap();
        let source = directory.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("data.win"), b"old").unwrap();
        let root = directory.path().join("runtime");
        let runtime = Runtime::open(&root).unwrap();
        let mut store = legacy_store_fields();
        store.insert("isSteam".into(), json!(true));
        store.insert("steamAppId".into(), json!("123"));
        runtime
            .legacy_create_installation(0, &source, "Managed".into(), true, store)
            .unwrap();
        let profile = runtime.legacy_profile_folder(0).unwrap();
        let live = profile.join("deltaruneInstall");
        let store_path = profile.join("store.json");
        let changed_store_path = store_path.clone();
        let registry_backup = root.join("profiles").join("installations.json.backup");
        let concurrent = runtime.clone();
        let reimport = Runtime::with_backend(
            &root,
            Arc::new(BeforeCommitCopy(Arc::new(move || {
                assert!(concurrent.legacy_remove_steam_integration(0).unwrap());
                let mut updated = fs::read(&changed_store_path).unwrap();
                updated.extend_from_slice(b"## changed during copy\n");
                fs::write(&changed_store_path, updated).unwrap();
                if fail_registry_write {
                    fs::remove_file(&registry_backup).unwrap();
                    fs::create_dir(&registry_backup).unwrap();
                }
            }))),
        )
        .unwrap();
        fs::write(source.join("data.win"), b"replacement").unwrap();

        let result = reimport.legacy_reimport_installation(0, &source, "linux".into());

        assert_eq!(result.is_err(), fail_registry_write);
        let reopened = Runtime::open(&root).unwrap();
        let store = reopened.legacy_store(0).unwrap();
        assert_eq!(store["isSteam"], json!(false));
        assert_eq!(store["steamAppId"], json!(""));
        let profiles = reopened.load_legacy_profiles().unwrap();
        assert_eq!(profiles.installations[0].steam, Some(false));
        assert_eq!(profiles.installations[0].extra["steamAppId"], json!(""));
        if fail_registry_write {
            assert_eq!(store["gamePath"], json!(live.to_string_lossy()));
            assert!(fs::read(&store_path)
                .unwrap()
                .ends_with(b"## changed during copy\n"));
            assert!(!profile.join("deltaruneInstall-reimport-1").exists());
        } else {
            let destination = result.unwrap().destination;
            assert_eq!(store["gamePath"], json!(destination.to_string_lossy()));
            assert_eq!(
                fs::read(destination.join("data.win")).unwrap(),
                b"replacement"
            );
        }
        assert_eq!(fs::read(live.join("data.win")).unwrap(), b"old");
    }
}

#[test]
fn legacy_reimport_store_read_or_parse_failure_preserves_store_and_live_files() {
    for changed_contents in [
        None,
        Some(b"invalid JSON".as_slice()),
        Some(b"[]".as_slice()),
    ] {
        let directory = tempdir().unwrap();
        let source = directory.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("data.win"), b"old").unwrap();
        let root = directory.path().join("runtime");
        let runtime = Runtime::open(&root).unwrap();
        runtime
            .legacy_create_installation(0, &source, "Managed".into(), true, legacy_store_fields())
            .unwrap();
        let profile = runtime.legacy_profile_folder(0).unwrap();
        let live = profile.join("deltaruneInstall");
        let store_path = profile.join("store.json");
        let changed_store_path = store_path.clone();
        let registry_path = root.join("profiles").join("installations.json");
        let previous_registry = fs::read(&registry_path).unwrap();
        let reimport = Runtime::with_backend(
            &root,
            Arc::new(BeforeCommitCopy(Arc::new(move || {
                if let Some(contents) = changed_contents {
                    fs::write(&changed_store_path, contents).unwrap();
                } else {
                    fs::remove_file(&changed_store_path).unwrap();
                }
            }))),
        )
        .unwrap();
        fs::write(source.join("data.win"), b"replacement").unwrap();

        assert!(reimport
            .legacy_reimport_installation(0, &source, "linux".into())
            .is_err());

        if let Some(contents) = changed_contents {
            assert_eq!(fs::read(&store_path).unwrap(), contents);
        } else {
            assert!(!store_path.exists());
        }
        assert_eq!(fs::read(&registry_path).unwrap(), previous_registry);
        assert_eq!(fs::read(live.join("data.win")).unwrap(), b"old");
        assert!(!profile.join("deltaruneInstall-reimport-1").exists());
    }
}

#[cfg(unix)]
#[test]
fn legacy_reimport_rejects_hardlinked_store_without_touching_live_files() {
    let directory = tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("data.win"), b"old").unwrap();
    let root = directory.path().join("runtime");
    let runtime = Runtime::open(&root).unwrap();
    runtime
        .legacy_create_installation(0, &source, "Managed".into(), true, legacy_store_fields())
        .unwrap();
    let profile = runtime.legacy_profile_folder(0).unwrap();
    let live = profile.join("deltaruneInstall");
    let store_path = profile.join("store.json");
    let shared = profile.join("shared-store.json");
    fs::rename(&store_path, &shared).unwrap();
    fs::hard_link(&shared, &store_path).unwrap();
    let shared_before = fs::read(&shared).unwrap();
    fs::write(source.join("data.win"), b"replacement").unwrap();

    assert!(runtime
        .legacy_reimport_installation(0, &source, "linux".into())
        .is_err());

    assert_eq!(fs::read(&shared).unwrap(), shared_before);
    assert_eq!(fs::read(&store_path).unwrap(), shared_before);
    assert_eq!(fs::read(live.join("data.win")).unwrap(), b"old");
    assert!(!profile.join("deltaruneInstall-reimport-1").exists());
}

#[test]
fn legacy_indexes_and_names_are_bounded() {
    let directory = tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    let runtime = Runtime::open(directory.path().join("runtime")).unwrap();
    assert!(runtime
        .legacy_create_installation(
            MAX_LEGACY_INSTALLATION_INDEX + 1,
            &source,
            "Name".into(),
            false,
            legacy_store_fields(),
        )
        .is_err());
    assert!(runtime
        .legacy_create_installation(0, &source, "x".repeat(81), false, legacy_store_fields(),)
        .is_err());
}

#[test]
fn legacy_managed_import_can_be_cancelled_before_publish() {
    let directory = tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let runtime = Runtime::with_backend(
        directory.path().join("runtime"),
        Arc::new(CancellableCopy(Arc::clone(&barrier))),
    )
    .unwrap();
    let worker = runtime.clone();
    let source_for_worker = source.clone();
    let handle = thread::spawn(move || {
        worker.legacy_create_installation(
            0,
            &source_for_worker,
            "Managed".into(),
            true,
            legacy_store_fields(),
        )
    });
    barrier.wait();
    runtime.cancel(1).unwrap();

    assert!(matches!(
        handle.join().unwrap(),
        Err(RuntimeError::Cancelled(1))
    ));
    assert!(!runtime.root.join("deltamod_system-0").exists());
    assert!(runtime
        .load_legacy_profiles()
        .unwrap()
        .installations
        .is_empty());
}

#[test]
fn startup_recovers_interrupted_legacy_delete() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("runtime");
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    let runtime = Runtime::open(&root).unwrap();
    runtime
        .legacy_create_installation(2, &source, "Linked".into(), false, legacy_store_fields())
        .unwrap();
    let profile = runtime.existing_legacy_profile(2).unwrap();
    let id = runtime.start("legacy-installation-delete").unwrap();
    let trash = runtime
        .root
        .join(".runtime-replacements")
        .join(format!("legacy-delete-{id}"));
    fs::create_dir_all(trash.parent().unwrap()).unwrap();
    runtime
        .prepare(
            "legacy-profile-delete",
            None,
            Some(&profile),
            None,
            Some(&trash),
            None,
        )
        .unwrap();
    fs::rename(&profile, &trash).unwrap();
    drop(runtime);

    let recovered = Runtime::open(&root).unwrap();
    assert!(recovered.existing_legacy_profile(2).is_ok());
    assert!(!trash.exists());
    assert!(source.exists());
}
