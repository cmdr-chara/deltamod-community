use crate::{error, state::AppState};
use deltamod_installations_domain::{Edition, GamePlatform, InstallationId, Ownership};
use deltamod_profile_install_runtime::{PatchPlanInput, ProgressEvent, Runtime as ProfileRuntime};
use deltamod_tauri_os_adapters::{DialogBackend, DialogRequest, ValidatedFolder};
use deltamod_updater_launch_runtime::steam_discovery::{
    steam_app_id, steam_installation_candidates, steam_library_roots, valid_steam_install_dir,
    MAX_VDF_BYTES,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
use tauri::{AppHandle, Emitter};
use tauri_plugin_opener::OpenerExt;

const MAX_INSTALLATION_INDEX: u32 = 255;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlatformDefinition {
    executable: String,
    #[serde(default)]
    data_files: Vec<String>,
    bundle: Option<String>,
}

fn legacy_index(data: &[Value], channel: &'static str) -> Result<u32, String> {
    let raw = data.first().ok_or_else(|| error::invalid(channel))?;
    let parsed = match raw {
        Value::String(value) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
            value.parse::<u32>().ok()
        }
        Value::Number(value) => value.as_u64().and_then(|value| u32::try_from(value).ok()),
        _ => None,
    };
    parsed
        .filter(|index| *index <= MAX_INSTALLATION_INDEX)
        .ok_or_else(|| error::invalid(channel))
}

fn safe_relative(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('\\')
        && !Path::new(value).is_absolute()
        && Path::new(value)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

fn game_definition(root: &Path, id: &str, channel: &'static str) -> Result<Value, String> {
    if id.is_empty()
        || id.len() > 80
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(error::invalid(channel));
    }
    let path = root.join("games").join(format!("{id}.json"));
    let metadata = fs::symlink_metadata(&path).map_err(|_| error::invalid(channel))?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > MAX_VDF_BYTES as u64
    {
        return Err(error::invalid(channel));
    }
    let file_name = path.file_name().ok_or_else(|| error::invalid(channel))?;
    let bytes = deltamod_tools_runtime::read_relative_regular_file(
        &root.join("games"),
        Path::new(file_name),
        MAX_VDF_BYTES as u64,
    )
    .map_err(|_| error::internal())?;
    serde_json::from_slice(&bytes).map_err(|_| error::internal())
}

fn platform_definitions(game: &Value) -> BTreeMap<String, PlatformDefinition> {
    let mut definitions: BTreeMap<String, PlatformDefinition> = game
        .get("platforms")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    if !definitions.contains_key("win32") {
        if let Some(executable) = game.get("exeName").and_then(Value::as_str) {
            definitions.insert(
                "win32".into(),
                PlatformDefinition {
                    executable: executable.into(),
                    data_files: vec!["data.win".into()],
                    bundle: None,
                },
            );
        }
    }
    definitions
}

fn resolve_game_folder(folder: &Path, game: &Value) -> Option<String> {
    let host = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        value => value,
    };
    let mut candidates = vec![host];
    if host == "linux" {
        candidates.push("win32");
    }
    let definitions = platform_definitions(game);
    candidates.into_iter().find_map(|platform| {
        let definition = definitions.get(platform)?;
        let required = std::iter::once(definition.executable.as_str())
            .chain(definition.data_files.iter().map(String::as_str))
            .chain(definition.bundle.iter().map(String::as_str));
        required
            .into_iter()
            .all(|relative| safe_relative(relative) && folder.join(relative).exists())
            .then(|| platform.to_owned())
    })
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

