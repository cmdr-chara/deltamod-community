use crate::{error, state::AppState};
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

fn valid_game_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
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
mod tests {
    use super::*;
    use std::{fs, io::Write};
    use zip::write::SimpleFileOptions;

    fn state() -> (AppState, std::path::PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("deltamod-shell-test-{nonce}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let resource = root.join("resource");
        fs::create_dir_all(&resource).unwrap();
        (
            AppState::initialize(root.join("data"), resource).unwrap(),
            root,
        )
    }

    #[test]
    fn should_go_install_manager_matches_exact_argument_membership() {
        assert!(should_go_install_manager(["deltamod", "---im"]));
        assert!(should_go_install_manager(["---im", "--developer"]));
        for arguments in [
            &["deltamod"][..],
            &["deltamod", "--im"][..],
            &["deltamod", "---IM"][..],
            &["deltamod", "prefix---im"][..],
            &["deltamod", "---im=true"][..],
        ] {
            assert!(!should_go_install_manager(arguments));
        }
    }

    #[test]
    fn execute_argument_command_is_an_explicit_json_null_noop() {
        let (state, root) = state();
        assert_eq!(
            dispatch(&state, "executeArgumentCmd", &[]).unwrap(),
            Some(Value::Null)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn get_edition_by_index_returns_the_legacy_game_pid_or_unknown() {
        let (state, root) = state();
        let source = root.join("legacy-game");
        fs::create_dir_all(&source).unwrap();

        let mut known_store = serde_json::Map::new();
        known_store.insert("gamePid".into(), json!("toby.deltarune"));
        state
            .profile_runtime
            .legacy_create_installation(4, &source, "Known".into(), false, known_store)
            .unwrap();
        state
            .profile_runtime
            .legacy_create_installation(5, &source, "Missing".into(), false, serde_json::Map::new())
            .unwrap();

        assert_eq!(
            dispatch(&state, "getEditionByIndex", &[json!(4)]).unwrap(),
            Some(json!("toby.deltarune"))
        );
        assert_eq!(
            dispatch(&state, "getEditionByIndex", &[json!("5")]).unwrap(),
            Some(json!("Unknown"))
        );
        assert_eq!(
            dispatch(
                &state,
                "getEditionByIndex",
                &[json!(MAX_LEGACY_INSTALLATION_INDEX)]
            )
            .unwrap(),
            Some(json!("Unknown"))
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn get_edition_by_index_rejects_invalid_indices_without_leaking_paths() {
        let (state, root) = state();
        let invalid_payloads = [
            Vec::new(),
            vec![Value::Null],
            vec![json!(true)],
            vec![json!(-1)],
            vec![json!(1.5)],
            vec![json!("")],
            vec![json!("-1")],
            vec![json!("../1")],
            vec![json!(MAX_LEGACY_INSTALLATION_INDEX + 1)],
            vec![json!((MAX_LEGACY_INSTALLATION_INDEX + 1).to_string())],
            vec![json!("999999999999999999999999999999999999")],
        ];
        for payload in invalid_payloads {
            assert_eq!(
                dispatch(&state, "getEditionByIndex", &payload),
                Err("TAURI_INVALID_PAYLOAD:getEditionByIndex".into())
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn mod_channels_preserve_legacy_shapes() {
        let (state, root) = state();
        assert!(state.credentials.is_none());
        let mod_dir = state.data_root.root.join("mods").join("folder");
        fs::create_dir_all(&mod_dir).unwrap();
        fs::write(
            mod_dir.join("manifest.json"),
            r#"{"uid":"mod-a","name":"A","variants":[]}"#,
        )
        .unwrap();
        assert!(dispatch(&state, "getModList", &[])
            .unwrap()
            .unwrap()
            .get("modList")
            .is_some());
        assert_eq!(
            dispatch(&state, "howManyMods", &[]).unwrap(),
            Some(json!(1))
        );
        assert_eq!(
            dispatch(&state, "getModState", &[json!("mod-a")]).unwrap(),
            Some(json!(false))
        );
        let record = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
        assert_eq!(record[0]["isIncompatible"], json!(false));
        assert_eq!(record[0]["incompatibilityReason"], json!(""));
        assert_eq!(record[0]["hashDifferentFiles"], json!([]));
        let _ = fs::remove_dir_all(root);
    }

    fn import_variant_packet(state: &AppState, root: &Path) -> std::path::PathBuf {
        let archive_path = root.join("variants.zip");
        let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path).unwrap());
        let manifest = r#"
[metadata]
name = "Variant fixture"
version = "1.0"
packageID = "example.mod"
game = "toby.deltarune"

[[variants]]
filename = "modding.xml"
name = "Default"

[[variants]]
filename = "variants/alternate.xml"
name = "Alternate"

[[variants]]
filename = " alternate.xml"
name = "Leading whitespace"
"#;
        for (name, contents) in [
            ("meta.toml", manifest),
            (
                "modding.xml",
                r#"<mod><patch type="copy" patch="default.dat" to="choice.dat"/></mod>"#,
            ),
            (
                "variants/alternate.xml",
                r#"<mod><patch type="copy" patch="alternate.dat" to="choice.dat"/></mod>"#,
            ),
            (
                " alternate.xml",
                r#"<mod><patch type="copy" patch="alternate.dat" to="choice.dat"/></mod>"#,
            ),
            ("default.dat", "default"),
            ("alternate.dat", "alternate"),
        ] {
            archive
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            archive.write_all(contents.as_bytes()).unwrap();
        }
        archive.finish().unwrap();
        deltamod_archive_import_runtime::import_archive_with_source(
            &archive_path,
            &state.data_root.root.join("packets"),
            deltamod_archive_import_runtime::Limits::default(),
            None,
            || false,
            |_| deltamod_archive_import_runtime::DuplicateDecision::Cancel,
        )
        .unwrap()
        .destination
    }

    #[test]
    fn imported_packet_variant_round_trips_through_renderer_channels_and_patching() {
        let (state, root) = state();
        let packet = import_variant_packet(&state, &root);
        let list = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
        let record = &list[0];
        assert_eq!(record["folder"], json!("example.mod"));
        assert_eq!(record["_selectedVariant"], Value::Null);
        assert_eq!(
            record["variants"][1],
            json!({"filename":"variants/alternate.xml","name":"Alternate"})
        );
        let uid = record["uid"].as_str().unwrap().to_owned();
        assert_eq!(
            dispatch(
                &state,
                "setModVariant",
                &[
                    record["variants"][1]["filename"].clone(),
                    record["folder"].clone()
                ],
            )
            .unwrap(),
            Some(json!(true))
        );
        assert_eq!(
            fs::read_to_string(packet.join("__variant")).unwrap(),
            "variants/alternate.xml"
        );
        drop(state);

        let reopened = AppState::initialize(root.join("data"), root.join("resource")).unwrap();
        let refreshed = dispatch(&reopened, "getModList", &[]).unwrap().unwrap();
        assert_eq!(
            refreshed["modList"][0]["_selectedVariant"],
            json!("variants/alternate.xml")
        );
        // The selected variant must remain usable independently of the default
        // XML: the patch planner consumes the marker written by this channel.
        fs::write(packet.join("modding.xml"), "<invalid").unwrap();
        fs::create_dir_all(&reopened.patching.game_root).unwrap();
        assert!(reopened.patching.build_plan(&[uid]).is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn packet_variant_rejections_preserve_the_current_selection() {
        let (state, root) = state();
        let packet = import_variant_packet(&state, &root);
        assert_eq!(
            dispatch(
                &state,
                "setModVariant",
                &[json!("modding.xml"), json!("example.mod")]
            )
            .unwrap(),
            Some(json!(true))
        );
        for variant in [
            "../outside.xml",
            "%2e%2e/outside.xml",
            "variants\\alternate.xml",
            "/outside.xml",
            "C:/outside.xml",
            "variants/alternate.xml:stream",
            "variants//alternate.xml",
            "variants/undeclared.xml",
            "",
        ] {
            assert!(
                dispatch(
                    &state,
                    "setModVariant",
                    &[json!(variant), json!("example.mod")],
                )
                .is_err(),
                "{variant}"
            );
        }
        for folder in [
            "../example.mod",
            "example.mod/..",
            "example.mod/",
            "missing",
        ] {
            assert!(
                dispatch(
                    &state,
                    "setModVariant",
                    &[json!("modding.xml"), json!(folder)],
                )
                .is_err(),
                "{folder}"
            );
        }
        assert_eq!(
            fs::read_to_string(packet.join("__variant")).unwrap(),
            "modding.xml"
        );
        // Packets without explicit variants still support the conventional default.
        fs::write(
            packet.join("meta.toml"),
            "[metadata]\nname='Default only'\npackageID='example.mod'\n",
        )
        .unwrap();
        assert!(dispatch(
            &state,
            "setModVariant",
            &[json!("modding.xml"), json!("example.mod")],
        )
        .is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn declared_variant_with_leading_whitespace_cannot_change_selection() {
        let (state, root) = state();
        let packet = import_variant_packet(&state, &root);
        assert!(packet.join(" alternate.xml").is_file());
        let list = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
        assert_eq!(list[0]["variants"].as_array().unwrap().len(), 2);
        dispatch(
            &state,
            "setModVariant",
            &[json!("modding.xml"), json!("example.mod")],
        )
        .unwrap();

        assert!(dispatch(
            &state,
            "setModVariant",
            &[json!(" alternate.xml"), json!("example.mod")],
        )
        .is_err());

        assert_eq!(
            fs::read_to_string(packet.join("__variant")).unwrap(),
            "modding.xml"
        );
        let refreshed = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
        assert_eq!(refreshed[0]["_selectedVariant"], json!("modding.xml"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn modern_variant_channel_resolves_folder_to_uid_and_preserves_selection() {
        let (state, root) = state();
        let mod_dir = state.data_root.root.join("mods").join("different-folder");
        fs::create_dir(&mod_dir).unwrap();
        fs::write(
            mod_dir.join("manifest.json"),
            r#"{"uid":"mod-a","name":"A","variants":[{"id":"default","label":"Default"},{"id":"alternate","label":"Alternate"}]}"#,
        )
        .unwrap();
        assert_eq!(
            dispatch(
                &state,
                "setModVariant",
                &[json!("alternate"), json!("different-folder")],
            )
            .unwrap(),
            Some(json!(true))
        );
        assert!(dispatch(
            &state,
            "setModVariant",
            &[json!("undeclared"), json!("different-folder")],
        )
        .is_err());
        drop(state);
        let reopened = AppState::initialize(root.join("data"), root.join("resource")).unwrap();
        let list = dispatch(&reopened, "getModListFull", &[]).unwrap().unwrap();
        assert_eq!(list[0]["uid"], json!("mod-a"));
        assert_eq!(list[0]["_selectedVariant"], json!("alternate"));
        assert_eq!(list[0]["variants"][1]["filename"], json!("alternate"));
        assert_eq!(list[0]["variants"][1]["id"], json!("alternate"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn imported_packet_metadata_uses_the_legacy_renderer_shape() {
        let (state, root) = state();
        let packet = state.data_root.root.join("packets").join("example.mod");
        fs::create_dir_all(&packet).unwrap();
        fs::write(
            packet.join("meta.toml"),
            r#"
[metadata]
name = "Example"
version = "1.2"
description = "Imported packet"
author = ["Tester"]
game = "toby.deltarune"
packageID = "example.mod"
gamebanana_id = "123"
gamebanana_model = "Mod"
"#,
        )
        .unwrap();
        fs::write(
            packet.join("__deltaID.json"),
            r#"{"uniqueId":"packet-uid","new":true}"#,
        )
        .unwrap();
        fs::write(packet.join("modding.xml"), "<mod/>").unwrap();
        let list = dispatch(&state, "getModList", &[]).unwrap().unwrap();
        let record = &list["modList"][0];
        assert_eq!(record["uid"], json!("packet-uid"));
        assert_eq!(record["folder"], json!("example.mod"));
        assert_eq!(record["description"], json!("Imported packet"));
        assert_eq!(record["author"], json!(["Tester"]));
        assert_eq!(record["gamebanana"]["supports"], json!(true));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn mod_list_hides_packets_for_a_different_active_game() {
        let (state, root) = state();
        let game_source = root.join("undertale-game");
        fs::create_dir_all(&game_source).unwrap();
        let mut store = serde_json::Map::new();
        store.insert("gamePid".into(), json!("toby.undertale"));
        state
            .profile_runtime
            .legacy_create_installation(0, &game_source, "UNDERTALE".into(), false, store)
            .unwrap();

        for (folder, uid, game) in [
            ("undertale.mod", "undertale-mod", "toby.undertale"),
            ("deltarune.mod", "deltarune-mod", "toby.deltarune"),
        ] {
            let packet = state.data_root.root.join("packets").join(folder);
            fs::create_dir_all(&packet).unwrap();
            fs::write(
                packet.join("meta.toml"),
                format!(
                    "[metadata]\nname = '{uid}'\nversion = '1.0'\ngame = '{game}'\npackageID = '{uid}'\n"
                ),
            )
            .unwrap();
            fs::write(
                packet.join("__deltaID.json"),
                format!(r#"{{"uniqueId":"{uid}"}}"#),
            )
            .unwrap();
            fs::write(
                packet.join("modding.xml"),
                r#"<mod><patch type="override" patch="new.bin" to="data.win"/></mod>"#,
            )
            .unwrap();
        }

        let result = dispatch(&state, "getModList", &[]).unwrap().unwrap();
        let records = result["modList"].as_array().unwrap();
        let undertale = records
            .iter()
            .find(|record| record["uid"] == "undertale-mod")
            .unwrap();
        let deltarune = records
            .iter()
            .find(|record| record["uid"] == "deltarune-mod")
            .unwrap();
        assert_eq!(undertale["isIncompatible"], json!(false));
        assert_eq!(deltarune["isIncompatible"], json!(true));
        assert!(deltarune["incompatibilityReason"]
            .as_str()
            .unwrap()
            .contains("toby.undertale"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn catalogue_reports_patch_blockers_even_with_hash_checks_disabled() {
        let (state, root) = state();
        let packet = import_variant_packet(&state, &root);
        for enabled in [false, true] {
            state
                .preferences
                .lock()
                .unwrap()
                .unique_flags
                .insert("HASHCHECKS".into(), enabled);
            for kind in ["override", "xdelta", "g3mpatch", "csx"] {
                fs::write(
                    packet.join("modding.xml"),
                    format!(r#"<mod><patch type="{kind}" patch="new.bin" to="data.win"/></mod>"#),
                )
                .unwrap();
                let result = dispatch(&state, "getModList", &[]).unwrap().unwrap();
                let record = &result["modList"][0];
                assert!(record.get("_patchSupportError").is_none());
                let reason = record["incompatibilityReason"].as_str().unwrap_or("");
                match kind {
                    "override" => assert_eq!(record["isIncompatible"], json!(false)),
                    // UndertaleModCli scripts still have no confined staging path.
                    "csx" => {
                        assert_eq!(record["isIncompatible"], json!(true));
                        assert!(reason.contains("CSX script mods are not supported"));
                        assert!(reason.contains("xdelta, G3M, or file-replacement"));
                    }
                    // G3MTool mods stage when the packaged tool exists; otherwise
                    // the reason names the missing tool, never a blanket block.
                    _ => {
                        if record["isIncompatible"] == json!(true) {
                            assert!(reason.contains("G3MTool is unavailable"), "{reason}");
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn hash_checks_enrich_each_mod_without_failing_the_list() {
        let (state, root) = state();
        fs::create_dir_all(&state.patching.game_root).unwrap();
        fs::write(state.patching.game_root.join("data.win"), b"data").unwrap();
        state
            .preferences
            .lock()
            .unwrap()
            .unique_flags
            .insert("HASHCHECKS".into(), true);
        for (folder, manifest) in [
            ("good", r#"{"uid":"good","name":"Good","neededFiles":[{"file":"data.win","checksum":"3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7"}]}"#.to_owned()),
            ("bad", r#"{"uid":"bad","name":"Bad","neededFiles":[{"file":"../outside","checksum":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#.to_owned()),
        ] {
            let directory = state.data_root.root.join("mods").join(folder);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("manifest.json"), manifest).unwrap();
        }
        let result = dispatch(&state, "getModList", &[]).unwrap().unwrap();
        let records = result["modList"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(
            records
                .iter()
                .find(|record| record["uid"] == "good")
                .unwrap()["isIncompatible"],
            false
        );
        assert_eq!(
            records
                .iter()
                .find(|record| record["uid"] == "bad")
                .unwrap()["isIncompatible"],
            true
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn theme_and_profile_channels_are_real_reads() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("deltamod-shell-theme-test-{nonce}"));
        let resource = root.join("resource");
        fs::create_dir_all(resource.join("themes").join("data")).unwrap();
        fs::write(
            resource.join("themes").join("data").join("base.theme.json"),
            r#"{"id":"base","name":"Base","description":"Built in"}"#,
        )
        .unwrap();
        let state = AppState::initialize(root.join("data"), resource).unwrap();
        assert_eq!(
            dispatch(&state, "getTheme", &[]).unwrap(),
            Some(json!("base"))
        );
        let themes = dispatch(&state, "getThemes", &[]).unwrap().unwrap();
        assert_eq!(themes[0]["builtIn"], json!(true));
        assert_eq!(themes[0]["description"], json!("Built in"));
        assert_eq!(
            dispatch(&state, "setTheme", &[json!("base")]).unwrap(),
            Some(json!(true))
        );
        let summary = dispatch(&state, "getOfficialProfileSummary", &[])
            .unwrap()
            .unwrap();
        assert_eq!(summary.get("installed"), Some(&json!(false)));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn every_packaged_theme_round_trips_through_tauri_channels() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("deltamod-shell-catalog-test-{nonce}"));
        let web_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("web");
        let state = AppState::initialize(root.join("data"), web_root).unwrap();
        let themes = dispatch(&state, "getThemes", &[])
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        let expected_count = fs::read_dir(state._assets.builtin_theme.join("data"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".theme.json"))
            })
            .count();

        assert_eq!(themes.len(), expected_count);
        assert!(themes.len() >= 14);
        for theme in themes {
            let id = theme["id"].as_str().unwrap();
            assert_eq!(theme["builtIn"], json!(true));
            for field in [
                "name",
                "description",
                "background",
                "mainSong",
                "musicTrack",
                "color",
                "soulColor",
            ] {
                assert!(theme[field].as_str().is_some_and(|value| !value.is_empty()));
            }
            assert!(state
                ._assets
                .builtin_theme
                .join("img")
                .join(theme["background"].as_str().unwrap())
                .is_file());
            let background_uri = format!(
                "theme://asset/img/{}",
                theme["background"].as_str().unwrap()
            );
            let background_plan = state.assets.resolve(&background_uri).unwrap();
            assert!(background_plan.path.is_file());
            assert!(background_plan.content_type.starts_with("image/"));
            assert!(state
                ._assets
                .builtin_theme
                .join("mus")
                .join(theme["mainSong"].as_str().unwrap())
                .is_file());
            let music_uri = format!("theme://asset/mus/{}", theme["mainSong"].as_str().unwrap());
            let music_plan = state.assets.resolve(&music_uri).unwrap();
            assert!(music_plan.path.is_file());
            assert!(music_plan.content_type.starts_with("audio/"));
            if let Some(video) = theme.get("backgroundVideo").and_then(Value::as_str) {
                assert!(state
                    ._assets
                    .builtin_theme
                    .join("video")
                    .join(video)
                    .is_file());
            }

            assert_eq!(
                dispatch(&state, "setTheme", &[json!(id)]).unwrap(),
                Some(json!(true))
            );
            assert_eq!(dispatch(&state, "getTheme", &[]).unwrap(), Some(json!(id)));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn game_name_does_not_escape_the_packaged_games_root() {
        let (state, root) = state();
        fs::write(root.join("escape.json"), r#"{"name":"escaped"}"#).unwrap();
        assert_eq!(game_name(&state, "../escape"), "../escape");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn active_theme_link_is_not_followed() {
        let (state, root) = state();
        let external = root.join("external-theme.json");
        fs::write(&external, r#"{"id":"external"}"#).unwrap();
        std::os::unix::fs::symlink(&external, active_theme_path(&state)).unwrap();
        assert_eq!(active_theme_id(&state), "base");
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_packaged_theme_is_rejected() {
        let root = std::env::temp_dir().join(format!(
            "deltamod-theme-package-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        let shared = root.join("shared.theme.json");
        fs::write(&shared, r#"{"id":"shared","name":"Shared"}"#).unwrap();
        fs::hard_link(&shared, data.join("shared.theme.json")).unwrap();
        assert!(packaged_themes(&root).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_variant_marker_is_not_read() {
        let root = std::env::temp_dir().join(format!(
            "deltamod-variant-marker-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let shared = root.join("shared-variant");
        fs::write(&shared, "modding.xml").unwrap();
        fs::hard_link(&shared, root.join("__variant")).unwrap();
        assert_eq!(selected_packet_variant(&root), None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn custom_theme_round_trips_metadata_assets_and_description() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("deltamod-shell-custom-theme-{nonce}"));
        let web_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("web");
        let state = AppState::initialize(root.join("data"), web_root).unwrap();
        let theme_root = state.data_root.root.join("themes").join("custom_test");
        fs::create_dir_all(&theme_root).unwrap();
        fs::write(
            theme_root.join("theme.json"),
            r##"{"id":"custom_test","name":"Custom","description":"Custom theme","builtIn":false,"icon":"background.png","music":"music.ogg","color":"#143E80","soulColor":"#003CFF"}"##,
        )
        .unwrap();
        fs::write(theme_root.join("background.png"), b"test image").unwrap();
        fs::write(theme_root.join("music.ogg"), b"test audio").unwrap();
        let fallback_root = state.data_root.root.join("themes").join("custom_empty");
        fs::create_dir_all(&fallback_root).unwrap();
        fs::write(
            fallback_root.join("theme.json"),
            r#"{"id":"custom_empty","name":"Empty description","description":"","builtIn":false}"#,
        )
        .unwrap();

        let themes = dispatch(&state, "getThemes", &[]).unwrap().unwrap();
        let custom = themes
            .as_array()
            .unwrap()
            .iter()
            .find(|theme| theme["id"] == "custom_test")
            .unwrap();
        assert_eq!(custom["background"], "background.png");
        assert_eq!(custom["mainSong"], "music.ogg");
        assert_eq!(custom["color"], "#143E80");
        assert_eq!(custom["soulColor"], "#003CFF");
        assert_eq!(custom["runtimeLayout"], true);
        assert_eq!(custom["description"], "Custom theme");
        assert!(custom["descriptionSource"].is_null());
        assert_eq!(custom["musicTrackSource"], "Custom audio");
        let fallback = themes
            .as_array()
            .unwrap()
            .iter()
            .find(|theme| theme["id"] == "custom_empty")
            .unwrap();
        assert_eq!(fallback["descriptionSource"], "Custom theme");
        assert_eq!(
            fallback["description"],
            crate::localization::text("Custom theme")
        );
        assert!(state
            .assets
            .resolve("theme://asset/custom_test/background.png")
            .is_ok());
        assert_eq!(
            dispatch(&state, "setTheme", &[json!("custom_test")]).unwrap(),
            Some(json!(true))
        );
        assert_eq!(
            dispatch(&state, "getTheme", &[]).unwrap(),
            Some(json!("custom_test"))
        );
        assert_eq!(
            dispatch(
                &state,
                "renameCustomTheme",
                &[json!("custom_test"), json!("Renamed"), json!("Updated")]
            )
            .unwrap(),
            Some(json!(true))
        );
        let stored: Value =
            serde_json::from_slice(&fs::read(theme_root.join("theme.json")).unwrap()).unwrap();
        assert_eq!(stored["name"], "Renamed");
        assert_eq!(stored["description"], "Updated");
        let _ = fs::remove_dir_all(root);
    }
}
