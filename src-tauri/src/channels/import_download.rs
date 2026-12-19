use crate::{error, state::AppState};
use deltamod_archive_import_runtime::{
    import_archive_with_resolver, DuplicateDecision, ImportError, LegacySourceMetadata, Limits,
    RawPackage, RawPlan, MAX_CHAPTER, ROOT_DATA,
};
use deltamod_game_download_runtime::CancellationToken;
use deltamod_network_runtime::import_download::{
    cancellable, validate_download_url, DownloadPolicy, HostAllowlist,
};
use deltamod_network_runtime::{GameBanana, RuntimeError};
use deltamod_tauri_os_adapters::{
    validate_dialog_selection, ChoiceBackend, DialogBackend, DialogFilter, DialogRequest,
};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::HashMap, fs, sync::Mutex};
use tauri::{AppHandle, Emitter};
use tokio::sync::watch;
use uuid::Uuid;

const PROTOCOL_DOWNLOAD_FAILED: &str = "The GameBanana one-click download failed.";
const PROTOCOL_IMPORT_FAILED: &str = "The downloaded GameBanana mod could not be imported.";
const MAX_PROTOCOL_ID: u32 = 2_000_000_000;
const MAX_COLLECTION_PAGES: u32 = 64;
const MAX_COLLECTION_ITEMS: usize = 256;
const MAX_COLLECTION_FILES: usize = 128;
const MAX_ACTIVE_MOD_DOWNLOADS: usize = 64;
const GAMEBANANA_TOOL_ID: u64 = 20_575;

pub(crate) struct ProtocolImportRequest<'a> {
    pub item_id: u32,
    pub file_id: u32,
    pub source_url: &'a str,
}

fn valid_operation_id(value: &str) -> bool {
    (1..=32).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub(crate) fn valid_mod_download_operation_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) struct ModDownloadCancellationGuard<'a> {
    operations: &'a Mutex<HashMap<String, watch::Sender<bool>>>,
    operation_id: String,
    sender: watch::Sender<bool>,
}

impl ModDownloadCancellationGuard<'_> {
    pub(crate) fn sender(&self) -> &watch::Sender<bool> {
        &self.sender
    }
}

impl Drop for ModDownloadCancellationGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut operations) = self.operations.lock() {
            if operations
                .get(&self.operation_id)
                .is_some_and(|existing| existing.same_channel(&self.sender))
            {
                operations.remove(&self.operation_id);
            }
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn register_mod_download<'a>(
    operations: &'a Mutex<HashMap<String, watch::Sender<bool>>>,
    operation_id: &str,
) -> Result<(ModDownloadCancellationGuard<'a>, watch::Receiver<bool>), String> {
    if !valid_mod_download_operation_id(operation_id) {
        return Err(error::invalid("cancelModDownload"));
    }
    let mut active = operations.lock().map_err(|_| error::internal())?;
    if active.contains_key(operation_id) {
        return Err("MOD_DOWNLOAD_ALREADY_ACTIVE".to_owned());
    }
    if active.len() >= MAX_ACTIVE_MOD_DOWNLOADS {
        return Err("MOD_DOWNLOAD_LIMIT_EXCEEDED".to_owned());
    }
    let (sender, receiver) = watch::channel(false);
    active.insert(operation_id.to_owned(), sender.clone());
    drop(active);
    Ok((
        ModDownloadCancellationGuard {
            operations,
            operation_id: operation_id.to_owned(),
            sender,
        },
        receiver,
    ))
}

fn forward_parent_cancellation(
    runtime: &tokio::runtime::Runtime,
    parent: &watch::Receiver<bool>,
    target: &watch::Sender<bool>,
) -> AbortOnDrop {
    let mut parent = parent.clone();
    let target = target.clone();
    AbortOnDrop(runtime.spawn(async move {
        loop {
            if *parent.borrow_and_update() {
                let _ = target.send_replace(true);
                return;
            }
            if parent.changed().await.is_err() {
                return;
            }
        }
    }))
}

pub(crate) fn cancel_mod_download_in_map(
    operations: &HashMap<String, watch::Sender<bool>>,
    data: &[Value],
) -> Result<Value, String> {
    if data.len() != 1 {
        return Err(error::invalid("cancelModDownload"));
    }
    let operation_id = data[0]
        .as_str()
        .filter(|value| valid_mod_download_operation_id(value))
        .ok_or_else(|| error::invalid("cancelModDownload"))?;
    if let Some(sender) = operations.get(operation_id) {
        let already_cancelled = sender.send_replace(true);
        Ok(json!(!already_cancelled))
    } else {
        Ok(json!(false))
    }
}

pub(crate) fn cancel_all_mod_downloads(state: &AppState) {
    if let Ok(operations) = state.mod_download_cancellations.lock() {
        for sender in operations.values() {
            let _ = sender.send_replace(true);
        }
    }
    if let Ok(operations) = state.game_download_cancellations.lock() {
        for token in operations.values() {
            token.cancel();
        }
    }
}

fn emit_download_error(app: &AppHandle, operation_id: &str, message: &str) {
    eprintln!("[dlmodURL] operation {operation_id} failed: {message}");
    let _ = app.emit(
        "dlmodURL-progress",
        json!({
            "progress": 0,
            "downloaded": 0,
            "queryme": operation_id,
            "error": true,
            "message": message
        }),
    );
}

fn duplicate_decision<D: ChoiceBackend>(
    dialogs: &D,
    existing: deltamod_archive_import_runtime::ExistingMod<'_>,
) -> Result<DuplicateDecision, String> {
    let unknown = crate::localization::text("Unknown");
    let old_version = existing.old_version.unwrap_or(&unknown);
    let new_version = existing.new_version.unwrap_or(&unknown);
    let message = crate::localization::format(
        "The mod \"{0}\" is already installed.\n\nInstalled version: {1}\nVersion to import: {2}\n\nHow would you like to proceed?",
        &[existing.package_id, old_version, new_version],
    );
    match dialogs
        .choose(
            "Import Failed",
            &message,
            &[
                crate::localization::text("Delete old version"),
                crate::localization::text("Keep old version"),
                crate::localization::text("Cancel import"),
            ],
        )
        .map_err(|_| error::internal())?
    {
        Some(0) => Ok(DuplicateDecision::Replace),
        Some(1) => Ok(DuplicateDecision::KeepExisting),
        Some(2) | None => Ok(DuplicateDecision::Cancel),
        Some(_) => Err(error::internal()),
    }
}

