#![forbid(unsafe_code)]

use deltamod_mods_themes_domain as domain;
use deltamod_storage_domain::StorageError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, RuntimeError>;

const MAX_STAGED_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("path is outside managed root: {0}")]
    OutsideRoot(PathBuf),
    #[error("unsafe filesystem entry: {0}")]
    UnsafePath(PathBuf),
    #[error("not found: {0}")]
    NotFound(PathBuf),
    #[error("filesystem error at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("invalid JSON at {path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("domain validation failed: {0}")]
    Domain(String),
    #[error("archive operation is unavailable: {0}")]
    Archive(String),
}

impl From<domain::DomainError> for RuntimeError {
    fn from(e: domain::DomainError) -> Self {
        Self::Domain(e.0)
    }
}
fn io_at(path: &Path, source: io::Error) -> RuntimeError {
    RuntimeError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn storage_at(path: &Path, error: StorageError) -> RuntimeError {
    match error {
        StorageError::Io(source) => io_at(path, source),
        StorageError::Json(source) => RuntimeError::Json {
            path: path.to_path_buf(),
            source,
        },
        other => RuntimeError::Invalid(format!(
            "storage operation failed at {}: {other}",
            path.display()
        )),
    }
}

fn secure_copy_at(path: &Path, error: deltamod_tools_runtime::SecurePathError) -> RuntimeError {
    match error {
        deltamod_tools_runtime::SecurePathError::Io(source) => io_at(path, source),
        deltamod_tools_runtime::SecurePathError::Unsupported => {
            RuntimeError::Archive("verified archive copies are unsupported".into())
        }
        _ => RuntimeError::UnsafePath(path.to_path_buf()),
    }
}

fn secure_replace_at(path: &Path, error: deltamod_tools_runtime::SecurePathError) -> RuntimeError {
    match error {
        deltamod_tools_runtime::SecurePathError::Io(source) => io_at(path, source),
        deltamod_tools_runtime::SecurePathError::Unsupported => {
            RuntimeError::Archive("atomic archive replacement is unsupported".into())
        }
        _ => RuntimeError::UnsafePath(path.to_path_buf()),
    }
}

fn secure_publish_at(path: &Path, error: deltamod_tools_runtime::SecurePathError) -> RuntimeError {
    match error {
        deltamod_tools_runtime::SecurePathError::Io(source) => io_at(path, source),
        deltamod_tools_runtime::SecurePathError::Unsupported => {
            RuntimeError::Invalid("atomic theme publication is unsupported".into())
        }
        _ => RuntimeError::UnsafePath(path.to_path_buf()),
    }
}

/// Publish a staged theme tree without overwriting a destination that appears
/// after the preflight check. The staging and destination roots are siblings
/// inside the application data root, so the deepest shared ancestor is pinned
/// for the no-overwrite rename.
fn rename_theme_tree(staging: &Path, final_dir: &Path) -> Result<()> {
    let root = staging
        .ancestors()
        .find(|ancestor| final_dir.starts_with(ancestor))
        .ok_or_else(|| RuntimeError::Invalid("theme paths share no ancestor".into()))?;
    let from = staging
        .strip_prefix(root)
        .map_err(|_| RuntimeError::Invalid("theme staging escaped its root".into()))?;
    let to = final_dir
        .strip_prefix(root)
        .map_err(|_| RuntimeError::Invalid("theme destination escaped its root".into()))?;
    deltamod_tools_runtime::rename_owned_tree(root, from, to)
        .map_err(|error| secure_publish_at(final_dir, error))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EventIntent {
    ModsChanged,
    ModStateChanged { uid: String },
    ThemesChanged,
    ActiveThemeChanged { id: String },
    PreferencesChanged,
    SharedChanged,
    SponsorsChanged,
}

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub data_root: PathBuf,
    pub mods_root: PathBuf,
    pub themes_root: PathBuf,
    pub default_theme: String,
}
impl RuntimeConfig {
    pub fn new(
        data_root: impl Into<PathBuf>,
        mods_root: impl Into<PathBuf>,
        themes_root: impl Into<PathBuf>,
        default_theme: impl Into<String>,
    ) -> Self {
        Self {
            data_root: data_root.into(),
            mods_root: mods_root.into(),
            themes_root: themes_root.into(),
            default_theme: default_theme.into(),
        }
    }
}

#[derive(Clone)]
pub struct Runtime {
    inner: Arc<Inner>,
}
struct Inner {
    config: RuntimeConfig,
    lock: Mutex<()>,
    events: Mutex<Vec<EventIntent>>,
}
impl Runtime {
    pub fn open(config: RuntimeConfig) -> Result<Self> {
        for root in [&config.data_root, &config.mods_root, &config.themes_root] {
            fs::create_dir_all(root).map_err(|e| io_at(root, e))?;
            ensure_safe_dir(root)?;
        }
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                lock: Mutex::new(()),
                events: Mutex::new(Vec::new()),
            }),
        })
    }
    pub fn mods(&self) -> ModService {
        ModService {
            runtime: self.clone(),
        }
    }
    pub fn themes(&self) -> ThemeService {
        ThemeService {
            runtime: self.clone(),
        }
    }
    pub fn preferences(&self) -> PreferenceService {
        PreferenceService {
            runtime: self.clone(),
        }
    }
    pub fn shared(&self) -> SharedService {
        SharedService {
            runtime: self.clone(),
        }
    }
    pub fn sponsors(&self) -> SponsorService {
        SponsorService {
            runtime: self.clone(),
        }
    }
    pub fn drain_events(&self) -> Vec<EventIntent> {
        self.inner
            .events
            .lock()
            .map(|mut e| std::mem::take(&mut *e))
            .unwrap_or_default()
    }
    fn emit(&self, event: EventIntent) {
        if let Ok(mut events) = self.inner.events.lock() {
            events.push(event);
        }
    }
    fn transaction<T>(&self, f: impl FnOnce(&Runtime) -> Result<T>) -> Result<T> {
        let _guard = self
            .inner
            .lock
            .lock()
            .map_err(|_| RuntimeError::Invalid("mutation lock poisoned".into()))?;
        f(self)
    }
}

