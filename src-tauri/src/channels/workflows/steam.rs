use super::*;

pub(super) fn resolve_game_folder(folder: &Path, game: &Value) -> Option<String> {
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

pub(super) struct SteamSource {
    pub(super) path: Option<PathBuf>,
    pub(super) folder: String,
    pub(super) app_id: String,
}

pub(super) fn steam_app_id_value(value: &Value) -> Option<u32> {
    match value {
        Value::String(value) => steam_app_id(value),
        Value::Number(value) => u32::try_from(value.as_u64()?).ok().filter(|id| *id > 0),
        _ => None,
    }
}

pub(super) fn steam_source_in_folders(
    game: &Value,
    common_folders: Vec<PathBuf>,
) -> Option<SteamSource> {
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

pub(super) fn steam_source(game: &Value) -> Option<SteamSource> {
    steam_source_in_folders(game, steam_common_folders())
}

pub(super) fn picked_steam_source(
    selected: &Path,
    source: &SteamSource,
    game: &Value,
) -> Option<PathBuf> {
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
