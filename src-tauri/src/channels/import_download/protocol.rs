use super::*;

pub(super) fn protocol_operation_id() -> String {
    Uuid::new_v4().to_string()
}

pub(super) fn protocol_current_item(item_id: u32, file_id: u32) -> String {
    format!("GameBanana item {item_id}, file {file_id}")
}

pub(crate) fn protocol_source_file_id(source_url: &str) -> Option<u32> {
    validate_download_url(source_url, HostAllowlist::GAMEBANANA).ok()?;
    let authority_and_path = source_url.strip_prefix("https://")?;
    let (authority, path) = authority_and_path.split_once('/')?;
    if authority.contains([':', '@'])
        || !authority
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        return None;
    }
    let file = path.strip_prefix("mmdl/")?;
    if file.is_empty()
        || file.contains(['/', '?', '#'])
        || !file.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    file.parse::<u32>()
        .ok()
        .filter(|file_id| *file_id > 0 && *file_id <= MAX_PROTOCOL_ID)
}

pub(crate) fn protocol_source_matches_file_id(source_url: &str, file_id: u32) -> bool {
    protocol_source_file_id(source_url) == Some(file_id)
}

pub(super) fn validate_protocol_import_request(
    item_id: u32,
    file_id: u32,
    source_url: &str,
) -> Result<(), String> {
    if item_id == 0
        || item_id > MAX_PROTOCOL_ID
        || file_id == 0
        || file_id > MAX_PROTOCOL_ID
        || !protocol_source_matches_file_id(source_url, file_id)
    {
        return Err(PROTOCOL_DOWNLOAD_FAILED.into());
    }
    Ok(())
}

pub(super) fn protocol_percentage(completed: u64, total: Option<u64>) -> Option<u64> {
    total
        .filter(|total| *total > 0)
        .map(|total| ((u128::from(completed) * 100) / u128::from(total)) as u64)
}

pub(super) fn protocol_download_progress_payload(
    operation_id: &str,
    completed: u64,
    total: Option<u64>,
    current_item: &str,
) -> Value {
    json!({
        "operationId": operation_id,
        "phase": "download",
        "completed": completed,
        "total": total.unwrap_or(0),
        "currentItem": current_item,
        "percentage": protocol_percentage(completed, total)
    })
}

pub(crate) fn run_protocol_import<D: ChoiceBackend>(
    app: &AppHandle,
    state: &AppState,
    dialogs: &D,
    request: ProtocolImportRequest<'_>,
    cancel: &watch::Receiver<bool>,
    with_current_generation: &(dyn Fn(&mut dyn FnMut()) + Sync),
) -> Result<Value, String> {
    let ProtocolImportRequest {
        item_id,
        file_id,
        source_url,
    } = request;
    validate_protocol_import_request(item_id, file_id, source_url)?;
    if *cancel.borrow() {
        return Err(PROTOCOL_DOWNLOAD_FAILED.into());
    }
    let source = LegacySourceMetadata::new(item_id.to_string(), "Mod")
        .map_err(|_| PROTOCOL_IMPORT_FAILED.to_owned())?;
    let operation_id = protocol_operation_id();
    let current_item = protocol_current_item(item_id, file_id);
    let runtime = state
        .network_runtime
        .lock()
        .map_err(|_| PROTOCOL_DOWNLOAD_FAILED.to_owned())?;
    let downloaded = runtime.block_on(state.network.download_allowlisted(
        operation_id,
        source_url,
        HostAllowlist::GAMEBANANA,
        DownloadPolicy::mods(),
        cancel,
        |progress| {
            if *cancel.borrow() {
                return;
            }
            let payload = protocol_download_progress_payload(
                &progress.operation_id,
                progress.completed,
                progress.total,
                &current_item,
            );
            let mut emit = || {
                if !*cancel.borrow() {
                    let _ = app.emit("protocol-download-progress", &payload);
                }
            };
            with_current_generation(&mut emit);
        },
    ));
    drop(runtime);
    let downloaded = downloaded.map_err(|_| PROTOCOL_DOWNLOAD_FAILED.to_owned())?;
    if *cancel.borrow() {
        return Err(PROTOCOL_DOWNLOAD_FAILED.into());
    }
    let imported = run_import(
        dialogs,
        &downloaded.path,
        &state.data_root.root.join("packets"),
        Some(&source),
        || *cancel.borrow(),
    )
    .map_err(|_| PROTOCOL_IMPORT_FAILED.to_owned())?;
    if *cancel.borrow() {
        return Err(PROTOCOL_IMPORT_FAILED.into());
    }
    Ok(imported)
}
