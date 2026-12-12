#![forbid(unsafe_code)]

pub mod mac_bundle;
mod runtime_compatibility;
mod runtime_lifecycle;
mod runtime_planning;
mod runtime_staging;
mod selection;
mod staging;

pub use staging::{
    PatchMechanism, PatchTargetIdentity, StagedArtifact, StagedPatchSet, StagingDiagnostic,
    StagingError, StagingErrorCode, MAX_STAGED_ARTIFACT_BYTES, MAX_STAGED_TOTAL_BYTES,
};

use deltamod_hash_worker::Event as NativeHashEvent;
#[cfg(unix)]
use deltamod_lifecycle_runtime::LifecycleWorkspace;
#[cfg(any(unix, windows))]
use deltamod_lifecycle_runtime::{
    file_plan_fingerprint, DurableLifecycleStore, ExecutionIdentity, InstallFilePlan,
    InstallMetadata, LifecycleOutcome, OsLifecycleWorkspace, ReleaseARuntime, StagingSource,
    StartupRecoveryOutcome, ValidatedInstallPlan,
};
use deltamod_native_core::{
    patch_plan::{validate_patch_plan, PatchCandidate, PatchPlanRequest, PatchPlatform, PatchType},
    patch_transaction::{backup, load_journal, restore, write_journal, Journal},
    path_security::validate_relative_path,
};
#[cfg(any(unix, windows))]
use deltamod_product_contracts::{
    LifecycleOperationKind, MutationAction, OperationIntent, OperationRequest, OperationState,
    ProviderArtifactKind, ProviderId, ProviderItemKind, ProviderRef, ProviderResourceId,
    ValidatedRelativePath,
};
use deltamod_tools_runtime::{
    copy_relative_regular_file_verified, g3m_apply, g3m_merge, inspect_regular_file,
    inspect_regular_file_size, inspect_relative_regular_file, read_relative_regular_file,
    run_bounded_streaming_with_cancel_probe, undertale_mod_cli, OutputStream,
    RuntimeError as ToolRuntimeError, ToolKind, ToolPath, DEFAULT_TIMEOUT, MAX_OUTPUT_BYTES,
};
use deltamod_updater_launch_runtime::{GameRuntime, LaunchDisposition};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;
use thiserror::Error;

pub const JOURNAL_NAME: &str = ".deltamod-community-patch-journal.json";
const MAX_SELECTED_MODS: usize = 1_000;
const MAX_ID_BYTES: usize = 256;
const MAX_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_SCRIPT_RESOURCE_ENTRIES: usize = 50_000;
const MAX_SCRIPT_RESOURCE_DEPTH: usize = 32;
const MAX_SCRIPT_RESOURCE_PATH_BYTES: usize = 32_768;
static TRANSACTION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum Error {
    #[error("The selected mod list is invalid.")]
    InvalidSelection,
    #[error("A selected mod is missing, unreadable, or has a duplicated identity. Refresh the mod list and select it again.")]
    SelectionUnavailable,
    #[error("The current game directory is unavailable.")]
    GameUnavailable,
    #[error("The community mod store is unavailable.")]
    ModStoreUnavailable,
    #[error("Mod \"{0}\" is missing its patch manifest.")]
    MissingManifest(String),
    #[error("Mod \"{0}\" has invalid metadata or patch XML.")]
    InvalidManifest(String),
    #[error("Mod \"{mod_name}\" uses unsupported patch type \"{patch_type}\".")]
    UnsupportedPatch {
        mod_name: String,
        patch_type: String,
    },
    #[error("Patch target contains an unsafe platform path.")]
    InvalidTarget,
    #[error("Patch plan validation failed: {0}")]
    Plan(String),
    #[error("Packaged patch tool is unavailable: {0}")]
    Tool(String),
    #[error("Patching was cancelled.")]
    Cancelled,
    #[error("Patch transaction failed: {0}")]
    Transaction(String),
    #[error("The transactional lifecycle filesystem boundary is unavailable on this platform.")]
    LifecycleBoundaryUnavailable,
    #[error("Patch staging failed: {0}")]
    Staging(String),
    #[error("Game hashing failed: {0}")]
    Hash(String),
    #[error("Selected mod \"{mod_name}\" is incompatible: {reason}")]
    IncompatibleMod { mod_name: String, reason: String },
    #[error("The patched game could not be started: {0}")]
    Launch(String),
    #[error("Patching failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlatformDefinition {
    pub data_files: Vec<String>,
    pub patch_layout: String,
    pub content_root: Option<String>,
}

