use super::*;

pub(crate) fn updater_gate(app: Option<&tauri::AppHandle>) -> UpdaterGate {
    let Some(app) = app else {
        return UpdaterGate::disabled();
    };
    let config = app.config();
    let updater = config
        .plugins
        .0
        .get("updater")
        .and_then(|value| value.as_object());
    let endpoints = updater
        .and_then(|value| value.get("endpoints"))
        .and_then(|value| value.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let public_key = updater
        .and_then(|value| value.get("pubkey"))
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let endpoints = if endpoints.as_slice() == [UPDATE_ENDPOINT] {
        endpoints
    } else {
        Vec::new()
    };
    let updater_artifacts = matches!(
        config.bundle.create_updater_artifacts,
        tauri::utils::config::Updater::Bool(true)
    );
    UpdaterGate::configured(
        !cfg!(debug_assertions),
        cfg!(any(target_os = "windows", target_os = "macos")),
        updater_artifacts,
        &endpoints,
        public_key,
    )
}

pub(crate) fn packaged_game_download_catalog(
    resources: &std::path::Path,
) -> Result<GameDownloadCatalog, &'static str> {
    let root = resources.join("games");
    let mut values = Vec::new();
    for entry in fs::read_dir(&root).map_err(|_| "packaged game catalog unavailable")? {
        let path = entry
            .map_err(|_| "packaged game catalog unavailable")?
            .path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let metadata =
            fs::symlink_metadata(&path).map_err(|_| "packaged game catalog unavailable")?;
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 1024 * 1024
        {
            return Err("packaged game catalog unavailable");
        }
        let file_name = path
            .file_name()
            .ok_or("packaged game catalog unavailable")?;
        let bytes = deltamod_tools_runtime::read_relative_regular_file(
            &root,
            Path::new(file_name),
            1024 * 1024,
        )
        .map_err(|_| "packaged game catalog unavailable")?;
        values
            .push(serde_json::from_slice(&bytes).map_err(|_| "packaged game catalog unavailable")?);
    }
    GameDownloadCatalog::from_legacy_values(&values)
        .map_err(|_| "packaged game catalog unavailable")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ButlerProvenance {
    pub(crate) version: String,
    pub(crate) executable: String,
    sha256: String,
}

pub(crate) fn packaged_butler(
    resources: &std::path::Path,
    data_root: &std::path::Path,
) -> Result<ButlerdAdapter, &'static str> {
    let root = resources.join("third-party").join("butler");
    let provenance_path = root.join("provenance.json");
    let metadata = fs::symlink_metadata(&provenance_path).map_err(|_| "butler unavailable")?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 16 * 1024 {
        return Err("butler unavailable");
    }
    let bytes = deltamod_tools_runtime::read_relative_regular_file(
        &root,
        Path::new("provenance.json"),
        16 * 1024,
    )
    .map_err(|_| "butler unavailable")?;
    let provenance: ButlerProvenance =
        serde_json::from_slice(&bytes).map_err(|_| "butler unavailable")?;
    if provenance.version != "15.30.0"
        || provenance.executable.contains(['/', '\\'])
        || provenance.executable.is_empty()
    {
        return Err("butler unavailable");
    }
    ButlerdAdapter::new(ButlerConfig {
        executable: root.join(provenance.executable),
        executable_sha256: provenance.sha256,
        database: data_root.join("butler").join("butler.db"),
        user_agent: format!("Deltamod-Community/{}", env!("CARGO_PKG_VERSION")),
    })
    .map_err(|_| "butler unavailable")
}

pub(crate) fn patching_runtime(
    root: &DataRoot,
    resources: &std::path::Path,
    store_path: &std::path::Path,
) -> Result<PatchingRuntime, &'static str> {
    let store = deltamod_storage_domain::load_json::<serde_json::Map<String, serde_json::Value>>(
        store_path,
    )
    .unwrap_or_default();
    let game_root = store
        .get("gamePath")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            store_path
                .parent()
                .unwrap_or(&root.root)
                .join("deltaruneInstall")
        });
    let platform_name = store
        .get("gamePlatform")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(match std::env::consts::OS {
            "windows" => "win32",
            "macos" => "darwin",
            other => other,
        });
    let platform = match platform_name {
        "win32" => PatchPlatform::Win32,
        "darwin" => PatchPlatform::Darwin,
        _ => PatchPlatform::Linux,
    };
    let definition = patch_definition(resources, &store, platform_name);
    let packaged_tools = resources.join("third-party");
    let tools_root = if packaged_tools.is_dir() {
        packaged_tools
    } else if cfg!(debug_assertions) {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .ok_or("tool root unavailable")?
            .join("tools")
    } else {
        return Err("tool root unavailable");
    };
    Ok(PatchingRuntime {
        game_root,
        mod_root: root.root.join("packets"),
        tools_root,
        hash_cache_path: root.root.join("_game-hashes.json"),
        reference_root: store
            .get("gamePid")
            .and_then(serde_json::Value::as_str)
            .and_then(|id| reference_files_root(root, id)),
        platform,
        platform_name: match std::env::consts::OS {
            "windows" => "win32",
            "macos" => "darwin",
            other => other,
        }
        .into(),
        arch: match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => other,
        }
        .into(),
        definition,
    })
}

/// Where "Add Windows reference files" stores a game's unmodified primary-platform files.
/// The folder may not exist yet; patching checks for each file when it is needed.
pub(crate) fn valid_game_id(game_id: &str) -> bool {
    !game_id.is_empty()
        && game_id.len() <= 128
        && !game_id.starts_with('.')
        && game_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

pub(crate) fn reference_files_root(root: &DataRoot, game_id: &str) -> Option<PathBuf> {
    valid_game_id(game_id).then(|| root.root.join("reference-files").join(game_id))
}

pub(crate) fn patch_definition(
    resources: &std::path::Path,
    store: &serde_json::Map<String, serde_json::Value>,
    platform: &str,
) -> PlatformDefinition {
    let game = store
        .get("gamePid")
        .and_then(serde_json::Value::as_str)
        .filter(|id| valid_game_id(id))
        .and_then(|id| {
            let file_name = format!("{id}.json");
            let bytes = deltamod_tools_runtime::read_relative_regular_file(
                &resources.join("games"),
                Path::new(&file_name),
                64 * 1024,
            )
            .ok()?;
            deltamod_storage_domain::parse_legacy_json::<serde_json::Value>(&bytes).ok()
        });
    let definition = game
        .as_ref()
        .and_then(|game| game.get("platforms"))
        .and_then(|platforms| platforms.get(platform));
    PlatformDefinition {
        data_files: definition
            .and_then(|value| value.get("dataFiles"))
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .filter(|values: &Vec<String>| !values.is_empty())
            .unwrap_or_else(|| vec!["data.win".into()]),
        patch_layout: definition
            .and_then(|value| value.get("patchLayout"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("windows-root")
            .into(),
        content_root: definition
            .and_then(|value| value.get("contentRoot"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    }
}