fn chapter_label(chapter: u8) -> String {
    if chapter == ROOT_DATA {
        crate::localization::text("Chapter select (root data.win)")
    } else {
        crate::localization::format("Chapter {0}", &[&chapter.to_string()])
    }
}

/// Builds the manifest plan for a Deltahub package. Patches whose file name
/// names a chapter are taken as-is; otherwise the user confirms the chapter,
/// with the README's chapter offered first.
fn raw_package_plan<D: ChoiceBackend>(
    dialogs: &D,
    package: &RawPackage,
    source: Option<&LegacySourceMetadata>,
) -> Result<Option<RawPlan>, String> {
    let mut chapters = Vec::with_capacity(package.patches.len());
    for patch in &package.patches {
        if let Some(chapter) = patch.chapter_from_name {
            chapters.push(chapter);
            continue;
        }
        let suggested = package.suggested_chapter(patch);
        let mut options = suggested.into_iter().collect::<Vec<_>>();
        options.extend(
            (1..=MAX_CHAPTER)
                .chain([ROOT_DATA])
                .filter(|c| Some(*c) != suggested),
        );
        let file_name = patch.path.rsplit('/').next().unwrap_or(&patch.path);
        let hint = match suggested {
            Some(chapter) => crate::localization::format(
                "Its README points to {0}, so that is offered first.",
                &[&chapter_label(chapter)],
            ),
            None => crate::localization::text("Check the mod's GameBanana page if you are unsure."),
        };
        let message = crate::localization::format(
            "This mod was packaged for Deltahub and does not say which chapter \"{0}\" patches.\n\n{1}\n\nWhich chapter does it patch?",
            &[file_name, &hint],
        );
        let labels = options
            .iter()
            .copied()
            .map(chapter_label)
            .collect::<Vec<_>>();
        match dialogs
            .choose("Choose the mod's chapter", &message, &labels)
            .map_err(|_| error::internal())?
        {
            Some(index) => chapters.push(*options.get(index).ok_or_else(error::internal)?),
            None => return Ok(None),
        }
    }

    let first_stem = package
        .patches
        .first()
        .map(|patch| patch.path.rsplit('/').next().unwrap_or(&patch.path))
        .and_then(|name| name.rsplit_once('.').map(|(stem, _)| stem))
        .unwrap_or("mod");
    let name = first_stem
        .split(['_', '-', ' '])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ");
    let safe_id = |text: &str| {
        text.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .take(64)
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let package_id = match source.map(|source| safe_id(&source.gamebanana_id)) {
        Some(id) if !id.is_empty() => format!("gb.{id}"),
        _ => {
            let stem = safe_id(first_stem);
            format!("local.{}", if stem.is_empty() { "mod" } else { &stem })
        }
    };
    Ok(Some(RawPlan {
        package_id,
        name: if name.is_empty() {
            "Imported mod".into()
        } else {
            name
        },
        chapters,
    }))
}

pub(crate) fn run_import<D: ChoiceBackend, C: Fn() -> bool>(
    dialogs: &D,
    archive: &std::path::Path,
    packet_root: &std::path::Path,
    source: Option<&LegacySourceMetadata>,
    cancelled: C,
) -> Result<Value, String> {
    let choice_error = RefCell::new(None);
    let result = import_archive_with_resolver(
        archive,
        packet_root,
        Limits::default(),
        source,
        cancelled,
        |existing| match duplicate_decision(dialogs, existing) {
            Ok(decision) => decision,
            Err(message) => {
                *choice_error.borrow_mut() = Some(message);
                DuplicateDecision::Cancel
            }
        },
        |package| match raw_package_plan(dialogs, package, source) {
            Ok(plan) => plan,
            Err(message) => {
                *choice_error.borrow_mut() = Some(message);
                None
            }
        },
    );
    if let Some(message) = choice_error.into_inner() {
        return Err(message);
    }
    match result {
        Ok(_) => Ok(json!(true)),
        Err(ImportError::Cancelled | ImportError::KeptExisting) => Ok(json!(false)),
        Err(import_error) => Err(import_error.to_string()),
    }
}

fn import_mod<D: DialogBackend + ChoiceBackend>(
    packet_root: &std::path::Path,
    dialogs: &D,
) -> Result<Value, String> {
    let request = DialogRequest::file("Choose a Deltamod compatible archive").filter(
        DialogFilter::new("Deltamod compatible archive", ["zip", "7z", "gz", "lzma"])
            .map_err(|_| error::internal())?,
    );
    let Some(selected) = dialogs.pick(&request).map_err(|_| error::internal())? else {
        return Ok(json!(false));
    };
    let selected =
        validate_dialog_selection(&request, selected).map_err(|_| error::invalid("importMod"))?;
    run_import(dialogs, &selected, packet_root, None, || false)
}

fn optional_source_metadata(data: &[Value]) -> Result<Option<LegacySourceMetadata>, String> {
    let Some(id) = data.get(2).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(model) = data.get(3).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let value_string = |value: &Value| match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    };
    LegacySourceMetadata::new(
        value_string(id).ok_or_else(|| error::invalid("dlmodURL"))?,
        value_string(model).ok_or_else(|| error::invalid("dlmodURL"))?,
    )
    .map(Some)
    .map_err(|_| error::invalid("dlmodURL"))
}

fn download_and_import<D: ChoiceBackend>(
    app: &AppHandle,
    state: &AppState,
    dialogs: &D,
    url: &str,
    operation_id: String,
    source: Option<&LegacySourceMetadata>,
) -> Result<Value, String> {
    download_and_import_with_cancel(app, state, dialogs, url, operation_id, source, None)
}

