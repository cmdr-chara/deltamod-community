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

mod requests;
mod steam;
use requests::*;

#[cfg(test)]
use steam::steam_source_in_folders;
use steam::{picked_steam_source, resolve_game_folder, steam_app_id_value, steam_source};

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
mod tests;
