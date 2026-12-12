use super::*;

pub(crate) const SMOKE_DATA_ROOT_ENV: &str = "DELTAMOD_SMOKE_DATA_ROOT";
pub(crate) const SMOKE_CAPABILITY_FILE_ENV: &str = "DELTAMOD_SMOKE_CAPABILITY_FILE";
pub(crate) const SMOKE_CAPABILITY_FILE: &str = ".deltamod-capability-evidence.json";
pub(crate) const SMOKE_PROTOCOL_FILE_ENV: &str = "DELTAMOD_SMOKE_PROTOCOL_FILE";
pub(crate) const SMOKE_PROTOCOL_FILE: &str = ".deltamod-protocol-evidence.json";
pub(crate) const SMOKE_PROTOCOL_QUEUE_FILE: &str = ".deltamod-protocol-queue-evidence.json";

fn smoke_capability_path(state: &state::AppState) -> Result<Option<PathBuf>, String> {
    let Some(raw) = std::env::var_os(SMOKE_CAPABILITY_FILE_ENV) else {
        return Ok(None);
    };
    let expected_root = std::env::var_os(SMOKE_DATA_ROOT_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| "TAURI_INVALID_SMOKE_CAPABILITY_PATH".to_owned())?;
    validate_smoke_evidence_path(
        &state.data_root.root,
        &expected_root,
        &PathBuf::from(raw),
        SMOKE_CAPABILITY_FILE,
    )
    .map(Some)
}

fn smoke_protocol_path(state: &state::AppState) -> Result<Option<PathBuf>, String> {
    let Some(raw) = std::env::var_os(SMOKE_PROTOCOL_FILE_ENV) else {
        return Ok(None);
    };
    let expected_root = std::env::var_os(SMOKE_DATA_ROOT_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| "TAURI_INVALID_SMOKE_PROTOCOL_PATH".to_owned())?;
    validate_smoke_evidence_path(
        &state.data_root.root,
        &expected_root,
        &PathBuf::from(raw),
        SMOKE_PROTOCOL_FILE,
    )
    .map_err(|_| "TAURI_INVALID_SMOKE_PROTOCOL_PATH".to_owned())
    .map(Some)
}

fn smoke_protocol_queue_path(state: &state::AppState) -> Result<Option<PathBuf>, String> {
    let Some(protocol_path) = smoke_protocol_path(state)? else {
        return Ok(None);
    };
    let queue_path = protocol_path.with_file_name(SMOKE_PROTOCOL_QUEUE_FILE);
    let expected_root = std::env::var_os(SMOKE_DATA_ROOT_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| "TAURI_INVALID_SMOKE_PROTOCOL_PATH".to_owned())?;
    validate_smoke_evidence_path(
        &state.data_root.root,
        &expected_root,
        &queue_path,
        SMOKE_PROTOCOL_QUEUE_FILE,
    )
    .map_err(|_| "TAURI_INVALID_SMOKE_PROTOCOL_PATH".to_owned())
    .map(Some)
}

pub(crate) fn validate_smoke_evidence_path(
    data_root: &Path,
    expected_root: &Path,
    candidate: &Path,
    file_name: &str,
) -> Result<PathBuf, String> {
    if candidate.file_name() != Some(OsStr::new(file_name)) {
        return Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into());
    }
    let parent = candidate
        .parent()
        .ok_or_else(|| "TAURI_INVALID_SMOKE_CAPABILITY_PATH".to_owned())?;
    let root = data_root
        .canonicalize()
        .map_err(|_| "TAURI_INVALID_SMOKE_CAPABILITY_PATH".to_owned())?;
    let expected_root = expected_root
        .canonicalize()
        .map_err(|_| "TAURI_INVALID_SMOKE_CAPABILITY_PATH".to_owned())?;
    let parent = parent
        .canonicalize()
        .map_err(|_| "TAURI_INVALID_SMOKE_CAPABILITY_PATH".to_owned())?;
    let contains_relative_component = candidate.components().any(|component| {
        matches!(
            component,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )
    });
    if expected_root != root || parent != root || contains_relative_component || candidate.exists()
    {
        return Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into());
    }
    let metadata = fs::symlink_metadata(&root)
        .map_err(|_| "TAURI_INVALID_SMOKE_CAPABILITY_PATH".to_owned())?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into());
        }
    }
    Ok(candidate.to_path_buf())
}