fn download_and_import_with_cancel<D: ChoiceBackend>(
    app: &AppHandle,
    state: &AppState,
    dialogs: &D,
    url: &str,
    operation_id: String,
    source: Option<&LegacySourceMetadata>,
    parent_cancel: Option<&watch::Receiver<bool>>,
) -> Result<Value, String> {
    if let Err(network_error) = validate_download_url(url, HostAllowlist::GAMEBANANA) {
        let message = network_error.to_string();
        emit_download_error(app, &operation_id, &message);
        return Err(message);
    }
    let (cancel_guard, cancel) =
        match register_mod_download(&state.mod_download_cancellations, &operation_id) {
            Ok(registered) => registered,
            Err(message) => {
                emit_download_error(app, &operation_id, &message);
                return Err(message);
            }
        };
    let _parent_forwarder = if let Some(parent) = parent_cancel {
        if *parent.borrow() {
            return Ok(json!(false));
        }
        Some(forward_parent_cancellation(
            &state.network_runtime,
            parent,
            cancel_guard.sender(),
        ))
    } else {
        None
    };
    let downloaded = state
        .network_runtime
        .block_on(state.network.download_allowlisted(
            operation_id.clone(),
            url,
            HostAllowlist::GAMEBANANA,
            DownloadPolicy::mods(),
            &cancel,
            |progress| {
                let percentage = progress
                    .total
                    .filter(|total| *total > 0)
                    .map(|total| progress.completed as f64 / total as f64 * 100.0)
                    .unwrap_or(0.0);
                let _ = app.emit(
                    "dlmodURL-progress",
                    json!({
                        "progress": percentage,
                        "downloaded": progress.completed,
                        "total": progress.total.unwrap_or(0),
                        "phase": "download",
                        "queryme": operation_id,
                        "error": false
                    }),
                );
            },
        ));
    let downloaded = match downloaded {
        Ok(downloaded) => downloaded,
        Err(RuntimeError::Cancelled) => return Ok(json!(false)),
        Err(network_error) => {
            let message = network_error.to_string();
            emit_download_error(app, &operation_id, &message);
            return Err(message);
        }
    };
    if *cancel.borrow() {
        return Ok(json!(false));
    }
    let _ = app.emit(
        "dlmodURL-progress",
        json!({
            "progress": 100,
            "downloaded": downloaded.bytes,
            "total": downloaded.total.unwrap_or(0),
            "phase": "import",
            "queryme": operation_id,
            "error": false
        }),
    );
    let result = run_import(
        dialogs,
        &downloaded.path,
        &state.data_root.root.join("packets"),
        source,
        || *cancel.borrow(),
    );
    match result {
        Ok(Value::Bool(true)) => {
            let _ = app.emit(
                "dlmodURL-progress",
                json!({
                    "progress": 100,
                    "downloaded": downloaded.bytes,
                    "total": downloaded.total.unwrap_or(0),
                    "phase": "complete",
                    "queryme": operation_id,
                    "error": false
                }),
            );
            Ok(json!(true))
        }
        Ok(Value::Bool(false)) => Ok(json!(false)),
        Ok(_) => {
            let message = "The downloaded mod was not imported.".to_owned();
            emit_download_error(app, &operation_id, &message);
            Err(message)
        }
        Err(message) => {
            emit_download_error(app, &operation_id, &message);
            Err(message)
        }
    }
}

fn download_mod<D: ChoiceBackend>(
    app: &AppHandle,
    state: &AppState,
    dialogs: &D,
    data: &[Value],
) -> Result<Value, String> {
    let url = data
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| error::invalid("dlmodURL"))?;
    let operation_id = data
        .get(1)
        .and_then(|value| match value {
            Value::String(value) => Some(value.clone()),
            Value::Number(value) => Some(value.to_string()),
            _ => None,
        })
        .filter(|value| valid_operation_id(value))
        .ok_or_else(|| error::invalid("dlmodURL"))?;
    let source = optional_source_metadata(data)?;
    download_and_import(app, state, dialogs, url, operation_id, source.as_ref())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CollectionFileCandidate {
    file_id: u32,
    url: String,
    label: String,
}

fn provider_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse::<u64>().ok())
        .filter(|id| *id > 0 && *id <= u64::from(MAX_PROTOCOL_ID))
}

fn safe_collection_model(value: &Value) -> Option<String> {
    let model = value.as_str()?.trim();
    if model.is_empty()
        || model.len() > 32
        || !model
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        || !model.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(model.to_owned())
}

fn normalized_collection_download_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let normalized = if let Some(file) = raw.strip_prefix("https://gamebanana.com/dl/") {
        format!("https://gamebanana.com/mmdl/{file}")
    } else if let Some(file) = raw.strip_prefix("https://files.gamebanana.com/dl/") {
        format!("https://files.gamebanana.com/mmdl/{file}")
    } else {
        raw.to_owned()
    };
    validate_download_url(&normalized, HostAllowlist::GAMEBANANA).ok()?;
    protocol_source_file_id(&normalized)?;
    Some(normalized)
}

fn collection_file_candidates(profile: &Value) -> Result<Vec<CollectionFileCandidate>, String> {
    let Some(files) = profile.get("_aFiles").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    if files.len() > MAX_COLLECTION_FILES {
        return Err("GAMEBANANA_COLLECTION_TOO_MANY_FILES".to_owned());
    }
    let mut candidates = Vec::new();
    for file in files {
        let integrated = file
            .get("_aModManagerIntegrations")
            .and_then(Value::as_array)
            .is_some_and(|integrations| {
                integrations.iter().any(|integration| {
                    provider_id(integration.get("_idToolRow").unwrap_or(&Value::Null))
                        == Some(GAMEBANANA_TOOL_ID)
                })
            });
        if !integrated {
            continue;
        }
        let Some(url) = file
            .get("_sDownloadUrl")
            .and_then(Value::as_str)
            .and_then(normalized_collection_download_url)
        else {
            continue;
        };
        let Some(file_id) = protocol_source_file_id(&url) else {
            continue;
        };
        let label = file
            .get("_sFile")
            .and_then(Value::as_str)
            .map(|value| {
                value
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(80)
                    .collect::<String>()
            })
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("GameBanana #{file_id}"));
        candidates.push(CollectionFileCandidate {
            file_id,
            url,
            label,
        });
    }
    Ok(candidates)
}