fn steam_common_folders() -> Vec<PathBuf> {
    let mut steam_roots = Vec::new();
    #[cfg(target_os = "windows")]
    {
        for variable in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Some(root) = std::env::var_os(variable) {
                push_unique(&mut steam_roots, PathBuf::from(root).join("Steam"));
            }
        }
        for letter in b'A'..=b'Z' {
            let drive = PathBuf::from(format!("{}:\\", char::from(letter)));
            if !drive.is_dir() {
                continue;
            }
            for relative in ["Steam", "SteamLibrary", "Program Files (x86)\\Steam"] {
                push_unique(&mut steam_roots, drive.join(relative));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        steam_roots.extend(
            deltamod_updater_launch_runtime::steam_discovery::linux_steam_roots(
                &home,
                xdg.as_deref(),
            ),
        );
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        push_unique(
            &mut steam_roots,
            PathBuf::from(home).join("Library/Application Support/Steam"),
        );
    }

    let mut library_roots = steam_roots.clone();
    for root in steam_roots {
        let manifest = root.join("steamapps/libraryfolders.vdf");
        let Ok(metadata) = fs::symlink_metadata(&manifest) else {
            continue;
        };
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() > MAX_VDF_BYTES as u64
        {
            continue;
        }
        let Ok(file) = fs::File::open(manifest) else {
            continue;
        };
        let mut contents = String::new();
        if file
            .take(MAX_VDF_BYTES as u64 + 1)
            .read_to_string(&mut contents)
            .is_ok()
            && contents.len() <= MAX_VDF_BYTES
        {
            for library in steam_library_roots(&contents) {
                push_unique(&mut library_roots, library);
            }
        }
    }

    let mut common = Vec::new();
    for root in library_roots {
        // Native, compatibility and Flatpak roots often resolve to the same
        // directory. Skip unavailable libraries and deduplicate canonical roots.
        if let Ok(folder) = fs::canonicalize(root.join("steamapps/common")) {
            if folder.is_dir() {
                push_unique(&mut common, folder);
            }
        }
    }
    common
}

struct SteamSource {
    path: Option<PathBuf>,
    folder: String,
    app_id: String,
}

fn steam_app_id_value(value: &Value) -> Option<u32> {
    match value {
        Value::String(value) => steam_app_id(value),
        Value::Number(value) => u32::try_from(value.as_u64()?).ok().filter(|id| *id > 0),
        _ => None,
    }
}

fn steam_source_in_folders(game: &Value, common_folders: Vec<PathBuf>) -> Option<SteamSource> {
    let data = game
        .get("availableFeatures")?
        .as_array()?
        .iter()
        .find(|feature| feature.get("feat").and_then(Value::as_str) == Some("steam"))?
        .get("data")?;
    let folder = data.get("folder")?.as_str()?;
    if !valid_steam_install_dir(folder) {
        return None;
    }
    let app_id = steam_app_id_value(data.get("appid")?)?;
    let source = steam_installation_candidates(common_folders, app_id, folder)
        .into_iter()
        .find(|candidate| resolve_game_folder(candidate, game).is_some());
    // No available library is a discovery miss, not invalid catalogue metadata.
    // Retain the identity so the native picker remains reachable on every OS.
    Some(SteamSource {
        path: source,
        folder: folder.to_owned(),
        app_id: app_id.to_string(),
    })
}

fn steam_source(game: &Value) -> Option<SteamSource> {
    steam_source_in_folders(game, steam_common_folders())
}

fn picked_steam_source(selected: &Path, source: &SteamSource, game: &Value) -> Option<PathBuf> {
    // The native picker may return the installation itself (including a renamed
    // Steam directory) or steamapps/common. Never derive a path from renderer data.
    let direct = resolve_game_folder(selected, game).is_some();
    let common = if direct { selected.parent()? } else { selected };
    let selected = fs::canonicalize(selected).ok()?;
    steam_installation_candidates(
        [common.to_path_buf()],
        steam_app_id(&source.app_id)?,
        &source.folder,
    )
    .into_iter()
    .find(|candidate| {
        (!direct || candidate == &selected) && resolve_game_folder(candidate, game).is_some()
    })
}

fn schedule_restart(app: AppHandle) {
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        app.restart();
    });
}

fn string_arg(data: &[Value], index: usize, channel: &'static str) -> Result<String, String> {
    data.get(index)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| error::invalid(channel))
}