fn ensure_safe_dir(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path).map_err(|e| io_at(path, e))?;
    if !m.is_dir() || m.file_type().is_symlink() {
        return Err(RuntimeError::UnsafePath(path.to_path_buf()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(RuntimeError::UnsafePath(path.to_path_buf()));
        }
    }
    Ok(())
}
fn child(root: &Path, name: &str) -> Result<PathBuf> {
    let p = root.join(name);
    if !p.starts_with(root) || p == root {
        return Err(RuntimeError::OutsideRoot(p));
    }
    Ok(p)
}
fn safe_entry(root: &Path, name: &str) -> Result<PathBuf> {
    let p = child(root, name)?;
    let m = fs::symlink_metadata(&p).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            RuntimeError::NotFound(p.clone())
        } else {
            io_at(&p, e)
        }
    })?;
    if m.file_type().is_symlink() {
        return Err(RuntimeError::UnsafePath(p));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(RuntimeError::UnsafePath(p));
        }
    }
    Ok(p)
}

fn remove_owned_directory(root: &Path, path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| RuntimeError::OutsideRoot(path.to_path_buf()))?;
    deltamod_tools_runtime::remove_owned_tree(root, relative)
        .map_err(|error| secure_copy_at(path, error))
}

fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| RuntimeError::Invalid("JSON path has no parent".into()))?;
    ensure_safe_dir(parent)?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| RuntimeError::Json {
        path: path.to_path_buf(),
        source: e,
    })?;
    deltamod_storage_domain::atomic_write_bytes(path, &bytes, false)
        .map_err(|e| storage_at(path, e))
}
fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    deltamod_storage_domain::load_strict_json(path).map_err(|e| storage_at(path, e))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModManifest {
    uid: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    variants: Vec<ManifestVariant>,
    #[serde(default, rename = "neededFiles")]
    needed_files: Option<Value>,
}
#[derive(Clone, Debug, Deserialize)]
struct ManifestVariant {
    id: String,
    #[serde(default)]
    label: String,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(Deserialize)]
