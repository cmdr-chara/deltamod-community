use super::*;

pub(crate) fn read_bounded_json_file(path: &Path, invalid: GameError) -> Result<Value, GameError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| invalid)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > MAX_JSON_BYTES {
        return Err(invalid);
    }
    let file = fs::File::open(path).map_err(|_| invalid)?;
    let opened = file.metadata().map_err(|_| invalid)?;
    if !opened.is_file() || opened.len() > MAX_JSON_BYTES {
        return Err(invalid);
    }
    let mut bytes = Vec::new();
    file.take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid)?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(invalid);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid)
}

pub(crate) fn platform_definitions(game: &Value) -> Result<Map<String, Value>, GameError> {
    let mut definitions = game
        .get("platforms")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !definitions.contains_key("win32") {
        if let Some(executable) = game.get("exeName").and_then(Value::as_str) {
            definitions.insert(
                "win32".into(),
                json!({"executable": executable, "dataFiles": ["data.win"], "patchLayout": "windows-root"}),
            );
        }
    }
    if definitions.is_empty() {
        Err(GameError::InvalidCatalog)
    } else {
        Ok(definitions)
    }
}

pub(crate) struct GameResolution {
    pub(crate) root: PathBuf,
    pub(crate) platform: String,
    pub(crate) executable: PathBuf,
    pub(crate) bundle: Option<PathBuf>,
}

impl GameResolution {
    pub(crate) fn from_definition(
        root: &Path,
        platform: &str,
        value: &Value,
    ) -> Result<Self, GameError> {
        let definition = value.as_object().ok_or(GameError::InvalidCatalog)?;
        let executable = definition
            .get("executable")
            .and_then(Value::as_str)
            .ok_or(GameError::InvalidCatalog)?;
        let executable = checked_required_path(root, executable, false)?;
        let data_files = definition
            .get("dataFiles")
            .and_then(Value::as_array)
            .ok_or(GameError::InvalidCatalog)?;
        if data_files.len() > 16 {
            return Err(GameError::InvalidCatalog);
        }
        for data in data_files {
            checked_required_path(root, data.as_str().ok_or(GameError::InvalidCatalog)?, false)?;
        }
        let bundle = definition
            .get("bundle")
            .and_then(Value::as_str)
            .map(|path| checked_required_path(root, path, true))
            .transpose()?;
        Ok(Self {
            root: root.to_path_buf(),
            platform: platform.to_owned(),
            executable,
            bundle,
        })
    }

    pub(crate) fn launch_spec(&self, host: HostPlatform) -> Result<LaunchSpec, GameError> {
        match self.platform.as_str() {
            "darwin" => {
                let bundle = self.bundle.as_ref().ok_or(GameError::InvalidCatalog)?;
                LaunchSpec::new(Platform::Macos, "/usr/bin/open", &self.root)
                    .map_err(|_| GameError::InvalidCatalog)
                    .map(|spec| spec.arg("-n").arg("-W").arg(bundle.to_string_lossy()))
            }
            "linux" => LaunchSpec::new(Platform::Linux, "sh", &self.root)
                .map_err(|_| GameError::InvalidCatalog)
                .map(|spec| spec.arg(self.executable.to_string_lossy())),
            "win32" if host == HostPlatform::Linux => {
                LaunchSpec::new(Platform::Wine, &self.executable, &self.root)
                    .map_err(|_| GameError::InvalidCatalog)
            }
            "win32" => LaunchSpec::new(Platform::Windows, &self.executable, &self.root)
                .map_err(|_| GameError::InvalidCatalog),
            _ => Err(GameError::UnsupportedPlatform),
        }
    }
}

pub(crate) fn checked_required_path(
    root: &Path,
    relative: &str,
    directory: bool,
) -> Result<PathBuf, GameError> {
    let relative_path = Path::new(relative);
    if relative.is_empty()
        || relative.len() > 512
        || relative_path.is_absolute()
        || relative_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(GameError::InvalidCatalog);
    }
    let path = root.join(relative_path);
    let metadata = fs::symlink_metadata(&path).map_err(|_| GameError::InstallationUnavailable)?;
    if metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(GameError::InstallationUnavailable);
    }
    let canonical = fs::canonicalize(path).map_err(|_| GameError::InstallationUnavailable)?;
    if !canonical.starts_with(root) {
        return Err(GameError::InstallationUnavailable);
    }
    Ok(canonical)
}