fn installation_id(
    data: &[Value],
    index: usize,
    channel: &'static str,
) -> Result<InstallationId, String> {
    InstallationId::new(string_arg(data, index, channel)?).map_err(|_| error::invalid(channel))
}

fn platform(value: &str, channel: &'static str) -> Result<GamePlatform, String> {
    match value {
        "windows" | "win32" => Ok(GamePlatform::Windows),
        "linux" => Ok(GamePlatform::Linux),
        "macos" | "darwin" => Ok(GamePlatform::Macos),
        "wine" => Ok(GamePlatform::Wine),
        _ => Err(error::invalid(channel)),
    }
}

fn edition(value: &str, channel: &'static str) -> Result<Edition, String> {
    if value.is_empty() || value.len() > 100 || value.chars().any(char::is_control) {
        return Err(error::invalid(channel));
    }
    Ok(match value {
        "original" => Edition::Original,
        "expanded" => Edition::Expanded,
        other => Edition::Other(other.to_owned()),
    })
}

fn emit_copy_events(app: &AppHandle, runtime: &ProfileRuntime) {
    let Ok(events) = runtime.drain_events() else {
        return;
    };
    for event in events {
        let payload = match event {
            ProgressEvent::Started {
                operation_id,
                operation,
            } => json!({
                "operationId": operation_id,
                "phase": "started",
                "operation": operation,
                "completed": 0
            }),
            ProgressEvent::Phase {
                operation_id,
                phase,
                completed,
                total,
            } => json!({
                "operationId": operation_id,
                "phase": phase,
                "completed": completed,
                "total": total
            }),
            ProgressEvent::Warning {
                operation_id,
                message,
            } => json!({
                "operationId": operation_id,
                "phase": "warning",
                "completed": 0,
                "message": message
            }),
            ProgressEvent::Finished {
                operation_id,
                success,
                message,
            } => json!({
                "operationId": operation_id,
                "phase": if success { "complete" } else { "failed" },
                "success": success,
                "message": message
            }),
        };
        let _ = app.emit("game-import-progress", payload);
    }
}

fn run_copy_workflow<T>(
    app: &AppHandle,
    runtime: &ProfileRuntime,
    work: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let forwarding = Arc::new(AtomicBool::new(true));
    let worker_flag = Arc::clone(&forwarding);
    let worker_app = app.clone();
    let worker_runtime = runtime.clone();
    let forwarder = thread::spawn(move || {
        while worker_flag.load(Ordering::Acquire) {
            emit_copy_events(&worker_app, &worker_runtime);
            thread::sleep(Duration::from_millis(10));
        }
        emit_copy_events(&worker_app, &worker_runtime);
    });
    let result = work();
    forwarding.store(false, Ordering::Release);
    let _ = forwarder.join();
    result
}

fn serialize<T: serde::Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|_| error::internal())
}