pub(crate) fn write_smoke_capability_evidence(
    app: &AppHandle,
    state: &state::AppState,
) -> Result<(), String> {
    let Some(path) = smoke_capability_path(state)? else {
        return Ok(());
    };
    let probe = (|| -> Result<Value, String> {
        let fixture_game = state.data_root.root.join("smoke-fixture-game");
        fs::create_dir(&fixture_game).map_err(|_| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?;
        #[cfg(target_os = "windows")]
        for relative in ["UNDERTALE.exe", "data.win"] {
            fs::write(
                fixture_game.join(relative),
                b"deltamod packaged smoke fixture\n",
            )
            .map_err(|_| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?;
        }
        #[cfg(target_os = "linux")]
        for relative in ["run.sh", "assets/game.unx"] {
            let target = fixture_game.join(relative);
            fs::create_dir_all(
                target
                    .parent()
                    .ok_or_else(|| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?,
            )
            .map_err(|_| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?;
            fs::write(target, b"deltamod packaged smoke fixture\n")
                .map_err(|_| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?;
        }
        #[cfg(target_os = "macos")]
        for relative in [
            "UNDERTALE.app/Contents/MacOS/Mac_Runner",
            "UNDERTALE.app/Contents/Resources/game.ios",
        ] {
            let target = fixture_game.join(relative);
            fs::create_dir_all(
                target
                    .parent()
                    .ok_or_else(|| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?,
            )
            .map_err(|_| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?;
            fs::write(target, b"deltamod packaged smoke fixture\n")
                .map_err(|_| "SMOKE_FIXTURE_CREATE_FAILED".to_owned())?;
        }
        let existing = state
            .profile_runtime
            .legacy_installations()
            .map_err(|_| "SMOKE_INSTALLATION_LIST_FAILED".to_owned())?;
        if existing.as_array().is_none_or(Vec::is_empty) {
            let mut store = serde_json::Map::new();
            store.insert("gamePid".into(), json!("toby.undertale"));
            store.insert("loadedDeltarune".into(), json!(true));
            state
                .profile_runtime
                .legacy_create_installation(0, &fixture_game, "Smoke fixture".into(), false, store)
                .map_err(|_| "SMOKE_INSTALLATION_CREATE_FAILED".to_owned())?;
        }

        let set_flag = dispatch_domain(
            app,
            state,
            "setUniqueFlag",
            &[json!("PACKAGED_SMOKE"), json!(true)],
        )?;
        let get_flag = dispatch_domain(app, state, "getUniqueFlag", &[json!("PACKAGED_SMOKE")])?;
        let persisted: state::Preferences = serde_json::from_slice(
            &fs::read(state.data_root.root.join("preferences.json"))
                .map_err(|_| "SMOKE_PERSISTENCE_READ_FAILED".to_owned())?,
        )
        .map_err(|_| "SMOKE_PERSISTENCE_PARSE_FAILED".to_owned())?;
        let themes = dispatch_domain(app, state, "getThemes", &[])?;
        let theme_ids = themes
            .as_array()
            .ok_or_else(|| "SMOKE_THEME_LIST_INVALID".to_owned())?
            .iter()
            .filter_map(|theme| theme.get("id").and_then(Value::as_str))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let active_theme = dispatch_domain(app, state, "getTheme", &[])?;
        let installations = dispatch_domain(app, state, "getInstallations", &[])?;
        let loaded_game = dispatch_domain(app, state, "loadedDeltarune", &[])?;
        let installation_count = installations
            .as_array()
            .ok_or_else(|| "SMOKE_INSTALLATION_LIST_INVALID".to_owned())?
            .len();
        let unknown_channel_error = match BackendChannel::from_str("smoke:unknown") {
            Err(()) => error::unavailable("unknown"),
            Ok(_) => return Err("SMOKE_UNKNOWN_CHANNEL_ACCEPTED".into()),
        };
        let checks = json!({
            "packaged": !cfg!(debug_assertions),
            "flagSet": set_flag == json!(true),
            "flagRead": get_flag == json!(true),
            "flagPersisted": persisted.unique_flags.get("PACKAGED_SMOKE") == Some(&true),
            "baseThemeAvailable": theme_ids.iter().any(|id| id == "base"),
            "baseThemeActive": active_theme == json!("base"),
            "installationListed": installation_count >= 1,
            "gameLoaded": loaded_game.get("loaded").and_then(Value::as_bool) == Some(true),
            "unknownChannelRejected": unknown_channel_error == "TAURI_COMMAND_UNAVAILABLE:unknown"
        });
        if checks
            .as_object()
            .is_none_or(|values| values.values().any(|value| value != &json!(true)))
        {
            return Err("SMOKE_CAPABILITY_CHECK_FAILED".into());
        }
        Ok(json!({
            "schemaVersion": 1,
            "status": "passed",
            "ok": true,
            "packageVersion": app.package_info().version.to_string(),
            "platform": platform_name(),
            "diagnostic": format!(
                "Deltamod Community {} - Tauri shell on {} - packaged mode",
                app.package_info().version,
                platform_name()
            ),
            "checks": checks,
            "themeCount": theme_ids.len(),
            "installationCount": installation_count,
            "unknownChannelError": unknown_channel_error
        }))
    })();
    let evidence = match probe {
        Ok(evidence) => evidence,
        Err(code) => json!({
            "schemaVersion": 1,
            "status": "failed",
            "ok": false,
            "error": code.chars().take(128).collect::<String>()
        }),
    };
    deltamod_storage_domain::save_json(&path, &evidence, false)
        .map_err(|_| "SMOKE_CAPABILITY_WRITE_FAILED".to_owned())
}

pub(crate) fn write_protocol_smoke_evidence(
    app: &AppHandle,
    item_id: u32,
    operation_id: u64,
    renderer_generation: u64,
) -> Result<(), String> {
    let state = app
        .try_state::<state::AppState>()
        .ok_or_else(|| "SMOKE_PROTOCOL_STATE_UNAVAILABLE".to_owned())?;
    let Some(path) = smoke_protocol_path(&state)? else {
        return Ok(());
    };
    let evidence = json!({
        "schemaVersion": 1,
        "status": "passed",
        "ok": true,
        "packageVersion": app.package_info().version.to_string(),
        "processId": std::process::id(),
        "action": "launch",
        "itemId": item_id,
        "operationId": operation_id,
        "rendererGeneration": renderer_generation,
        "checks": {
            "rendererReady": true,
            "singleInstanceWorker": true,
            "strictProtocolAction": true
        }
    });
    deltamod_storage_domain::save_json(&path, &evidence, false)
        .map_err(|_| "SMOKE_PROTOCOL_WRITE_FAILED".to_owned())
}

pub(crate) fn write_protocol_queue_smoke_evidence(
    app: &AppHandle,
    item_id: u32,
    renderer_ready: bool,
) -> Result<(), String> {
    let state = app
        .try_state::<state::AppState>()
        .ok_or_else(|| "SMOKE_PROTOCOL_STATE_UNAVAILABLE".to_owned())?;
    let Some(path) = smoke_protocol_queue_path(&state)? else {
        return Ok(());
    };
    let evidence = json!({
        "schemaVersion": 1,
        "status": "queued",
        "ok": true,
        "processId": std::process::id(),
        "action": "launch",
        "itemId": item_id,
        "rendererReadyAtQueue": renderer_ready
    });
    deltamod_storage_domain::save_json(&path, &evidence, false)
        .map_err(|_| "SMOKE_PROTOCOL_QUEUE_WRITE_FAILED".to_owned())
}