struct EnabledState {
    enabled: Vec<String>,
    #[serde(default)]
    selected_variants: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct ModService {
    runtime: Runtime,
}
impl ModService {
    fn state_path(&self) -> PathBuf {
        self.runtime.inner.config.data_root.join("mods-state.json")
    }
    pub fn list_json(&self) -> Result<Value> {
        let records = self.list()?;
        let root = self.runtime.inner.config.mods_root.clone();
        let selected = read_optional_state(&self.state_path())?.selected_variants;
        Ok(Value::Array(records.into_iter().map(|m| {
            let selected_variant = selected.get(m.uid.as_str()).filter(|selected| {
                m.variants.iter().any(|variant| variant.id.as_str() == selected.as_str())
            });
            json!({
                "uid": m.uid.to_string(), "folder": m.folder.to_string(), "name": m.name,
                "variants": m.variants.into_iter().map(|v| json!({
                    "id": v.id.to_string(), "label": v.label,
                    "filename": v.id.to_string(), "name": v.label
                })).collect::<Vec<_>>(),
                "_selectedVariant": selected_variant,
                "_neededFiles": read_json::<ModManifest>(&root.join(m.folder.as_str()).join("manifest.json"))
                    .ok().and_then(|manifest| manifest.needed_files)
            })
        }).collect()))
    }
    pub fn list(&self) -> Result<Vec<domain::ModRecord>> {
        let root = &self.runtime.inner.config.mods_root;
        ensure_safe_dir(root)?;
        let mut out = Vec::new();
        for entry in fs::read_dir(root).map_err(|e| io_at(root, e))? {
            let entry = entry.map_err(|e| io_at(root, e))?;
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let m = fs::symlink_metadata(&p).map_err(|e| io_at(&p, e))?;
            if !m.is_dir() || m.file_type().is_symlink() {
                continue;
            }
            let manifest_path = p.join("manifest.json");
            if let Ok(manifest) = read_json::<ModManifest>(&manifest_path) {
                let uid = domain::ModUid::new(&manifest.uid)?;
                let folder = domain::ModFolderId::new(&name)?;
                let variants = manifest
                    .variants
                    .into_iter()
                    .map(|v| {
                        Ok(domain::ModVariant {
                            id: domain::VariantId::new(&v.id)?,
                            label: v.label,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                domain::validate_declared_variants(&variants, None)?;
                out.push(domain::ModRecord {
                    uid,
                    folder,
                    name: manifest.name,
                    variants,
                });
            }
        }
        out.sort_by(|a, b| a.uid.cmp(&b.uid));
        Ok(out)
    }
    pub fn count(&self) -> Result<usize> {
        Ok(self.list()?.len())
    }
    pub fn state(&self) -> Result<domain::ModListState> {
        let mods = self.list()?;
        let enabled = read_optional_state(&self.state_path())?
            .enabled
            .into_iter()
            .filter_map(|s| domain::ModUid::new(&s).ok())
            .collect();
        Ok(domain::ModListState { mods, enabled })
    }
    pub fn toggle(&self, uid: &str, enabled: bool) -> Result<domain::ModListState> {
        let uid = domain::ModUid::new(uid)?;
        self.runtime.transaction(|rt| {
            let mut state = read_optional_state(&rt.mods().state_path())?;
            if enabled {
                if !state.enabled.iter().any(|v| v == uid.as_str()) {
                    state.enabled.push(uid.to_string());
                }
            } else {
                state.enabled.retain(|v| v != uid.as_str());
            }
            state.enabled = domain::normalize_enabled(
                &state
                    .enabled
                    .iter()
                    .filter_map(|v| domain::ModUid::new(v).ok())
                    .collect::<Vec<_>>(),
            )
            .into_iter()
            .map(|v| v.to_string())
            .collect();
            atomic_json(&rt.mods().state_path(), &state)?;
            rt.emit(EventIntent::ModStateChanged {
                uid: uid.to_string(),
            });
            rt.mods().state()
        })
    }
    pub fn set_variant(&self, uid: &str, variant: &str) -> Result<()> {
        let uid = domain::ModUid::new(uid)?;
        let variant = domain::VariantId::new(variant)?;
        self.runtime.transaction(|rt| {
            let records = rt.mods().list()?;
            let m = records
                .iter()
                .find(|m| m.uid == uid)
                .ok_or_else(|| RuntimeError::NotFound(uid.to_string().into()))?;
            domain::validate_declared_variants(&m.variants, Some(&variant))?;
            let mut state = read_optional_state(&rt.mods().state_path())?;
            state
                .selected_variants
                .insert(uid.to_string(), variant.to_string());
            atomic_json(&rt.mods().state_path(), &state)?;
            rt.emit(EventIntent::ModStateChanged {
                uid: uid.to_string(),
            });
            Ok(())
        })
    }
    pub fn remove(&self, uid: &str) -> Result<()> {
        let uid = domain::ModUid::new(uid)?;
        self.runtime.transaction(|rt| {
            let m = rt
                .mods()
                .list()?
                .into_iter()
                .find(|m| m.uid == uid)
                .ok_or_else(|| RuntimeError::NotFound(uid.to_string().into()))?;
            let path = domain::plan_mod_deletion(&rt.inner.config.mods_root, &m.folder)?.path();
            safe_entry(&rt.inner.config.mods_root, m.folder.as_str())?;
            remove_owned_directory(&rt.inner.config.mods_root, &path)?;
            let mut state = read_optional_state(&rt.mods().state_path())?;
            state.enabled.retain(|v| v != uid.as_str());
            state.selected_variants.remove(uid.as_str());
            atomic_json(&rt.mods().state_path(), &state)?;
            rt.emit(EventIntent::ModsChanged);
            Ok(())
        })
    }

    /// Legacy `removeMod` accepts the packet folder name and only removes directories
    /// carrying the legacy identity marker.
    pub fn remove_legacy_folder(&self, folder: &str) -> Result<bool> {
        let folder = domain::ModFolderId::new(folder)?;
        self.runtime.transaction(|rt| {
            let root = &rt.inner.config.mods_root;
            let path = match safe_entry(root, folder.as_str()) {
                Ok(path) => path,
                Err(RuntimeError::NotFound(_)) => return Ok(false),
                Err(error) => return Err(error),
            };
            let metadata = fs::symlink_metadata(&path).map_err(|e| io_at(&path, e))?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(RuntimeError::UnsafePath(path));
            }
            let marker = path.join("__deltaID.json");
            let marker_metadata = match fs::symlink_metadata(&marker) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(io_at(&marker, error)),
            };
            if !marker_metadata.is_file() || marker_metadata.file_type().is_symlink() {
                return Ok(false);
            }
            remove_owned_directory(root, &path)?;
            rt.emit(EventIntent::ModsChanged);
            Ok(true)
        })
    }

    /// Validates and stages an archive without pretending to extract it. The integration
    /// owns format-specific extraction, but receives a root-constrained staging path.
    pub fn stage_archive(
        &self,
        source: &Path,
        validator: &dyn ArchiveAssetValidator,
    ) -> Result<PathBuf> {
        let source_metadata = fs::symlink_metadata(source).map_err(|e| io_at(source, e))?;
        if !source_metadata.is_file() || source_metadata.file_type().is_symlink() {
            return Err(RuntimeError::UnsafePath(source.to_path_buf()));
        }
        let source = source.canonicalize().map_err(|e| io_at(source, e))?;
        validator.validate_archive(&source)?;
        let staging = self
            .runtime
            .inner
            .config
            .data_root
            .join("staging")
            .join("mod-import");
        fs::create_dir_all(&staging).map_err(|e| io_at(&staging, e))?;
        ensure_safe_dir(&staging)?;
        let file_name = source
            .file_name()
            .ok_or_else(|| RuntimeError::Invalid("archive has no name".into()))?;
        let destination = staging.join(file_name);
        let source_root = source
            .parent()
            .ok_or_else(|| RuntimeError::Invalid("archive has no parent".into()))?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = staging.join(format!(
            ".{}.copy-{}-{nonce}",
            file_name.to_string_lossy(),
            std::process::id()
        ));
        let temp_name = temp
            .file_name()
            .ok_or_else(|| RuntimeError::Invalid("archive copy has no name".into()))?
            .to_os_string();
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| io_at(&temp, e))?;
        let copy_result = deltamod_tools_runtime::copy_relative_regular_file_to_open_file_verified(
            source_root,
            Path::new(file_name),
            &mut output,
            MAX_STAGED_ARCHIVE_BYTES,
        )
        .map_err(|e| secure_copy_at(&source, e));
        drop(output);
        if let Err(error) = copy_result {
            let _ = deltamod_tools_runtime::remove_owned_file(&staging, Path::new(&temp_name));
            return Err(error);
        }
        let destination_name = destination
            .file_name()
            .ok_or_else(|| RuntimeError::Invalid("archive destination has no name".into()))?
            .to_os_string();
        if let Err(error) = deltamod_tools_runtime::rename_owned_file_replace(
            &staging,
            Path::new(&temp_name),
            Path::new(&destination_name),
        ) {
            let _ = deltamod_tools_runtime::remove_owned_file(&staging, Path::new(&temp_name));
            return Err(secure_replace_at(&destination, error));
        }
        #[cfg(not(windows))]
        fs::File::open(&staging)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| io_at(&staging, e))?;
        Ok(destination)
    }
}
fn storage_not_found(error: &RuntimeError) -> bool {
    matches!(
        error,
        RuntimeError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound
    )
}

fn read_json_or_default<T: for<'de> Deserialize<'de>>(
    path: &Path,
    default: impl FnOnce() -> T,
) -> Result<T> {
    match read_json(path) {
        Ok(value) => Ok(value),
        Err(error) if storage_not_found(&error) => Ok(default()),
        Err(error) => Err(error),
    }
}

fn read_optional_state(path: &Path) -> Result<EnabledState> {
    read_json_or_default(path, || EnabledState {
        enabled: Vec::new(),
        selected_variants: BTreeMap::new(),
    })
}

trait PlanPath {
    fn path(self) -> PathBuf;
}
impl PlanPath for domain::ModPlan {
    fn path(self) -> PathBuf {
        match self {
            domain::ModPlan::DeleteFolder(p) => p,
            domain::ModPlan::RemoveEnabled(_) => PathBuf::new(),
        }
    }
}

mod preferences;
#[cfg(test)]
mod tests;
mod themes;

pub use preferences::{PreferenceData, PreferenceService, SharedService, SponsorService};
pub use themes::{ThemeJson, ThemeService};
pub trait ArchiveAssetValidator: Send + Sync {
    fn validate_archive(&self, source: &Path) -> Result<()>;
}
pub trait ThemeAssetValidator: Send + Sync {
    fn validate_assets(&self, assets: &[domain::AssetInput]) -> Result<()>;
}
