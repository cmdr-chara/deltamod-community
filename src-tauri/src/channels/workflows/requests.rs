use super::*;

pub(crate) const MAX_INSTALLATION_INDEX: u32 = 255;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlatformDefinition {
    pub(crate) executable: String,
    #[serde(default)]
    pub(crate) data_files: Vec<String>,
    pub(crate) bundle: Option<String>,
}

pub(crate) fn legacy_index(data: &[Value], channel: &'static str) -> Result<u32, String> {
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

pub(crate) fn safe_relative(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('\\')
        && !Path::new(value).is_absolute()
        && Path::new(value)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

pub(crate) fn game_definition(
    root: &Path,
    id: &str,
    channel: &'static str,
) -> Result<Value, String> {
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

pub(crate) fn platform_definitions(game: &Value) -> BTreeMap<String, PlatformDefinition> {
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

pub(crate) fn schedule_restart(app: AppHandle) {
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        app.restart();
    });
}

pub(crate) fn string_arg(
    data: &[Value],
    index: usize,
    channel: &'static str,
) -> Result<String, String> {
    data.get(index)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| error::invalid(channel))
}

pub(crate) fn installation_id(
    data: &[Value],
    index: usize,
    channel: &'static str,
) -> Result<InstallationId, String> {
    InstallationId::new(string_arg(data, index, channel)?).map_err(|_| error::invalid(channel))
}

pub(crate) fn platform(value: &str, channel: &'static str) -> Result<GamePlatform, String> {
    match value {
        "windows" | "win32" => Ok(GamePlatform::Windows),
        "linux" => Ok(GamePlatform::Linux),
        "macos" | "darwin" => Ok(GamePlatform::Macos),
        "wine" => Ok(GamePlatform::Wine),
        _ => Err(error::invalid(channel)),
    }
}

pub(crate) fn edition(value: &str, channel: &'static str) -> Result<Edition, String> {
    if value.is_empty() || value.len() > 100 || value.chars().any(char::is_control) {
        return Err(error::invalid(channel));
    }
    Ok(match value {
        "original" => Edition::Original,
        "expanded" => Edition::Expanded,
        other => Edition::Other(other.to_owned()),
    })
}

pub(crate) fn emit_copy_events(app: &AppHandle, runtime: &ProfileRuntime) {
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

pub(crate) fn run_copy_workflow<T>(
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

pub(crate) fn serialize<T: serde::Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|_| error::internal())
}

pub(crate) fn valid_legacy_remove_folder(folder: &str) -> bool {
    !folder.is_empty()
        && folder.len() <= 128
        && folder != "."
        && folder != ".."
        && folder
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}
