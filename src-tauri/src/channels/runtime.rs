use crate::{
    error,
    state::{valid_game_id, AppState},
};
use deltamod_patching_runtime::{Compatibility, RequiredFile};
use deltamod_product_contracts::{PreflightTransactionRoot, ValidatedRelativePath};
use deltamod_profile_install_runtime::MAX_LEGACY_INSTALLATION_INDEX;
use deltamod_tools_runtime::ToolKind;
use serde_json::{json, Value};
use std::{collections::BTreeSet, ffi::OsStr, fs, path::Path};

const MAX_MOD_METADATA_BYTES: u64 = 1024 * 1024;

fn runtime_error(channel: &str) -> String {
    let _ = channel;
    error::internal()
}

fn arg_string(data: &[Value], index: usize, channel: &'static str) -> Result<String, String> {
    data.get(index)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| error::invalid(channel))
}

fn should_go_install_manager<I, S>(arguments: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    arguments
        .into_iter()
        .any(|argument| argument.as_ref() == OsStr::new("---im"))
}

fn legacy_installation_index(data: &[Value], channel: &'static str) -> Result<u32, String> {
    let raw = data.first().ok_or_else(|| error::invalid(channel))?;
    let parsed = match raw {
        Value::String(value) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
            value.parse::<u32>().ok()
        }
        Value::Number(value) => value.as_u64().and_then(|value| u32::try_from(value).ok()),
        _ => None,
    };
    parsed
        .filter(|index| *index <= MAX_LEGACY_INSTALLATION_INDEX)
        .ok_or_else(|| error::invalid(channel))
}

fn json_value_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub(crate) fn active_game_id(state: &AppState) -> Option<String> {
    let index = state
        .profile_runtime
        .legacy_system_index()
        .ok()?
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())?;
    state
        .profile_runtime
        .legacy_store(index)
        .ok()?
        .get("gamePid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn game_name(state: &AppState, id: &str) -> String {
    if !valid_game_id(id) {
        return id.to_owned();
    }
    let root = state._assets.app.join("games");
    let file_name = format!("{id}.json");
    deltamod_tools_runtime::read_relative_regular_file(&root, Path::new(&file_name), 64 * 1024)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|game| game.get("name").and_then(Value::as_str).map(str::to_owned))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| id.to_owned())
}

fn packaged_themes(root: &Path) -> Result<Vec<Value>, String> {
    let data_root = root.join("data");
    let mut themes = Vec::new();
    for entry in fs::read_dir(&data_root).map_err(|_| error::internal())? {
        let entry = entry.map_err(|_| error::internal())?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| error::internal())?;
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() > 256 * 1024
            || !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".theme.json"))
        {
            continue;
        }
        let file_name = entry.file_name();
        let bytes = deltamod_tools_runtime::read_relative_regular_file(
            &data_root,
            Path::new(&file_name),
            256 * 1024,
        )
        .map_err(|_| error::internal())?;
        let mut theme: Value = serde_json::from_slice(&bytes).map_err(|_| error::internal())?;
        let id = theme.get("id").and_then(Value::as_str).unwrap_or_default();
        if id.is_empty() || id.len() > 64 {
            return Err(error::internal());
        }
        theme
            .as_object_mut()
            .ok_or_else(error::internal)?
            .insert("builtIn".to_owned(), json!(true));
        themes.push(theme);
    }
    themes.sort_by(|a, b| {
        a.get("id")
            .and_then(Value::as_str)
            .cmp(&b.get("id").and_then(Value::as_str))
    });
    Ok(themes)
}