fn choose_collection_file<D: ChoiceBackend>(
    dialogs: &D,
    candidates: &[CollectionFileCandidate],
) -> Result<Option<CollectionFileCandidate>, String> {
    if candidates.is_empty() {
        return Ok(None);
    }
    if candidates.len() == 1 {
        return Ok(candidates.first().cloned());
    }
    let choices = candidates
        .iter()
        .map(|candidate| candidate.label.clone())
        .collect::<Vec<_>>();
    let selected = dialogs
        .choose(
            "Choose GameBanana file",
            "This collection item has multiple Deltamod-compatible files. Choose which one to restore.",
            &choices,
        )
        .map_err(|_| error::internal())?;
    Ok(selected.and_then(|index| candidates.get(index).cloned()))
}

#[allow(clippy::too_many_arguments)]
fn emit_collection_progress(
    app: &AppHandle,
    operation_id: &str,
    collection_id: u64,
    phase: &str,
    completed: usize,
    total: usize,
    current_item: Option<&str>,
    imported: usize,
    skipped: usize,
) {
    let _ = app.emit(
        "collection-restore-progress",
        json!({
            "operationId": operation_id,
            "collectionId": collection_id,
            "phase": phase,
            "completed": completed,
            "total": total,
            "currentItem": current_item,
            "imported": imported,
            "skipped": skipped
        }),
    );
}

pub(crate) fn restore_gamebanana_collection<D: DialogBackend + ChoiceBackend>(
    app: &AppHandle,
    state: &AppState,
    dialogs: &D,
    token: String,
    data: &[Value],
) -> Result<Value, String> {
    let collection_id = provider_id(
        data.first()
            .ok_or_else(|| error::invalid("gamebanana_downloadAllInCollection"))?,
    )
    .ok_or_else(|| error::invalid("gamebanana_downloadAllInCollection"))?;
    let operation_id = Uuid::new_v4().simple().to_string();
    let (_collection_guard, collection_cancel) =
        register_mod_download(&state.mod_download_cancellations, &operation_id)?;
    emit_collection_progress(
        app,
        &operation_id,
        collection_id,
        "resolving",
        0,
        0,
        None,
        0,
        0,
    );

    let api = GameBanana {
        client: &state.network,
        token: Some(token),
    };
    let mut records = Vec::new();
    let mut complete = false;
    for page in 1..=MAX_COLLECTION_PAGES {
        let response = match state.network_runtime.block_on(cancellable(
            &collection_cancel,
            api.collection_items::<Value>(collection_id, page),
        )) {
            Ok(response) => response,
            Err(RuntimeError::Cancelled) => {
                return Ok(json!({
                    "done": false,
                    "cancelled": true,
                    "operationId": operation_id,
                    "collectionId": collection_id,
                    "imported": 0,
                    "skipped": 0,
                    "skippedMods": []
                }));
            }
            Err(_) => return Err("GAMEBANANA_COLLECTION_REQUEST_FAILED".to_owned()),
        };
        let page_records = response
            .get("_aRecords")
            .and_then(Value::as_array)
            .ok_or_else(|| "GAMEBANANA_COLLECTION_RESPONSE_INVALID".to_owned())?;
        if records.len().saturating_add(page_records.len()) > MAX_COLLECTION_ITEMS {
            return Err("GAMEBANANA_COLLECTION_TOO_MANY_ITEMS".to_owned());
        }
        records.extend(page_records.iter().cloned());
        complete = response
            .pointer("/_aMetadata/_bIsComplete")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if complete || page_records.is_empty() {
            break;
        }
    }
    if !complete && !records.is_empty() {
        return Err("GAMEBANANA_COLLECTION_TOO_MANY_PAGES".to_owned());
    }

    let total = records.len();
    let mut imported = 0usize;
    let mut skipped = Vec::new();
    for (index, record) in records.iter().enumerate() {
        if *collection_cancel.borrow() {
            break;
        }
        let item_id = record.get("_idRow").and_then(provider_id);
        let model = record.get("_sModelName").and_then(safe_collection_model);
        let current_item = match (item_id, model.as_deref()) {
            (Some(item_id), Some(model)) => format!("{model} {item_id}"),
            _ => "invalid GameBanana collection item".to_owned(),
        };
        emit_collection_progress(
            app,
            &operation_id,
            collection_id,
            "resolving",
            index,
            total,
            Some(&current_item),
            imported,
            skipped.len(),
        );
        let (Some(item_id), Some(model)) = (item_id, model) else {
            skipped.push("invalid-record".to_owned());
            continue;
        };
        let profile = state.network_runtime.block_on(cancellable(
            &collection_cancel,
            api.submission_profile::<Value>(&model, item_id),
        ));
        let profile = match profile {
            Ok(profile) => profile,
            Err(RuntimeError::Cancelled) => break,
            Err(_) => {
                skipped.push(format!("{current_item}: profile-request-failed"));
                continue;
            }
        };
        let candidates = match collection_file_candidates(&profile) {
            Ok(candidates) => candidates,
            Err(reason) => {
                skipped.push(format!("{current_item}: {reason}"));
                continue;
            }
        };
        let Some(candidate) = choose_collection_file(dialogs, &candidates)? else {
            skipped.push(format!("{current_item}: no-compatible-file"));
            continue;
        };
        let source = match LegacySourceMetadata::new(item_id.to_string(), model.clone()) {
            Ok(source) => source,
            Err(_) => {
                skipped.push(format!("{current_item}: invalid-source"));
                continue;
            }
        };
        emit_collection_progress(
            app,
            &operation_id,
            collection_id,
            "downloading",
            index,
            total,
            Some(&current_item),
            imported,
            skipped.len(),
        );
        let item_operation = Uuid::new_v4().simple().to_string();
        match download_and_import_with_cancel(
            app,
            state,
            dialogs,
            &candidate.url,
            item_operation,
            Some(&source),
            Some(&collection_cancel),
        ) {
            Ok(Value::Bool(true)) => imported += 1,
            Ok(_) if *collection_cancel.borrow() => break,
            Ok(_) | Err(_) => skipped.push(format!("{current_item}: import-failed")),
        }
        emit_collection_progress(
            app,
            &operation_id,
            collection_id,
            "item-complete",
            index.saturating_add(1),
            total,
            Some(&current_item),
            imported,
            skipped.len(),
        );
    }
    let cancelled = *collection_cancel.borrow();
    emit_collection_progress(
        app,
        &operation_id,
        collection_id,
        if cancelled { "cancelled" } else { "complete" },
        if cancelled {
            imported.saturating_add(skipped.len()).min(total)
        } else {
            total
        },
        total,
        None,
        imported,
        skipped.len(),
    );
    Ok(json!({
        "done": !cancelled,
        "cancelled": cancelled,
        "operationId": operation_id,
        "collectionId": collection_id,
        "imported": imported,
        "skipped": skipped.len(),
        "skippedMods": skipped
    }))
}