impl PlatformDefinition {
    pub fn map_patch_target(&self, value: &str) -> Result<String, Error> {
        let normalized = value.replace('\\', "/");
        checked_relative(&normalized).map_err(|_| Error::InvalidTarget)?;
        if normalized.eq_ignore_ascii_case("data.win") {
            if let Some(data) = self.data_files.first() {
                checked_relative(data).map_err(|_| Error::InvalidTarget)?;
                // Preserve the spelling of an unchanged target on case-sensitive
                // volumes. Only translate an actual platform alias.
                return Ok(if data.eq_ignore_ascii_case(&normalized) {
                    normalized
                } else {
                    data.clone()
                });
            }
        }
        if let Some(content_root) = &self.content_root {
            checked_relative(content_root).map_err(|_| Error::InvalidTarget)?;
            if normalized.starts_with(&format!("{content_root}/")) {
                return Ok(normalized);
            }
        }
        let mapped = match self.patch_layout.as_str() {
            "gamemaker-linux-assets" | "gamemaker-mac-resources" => join_relative(
                self.content_root.as_deref().ok_or(Error::InvalidTarget)?,
                &normalized,
            )?,
            "deltarune-mac-resources" => {
                let mut chapter = normalized.clone();
                for number in 1..=5 {
                    let from = format!("chapter{number}_windows/");
                    if chapter.to_ascii_lowercase().starts_with(&from) {
                        chapter.replace_range(..from.len(), &format!("chapter{number}_mac/"));
                        break;
                    }
                }
                let mut parts = chapter.split('/').map(str::to_owned).collect::<Vec<_>>();
                if parts
                    .last()
                    .is_some_and(|part| part.eq_ignore_ascii_case("data.win"))
                {
                    *parts.last_mut().expect("checked above") = "game.ios".into();
                }
                join_relative(
                    self.content_root.as_deref().ok_or(Error::InvalidTarget)?,
                    &parts.join("/"),
                )?
            }
            _ => normalized,
        };
        checked_relative(&mapped).map_err(|_| Error::InvalidTarget)?;
        Ok(mapped)
    }
}

#[derive(Clone, Debug)]
struct Patch {
    candidate: PatchCandidate,
    source: PathBuf,
    source_sha256: String,
    mod_tree_sha256: Option<String>,
    target: PathBuf,
}

