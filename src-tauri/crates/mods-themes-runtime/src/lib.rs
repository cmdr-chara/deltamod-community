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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeJson {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub built_in: bool,
    pub icon: Option<String>,
    pub music: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub soul_color: Option<String>,
}
#[derive(Clone)]
pub struct ThemeService {
    runtime: Runtime,
}
impl ThemeService {
    fn active_path(&self) -> PathBuf {
        self.runtime
            .inner
            .config
            .data_root
            .join("active-theme.json")
    }
    pub fn list(&self) -> Result<Vec<ThemeJson>> {
        let root = &self.runtime.inner.config.themes_root;
        ensure_safe_dir(root)?;
        let mut out = Vec::new();
        for e in fs::read_dir(root).map_err(|e| io_at(root, e))? {
            let e = e.map_err(|e| io_at(root, e))?;
            let p = e.path();
            let m = fs::symlink_metadata(&p).map_err(|x| io_at(&p, x))?;
            if !m.is_dir() || m.file_type().is_symlink() {
                continue;
            }
            let f = p.join("theme.json");
            if f.is_file() {
                out.push(read_json(&f)?)
            }
        }
        out.sort_by(|a: &ThemeJson, b| a.id.cmp(&b.id));
        Ok(out)
    }
    pub fn get(&self, id: &str) -> Result<ThemeJson> {
        let id = domain::ThemeId::new(id)?;
        let p = safe_entry(&self.runtime.inner.config.themes_root, id.as_str())?.join("theme.json");
        read_json(&p)
    }
    pub fn set_active(&self, id: &str) -> Result<ThemeJson> {
        let id = domain::ThemeId::new(id)?;
        let theme = self.get(id.as_str())?;
        atomic_json(&self.active_path(), &json!({"id":id.as_str()}))?;
        self.runtime
            .emit(EventIntent::ActiveThemeChanged { id: id.to_string() });
        Ok(theme)
    }
    pub fn active(&self) -> Result<ThemeJson> {
        let id: Value = read_json(&self.active_path())?;
        self.get(
            id.get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RuntimeError::Invalid("active theme state".into()))?,
        )
    }
    pub fn rename(&self, id: &str, name: &str, description: &str) -> Result<ThemeJson> {
        if description.chars().count() > 500 || description.chars().any(|value| value == '\0') {
            return Err(RuntimeError::Invalid("theme description".into()));
        }
        let mut t = self.get(id)?;
        let tid = domain::ThemeId::new(id)?;
        let tr = domain::ThemeRecord {
            id: tid.clone(),
            name: t.name.clone(),
            built_in: t.built_in,
            icon: None,
            music: None,
        };
        domain::reject_builtin_mutation(&tr)?;
        let import = domain::ThemeImport {
            id: tid,
            name: name.to_string(),
            files: Vec::new(),
        };
        domain::validate_theme_import(&import)?;
        t.name = name.to_string();
        t.description = Some(description.to_string());
        let p = safe_entry(&self.runtime.inner.config.themes_root, id)?.join("theme.json");
        atomic_json(&p, &t)?;
        self.runtime.emit(EventIntent::ThemesChanged);
        Ok(t)
    }
    pub fn delete(&self, id: &str) -> Result<()> {
        let t = self.get(id)?;
        let tid = domain::ThemeId::new(id)?;
        let tr = domain::ThemeRecord {
            id: tid.clone(),
            name: t.name,
            built_in: t.built_in,
            icon: None,
            music: None,
        };
        domain::reject_builtin_mutation(&tr)?;
        let active = self.active().ok();
        let available = self
            .list()?
            .into_iter()
            .map(|x| domain::ThemeId::new(&x.id))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if active.as_ref().is_some_and(|x| x.id == id) {
            let fallback = domain::active_deletion_fallback(
                &tid,
                &tid,
                &available,
                &domain::ThemeId::new(&self.runtime.inner.config.default_theme)?,
            )?;
            self.set_active(fallback.as_str())?;
        }
        let p = safe_entry(&self.runtime.inner.config.themes_root, id)?;
        remove_owned_directory(&self.runtime.inner.config.themes_root, &p)?;
        self.runtime.emit(EventIntent::ThemesChanged);
        Ok(())
    }

    pub fn import(
        &self,
        theme: ThemeJson,
        assets: Vec<domain::AssetInput>,
        validator: &dyn ThemeAssetValidator,
    ) -> Result<()> {
        let id = domain::ThemeId::new(&theme.id)?;
        let import = domain::ThemeImport {
            id: id.clone(),
            name: theme.name.clone(),
            files: assets.clone(),
        };
        domain::validate_theme_import(&import)?;
        validator.validate_assets(&assets)?;
        self.runtime.transaction(|rt| {
            let root = &rt.inner.config.themes_root;
            let final_dir = child(root, id.as_str())?;
            if final_dir.exists() {
                return Err(RuntimeError::Invalid("theme already exists".into()));
            }
            let staging = rt
                .inner
                .config
                .data_root
                .join("staging")
                .join(format!("theme-{}", id));
            if staging.exists() {
                remove_owned_directory(&rt.inner.config.data_root, &staging)?;
            }
            fs::create_dir_all(&staging).map_err(|e| io_at(&staging, e))?;
            for asset in assets {
                let destination = child(&staging, &asset.name)?;
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|e| io_at(parent, e))?;
                }
                fs::write(&destination, asset.bytes).map_err(|e| io_at(&destination, e))?;
            }
            atomic_json(&staging.join("theme.json"), &theme)?;
            rename_theme_tree(&staging, &final_dir)?;
            rt.emit(EventIntent::ThemesChanged);
            Ok(())
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PreferenceData {
    #[serde(default)]
    pub unique_flags: BTreeMap<String, bool>,
}
#[derive(Clone)]
pub struct PreferenceService {
    runtime: Runtime,
}
impl PreferenceService {
    fn path(&self) -> PathBuf {
        self.runtime.inner.config.data_root.join("preferences.json")
    }
    pub fn get(&self, name: &str) -> Result<bool> {
        validate_flag(name)?;
        Ok(read_optional::<PreferenceData>(&self.path())?
            .unique_flags
            .get(name)
            .copied()
            .unwrap_or(false))
    }
    pub fn set(&self, name: &str, value: bool) -> Result<bool> {
        validate_flag(name)?;
        self.runtime.transaction(|rt| {
            let mut p = read_optional::<PreferenceData>(&rt.preferences().path())?;
            p.unique_flags.insert(name.to_string(), value);
            atomic_json(&rt.preferences().path(), &p)?;
            rt.emit(EventIntent::PreferencesChanged);
            Ok(value)
        })
    }
}
fn validate_flag(s: &str) -> Result<()> {
    if (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && s.as_bytes()[0].is_ascii_uppercase()
    {
        Ok(())
    } else {
        Err(RuntimeError::Invalid("invalid preference flag".into()))
    }
}
fn read_optional<T: Default + for<'de> Deserialize<'de>>(p: &Path) -> Result<T> {
    read_json_or_default(p, T::default)
}

#[derive(Clone)]
pub struct SharedService {
    runtime: Runtime,
}
impl SharedService {
    pub fn get(&self) -> Result<Value> {
        let p = self.runtime.inner.config.data_root.join("shared.json");
        read_json_or_default(&p, || json!([]))
    }
    pub fn set(&self, value: Value) -> Result<()> {
        let p = self.runtime.inner.config.data_root.join("shared.json");
        self.runtime.transaction(|rt| {
            let vars: Vec<WireSharedVariable> = serde_json::from_value(value.clone())
                .map_err(|e| RuntimeError::Invalid(e.to_string()))?;
            let vars = vars
                .into_iter()
                .map(WireSharedVariable::domain)
                .collect::<Result<Vec<_>>>()?;
            domain::validate_shared_variables(&vars)?;
            atomic_json(&p, &value)?;
            rt.emit(EventIntent::SharedChanged);
            Ok(())
        })
    }
}
#[derive(Deserialize)]
struct WireSharedVariable {
    name: String,
    kind: String,
    value: String,
}
impl WireSharedVariable {
    fn domain(self) -> Result<domain::SharedVariable> {
        let kind = match self.kind.as_str() {
            "text" | "Text" => domain::VariableType::Text,
            "integer" | "Integer" => domain::VariableType::Integer,
            "boolean" | "Boolean" => domain::VariableType::Boolean,
            "color" | "Color" => domain::VariableType::Color,
            "asset" | "Asset" => domain::VariableType::Asset,
            _ => return Err(RuntimeError::Invalid("invalid shared variable type".into())),
        };
        Ok(domain::SharedVariable {
            name: self.name,
            kind,
            value: self.value,
        })
    }
}
#[derive(Clone)]
pub struct SponsorService {
    runtime: Runtime,
}
impl SponsorService {
    pub fn list(&self) -> Result<Value> {
        let p = self.runtime.inner.config.data_root.join("sponsors.json");
        read_json_or_default(&p, || json!([]))
    }
    pub fn set(&self, value: Value) -> Result<()> {
        let p = self.runtime.inner.config.data_root.join("sponsors.json");
        let list: Vec<WireSponsor> = serde_json::from_value(value.clone())
            .map_err(|e| RuntimeError::Invalid(e.to_string()))?;
        for s in list {
            domain::validate_sponsor_manifest(&s.domain()?)?
        }
        atomic_json(&p, &value)?;
        self.runtime.emit(EventIntent::SponsorsChanged);
        Ok(())
    }
}
#[derive(Deserialize)]
struct WireSponsor {
    id: String,
    display_name: String,
    root: Option<String>,
}
impl WireSponsor {
    fn domain(&self) -> Result<domain::SponsorManifest> {
        Ok(domain::SponsorManifest {
            id: domain::SponsorId::new(&self.id)?,
            display_name: self.display_name.clone(),
            root: self
                .root
                .as_deref()
                .map(domain::AssetRef::new)
                .transpose()?,
        })
    }
}

pub trait ArchiveAssetValidator: Send + Sync {
    fn validate_archive(&self, source: &Path) -> Result<()>;
}
pub trait ThemeAssetValidator: Send + Sync {
    fn validate_assets(&self, assets: &[domain::AssetInput]) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    fn rt() -> Runtime {
        let d = tempdir().unwrap();
        let base = d.keep();
        Runtime::open(RuntimeConfig::new(
            base.join("data"),
            base.join("mods"),
            base.join("themes"),
            "base",
        ))
        .unwrap()
    }
    #[test]
    fn prefs_are_atomic_and_legacy_shaped() {
        let r = rt();
        assert!(!r.preferences().get("AUDIO").unwrap());
        assert!(r.preferences().set("AUDIO", true).unwrap());
        assert!(r.preferences().get("AUDIO").unwrap());
        assert!(r.preferences().get("audio").is_err())
    }
    #[test]
    fn mod_operations_use_manifests() {
        let r = rt();
        let p = r.inner.config.mods_root.join("folder");
        fs::create_dir_all(&p).unwrap();
        fs::write(
            p.join("manifest.json"),
            r#"{"uid":"mod-a","name":"A","variants":[{"id":"default","label":"Default"}]}"#,
        )
        .unwrap();
        assert_eq!(r.mods().count().unwrap(), 1);
        r.mods().toggle("mod-a", true).unwrap();
        r.mods().set_variant("mod-a", "default").unwrap();
        r.mods().remove("mod-a").unwrap();
        assert_eq!(r.mods().count().unwrap(), 0)
    }

    #[test]
    fn mod_variant_projection_preserves_both_contracts_and_saved_selection() {
        let r = rt();
        let folder = r.inner.config.mods_root.join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join("manifest.json"),
            r#"{"uid":"mod-a","name":"A","variants":[{"id":"default","label":"Default"},{"id":"alternate","label":"Alternate"}]}"#,
        )
        .unwrap();
        assert_eq!(
            r.mods().list_json().unwrap()[0]["_selectedVariant"],
            Value::Null
        );
        r.mods().set_variant("mod-a", "alternate").unwrap();

        let reopened = Runtime::open(r.inner.config.clone()).unwrap();
        let list = reopened.mods().list_json().unwrap();
        assert_eq!(list[0]["uid"], json!("mod-a"));
        assert_eq!(list[0]["folder"], json!("folder"));
        assert_eq!(list[0]["_selectedVariant"], json!("alternate"));
        assert_eq!(
            list[0]["variants"][1],
            json!({"id":"alternate","label":"Alternate","filename":"alternate","name":"Alternate"})
        );
    }
    #[test]
    fn legacy_removal_requires_marker_and_folder_name() {
        let r = rt();
        let unmarked = r.inner.config.mods_root.join("unmarked");
        fs::create_dir_all(&unmarked).unwrap();
        assert!(!r.mods().remove_legacy_folder("unmarked").unwrap());
        assert!(unmarked.exists());

        let marked = r.inner.config.mods_root.join("marked");
        fs::create_dir_all(&marked).unwrap();
        fs::write(marked.join("__deltaID.json"), b"{}").unwrap();
        assert!(r.mods().remove_legacy_folder("marked").unwrap());
        assert!(!marked.exists());
        assert!(r.mods().remove_legacy_folder("../outside").is_err());
    }
    #[cfg(unix)]
    #[test]
    fn broken_optional_state_link_is_not_treated_as_empty() {
        let r = rt();
        let missing = r.inner.config.data_root.join("missing-target.json");
        let linked = r.inner.config.data_root.join("shared.json");
        std::os::unix::fs::symlink(&missing, &linked).unwrap();
        assert!(r.shared().get().is_err());
    }

    struct ValidArchive;
    impl ArchiveAssetValidator for ValidArchive {
        fn validate_archive(&self, _: &Path) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn staged_archives_are_copied_verified_and_replace_prior_staging() {
        let r = rt();
        let input = tempdir().unwrap();
        let archive = input.path().join("sample.modarchive");
        fs::write(&archive, b"first").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&archive, fs::Permissions::from_mode(0o4755)).unwrap();
        }
        let staged = r.mods().stage_archive(&archive, &ValidArchive).unwrap();
        assert_eq!(fs::read(&staged).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&staged).unwrap().permissions().mode() & 0o7000,
                0
            );
        }

        fs::write(&archive, b"second").unwrap();
        let staged = r.mods().stage_archive(&archive, &ValidArchive).unwrap();
        assert_eq!(fs::read(&staged).unwrap(), b"second");
    }

    #[cfg(unix)]
    #[test]
    fn staging_rejects_linked_archives() {
        let r = rt();
        let input = tempdir().unwrap();
        let original = input.path().join("original.modarchive");
        let hardlinked = input.path().join("hardlinked.modarchive");
        let symlinked = input.path().join("symlinked.modarchive");
        fs::write(&original, b"archive").unwrap();
        fs::hard_link(&original, &hardlinked).unwrap();
        std::os::unix::fs::symlink(&original, &symlinked).unwrap();

        assert!(r.mods().stage_archive(&hardlinked, &ValidArchive).is_err());
        assert!(r.mods().stage_archive(&symlinked, &ValidArchive).is_err());
        let staging = r.inner.config.data_root.join("staging/mod-import");
        assert!(!staging.join("hardlinked.modarchive").exists());
        assert!(!staging.join("symlinked.modarchive").exists());
    }

    #[test]
    fn symlink_is_rejected() {
        let r = rt();
        let outside = tempdir().unwrap();
        let link = r.inner.config.themes_root.join("x");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(outside.path(), &link).is_err() {
            return;
        }
        assert!(r.themes().list().is_ok());
        assert!(r.themes().get("x").is_err())
    }

    #[test]
    fn theme_publish_never_overwrites_a_collision() {
        let root = tempdir().unwrap();
        let base = root.path();
        let staging = base.join("data/staging/theme-x");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("theme.json"), b"{}").unwrap();
        let final_dir = base.join("themes/x");
        fs::create_dir_all(&final_dir).unwrap();
        fs::write(final_dir.join("preserved"), b"preserved").unwrap();

        assert!(rename_theme_tree(&staging, &final_dir).is_err());
        assert_eq!(fs::read(final_dir.join("preserved")).unwrap(), b"preserved");
        assert!(staging.join("theme.json").exists());

        let target = base.join("themes/y");
        rename_theme_tree(&staging, &target).unwrap();
        assert!(!staging.exists());
        assert_eq!(fs::read(target.join("theme.json")).unwrap(), b"{}");
    }
}