fn protocol_operation_id() -> String {
    Uuid::new_v4().to_string()
}

fn protocol_current_item(item_id: u32, file_id: u32) -> String {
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

fn validate_protocol_import_request(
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

fn protocol_percentage(completed: u64, total: Option<u64>) -> Option<u64> {
    total
        .filter(|total| *total > 0)
        .map(|total| ((u128::from(completed) * 100) / u128::from(total)) as u64)
}

fn protocol_download_progress_payload(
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
    let (cancel_guard, op_cancel) =
        register_mod_download(&state.mod_download_cancellations, &operation_id)
            .map_err(|_| PROTOCOL_DOWNLOAD_FAILED.to_owned())?;
    let _protocol_forwarder =
        forward_parent_cancellation(&state.network_runtime, cancel, cancel_guard.sender());
    let current_item = protocol_current_item(item_id, file_id);
    let downloaded = state
        .network_runtime
        .block_on(state.network.download_allowlisted(
            operation_id,
            source_url,
            HostAllowlist::GAMEBANANA,
            DownloadPolicy::mods(),
            &op_cancel,
            |progress| {
                if *op_cancel.borrow() || *cancel.borrow() {
                    return;
                }
                let payload = protocol_download_progress_payload(
                    &progress.operation_id,
                    progress.completed,
                    progress.total,
                    &current_item,
                );
                let mut emit = || {
                    if !*op_cancel.borrow() && !*cancel.borrow() {
                        let _ = app.emit("protocol-download-progress", &payload);
                    }
                };
                with_current_generation(&mut emit);
            },
        ));
    let downloaded = downloaded.map_err(|_| PROTOCOL_DOWNLOAD_FAILED.to_owned())?;
    if *op_cancel.borrow() || *cancel.borrow() {
        return Err(PROTOCOL_DOWNLOAD_FAILED.into());
    }
    let imported = run_import(
        dialogs,
        &downloaded.path,
        &state.data_root.root.join("packets"),
        Some(&source),
        || *op_cancel.borrow() || *cancel.borrow(),
    )
    .map_err(|_| PROTOCOL_IMPORT_FAILED.to_owned())?;
    if *op_cancel.borrow() || *cancel.borrow() {
        return Err(PROTOCOL_IMPORT_FAILED.into());
    }
    Ok(imported)
}

fn emit_game_progress(app: &AppHandle, event: &deltamod_game_download_runtime::ProgressEvent) {
    let _ = app.emit("game-import-progress", event);
}

fn game_limits(
    plan: &deltamod_game_download_runtime::ImportTransactionPlan,
) -> deltamod_archive_import_runtime::Limits {
    deltamod_archive_import_runtime::Limits {
        max_entries: plan.archive_limits.max_files as usize,
        max_archive_bytes: plan.archive_limits.max_archive_bytes,
        max_entry_bytes: plan.archive_limits.max_expanded_bytes,
        max_expanded_bytes: plan.archive_limits.max_expanded_bytes,
        max_ratio: 1000,
        max_depth: 32,
        max_manifest_bytes: 1024 * 1024,
    }
}

fn download_game(app: &AppHandle, state: &AppState, data: &[Value]) -> Result<Value, String> {
    let game_id = data
        .first()
        .and_then(Value::as_str)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 80
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        })
        .ok_or_else(|| error::invalid("downloadGame"))?;
    let request = deltamod_game_download_runtime::GameRequest {
        game_id: game_id.to_owned(),
        platform: deltamod_game_download_runtime::Platform::current(),
        edition: deltamod_game_download_runtime::Edition::Original,
    };
    let (game, artifact) = state
        .game_download
        .catalog_selection(&request)
        .map_err(|value| value.to_string())?;
    let token = deltamod_game_download_runtime::CancellationToken::default();
    match &artifact.metadata {
        deltamod_game_download_runtime::ProviderMetadata::Itch { .. } => {
            let operation_id = Uuid::new_v4();
            state
                .game_download_cancellations
                .lock()
                .map_err(|_| error::internal())?
                .insert(operation_id.to_string(), token.clone());
            let destination = state
                .data_root
                .root
                .join("game-downloads")
                .join(format!("game-{operation_id}"));
            let result = (|| {
                let butlerd = state.butlerd.as_ref().ok_or_else(|| {
                    deltamod_game_download_runtime::RuntimeError::ButlerUnavailable.to_string()
                })?;
                let _ = app.emit(
                    "game-import-progress",
                    json!({
                        "operationId": operation_id, "phase": "resolving", "completed": 0,
                        "total": Value::Null, "currentItem": Value::Null
                    }),
                );
                let installed = butlerd
                    .install(&artifact.metadata, &destination, &token, |progress| {
                        let _ = app.emit(
                            "game-import-progress",
                            json!({
                                "operationId": operation_id, "phase": progress.phase,
                                "completed": progress.completed, "total": progress.total,
                                "currentItem": progress.current_item
                            }),
                        );
                    })
                    .map_err(|value| value.to_string())?;
                let executable =
                    fs::symlink_metadata(installed.join(&game.executable)).map_err(|_| {
                        "ITCH_INSTALL_INVALID: packaged executable is missing".to_owned()
                    })?;
                if !executable.is_file() || executable.file_type().is_symlink() {
                    return Err("ITCH_INSTALL_INVALID: packaged executable is invalid".to_owned());
                }
                let _ = app.emit(
                    "game-import-progress",
                    json!({
                        "operationId": operation_id, "phase": "ready", "completed": 1,
                        "total": 1, "currentItem": game.executable
                    }),
                );
                Ok(json!(installed.to_string_lossy()))
            })();
            state
                .game_download_cancellations
                .lock()
                .map_err(|_| error::internal())?
                .remove(&operation_id.to_string());
            if result.is_err() {
                let _ = fs::remove_dir_all(destination);
            }
            result
        }
        deltamod_game_download_runtime::ProviderMetadata::GameJolt { .. } => {
            struct GameCancelCleanup<'a> {
                operations: &'a Mutex<HashMap<String, CancellationToken>>,
                operation_id: Option<String>,
            }
            impl Drop for GameCancelCleanup<'_> {
                fn drop(&mut self) {
                    if let Some(operation_id) = self.operation_id.take() {
                        if let Ok(mut operations) = self.operations.lock() {
                            operations.remove(&operation_id);
                        }
                    }
                }
            }
            let mut cleanup = GameCancelCleanup {
                operations: &state.game_download_cancellations,
                operation_id: None,
            };
            let plan_result = state
                .network_runtime
                .block_on(
                    state
                        .game_download
                        .download_game(request, token.clone(), |event| {
                            if cleanup.operation_id.is_none() {
                                let id = event.operation_id.to_string();
                                if let Ok(mut operations) = state.game_download_cancellations.lock()
                                {
                                    operations.insert(id.clone(), token.clone());
                                }
                                cleanup.operation_id = Some(id);
                            }
                            emit_game_progress(app, &event);
                        }),
                );
            let plan = plan_result.map_err(|value| value.to_string())?;
            let destination = state
                .data_root
                .root
                .join("game-downloads")
                .join(format!("game-{}", plan.operation_id));
            let imported = deltamod_archive_import_runtime::import_game_archive(
                &plan.archive_path,
                &destination,
                &plan.executable,
                game_limits(&plan),
                || token.is_cancelled(),
            );
            if plan.delete_archive_after_import {
                let _ = fs::remove_file(&plan.archive_path);
            }
            drop(cleanup);
            let imported = imported.map_err(|value| value.to_string())?;
            Ok(json!(imported.root.to_string_lossy()))
        }
    }
}