fn all_themes(state: &AppState, channel: &str) -> Result<Vec<Value>, String> {
    let mut themes = packaged_themes(&state._assets.builtin_theme)?;
    let built_in_ids: BTreeSet<String> = themes
        .iter()
        .filter_map(|theme| theme.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    for custom in state
        .mods_themes
        .themes()
        .list()
        .map_err(|_| runtime_error(channel))?
    {
        if !built_in_ids.contains(&custom.id) {
            let description_source = custom
                .description
                .as_deref()
                .filter(|description| !description.is_empty())
                .is_none()
                .then_some("Custom theme");
            themes.push(json!({
                "id": custom.id,
                "name": custom.name,
                "description": custom.description.filter(|description| !description.is_empty()).unwrap_or_else(|| crate::localization::text("Custom theme")),
                "descriptionSource": description_source,
                "builtIn": false,
                "background": custom.icon,
                "mainSong": custom.music,
                "musicTrack": crate::localization::text("Custom audio"),
                "musicTrackSource": "Custom audio",
                "color": custom.color.unwrap_or_else(|| "rgb(205, 68, 81)".to_owned()),
                "soulColor": custom.soul_color.unwrap_or_else(|| "#FF0000".to_owned()),
                "runtimeLayout": true
            }));
        }
    }
    Ok(themes)
}

fn active_theme_path(state: &AppState) -> std::path::PathBuf {
    state
        .data_root
        .root
        .join("runtime")
        .join("active-theme.json")
}

fn active_theme_id(state: &AppState) -> String {
    deltamod_storage_domain::load_strict_json::<Value>(&active_theme_path(state))
        .ok()
        .and_then(|value| value.get("id").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "base".to_owned())
}

fn directory_size(root: &Path) -> u64 {
    let mut total = 0_u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

fn variant_relative_path(value: &str) -> Option<ValidatedRelativePath> {
    let path = ValidatedRelativePath::parse(value).ok()?;
    // These are literal filenames; marker readers trim surrounding whitespace.
    (path.as_str() == value && value.trim() == value).then_some(path)
}

fn legacy_variants(manifest: &toml::Value) -> Value {
    let Some(declared) = manifest.get("variants").and_then(toml::Value::as_array) else {
        return Value::Null;
    };
    let mut seen = BTreeSet::new();
    let variants = declared
        .iter()
        .filter_map(|variant| {
            let filename = variant.get("filename")?.as_str()?;
            variant_relative_path(filename)?;
            let name = variant.get("name")?.as_str()?;
            if name.is_empty() || !seen.insert(filename) {
                return None;
            }
            Some(json!({"filename": filename, "name": name}))
        })
        .collect::<Vec<_>>();
    if variants.is_empty() {
        Value::Null
    } else {
        json!(variants)
    }
}

fn selected_packet_variant(root: &Path) -> Option<String> {
    let root = PreflightTransactionRoot::open(root).ok()?;
    let _marker = root.inspect(&variant_relative_path("__variant")?).ok()?;
    let bytes = deltamod_tools_runtime::read_relative_regular_file(
        root.canonical_path(),
        Path::new("__variant"),
        4096,
    )
    .ok()?;
    let selected = String::from_utf8(bytes).ok()?.trim().to_owned();
    variant_relative_path(&selected)?;
    Some(selected)
}

fn set_mod_variant(state: &AppState, variant: &str, folder: &str) -> Result<(), String> {
    const CHANNEL: &str = "setModVariant";
    let mods = state
        .mods_themes
        .mods()
        .list()
        .map_err(|_| runtime_error(CHANNEL))?;
    let modern = mods.iter().find(|record| record.folder.as_str() == folder);
    let packets = legacy_mod_records(state);
    let packet = packets
        .iter()
        .find(|record| record.get("folder").and_then(Value::as_str) == Some(folder));
    match (modern, packet) {
        (Some(record), None) => state
            .mods_themes
            .mods()
            .set_variant(record.uid.as_str(), variant)
            .map_err(|_| runtime_error(CHANNEL)),
        (None, Some(packet)) => {
            let folder_path = variant_relative_path(folder)
                .filter(|path| !path.as_str().contains('/'))
                .ok_or_else(|| error::invalid(CHANNEL))?;
            let variant_path =
                variant_relative_path(variant).ok_or_else(|| error::invalid(CHANNEL))?;
            let declared = packet
                .get("variants")
                .and_then(Value::as_array)
                .is_some_and(|variants| {
                    variants
                        .iter()
                        .any(|entry| entry.get("filename").and_then(Value::as_str) == Some(variant))
                });
            if variant != "modding.xml" && !declared {
                return Err(error::invalid(CHANNEL));
            }
            let packets_root =
                PreflightTransactionRoot::open(&state.data_root.root.join("packets"))
                    .map_err(|_| runtime_error(CHANNEL))?;
            let packet_path = packets_root
                .inspect(&folder_path)
                .map_err(|_| error::invalid(CHANNEL))?;
            let packet_root = PreflightTransactionRoot::open(&packet_path)
                .map_err(|_| error::invalid(CHANNEL))?;
            let manifest = packet_root
                .inspect(&variant_path)
                .map_err(|_| error::invalid(CHANNEL))?;
            if !fs::symlink_metadata(manifest)
                .map(|metadata| metadata.is_file())
                .unwrap_or(false)
            {
                return Err(error::invalid(CHANNEL));
            }
            let marker = packet_root
                .inspect(&variant_relative_path("__variant").expect("fixed marker path"))
                .map_err(|_| error::invalid(CHANNEL))?;
            deltamod_storage_domain::atomic_write_bytes(&marker, variant.as_bytes(), false)
                .map_err(|_| runtime_error(CHANNEL))
        }
        // A folder name must identify one mod across the two supported stores.
        _ => Err(error::invalid(CHANNEL)),
    }
}

fn legacy_mod_records(state: &AppState) -> Vec<Value> {
    let root = state.data_root.root.join("packets");
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(directory) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !directory.is_dir() || directory.file_type().is_symlink() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().into_owned();
        let Ok(identity_bytes) = deltamod_tools_runtime::read_relative_regular_file(
            &path,
            Path::new("__deltaID.json"),
            64 * 1024,
        ) else {
            continue;
        };
        let Ok(identity) = serde_json::from_slice::<Value>(&identity_bytes) else {
            continue;
        };
        let Some(uid) = identity
            .get("uniqueId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
        else {
            continue;
        };
        let Ok(manifest_bytes) = deltamod_tools_runtime::read_relative_regular_file(
            &path,
            Path::new("meta.toml"),
            MAX_MOD_METADATA_BYTES,
        ) else {
            continue;
        };
        let Some(manifest) = std::str::from_utf8(&manifest_bytes)
            .ok()
            .and_then(|text| toml::from_str::<toml::Value>(text).ok())
        else {
            continue;
        };
        let Some(metadata) = manifest.get("metadata").and_then(toml::Value::as_table) else {
            continue;
        };
        let text = |key: &str, default: &str| {
            metadata
                .get(key)
                .and_then(toml::Value::as_str)
                .unwrap_or(default)
                .to_owned()
        };
        let author = metadata
            .get("author")
            .and_then(|value| serde_json::to_value(value).ok())
            .unwrap_or_else(|| json!(["Unknown"]));
        let needed_files = manifest
            .get("neededFiles")
            .and_then(|value| serde_json::to_value(value).ok())
            .unwrap_or(Value::Null);
        let gamebanana_id = metadata.get("gamebanana_id").and_then(toml::Value::as_str);
        let gamebanana_model = metadata
            .get("gamebanana_model")
            .and_then(toml::Value::as_str);
        records.push(json!({
            "uid": uid,
            "uniqueId": uid,
            "id": uid,
            "folder": folder,
            "name": text("name", &folder),
            "description": text("description", ""),
            "author": author,
            "version": text("version", "Unknown"),
            "game": text("game", "toby.deltarune"),
            "packageID": text("packageID", "und.und.und"),
            "size": ((directory_size(&path) as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0,
            "mergeSupport": metadata.get("mergeSupport").and_then(toml::Value::as_bool).unwrap_or(true),
            "variants": legacy_variants(&manifest),
            "_selectedVariant": selected_packet_variant(&path),
            "new": identity.get("new").and_then(Value::as_bool).unwrap_or(false),
            "gamebanana": {
                "supports": gamebanana_id.is_some() && gamebanana_model.is_some(),
                "id": gamebanana_id,
                "model": gamebanana_model
            },
            "_patchSupportError": state.patching.packet_staging_readiness(&folder).err().map(|error| error.to_string()),
            "_neededFiles": needed_files
        }));
    }
    records.sort_by(|a, b| {
        a.get("uid")
            .and_then(Value::as_str)
            .cmp(&b.get("uid").and_then(Value::as_str))
    });
    records
}

pub(crate) fn mod_list(state: &AppState, channel: &str) -> Result<Value, String> {
    let mut list = state
        .mods_themes
        .mods()
        .list_json()
        .map_err(|_| runtime_error(channel))?;
    list.as_array_mut()
        .ok_or_else(error::internal)?
        .extend(legacy_mod_records(state));
    let enabled = state
        .preferences
        .lock()
        .map_err(|_| runtime_error(channel))?
        .unique_flags
        .get("HASHCHECKS")
        .copied()
        .unwrap_or(false);
    let records = list.as_array_mut().ok_or_else(error::internal)?;
    let mut requirements = Vec::new();
    for record in records.iter_mut() {
        let object = record.as_object_mut().ok_or_else(error::internal)?;
        let needed = object.remove("_neededFiles").unwrap_or(Value::Null);
        object.insert("isIncompatible".into(), json!(false));
        object.insert("incompatibilityReason".into(), json!(""));
        object.insert("hashDifferentFiles".into(), json!([]));
        if !enabled || needed.is_null() {
            continue;
        }
        let id = object
            .get("uid")
            .and_then(Value::as_str)
            .ok_or_else(error::internal)?
            .to_owned();
        let required = match needed {
            Value::Array(values) => values
                .into_iter()
                .map(|value| {
                    serde_json::from_value(value).unwrap_or(RequiredFile {
                        file: None,
                        checksum: None,
                    })
                })
                .collect(),
            _ => vec![RequiredFile {
                file: None,
                checksum: None,
            }],
        };
        if !required.is_empty() {
            requirements.push((id, required));
        }
    }
    if enabled && !requirements.is_empty() {
        let checked = state.patching.check_required_files(&requirements);
        for record in records.iter_mut() {
            let object = record.as_object_mut().ok_or_else(error::internal)?;
            let id = object
                .get("uid")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let compatibility = match &checked {
                Ok(results) => results.get(id).cloned(),
                Err(error)
                    if requirements
                        .iter()
                        .any(|(required_id, _)| required_id == id) =>
                {
                    Some(Compatibility {
                        is_incompatible: true,
                        incompatibility_reason: format!(
                            "Required-file checks could not be completed: {error}"
                        ),
                        hash_different_files: Vec::new(),
                    })
                }
                Err(_) => None,
            };
            if let Some(compatibility) = compatibility {
                object.insert(
                    "isIncompatible".into(),
                    json!(compatibility.is_incompatible),
                );
                object.insert(
                    "incompatibilityReason".into(),
                    json!(compatibility.incompatibility_reason),
                );
                object.insert(
                    "hashDifferentFiles".into(),
                    json!(compatibility.hash_different_files),
                );
            }
        }
    }
    // A matching game hash cannot make a disabled patch mechanism runnable.
    // Keep this independent of HASHCHECKS and reuse the launch parser/policy.
    for record in records.iter_mut() {
        let object = record.as_object_mut().ok_or_else(error::internal)?;
        if let Some(Value::String(reason)) = object.remove("_patchSupportError") {
            object.insert("isIncompatible".into(), json!(true));
            object.insert("incompatibilityReason".into(), json!(reason));
        }
    }
    if let Some(active_game) = active_game_id(state) {
        let active_game_name = game_name(state, &active_game);
        for record in records.iter_mut() {
            let object = record.as_object_mut().ok_or_else(error::internal)?;
            let Some(mod_game) = object
                .get("game")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            if mod_game != active_game {
                object.insert("isIncompatible".into(), json!(true));
                object.insert(
                    "incompatibilityReason".into(),
                    json!(format!(
                        "Mod is for {} but your current game is {}",
                        game_name(state, &mod_game),
                        active_game_name
                    )),
                );
            }
        }
    }
    Ok(list)
}

pub fn dispatch(state: &AppState, channel: &str, data: &[Value]) -> Result<Option<Value>, String> {
    match channel {
        "shouldGoIM" => Ok(Some(json!(should_go_install_manager(std::env::args_os())))),
        "executeArgumentCmd" => Ok(Some(Value::Null)),
        "getEditionByIndex" => {
            let index = legacy_installation_index(data, "getEditionByIndex")?;
            let game_pid = state
                .profile_runtime
                .legacy_store(index)
                .ok()
                .and_then(|store| store.get("gamePid").cloned())
                .filter(json_value_is_truthy)
                .unwrap_or_else(|| json!("Unknown"));
            Ok(Some(game_pid))
        }
        "getModListFull" => Ok(Some(mod_list(state, channel)?)),
        "getModList" => {
            let list = mod_list(state, channel)?;
            Ok(Some(json!({"modList": list, "errors": []})))
        }
        "howManyMods" => Ok(Some(json!(
            state
                .mods_themes
                .mods()
                .count()
                .map_err(|_| runtime_error(channel))?
                + legacy_mod_records(state).len()
        ))),
        "getModState" => {
            let uid = arg_string(data, 0, "getModState")?;
            let state_value = state
                .mods_themes
                .mods()
                .state()
                .map_err(|_| runtime_error(channel))?;
            Ok(Some(json!(state_value
                .enabled
                .iter()
                .any(|item| item.as_str() == uid))))
        }
        "toggleModState" => {
            let uid = arg_string(data, 0, "toggleModState")?;
            let enabled = data
                .get(1)
                .and_then(Value::as_bool)
                .ok_or_else(|| error::invalid("toggleModState"))?;
            state
                .mods_themes
                .mods()
                .toggle(&uid, enabled)
                .map_err(|_| runtime_error(channel))?;
            Ok(Some(Value::Null))
        }
        "setModVariant" => {
            let variant = arg_string(data, 0, "setModVariant")?;
            let folder = arg_string(data, 1, "setModVariant")?;
            set_mod_variant(state, &variant, &folder)?;
            Ok(Some(json!(true)))
        }
        "removeMod" => {
            let uid = arg_string(data, 0, "removeMod")?;
            state
                .mods_themes
                .mods()
                .remove(&uid)
                .map_err(|_| runtime_error(channel))?;
            Ok(Some(Value::Null))
        }
        "getThemes" => Ok(Some(json!(all_themes(state, channel)?))),
        "getTheme" => {
            let available: BTreeSet<String> = all_themes(state, channel)?
                .into_iter()
                .filter_map(|theme| theme.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
            let active = active_theme_id(state);
            let id = if available.contains(&active) {
                active
            } else {
                "base".to_owned()
            };
            Ok(Some(json!(id)))
        }
        "setTheme" => {
            let id = arg_string(data, 0, "setTheme")?;
            let built_in = packaged_themes(&state._assets.builtin_theme)?
                .iter()
                .any(|theme| theme.get("id").and_then(Value::as_str) == Some(id.as_str()));
            if built_in {
                deltamod_storage_domain::save_json(
                    &active_theme_path(state),
                    &json!({"id": id}),
                    true,
                )
                .map_err(|_| runtime_error(channel))?;
            } else {
                state
                    .mods_themes
                    .themes()
                    .set_active(&id)
                    .map_err(|_| runtime_error(channel))?;
            }
            Ok(Some(json!(true)))
        }
        "renameCustomTheme" => {
            let id = arg_string(data, 0, "renameCustomTheme")?;
            let name = arg_string(data, 1, "renameCustomTheme")?;
            let description = arg_string(data, 2, "renameCustomTheme")?;
            state
                .mods_themes
                .themes()
                .rename(&id, &name, &description)
                .map_err(|_| runtime_error(channel))?;
            Ok(Some(json!(true)))
        }
        "deleteCustomTheme" => {
            let id = arg_string(data, 0, "deleteCustomTheme")?;
            state
                .mods_themes
                .themes()
                .delete(&id)
                .map_err(|_| runtime_error(channel))?;
            Ok(Some(json!(true)))
        }
        "getSponsor" => {
            let path = state.data_root.root.join("_sponsor");
            let value = fs::read_to_string(path).unwrap_or_else(|_| "cd".to_owned());
            Ok(Some(json!(value
                .trim()
                .chars()
                .take(64)
                .collect::<String>())))
        }
        "fetchSharedVariable" => {
            let name = arg_string(data, 0, "fetchSharedVariable")?;
            if !matches!(name.as_str(), "errorMessage" | "gb1click") {
                return Err(error::invalid("fetchSharedVariable"));
            }
            let value = state
                .mods_themes
                .shared()
                .get()
                .map_err(|_| runtime_error(channel))?;
            Ok(Some(value.get(&name).cloned().unwrap_or(Value::Null)))
        }
        "getOfficialProfileSummary" => Ok(Some(
            state
                .profile_runtime
                .get_official_profile_summary()
                .map_err(|_| runtime_error(channel))?,
        )),
        "undertaleModTool:status" => {
            let platform = crate::platform_name();
            let arch = match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                other => other,
            };
            let path = ToolKind::UndertaleModCli
                .packaged_path(&state.patching.tools_root, platform, arch)
                .ok();
            let verified = path
                .as_deref()
                .and_then(|candidate| {
                    deltamod_tools_runtime::verify_packaged_tool(
                        candidate,
                        ToolKind::UndertaleModCli,
                        platform,
                        arch,
                    )
                    .ok()
                })
                .is_some();
            Ok(Some(json!({
                "available": verified,
                "provenance": if verified { "packaged" } else { "unavailable" },
                "launchable": false
            })))
        }
        "fireUpdate" => Ok(Some(json!({
            "state": "idle",
            "available": false,
            "supported": false
        }))),
        "cancelOfficialProfileImport" => {
            let value = data
                .first()
                .ok_or_else(|| error::invalid("cancelOfficialProfileImport"))?;
            if let Some(id) = value.as_u64() {
                state
                    .profile_runtime
                    .cancel(id)
                    .map_err(|_| runtime_error(channel))?;
                Ok(Some(json!(true)))
            } else if value.as_str().is_some() {
                // Legacy imports use UUIDs, while the filesystem runtime uses numeric IDs.
                // No UUID-backed import is started by this shell, so the legacy no-op result
                // is the truthful recovery response.
                Ok(Some(json!(false)))
            } else {
                Err(error::invalid("cancelOfficialProfileImport"))
            }
        }
        "getInstallations" => Ok(Some(
            state
                .profile_runtime
                .legacy_installations()
                .map_err(|_| runtime_error(channel))?,
        )),
        "getSystemIndex" => Ok(Some(
            state
                .profile_runtime
                .legacy_system_index()
                .map_err(|_| runtime_error(channel))?,
        )),
        "getMaxExistingIndex" | "isCurrentIndexSteam" => {
            let profile = state.profile().map_err(|_| error::internal())?;
            if channel == "getMaxExistingIndex" {
                Ok(Some(json!(profile
                    .installations
                    .iter()
                    .filter_map(|x| x.index)
                    .max()
                    .unwrap_or(0))))
            } else {
                Ok(Some(json!(profile.installations.iter().any(|x| x.index
                    == profile.current_index
                    && x.steam == Some(true)))))
            }
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests;