#[derive(Debug)]
pub struct PatchPlan {
    game_root: PathBuf,
    patches: Vec<Patch>,
    operation_count: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub operation_id: String,
    pub phase: String,
    pub completed: usize,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_item: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HashResult {
    pub done: bool,
    pub file_count: usize,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RequiredFile {
    pub file: Option<String>,
    pub checksum: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Compatibility {
    pub is_incompatible: bool,
    pub incompatibility_reason: String,
    pub hash_different_files: Vec<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PatchResult {
    pub patched: bool,
    pub log: String,
    pub full_log: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LifecycleStorageRoots {
    pub store: PathBuf,
    pub workspace: PathBuf,
}

pub struct Runtime {
    pub game_root: PathBuf,
    pub mod_root: PathBuf,
    pub tools_root: PathBuf,
    pub hash_cache_path: PathBuf,
    /// Unmodified files of the game's primary platform (DELTARUNE's Windows
    /// `data.win` files). On macOS, Windows `.xdelta` mods are applied to these
    /// rather than to the Mac `game.ios`, whose texture packing differs.
    pub reference_root: Option<PathBuf>,
    pub platform: PatchPlatform,
    pub platform_name: String,
    pub arch: String,
    pub definition: PlatformDefinition,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct HashCache {
    schema_version: u8,
    entries: BTreeMap<String, HashEntry>,
}
#[derive(Deserialize, Serialize)]
struct HashEntry {
    signature: String,
    sha256: String,
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn normalized_hash_key(relative: &Path, platform: PatchPlatform) -> String {
    let value = relative.to_string_lossy().replace('\\', "/");
    if platform == PatchPlatform::Win32 {
        value.to_lowercase()
    } else {
        value
    }
}

fn load_hash_cache(path: &Path) -> HashCache {
    let empty = || HashCache {
        schema_version: 1,
        entries: BTreeMap::new(),
    };
    let Some(parent) = path.parent() else {
        return empty();
    };
    let Some(name) = path.file_name() else {
        return empty();
    };
    let Ok(bytes) = read_relative_regular_file(parent, Path::new(name), 64 * 1024 * 1024) else {
        return empty();
    };
    deltamod_storage_domain::parse_legacy_json::<HashCache>(&bytes)
        .ok()
        .filter(|cache| cache.schema_version == 1)
        .unwrap_or_else(empty)
}

fn atomic_hash_cache_json(
    path: &Path,
    value: &HashCache,
) -> Result<(), deltamod_storage_domain::StorageError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    deltamod_storage_domain::atomic_write_bytes(path, &bytes, true)
}

fn read_legacy_required_files(root: &Path) -> Result<Vec<RequiredFile>, String> {
    let bytes = read_relative_regular_file(root, Path::new("meta.toml"), MAX_METADATA_BYTES)
        .map_err(|_| "Missing, unreadable, or unsafe meta.toml.".to_owned())?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "Malformed meta.toml.".to_owned())?;
    let value: toml::Value = toml::from_str(text).map_err(|_| "Malformed meta.toml.".to_owned())?;
    let Some(required) = value.get("neededFiles") else {
        return Ok(Vec::new());
    };
    let values = required
        .as_array()
        .ok_or_else(|| "Invalid neededFiles list.".to_owned())?;
    values
        .iter()
        .map(|item| {
            let table = item
                .as_table()
                .ok_or_else(|| "Invalid neededFiles entry.".to_owned())?;
            Ok(RequiredFile {
                file: table
                    .get("file")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned),
                checksum: table
                    .get("checksum")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

fn validate_selection(selected: &[String]) -> Result<(), Error> {
    if selected.len() > MAX_SELECTED_MODS
        || selected
            .iter()
            .any(|id| id.is_empty() || id.len() > MAX_ID_BYTES || id.chars().any(char::is_control))
    {
        return Err(Error::InvalidSelection);
    }
    Ok(())
}
fn validate_operation_id(id: &str) -> Result<(), Error> {
    if id.is_empty()
        || id.len() > 128
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        Err(Error::InvalidSelection)
    } else {
        Ok(())
    }
}
fn checked_relative(value: &str) -> Result<PathBuf, ()> {
    let path = validate_relative_path(value).map_err(|_| ())?;
    if path == Path::new(".") {
        Err(())
    } else {
        Ok(path)
    }
}

fn join_relative(a: &str, b: &str) -> Result<String, Error> {
    checked_relative(a).map_err(|_| Error::InvalidTarget)?;
    Ok(format!(
        "{}/{}",
        a.trim_end_matches('/'),
        b.trim_start_matches('/')
    ))
}
fn require_directory(path: &Path, error: Error) -> Result<(), Error> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Err(error);
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        Ok(())
    } else {
        Err(error)
    }
}
fn read_bounded_json(path: &Path) -> Result<Value, Error> {
    let parent = path.parent().ok_or(Error::InvalidTarget)?;
    let name = path.file_name().ok_or(Error::InvalidTarget)?;
    let bytes = read_relative_regular_file(parent, Path::new(name), MAX_METADATA_BYTES)
        .map_err(|_| Error::SelectionUnavailable)?;
    serde_json::from_slice(&bytes).map_err(|_| Error::SelectionUnavailable)
}
fn read_mod_name(root: &Path) -> Option<String> {
    let bytes =
        read_relative_regular_file(root, Path::new("meta.toml"), MAX_METADATA_BYTES).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    toml::from_str::<toml::Value>(text)
        .ok()?
        .get("metadata")?
        .get("name")?
        .as_str()
        .filter(|name| name.len() <= MAX_ID_BYTES && !name.chars().any(char::is_control))
        .map(str::to_owned)
}
fn parse_patch_type(value: &str) -> Option<PatchType> {
    Some(match value {
        "override" => PatchType::Override,
        "copy" => PatchType::Copy,
        "xdelta" => PatchType::Xdelta,
        "g3mpatch" => PatchType::G3mPatch,
        "csx" => PatchType::Csx,
        _ => return None,
    })
}
fn grouped(plan: &PatchPlan, kind: PatchType) -> Vec<(String, Vec<&Patch>)> {
    let mut groups: Vec<(String, Vec<&Patch>)> = Vec::new();
    let mut indices = HashMap::new();
    for patch in plan
        .patches
        .iter()
        .filter(|p| p.candidate.patch_type == kind)
    {
        let key = patch.candidate.mapped_target.clone();
        let index = *indices.entry(key.clone()).or_insert_with(|| {
            groups.push((key, Vec::new()));
            groups.len() - 1
        });
        groups[index].1.push(patch);
    }
    groups
}
fn grouped_merges(plan: &PatchPlan) -> Vec<(String, Vec<&Patch>)> {
    let mut groups: Vec<(String, Vec<&Patch>)> = Vec::new();
    let mut indices = HashMap::new();
    for patch in plan.patches.iter().filter(|p| {
        matches!(
            p.candidate.patch_type,
            PatchType::Xdelta | PatchType::G3mPatch
        )
    }) {
        let key = patch.candidate.mapped_target.clone();
        let index = *indices.entry(key.clone()).or_insert_with(|| {
            groups.push((key, Vec::new()));
            groups.len() - 1
        });
        groups[index].1.push(patch);
    }
    groups
}
fn backup_target(
    plan: &PatchPlan,
    patch: &Patch,
    journal_path: &Path,
    journal: &mut Journal,
) -> Result<(), Error> {
    backup(
        &plan.game_root,
        journal_path,
        journal,
        &patch.candidate.mapped_target,
    )
    .map_err(|e| Error::Transaction(e.to_string()))
}
/// Tool output captured as stream-tagged chunks in approximate emission
/// order, mirroring how the Node compatibility runtime interleaves piped
/// stdout/stderr 'data' events. Cross-stream ordering is best-effort because
/// reader scheduling decides which pipe is drained first; per-stream content
/// and order are exact.
pub(crate) struct ToolOutput {
    pub(crate) chunks: Vec<(bool, String)>,
}

impl ToolOutput {
    pub(crate) fn combined(&self) -> String {
        self.chunks.iter().map(|(_, text)| text.as_str()).collect()
    }

    /// One `prefix + chunk + '\n'` entry per chunk in capture order, matching
    /// the per-chunk log entries the Node runtime appends to its patch log.
    pub(crate) fn prefixed_log(&self, stdout_prefix: &str, stderr_prefix: &str) -> String {
        let mut log = String::new();
        for (stderr, text) in &self.chunks {
            log.push_str(if *stderr {
                stderr_prefix
            } else {
                stdout_prefix
            });
            log.push_str(text);
            log.push('\n');
        }
        log
    }
}

fn run_tool(
    spec: &deltamod_tools_runtime::CommandSpec,
    cancelled: &impl Fn() -> bool,
) -> Result<ToolOutput, Error> {
    let output =
        run_bounded_streaming_with_cancel_probe(spec, DEFAULT_TIMEOUT, MAX_OUTPUT_BYTES, cancelled)
            .map_err(|error| match error {
                ToolRuntimeError::Cancelled { .. } => Error::Cancelled,
                other => Error::Tool(other.to_string()),
            })?;
    let status = output.status;
    let output = ToolOutput {
        chunks: output
            .chunks
            .iter()
            .map(|chunk| {
                (
                    chunk.stream == OutputStream::Stderr,
                    String::from_utf8_lossy(&chunk.bytes).into_owned(),
                )
            })
            .collect(),
    };
    if !status.success() {
        return Err(Error::Tool(format!(
            "tool exited with {status}: {}",
            output.combined()
        )));
    }
    Ok(output)
}
fn verify_approved_source(patch: &Patch) -> Result<(), Error> {
    let relative = checked_relative(&patch.candidate.patch).map_err(|_| Error::InvalidTarget)?;
    if patch.candidate.mod_root.join(&relative) != patch.source {
        return Err(Error::Plan(format!(
            "Patch source \"{}\" changed after approval",
            patch.candidate.patch
        )));
    }
    let inspected = inspect_relative_regular_file(
        &patch.candidate.mod_root,
        &relative,
        MAX_STAGED_ARTIFACT_BYTES,
    )
    .map_err(|error| Error::Plan(error.to_string()))?;
    if inspected.sha256() != patch.source_sha256 {
        return Err(Error::Plan(format!(
            "Patch source \"{}\" changed after approval",
            patch.candidate.patch
        )));
    }
    Ok(())
}
struct ScriptResourceEntry {
    relative: PathBuf,
    directory: bool,
}

fn inspect_script_resource_tree(root: &Path) -> Result<Vec<ScriptResourceEntry>, Error> {
    fn visit(
        current: &Path,
        relative: &Path,
        depth: usize,
        entries: &mut Vec<ScriptResourceEntry>,
        remaining_bytes: &mut u64,
    ) -> Result<(), Error> {
        if depth > MAX_SCRIPT_RESOURCE_DEPTH {
            return Err(Error::Plan(format!(
                "Script resources exceed the nesting limit: {}",
                relative.display()
            )));
        }
        let mut children = fs::read_dir(current)?.collect::<Result<Vec<_>, _>>()?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            if entries.len() >= MAX_SCRIPT_RESOURCE_ENTRIES {
                return Err(Error::Plan(
                    "Script resources exceed the supported entry limit".into(),
                ));
            }
            let child_relative = if relative.as_os_str().is_empty() {
                PathBuf::from(child.file_name())
            } else {
                relative.join(child.file_name())
            };
            if child_relative.as_os_str().as_encoded_bytes().len() > MAX_SCRIPT_RESOURCE_PATH_BYTES
            {
                return Err(Error::Plan(format!(
                    "Script resource path exceeds the supported limit: {}",
                    child_relative.display()
                )));
            }
            let metadata = fs::symlink_metadata(child.path())?;
            if metadata.file_type().is_symlink() {
                return Err(Error::Plan(
                    "Script resources contain a symbolic link".into(),
                ));
            }
            let directory = metadata.is_dir();
            if metadata.is_file() {
                if metadata.len() > *remaining_bytes {
                    return Err(Error::Plan(
                        "Script resources exceed the supported total size limit".into(),
                    ));
                }
                *remaining_bytes -= metadata.len();
            }
            if !directory && !metadata.is_file() {
                return Err(Error::Plan(
                    "Script resources contain an unsupported file".into(),
                ));
            }
            entries.push(ScriptResourceEntry {
                relative: child_relative.clone(),
                directory,
            });
            if directory {
                visit(
                    &child.path(),
                    &child_relative,
                    depth + 1,
                    entries,
                    remaining_bytes,
                )?;
            }
        }
        Ok(())
    }

    let mut entries = Vec::new();
    let mut remaining_bytes = MAX_STAGED_TOTAL_BYTES;
    visit(root, Path::new(""), 0, &mut entries, &mut remaining_bytes)?;
    Ok(entries)
}

fn tree_sha256(root: &Path) -> Result<String, Error> {
    let mut entries = Vec::new();
    for entry in inspect_script_resource_tree(root)?
        .into_iter()
        .filter(|entry| !entry.directory)
    {
        let relative = entry.relative.to_string_lossy().replace('\\', "/");
        let inspected =
            inspect_relative_regular_file(root, &entry.relative, MAX_STAGED_ARTIFACT_BYTES)
                .map_err(|error| Error::Plan(error.to_string()))?;
        entries.push(format!("{relative}\0{}\n", inspected.sha256()));
    }
    let digest = sha2_digest(entries.concat().as_bytes());
    Ok(digest)
}
fn sha2_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}
fn copy_tree(source: &Path, destination: &Path) -> Result<(), Error> {
    fs::create_dir_all(destination)?;
    for entry in inspect_script_resource_tree(source)? {
        let target = destination.join(&entry.relative);
        if entry.directory {
            fs::create_dir_all(&target)?;
            continue;
        }
        copy_relative_regular_file_verified(
            source,
            &entry.relative,
            &target,
            MAX_STAGED_ARTIFACT_BYTES,
        )
        .map_err(|error| Error::Plan(error.to_string()))?;
    }
    Ok(())
}
fn restore_existing(root: &Path) -> Result<(), Error> {
    let path = root.join(JOURNAL_NAME);
    let Some(mut journal) =
        load_journal(&path).map_err(|error| Error::Transaction(error.to_string()))?
    else {
        return Ok(());
    };
    restore(root, &path, &mut journal).map_err(|error| Error::Transaction(error.to_string()))
}
fn json_object_exists(path: &Path) -> Result<bool, io::Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync_json_parent(path: &Path) -> Result<(), io::Error> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
    File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_json_parent(_path: &Path) -> Result<(), io::Error> {
    Ok(())
}

fn owned_json_rename(
    parent: &Path,
    from: &std::ffi::OsStr,
    to: &std::ffi::OsStr,
) -> Result<(), io::Error> {
    deltamod_tools_runtime::rename_owned_file_replace(parent, Path::new(from), Path::new(to))
        .map_err(|error| io::Error::other(error.to_string()))
}

fn owned_json_remove(parent: &Path, name: &std::ffi::OsStr) -> Result<(), io::Error> {
    deltamod_tools_runtime::remove_owned_file(parent, Path::new(name))
        .map_err(|error| io::Error::other(error.to_string()))
}

fn atomic_json(path: &Path, value: &impl Serialize) -> Result<(), io::Error> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing name"))?;
    let backup = path.with_extension("json.bak");
    let backup_name = backup
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing backup name"))?;

    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.as_file_mut().flush()?;
    temp.as_file_mut().sync_all()?;
    let (file, temp_path) = temp.keep().map_err(|error| error.error)?;
    drop(file);
    let temp_name = temp_path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing temp name"))?;

    // Same backup-first rotation protocol as the Node runtime; every mutation
    // goes through owned, no-follow primitives pinned to the parent directory
    // so a leaf or directory swapped mid-rotation fails closed instead of
    // redirecting a rename or unlink.
    //
    // A non-regular leaf at the journal location (a planted or legacy link)
    // can never be valid journal content. Unlinking it up front preserves the
    // Node-runtime behavior of replacing it with a regular file, and the
    // unlink itself is content-safe by construction.
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.file_type().is_file() {
            deltamod_tools_runtime::remove_owned_leaf(parent, Path::new(name))
                .map_err(|error| io::Error::other(error.to_string()))?;
        }
    }
    if !json_object_exists(path)? && json_object_exists(&backup)? {
        owned_json_rename(parent, backup_name, name)?;
        sync_json_parent(path)?;
    }

    if !json_object_exists(path)? {
        if let Err(error) = owned_json_rename(parent, temp_name, name) {
            let _ = owned_json_remove(parent, temp_name);
            return Err(error);
        }
        if let Err(error) = sync_json_parent(path) {
            let _ = owned_json_remove(parent, name);
            return Err(error);
        }
        return Ok(());
    }

    if json_object_exists(&backup)? {
        owned_json_remove(parent, backup_name)?;
    }
    owned_json_rename(parent, name, backup_name)?;
    if let Err(error) = sync_json_parent(path) {
        let _ = owned_json_rename(parent, backup_name, name);
        let _ = owned_json_remove(parent, temp_name);
        return Err(error);
    }
    if let Err(error) = owned_json_rename(parent, temp_name, name) {
        let _ = owned_json_rename(parent, backup_name, name);
        let _ = owned_json_remove(parent, temp_name);
        return Err(error);
    }

    if sync_json_parent(path).is_ok() {
        let _ = owned_json_remove(parent, backup_name);
        let _ = sync_json_parent(path);
    }
    Ok(())
}
fn new_journal() -> Journal {
    Journal {
        schema_version: 1,
        transaction_id: format!(
            "{}-{}",
            now_millis(),
            std::process::id() as u64 + TRANSACTION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ),
        state: "patching".into(),
        started_at: Some(now_iso8601()),
        completed_at: None,
        operations: vec![],
    }
}

fn now_iso8601() -> String {
    iso8601_millis_utc(now_millis())
}

fn iso8601_millis_utc(milliseconds: u128) -> String {
    let milliseconds = i64::try_from(milliseconds).unwrap_or(i64::MAX);
    let seconds = milliseconds.div_euclid(1_000);
    let millis = milliseconds.rem_euclid(1_000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(any(unix, windows))]
fn lifecycle_installation_id(game_root: &Path, _platform: PatchPlatform) -> String {
    #[cfg(windows)]
    {
        let identity = game_root.to_string_lossy().to_lowercase().into_bytes();
        format!("game-{}", &sha2_digest(&identity)[..32])
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let canonical = fs::canonicalize(game_root).unwrap_or_else(|_| game_root.to_owned());
        let metadata = fs::metadata(&canonical).ok();
        unix_installation_id(
            &canonical,
            metadata
                .as_ref()
                .filter(|_| _platform != PatchPlatform::Darwin)
                .map(|metadata| metadata.dev()),
            metadata.as_ref().map(|metadata| metadata.ino()),
        )
    }
}

#[cfg(unix)]
fn unix_installation_id(canonical: &Path, device: Option<u64>, inode: Option<u64>) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let mut bytes = canonical.as_os_str().as_bytes().to_vec();
    if let Some(device) = device {
        bytes.extend_from_slice(&device.to_le_bytes());
    }
    if let Some(inode) = inode {
        bytes.extend_from_slice(&inode.to_le_bytes());
    }
    format!("game-{}", &sha2_digest(&bytes)[..32])
}

#[cfg(any(unix, windows))]
fn lifecycle_path_key(path: &str, platform: PatchPlatform) -> String {
    let normalized = path.replace('\\', "/");
    if platform == PatchPlatform::Win32 {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

#[cfg(any(unix, windows))]
fn local_patch_provider() -> Result<ProviderRef, Error> {
    ProviderRef::new(
        ProviderId::parse("local").map_err(|error| Error::Transaction(error.to_string()))?,
        ProviderItemKind::LocalArchive,
        ProviderResourceId::parse("active-patch-set")
            .map_err(|error| Error::Transaction(error.to_string()))?,
        None,
        None,
        ProviderArtifactKind::Unknown,
        None,
        None,
    )
    .map_err(|error| Error::Transaction(error.to_string()))
}

#[cfg(any(unix, windows))]
fn lifecycle_restore_operation_id(operation_id: &str) -> String {
    format!(
        "patch-restore-{}",
        &sha2_digest(operation_id.as_bytes())[..32]
    )
}

#[cfg(any(unix, windows))]
fn lifecycle_identity(operation_id: &str, phase: &str) -> ExecutionIdentity {
    ExecutionIdentity {
        owner_instance_id: format!("tauri-{}", std::process::id()),
        lease_id: format!("{operation_id}-{phase}-lease"),
        recovery_generation_id: format!("{operation_id}-{phase}-generation"),
        now_ms: u64::try_from(now_millis()).unwrap_or(u64::MAX),
        lease_ttl_ms: 5 * 60 * 1_000,
    }
}

#[cfg(any(unix, windows))]
fn require_lifecycle_success(outcome: LifecycleOutcome) -> Result<(), Error> {
    match outcome {
        LifecycleOutcome::Succeeded { .. } => Ok(()),
        LifecycleOutcome::Existing { operation } => {
            if operation.state == OperationState::Succeeded {
                Ok(())
            } else {
                Err(Error::Transaction(
                    operation
                        .error
                        .as_ref()
                        .map_or(
                            match operation.state {
                                OperationState::Queued
                                | OperationState::Running
                                | OperationState::Cancelling => "installation_busy",
                                OperationState::RecoveryRequired | OperationState::Recovered => {
                                    "recovery_required"
                                }
                                OperationState::Cancelled => "cancelled",
                                OperationState::Failed | OperationState::Succeeded => "internal",
                            },
                            |error| error.code.as_str(),
                        )
                        .into(),
                ))
            }
        }
        LifecycleOutcome::Busy { error, .. }
        | LifecycleOutcome::Rejected { error, .. }
        | LifecycleOutcome::RecoveryRequired { error, .. } => {
            Err(Error::Transaction(error.code.as_str().into()))
        }
    }
}
fn percent(completed: usize, total: usize) -> f64 {
    if total == 0 {
        100.0
    } else {
        (completed as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    }
}
fn progress_event(
    id: &str,
    phase: &str,
    completed: usize,
    total: usize,
    item: Option<String>,
    log: Option<String>,
) -> Progress {
    Progress {
        operation_id: id.into(),
        phase: phase.into(),
        completed,
        total,
        current_item: item,
        log,
        percent: Some(percent(completed, total)),
    }
}
fn check_cancel(cancelled: &impl Fn() -> bool) -> Result<(), Error> {
    if cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