fn cancel_game_download(
    operations: &HashMap<String, CancellationToken>,
    data: &[Value],
) -> Result<Option<Value>, String> {
    let operation = data
        .first()
        .ok_or_else(|| error::invalid("cancelGameImport"))?;
    // Local copies emit numeric IDs and are owned by workflows::dispatch.
    if operation.as_u64().is_some() {
        return Ok(None);
    }
    let operation_id = operation
        .as_str()
        .ok_or_else(|| error::invalid("cancelGameImport"))?;
    if let Some(token) = operations.get(operation_id) {
        token.cancel();
        Ok(Some(json!(true)))
    } else if operation_id.parse::<u64>().is_ok() {
        Ok(None)
    } else {
        // Downloads can finish between their final progress event and a cancel
        // click. Preserve the existing no-op response for an expired token.
        Ok(Some(json!(false)))
    }
}

/// Isolated legacy channel adapter. Integration must place this before `workflows::dispatch`,
/// which currently returns an unavailable error for `importMod` and `dlmodURL`.
pub fn dispatch<D: DialogBackend + ChoiceBackend>(
    app: &AppHandle,
    _state: &AppState,
    dialogs: &D,
    channel: &str,
    data: &[Value],
) -> Result<Option<Value>, String> {
    match channel {
        "importMod" => import_mod(&_state.data_root.root.join("packets"), dialogs).map(Some),
        "dlmodURL" => download_mod(app, _state, dialogs, data).map(Some),
        "downloadGame" => download_game(app, _state, data).map(Some),
        "cancelModDownload" => {
            let operations = _state
                .mod_download_cancellations
                .lock()
                .map_err(|_| error::internal())?;
            cancel_mod_download_in_map(&operations, data).map(Some)
        }
        "cancelGameImport" => {
            let operations = _state
                .game_download_cancellations
                .lock()
                .map_err(|_| error::internal())?;
            cancel_game_download(&operations, data)
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deltamod_tauri_os_adapters::AdapterError;
    use std::path::{Path, PathBuf};

    struct TestDialogs(Option<usize>);

    impl DialogBackend for TestDialogs {
        fn pick(&self, _: &DialogRequest) -> Result<Option<PathBuf>, AdapterError> {
            Ok(None)
        }
    }

    impl ChoiceBackend for TestDialogs {
        fn choose(&self, _: &str, _: &str, _: &[String]) -> Result<Option<usize>, AdapterError> {
            Ok(self.0)
        }
    }

    fn raw_package(name_chapter: Option<u8>, readme_chapter: Option<u8>) -> RawPackage {
        RawPackage {
            patches: vec![deltamod_archive_import_runtime::RawPatch {
                path: "kaizo_knight.xdelta".into(),
                chapter_from_name: name_chapter,
            }],
            music: Vec::new(),
            chapter_from_readme: readme_chapter,
        }
    }

    #[test]
    fn raw_package_prompt_offers_the_readme_chapter_first() {
        let source = LegacySourceMetadata::new("662826", "Mod").unwrap();
        let plan = raw_package_plan(
            &TestDialogs(Some(0)),
            &raw_package(None, Some(3)),
            Some(&source),
        )
        .unwrap()
        .unwrap();
        assert_eq!(plan.chapters, [3]);
        assert_eq!(plan.package_id, "gb.662826");
        assert_eq!(plan.name, "Kaizo Knight");
        // Without a hint the list starts at Chapter 1; cancelling cancels the import.
        let plan = raw_package_plan(&TestDialogs(Some(1)), &raw_package(None, None), None)
            .unwrap()
            .unwrap();
        assert_eq!(plan.chapters, [2]);
        assert_eq!(plan.package_id, "local.kaizo_knight");
        assert_eq!(
            raw_package_plan(&TestDialogs(None), &raw_package(None, Some(3)), None).unwrap(),
            None
        );
    }

    #[test]
    fn raw_package_named_patches_skip_the_prompt() {
        // TestDialogs(None) would cancel if asked, so a plan proves no prompt appeared.
        let plan = raw_package_plan(&TestDialogs(None), &raw_package(Some(4), Some(3)), None)
            .unwrap()
            .unwrap();
        assert_eq!(plan.chapters, [4]);
    }

    #[test]
    fn collection_download_urls_are_normalized_and_bounded() {
        assert_eq!(
            normalized_collection_download_url("https://gamebanana.com/dl/456"),
            Some("https://gamebanana.com/mmdl/456".to_owned())
        );
        assert_eq!(
            normalized_collection_download_url("https://files.gamebanana.com/dl/789"),
            Some("https://files.gamebanana.com/mmdl/789".to_owned())
        );
        for url in [
            "http://gamebanana.com/dl/456",
            "https://gamebanana.com/dl/456/extra",
            "https://evil.example/mmdl/456",
            "https://gamebanana.com/mods/123",
        ] {
            assert_eq!(normalized_collection_download_url(url), None, "{url}");
        }
    }

    #[test]
    fn collection_file_candidates_require_the_deltamod_integration() {
        let profile = json!({
            "_aFiles": [
                {
                    "_idRow": 99,
                    "_sFile": "ignored.zip",
                    "_sDownloadUrl": "https://gamebanana.com/dl/999",
                    "_aModManagerIntegrations": [{"_idToolRow": 123}]
                },
                {
                    "_idRow": 456,
                    "_sFile": "restore.zip",
                    "_sDownloadUrl": "https://gamebanana.com/dl/456",
                    "_aModManagerIntegrations": [{"_idToolRow": 20575}]
                },
                {
                    "_idRow": 457,
                    "_sFile": "unsafe.zip",
                    "_sDownloadUrl": "https://evil.example/dl/457",
                    "_aModManagerIntegrations": [{"_idToolRow": 20575}]
                }
            ]
        });
        let candidates = collection_file_candidates(&profile).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].file_id, 456);
        assert_eq!(candidates[0].url, "https://gamebanana.com/mmdl/456");
    }

    #[test]
    fn collection_file_choice_uses_the_native_choice_backend() {
        let candidates = vec![
            CollectionFileCandidate {
                file_id: 456,
                url: "https://gamebanana.com/mmdl/456".to_owned(),
                label: "first.zip".to_owned(),
            },
            CollectionFileCandidate {
                file_id: 457,
                url: "https://gamebanana.com/mmdl/457".to_owned(),
                label: "second.zip".to_owned(),
            },
        ];
        let selected = choose_collection_file(&TestDialogs(Some(1)), &candidates)
            .unwrap()
            .unwrap();
        assert_eq!(selected.file_id, 457);
        assert!(choose_collection_file(&TestDialogs(None), &candidates)
            .unwrap()
            .is_none());
    }

    #[test]
    fn legacy_download_ids_are_bounded() {
        assert!(valid_operation_id("abc123"));
        assert!(valid_operation_id("A"));
        assert!(!valid_operation_id(""));
        assert!(!valid_operation_id("has-dash"));
        assert!(!valid_operation_id(&"a".repeat(33)));
    }

    #[test]
    fn copy_cancellation_ids_pass_through_without_cancelling_downloads() {
        let token = CancellationToken::default();
        let operations = HashMap::from([(Uuid::new_v4().to_string(), token.clone())]);
        for operation in [json!(1), json!("1"), json!(0), json!(u64::MAX)] {
            assert_eq!(cancel_game_download(&operations, &[operation]), Ok(None));
            assert!(!token.is_cancelled());
        }
    }

    #[test]
    fn download_cancellation_targets_only_the_registered_uuid() {
        let id = Uuid::new_v4().to_string();
        let selected = CancellationToken::default();
        let other = CancellationToken::default();
        let operations = HashMap::from([
            (id.clone(), selected.clone()),
            (Uuid::new_v4().to_string(), other.clone()),
        ]);
        assert_eq!(
            cancel_game_download(&operations, &[json!(id)]),
            Ok(Some(json!(true)))
        );
        assert!(selected.is_cancelled());
        assert!(!other.is_cancelled());
        assert_eq!(
            cancel_game_download(&operations, &[json!(Uuid::new_v4().to_string())]),
            Ok(Some(json!(false)))
        );
    }

    #[test]
    fn malformed_cancellation_ids_are_rejected() {
        let operations = HashMap::new();
        assert!(cancel_game_download(&operations, &[]).is_err());
        for operation in [json!(-1), json!(1.5), json!(null), json!([]), json!({})] {
            assert!(cancel_game_download(&operations, &[operation]).is_err());
        }
    }

    #[test]
    fn source_metadata_preserves_legacy_number_and_string_inputs() {
        let source = optional_source_metadata(&[
            json!("https://gamebanana.com/file"),
            json!("op"),
            json!(42),
            json!("Mod"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(source.gamebanana_id, "42");
        assert_eq!(source.gamebanana_model, "Mod");
    }

    #[test]
    fn protocol_source_identity_is_bound_to_the_exact_mmdl_file_path() {
        assert_eq!(
            protocol_source_file_id("https://gamebanana.com/mmdl/456"),
            Some(456)
        );
        assert_eq!(
            protocol_source_file_id("https://files.gamebanana.com/mmdl/456"),
            Some(456)
        );
        assert!(protocol_source_matches_file_id(
            "https://gamebanana.com/mmdl/456",
            456
        ));
        assert!(!protocol_source_matches_file_id(
            "https://gamebanana.com/mmdl/456",
            457
        ));
    }

    #[test]
    fn protocol_source_identity_rejects_arbitrary_or_ambiguous_urls_before_download() {
        for source in [
            "http://gamebanana.com/mmdl/456",
            "https://gamebanana.com.evil.example/mmdl/456",
            "https://gamebanana.com/dl/456",
            "https://gamebanana.com/mods/123",
            "https://gamebanana.com/mmdl/456/extra",
            "https://gamebanana.com/mmdl/456?download=1",
            "https://gamebanana.com/mmdl/456#download",
            "https://gamebanana.com/mmdl/%34%35%36",
            "https://gamebanana.com:443/mmdl/456",
            "https://gamebanana.com\\evil/mmdl/456",
            "https://gamebanana.com%2fevil/mmdl/456",
        ] {
            assert_eq!(protocol_source_file_id(source), None, "{source}");
        }
        assert_eq!(
            validate_protocol_import_request(123, 457, "https://gamebanana.com/mmdl/456"),
            Err(PROTOCOL_DOWNLOAD_FAILED.into())
        );
        assert_eq!(
            validate_protocol_import_request(0, 456, "https://gamebanana.com/mmdl/456"),
            Err(PROTOCOL_DOWNLOAD_FAILED.into())
        );
    }

    #[test]
    fn protocol_progress_matches_the_electron_shape_and_flooring() {
        assert_eq!(
            protocol_download_progress_payload(
                "4b9ff748-39df-4a4d-9402-d29e8ca8c8b2",
                1,
                Some(3),
                "GameBanana item 12, file 13",
            ),
            json!({
                "operationId": "4b9ff748-39df-4a4d-9402-d29e8ca8c8b2",
                "phase": "download",
                "completed": 1,
                "total": 3,
                "currentItem": "GameBanana item 12, file 13",
                "percentage": 33
            })
        );
    }

    #[test]
    fn protocol_progress_uses_null_percentage_when_total_is_unknown() {
        let payload = protocol_download_progress_payload(
            "4b9ff748-39df-4a4d-9402-d29e8ca8c8b2",
            512,
            None,
            "GameBanana item 12, file 13",
        );
        assert_eq!(payload["total"], json!(0));
        assert_eq!(payload["percentage"], Value::Null);
        assert_eq!(payload.as_object().unwrap().len(), 6);
    }

    #[test]
    fn protocol_progress_does_not_expose_remote_urls() {
        let current_item = protocol_current_item(u32::MAX, u32::MAX);
        assert!(current_item.len() <= 64);
        assert!(current_item
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b',')));
        assert!(!current_item.contains("://"));
        assert!(!PROTOCOL_DOWNLOAD_FAILED.contains("://"));
        assert!(!PROTOCOL_IMPORT_FAILED.contains("://"));
    }

    #[test]
    fn protocol_operation_ids_are_unique_uuid_values() {
        let first = protocol_operation_id();
        let second = protocol_operation_id();
        assert_ne!(first, second);
        assert!(Uuid::parse_str(&first).is_ok());
        assert!(Uuid::parse_str(&second).is_ok());
    }

    #[test]
    fn picker_cancellation_has_exact_legacy_false_shape() {
        assert_eq!(
            import_mod(Path::new("unused"), &TestDialogs(None)).unwrap(),
            json!(false)
        );
    }

    #[test]
    fn mod_download_cancellation_guard_registers_signals_and_cleans_up_deterministically() {
        let operations = Mutex::new(HashMap::new());
        let (guard, receiver) = register_mod_download(&operations, "mod-op_01").unwrap();
        assert!(!*receiver.borrow());
        assert_eq!(operations.lock().unwrap().len(), 1);

        // Duplicate active operation IDs must be rejected without clobbering the active handle.
        assert!(register_mod_download(&operations, "mod-op_01").is_err());
        assert!(!*receiver.borrow());
        assert_eq!(operations.lock().unwrap().len(), 1);

        assert_eq!(
            cancel_mod_download_in_map(&operations.lock().unwrap(), &[json!("mod-op_01")]),
            Ok(json!(true))
        );
        assert!(*receiver.borrow());
        assert_eq!(
            cancel_mod_download_in_map(&operations.lock().unwrap(), &[json!("mod-op_01")]),
            Ok(json!(false))
        );

        drop(guard);
        assert!(operations.lock().unwrap().is_empty());
        assert_eq!(
            cancel_mod_download_in_map(&operations.lock().unwrap(), &[json!("mod-op_01")]),
            Ok(json!(false))
        );
    }

    #[test]
    fn mod_download_cancellation_rejects_malformed_payloads_and_caps_active_entries() {
        let operations = Mutex::new(HashMap::new());
        for bad in [
            vec![],
            vec![json!("op1"), json!("extra")],
            vec![json!("")],
            vec![json!("../bad")],
            vec![json!("a".repeat(65))],
            vec![json!(123)],
            vec![json!(null)],
        ] {
            assert!(cancel_mod_download_in_map(&operations.lock().unwrap(), &bad).is_err());
        }

        let mut guards = Vec::new();
        for index in 0..MAX_ACTIVE_MOD_DOWNLOADS {
            guards.push(register_mod_download(&operations, &format!("op-{index}")).unwrap());
        }
        assert_eq!(
            register_mod_download(&operations, "overflow").err(),
            Some("MOD_DOWNLOAD_LIMIT_EXCEEDED".to_owned())
        );
        drop(guards);
        assert!(operations.lock().unwrap().is_empty());
    }

    #[test]
    fn duplicate_native_choices_map_to_importer_decisions() {
        let existing = |dialogs: &TestDialogs| {
            duplicate_decision(
                dialogs,
                deltamod_archive_import_runtime::ExistingMod {
                    package_id: "example.mod",
                    destination: Path::new("unused"),
                    old_version: Some("1"),
                    new_version: Some("2"),
                },
            )
            .unwrap()
        };
        assert_eq!(existing(&TestDialogs(Some(0))), DuplicateDecision::Replace);
        assert_eq!(
            existing(&TestDialogs(Some(1))),
            DuplicateDecision::KeepExisting
        );
        assert_eq!(existing(&TestDialogs(Some(2))), DuplicateDecision::Cancel);
        assert_eq!(existing(&TestDialogs(None)), DuplicateDecision::Cancel);
    }
}