fn valid_legacy_remove_folder(folder: &str) -> bool {
    !folder.is_empty()
        && folder.len() <= 128
        && folder != "."
        && folder != ".."
        && folder
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// Workflow channels that can be enabled without weakening the native filesystem boundary.
/// Dialog-owned Electron channels remain unavailable until a Tauri dialog integration exists.
pub fn dispatch(
    app: &AppHandle,
    state: &AppState,
    channel: &str,
    data: &[Value],
) -> Result<Option<Value>, String> {
    let result = match channel {
        "createNewInstallation" => {
            let steam = data.first().and_then(Value::as_str) == Some("steam");
            let from_locate = data.get(1).and_then(Value::as_str) == Some("locate");
            let from_manager = data.get(3).and_then(Value::as_bool).unwrap_or(false);
            let game_id = string_arg(data, 4, "createNewInstallation")?;
            let copy_to_managed = data.get(5).and_then(Value::as_str) == Some("copy");
            if !steam && !from_locate {
                return Err(error::invalid("createNewInstallation"));
            }
            let game = game_definition(&state._assets.app, &game_id, "createNewInstallation")?;
            let (source, steam_app_id) = if steam {
                let discovered = steam_source(&game)
                    .ok_or_else(|| error::unavailable("createNewInstallation"))?;
                let source = if let Some(source) = discovered.path.as_ref() {
                    source.clone()
                } else {
                    let dialogs =
                        deltamod_tauri_os_adapters::tauri_adapter::TauriDialogBackend::new(app)
                            .with_translator(crate::localization::text);
                    let Some(common) = dialogs
                        .pick(&DialogRequest::folder(
                            "Select the Steam game or common folder",
                        ))
                        .map_err(|_| error::internal())?
                    else {
                        return Ok(Some(json!(false)));
                    };
                    let Some(source) = picked_steam_source(&common, &discovered, &game) else {
                        return Ok(Some(json!(false)));
                    };
                    source
                };
                let app_id = discovered.app_id;
                if state.profile()?.installations.iter().any(|record| {
                    record.extra.get("steamAppId").and_then(steam_app_id_value)
                        == steam_app_id(&app_id)
                }) {
                    return Ok(Some(json!(false)));
                }
                (source, app_id)
            } else {
                (
                    PathBuf::from(string_arg(data, 2, "createNewInstallation")?),
                    String::new(),
                )
            };
            if !source.is_absolute() {
                return Err(error::invalid("createNewInstallation"));
            }
            let platform = match resolve_game_folder(&source, &game) {
                Some(platform) => platform,
                None => return Ok(Some(json!(false))),
            };
            // On macOS mods are applied to Deltamod's own copy of the app bundle, so
            // the original stays untouched and launchable. Only the bundle is copied:
            // its containing folder is often /Applications.
            let mac_bundle = (platform == "darwin")
                .then(|| {
                    platform_definitions(&game)
                        .remove("darwin")
                        .and_then(|definition| definition.bundle)
                })
                .flatten();
            let profile = state.profile()?;
            let index = if from_locate && !from_manager {
                profile.current_index.unwrap_or(0)
            } else {
                profile
                    .installations
                    .iter()
                    .filter_map(|record| record.index)
                    .max()
                    .unwrap_or(0)
                    .checked_add(1)
                    .filter(|index| *index <= MAX_INSTALLATION_INDEX)
                    .ok_or_else(|| error::invalid("createNewInstallation"))?
            };
            let mut store = Map::new();
            store.insert(
                "version".into(),
                json!(format!("DELTAMOD_DATA_{}", app.package_info().version)),
            );
            store.insert("loadedDeltarune".into(), json!(true));
            store.insert("gamePid".into(), json!(game_id));
            store.insert("gamePlatform".into(), json!(platform));
            store.insert("deltaruneEdition".into(), json!("rem"));
            store.insert("enabledMods".into(), json!([]));
            // A managed copy must launch directly; a Steam URI would open the original.
            store.insert("isSteam".into(), json!(steam && mac_bundle.is_none()));
            store.insert("steamAppId".into(), json!(steam_app_id));
            let name = crate::localization::format("Install #{0}", &[&(index + 1).to_string()]);
            let created = run_copy_workflow(app, &state.profile_runtime, || {
                match &mac_bundle {
                    Some(bundle) => state
                        .profile_runtime
                        .legacy_create_bundle_installation(index, &source, bundle, name, store),
                    None => state.profile_runtime.legacy_create_installation(
                        index,
                        &source,
                        name,
                        copy_to_managed,
                        store,
                    ),
                }
                .map_err(|_| error::internal())
            })?;
            if let (true, Some(bundle)) = (created, &mac_bundle) {
                if let Ok(folder) = state.profile_runtime.legacy_managed_folder(index) {
                    deltamod_patching_runtime::mac_bundle::clear_quarantine(&folder.join(bundle));
                }
            }
            let _ = app.emit(
                "page",
                if from_manager {
                    "installmanager"
                } else {
                    "main"
                },
            );
            // The patching runtime is built from the active installation at
            // startup; reload it when that installation was just (re)created.
            if created && Some(index) == profile.current_index.or(Some(0)) {
                schedule_restart(app.clone());
            }
            json!(created)
        }
        "repairInstallation" => {
            let index = legacy_index(data, "repairInstallation")?;
            let profile = state
                .profile_runtime
                .legacy_profile_folder(index)
                .map_err(|_| error::internal())?;
            let store_result = state.profile_runtime.legacy_store(index);
            let store_missing = store_result.is_err();
            let store = store_result.unwrap_or_default();
            let game_path = store
                .get("gamePath")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| profile.join("deltaruneInstall"));
            let recovery = if game_path.is_dir() {
                state
                    .profile_runtime
                    .restore_patch_transaction(&game_path)
                    .map(|_| ())
            } else {
                Ok(())
            };
            if let Err(failure) = recovery {
                json!({"repaired":false,"issues":[format!("Patch recovery failed: {failure}")]})
            } else {
                let mut issues = Vec::new();
                if store_missing {
                    issues.push("Installation data store is missing");
                }
                let game_id = store.get("gamePid").and_then(Value::as_str);
                let valid = game_id
                    .and_then(|id| {
                        game_definition(&state._assets.app, id, "repairInstallation").ok()
                    })
                    .and_then(|game| resolve_game_folder(&game_path, &game))
                    .is_some();
                if !valid {
                    issues.push("Game directory, executable, or GameMaker data file is missing");
                }
                json!({"repaired":issues.is_empty(),"issues":issues})
            }
        }
        "reimportInstallation" => {
            let index = legacy_index(data, "reimportInstallation")?;
            let store = state
                .profile_runtime
                .legacy_store(index)
                .map_err(|_| error::internal())?;
            let game_id = store
                .get("gamePid")
                .and_then(Value::as_str)
                .ok_or_else(|| error::invalid("reimportInstallation"))?;
            let game = game_definition(&state._assets.app, game_id, "reimportInstallation")?;
            let dialogs = deltamod_tauri_os_adapters::tauri_adapter::TauriDialogBackend::new(app)
                .with_translator(crate::localization::text);
            let selected = dialogs
                .pick(&DialogRequest::folder(
                    "Choose a clean game installation to re-import",
                ))
                .map_err(|_| error::internal())?;
            let Some(source) = selected else {
                return Ok(Some(json!({"cancelled":true})));
            };
            let platform = resolve_game_folder(&source, &game)
                .ok_or_else(|| error::invalid("reimportInstallation"))?;
            serialize(run_copy_workflow(app, &state.profile_runtime, || {
                state
                    .profile_runtime
                    .legacy_reimport_installation(index, &source, platform)
                    .map_err(|_| error::internal())
            })?)?
        }
        "cancelGameImport" => {
            let id = data
                .first()
                .and_then(|value| {
                    value
                        .as_u64()
                        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
                })
                .ok_or_else(|| error::invalid("cancelGameImport"))?;
            json!(state.profile_runtime.cancel(id).is_ok())
        }
        "deleteSystemIndex" => {
            let deleted = state
                .profile_runtime
                .legacy_delete_installation(legacy_index(data, "deleteSystemIndex")?)
                .map_err(|_| error::internal())?;
            schedule_restart(app.clone());
            json!(deleted)
        }
        "setInstallationCName" => {
            let index = legacy_index(data, "setInstallationCName")?;
            let name = string_arg(data, 1, "setInstallationCName")?
                .replace(['\r', '\n', '\0'], " ")
                .trim()
                .to_owned();
            if name.is_empty() || name.len() > 80 || name.chars().any(char::is_control) {
                return Err(error::invalid("setInstallationCName"));
            }
            json!(state
                .profile_runtime
                .legacy_set_name(index, name)
                .map_err(|_| error::internal())?)
        }
        "changeSystemIndex" => {
            state
                .profile_runtime
                .legacy_change_system_index(legacy_index(data, "changeSystemIndex")?)
                .map_err(|_| error::internal())?;
            schedule_restart(app.clone());
            Value::Null
        }
        "openInstallationFolder" => {
            let folder = state
                .profile_runtime
                .legacy_game_folder(legacy_index(data, "openInstallationFolder")?)
                .map_err(|_| error::internal())?;
            let folder = ValidatedFolder::from_backend_exact(&folder)
                .map_err(|_| error::unavailable("openInstallationFolder"))?;
            app.opener()
                .open_path(folder.path().to_string_lossy(), None::<&str>)
                .map_err(|_| error::internal())?;
            json!("")
        }
        "createInstallation" => {
            let source = PathBuf::from(string_arg(data, 0, "createInstallation")?);
            if !source.is_absolute() {
                return Err(error::invalid("createInstallation"));
            }
            let name = string_arg(data, 1, "createInstallation")?;
            let platform = platform(
                &string_arg(data, 2, "createInstallation")?,
                "createInstallation",
            )?;
            let ownership = match data.get(3).and_then(Value::as_str) {
                Some("managed-copy" | "copy") => Ownership::ManagedCopy,
                Some("linked-external" | "link") => Ownership::LinkedExternal,
                _ => return Err(error::invalid("createInstallation")),
            };
            serialize(
                state
                    .profile_runtime
                    .create_installation(&source, name, platform, ownership)
                    .map_err(|_| error::internal())?,
            )?
        }
        "copyInstallation" => serialize(
            state
                .profile_runtime
                .copy_installation(
                    &installation_id(data, 0, "copyInstallation")?,
                    string_arg(data, 1, "copyInstallation")?,
                )
                .map_err(|_| error::internal())?,
        )?,
        "removeInstallation" => serialize(
            state
                .profile_runtime
                .delete_installation(
                    &installation_id(data, 0, "removeInstallation")?,
                    data.get(1)
                        .and_then(Value::as_bool)
                        .ok_or_else(|| error::invalid("removeInstallation"))?,
                )
                .map_err(|_| error::internal())?,
        )?,
        "setCurrentInstallation" => {
            let id = match data.first() {
                Some(Value::Null) | None => None,
                Some(Value::String(_)) => Some(installation_id(data, 0, "setCurrentInstallation")?),
                _ => return Err(error::invalid("setCurrentInstallation")),
            };
            serialize(
                state
                    .profile_runtime
                    .select(id.as_ref())
                    .map_err(|_| error::internal())?,
            )?
        }
        "setCurrentInstallationVariant" => serialize(
            state
                .profile_runtime
                .set_edition(
                    &installation_id(data, 0, "setCurrentInstallationVariant")?,
                    edition(
                        &string_arg(data, 1, "setCurrentInstallationVariant")?,
                        "setCurrentInstallationVariant",
                    )?,
                )
                .map_err(|_| error::internal())?,
        )?,
        "removeMod" => {
            let folder = string_arg(data, 0, "removeMod")?;
            if !valid_legacy_remove_folder(&folder) {
                return Err(error::invalid("removeMod"));
            }
            let root = state.data_root.root.join("packets");
            let path = root.join(&folder);
            let directory = fs::symlink_metadata(&path).map_err(|_| error::internal())?;
            let marker =
                fs::symlink_metadata(path.join("__deltaID.json")).map_err(|_| error::internal())?;
            if !directory.is_dir()
                || directory.file_type().is_symlink()
                || !marker.is_file()
                || marker.file_type().is_symlink()
            {
                return Err(error::invalid("removeMod"));
            }
            let canonical_root = fs::canonicalize(&root).map_err(|_| error::internal())?;
            deltamod_tools_runtime::remove_owned_tree(&canonical_root, Path::new(&folder))
                .map_err(|_| error::internal())?;
            json!(true)
        }
        "preparePatchPlan" => {
            let input: PatchPlanInput = serde_json::from_value(
                data.first()
                    .cloned()
                    .ok_or_else(|| error::invalid("preparePatchPlan"))?,
            )
            .map_err(|_| error::invalid("preparePatchPlan"))?;
            serialize(
                state
                    .profile_runtime
                    .prepare_patch_plan(input)
                    .map_err(|_| error::internal())?,
            )?
        }
        "restorePatchTransaction" => json!(state
            .profile_runtime
            .restore_patch_transaction(&PathBuf::from(string_arg(
                data,
                0,
                "restorePatchTransaction"
            )?))
            .map_err(|_| error::internal())?),
        "importMod" | "dlmodURL" | "precalcGameHashes" | "executePatchPlan" | "patchAndRun" => {
            return Err(error::unavailable(channel));
        }
        _ => return Ok(None),
    };
    emit_copy_events(app, &state.profile_runtime);
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn game_definition_rejects_hardlinked_packaged_json() {
        let root = std::env::temp_dir().join(format!(
            "deltamod-workflow-game-json-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("games")).unwrap();
        let shared = root.join("shared.json");
        fs::write(&shared, r#"{"platforms":{}}"#).unwrap();
        let packaged = root.join("games/test.game.json");
        fs::hard_link(&shared, &packaged).unwrap();
        assert!(game_definition(&root, "test.game", "test").is_err());
        fs::remove_file(&packaged).unwrap();
        fs::write(&packaged, r#"{"platforms":{}}"#).unwrap();
        assert!(game_definition(&root, "test.game", "test").is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parses_modern_steam_library_paths() {
        let roots = steam_library_roots(
            r#"
            "libraryfolders"
            {
                "0" { "path" "C:\\Program Files (x86)\\Steam" }
                "1" { "path" "E:\\SteamLibrary" }
            }
            "#,
        );
        assert_eq!(
            roots,
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from(r"E:\SteamLibrary")
            ]
        );
    }

    #[test]
    fn ignores_unrelated_vdf_fields_and_duplicate_paths() {
        let roots = steam_library_roots(
            r#"
            "path" "E:\\SteamLibrary"
            "apps" "391540"
            "path" "E:\\SteamLibrary"
            "#,
        );
        assert!(roots.is_empty());
    }

    fn steam_game_fixture(app_id: Value) -> Value {
        json!({
            "availableFeatures": [{"feat":"steam", "data":{"folder":"Game", "appid":app_id}}],
            "platforms": {
                "win32": {"executable":"GAME.exe", "dataFiles":["data.win"]},
                "linux": {"executable":"runner", "dataFiles":["data.win"]},
                "darwin": {
                    "executable":"Game.app/Contents/MacOS/runner",
                    "dataFiles":["Game.app/Contents/Resources/game.ios"],
                    "bundle":"Game.app"
                }
            }
        })
    }

    #[test]
    fn legacy_remove_folder_rejects_current_and_parent_components() {
        for folder in [".", ".."] {
            assert!(!valid_legacy_remove_folder(folder));
        }
        for folder in ["mod", "mod-1", ".hidden"] {
            assert!(valid_legacy_remove_folder(folder));
        }
    }

    #[test]
    fn steam_discovery_miss_preserves_identity_for_the_manual_picker() {
        for id in [json!("391540"), json!(391540), json!("000391540")] {
            assert_eq!(steam_app_id_value(&id), Some(391540));
            let source = steam_source_in_folders(&steam_game_fixture(id), Vec::new()).unwrap();
            assert!(source.path.is_none());
            assert_eq!(source.folder, "Game");
            assert_eq!(source.app_id, "391540");
        }
    }

    #[test]
    fn steam_catalogue_rejects_ids_that_cannot_be_launched() {
        for id in [
            json!(""),
            json!("0"),
            json!(0),
            json!(-1),
            json!("+1"),
            json!(4294967296_u64),
            json!(true),
        ] {
            assert!(steam_source_in_folders(&steam_game_fixture(id), Vec::new()).is_none());
        }
        let mut game = steam_game_fixture(json!("391540"));
        game["availableFeatures"][0]["data"]["folder"] = json!("../outside");
        assert!(steam_source_in_folders(&game, Vec::new()).is_none());
    }

    struct SteamFixture(PathBuf);
    impl SteamFixture {
        fn new() -> Self {
            use std::sync::atomic::AtomicU64;
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "deltamod-steam-workflow-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn game(path: &Path) {
            fs::create_dir_all(path.join("Game.app/Contents/MacOS")).unwrap();
            fs::create_dir_all(path.join("Game.app/Contents/Resources")).unwrap();
            for name in [
                "GAME.exe",
                "runner",
                "data.win",
                "Game.app/Contents/MacOS/runner",
                "Game.app/Contents/Resources/game.ios",
            ] {
                fs::write(path.join(name), b"test-only fixture").unwrap();
            }
        }
    }
    impl Drop for SteamFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stale_game_folder_does_not_shadow_a_valid_later_library() {
        let fixture = SteamFixture::new();
        let first = fixture.0.join("first/steamapps/common");
        let second = fixture.0.join("second/steamapps/common");
        fs::create_dir_all(first.join("Game")).unwrap();
        SteamFixture::game(&second.join("Game"));
        let expected = fs::canonicalize(second.join("Game")).unwrap();
        let source =
            steam_source_in_folders(&steam_game_fixture(json!("391540")), vec![first, second])
                .unwrap();
        assert_eq!(source.path, Some(expected));
    }

    #[test]
    fn picker_accepts_a_common_folder_or_the_valid_game_itself() {
        let fixture = SteamFixture::new();
        let common = fixture.0.join("steamapps/common");
        let game = steam_game_fixture(json!("391540"));
        SteamFixture::game(&common.join("Game"));
        let source = steam_source_in_folders(&game, Vec::new()).unwrap();
        let expected = fs::canonicalize(common.join("Game")).unwrap();
        assert_eq!(
            picked_steam_source(&common, &source, &game),
            Some(expected.clone())
        );
        assert_eq!(
            picked_steam_source(&expected, &source, &game),
            Some(expected)
        );
        assert!(picked_steam_source(&fixture.0.join("missing"), &source, &game).is_none());
    }

    #[test]
    fn picker_and_auto_discovery_accept_a_manifest_selected_directory() {
        let fixture = SteamFixture::new();
        let common = fixture.0.join("steamapps/common");
        SteamFixture::game(&common.join("Renamed Game"));
        fs::write(
            common.parent().unwrap().join("appmanifest_391540.acf"),
            r#""AppState" { "appid" "391540" "installdir" "Renamed Game" }"#,
        )
        .unwrap();
        let game = steam_game_fixture(json!("391540"));
        let source = steam_source_in_folders(&game, vec![common.clone()]).unwrap();
        let expected = fs::canonicalize(common.join("Renamed Game")).unwrap();
        assert_eq!(source.path, Some(expected.clone()));
        assert_eq!(picked_steam_source(&common, &source, &game), Some(expected));
    }

    #[test]
    fn direct_picker_does_not_bypass_an_invalid_or_mismatched_manifest() {
        let fixture = SteamFixture::new();
        let common = fixture.0.join("steamapps/common");
        let selected = common.join("Game");
        SteamFixture::game(&selected);
        SteamFixture::game(&common.join("Other"));
        let game = steam_game_fixture(json!("391540"));
        let source = steam_source_in_folders(&game, Vec::new()).unwrap();
        for contents in [
            "invalid",
            r#""AppState" { "appid" "7" "installdir" "Game" }"#,
            r#""AppState" { "appid" "391540" "installdir" "Other" }"#,
        ] {
            fs::write(
                common.parent().unwrap().join("appmanifest_391540.acf"),
                contents,
            )
            .unwrap();
            assert!(picked_steam_source(&selected, &source, &game).is_none());
        }
    }
}
