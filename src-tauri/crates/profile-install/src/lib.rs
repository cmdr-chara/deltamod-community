#![forbid(unsafe_code)]
//! Tauri-independent filesystem adapter for profile and installation channels.
//!
//! The adapter owns persistence and transactions. A UI integration only needs to
//! translate channel arguments and forward [`ProgressEvent`] values.

use deltamod_installations_domain::{
    allocate_installation_id, Edition, GamePlatform, Installation, InstallationId,
    InstallationListResponse, InstallationResponse, OperationResponse, OperationState, Ownership,
};
use deltamod_native_core::staged_copy::{
    copy_directory_staged, inspect_source_tree, StagedCopyError,
};
use deltamod_native_core::{patch_plan, patch_transaction};
use deltamod_storage_domain::{
    atomic_write_bytes, atomic_write_json, load_json, parse_legacy_json, InstallationRecord,
    ProfileStore, StorageError,
};
use deltamod_tools_runtime::{
    inspect_directory_identity, read_relative_regular_file, StablePathIdentity,
};
use serde::{Deserialize, Serialize};

mod recovery;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("domain: {0}")]
    Domain(String),
    #[error("copy: {0}")]
    Copy(#[from] StagedCopyError),
    #[error("storage: {0}")]
    Storage(#[from] StorageError),
    #[error("operation {0} is not available")]
    UnknownOperation(u64),
    #[error("operation {0} is already committed")]
    CommittedOperation(u64),
    #[error("operation {0} was cancelled")]
    Cancelled(u64),
    #[error("secure filesystem: {0}")]
    SecurePath(#[from] deltamod_tools_runtime::SecurePathError),
    #[error("journal is invalid: {0}")]
    Journal(String),
    #[error("patch plan: {0}")]
    PatchPlan(#[from] patch_plan::PatchPlanError),
    #[error("patch recovery: {0}")]
    PatchRecovery(#[from] patch_transaction::TransactionError),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ProgressEvent {
    Started {
        operation_id: u64,
        operation: String,
    },
    Phase {
        operation_id: u64,
        phase: String,
        completed: u64,
        total: Option<u64>,
    },
    Warning {
        operation_id: u64,
        message: String,
    },
    Finished {
        operation_id: u64,
        success: bool,
        message: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchPlanInput {
    pub game_root: PathBuf,
    pub platform: PatchPlatformInput,
    #[serde(default)]
    pub patches: Vec<PatchCandidateInput>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PatchPlatformInput {
    Win32,
    Linux,
    Darwin,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchCandidateInput {
    pub patch_type: PatchTypeInput,
    pub patch: String,
    pub to: String,
    pub mapped_target: String,
    pub mod_name: String,
    pub mod_id: String,
    pub mod_root: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PatchTypeInput {
    Override,
    Copy,
    Xdelta,
    #[serde(alias = "g3mPatch")]
    G3mPatch,
    Csx,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PatchPlanResponse {
    pub operation_count: usize,
    pub patch_count: usize,
    pub snapshot_count: usize,
}

pub const MAX_LEGACY_INSTALLATION_INDEX: u32 = 255;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LegacyReimportResponse {
    pub repaired: bool,
    pub operation_id: u64,
    pub destination: PathBuf,
}

pub trait CopyBackend: Send + Sync {
    fn copy(
        &self,
        source: &Path,
        destination: &Path,
        staging: &Path,
        cancelled: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u64, &str) -> Result<(), StagedCopyError>,
        before_commit: &dyn Fn() -> Result<(), StagedCopyError>,
    ) -> Result<(), StagedCopyError>;
}

#[derive(Debug, Default)]
pub struct StagedCopyBackend;
impl CopyBackend for StagedCopyBackend {
    fn copy(
        &self,
        source: &Path,
        destination: &Path,
        staging: &Path,
        cancelled: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u64, &str) -> Result<(), StagedCopyError>,
        before_commit: &dyn Fn() -> Result<(), StagedCopyError>,
    ) -> Result<(), StagedCopyError> {
        let inventory = inspect_source_tree(source)?;
        copy_directory_staged(
            &inventory,
            destination,
            staging,
            3,
            progress,
            before_commit,
            cancelled,
        )
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    installations: Vec<Installation>,
    selected_id: Option<InstallationId>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    operation_id: u64,
    kind: String,
    source: Option<String>,
    destination: Option<String>,
    staging: Option<String>,
    #[serde(default)]
    replacement: Option<String>,
    #[serde(default)]
    backup: Option<String>,
    status: JournalStatus,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum JournalStatus {
    Prepared,
    Committed,
}

#[derive(Debug)]
struct OperationEntry {
    state: OperationState,
    cancel: bool,
}
#[derive(Debug, Default)]
struct Operations {
    next: u64,
    entries: BTreeMap<u64, OperationEntry>,
}

#[derive(Clone)]
pub struct Runtime {
    root: PathBuf,
    root_identity: StablePathIdentity,
    state_path: PathBuf,
    operations: Arc<Mutex<Operations>>,
    copy: Arc<dyn CopyBackend>,
    events: Arc<Mutex<Vec<ProgressEvent>>>,
}

// Every started filesystem operation ends visibly, even when an early error
// must preserve its journal for recovery. Drop never deletes recovery data.
struct OperationCompletion<'a> {
    runtime: &'a Runtime,
    id: u64,
}
impl Drop for OperationCompletion<'_> {
    fn drop(&mut self) {
        let failed = if let Ok(mut operations) = self.runtime.operations.lock() {
            if let Some(entry) = operations.entries.get_mut(&self.id) {
                if matches!(
                    entry.state,
                    OperationState::Running
                        | OperationState::Cancelling
                        | OperationState::Committing
                ) {
                    entry.state = if entry.cancel {
                        OperationState::Cancelled
                    } else {
                        OperationState::Failed
                    };
                }
                entry.state != OperationState::Completed
            } else {
                false
            }
        } else {
            false
        };
        if failed {
            if let Ok(mut events) = self.runtime.events.lock() {
                if !events.iter().any(|event| matches!(event, ProgressEvent::Finished { operation_id, .. } if *operation_id == self.id)) {
                    events.push(ProgressEvent::Finished {
                        operation_id: self.id, success: false,
                        message: Some("Operation did not complete. Retained recovery data has not been discarded.".into()),
                    });
                }
            }
        }
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime").field("root", &self.root).finish()
    }
}

impl Runtime {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, RuntimeError> {
        Self::with_backend(root, Arc::new(StagedCopyBackend))
    }

    pub fn with_backend(
        root: impl Into<PathBuf>,
        copy: Arc<dyn CopyBackend>,
    ) -> Result<Self, RuntimeError> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        // Reject links/reparse points before canonicalizing away the evidence.
        let root_identity = inspect_directory_identity(&root)?;
        let root = fs::canonicalize(root)?;
        let runtime = Self {
            state_path: root.join("installations-adapter.json"),
            root_identity,
            root,
            operations: Arc::new(Mutex::new(Operations::default())),
            copy,
            events: Arc::new(Mutex::new(Vec::new())),
        };
        {
            let _lease = runtime.mutation_lease()?;
            runtime.ensure_owned_directory(&runtime.root.join("installations"))?;
            runtime.ensure_owned_directory(&runtime.root.join(".runtime-journals"))?;
            runtime.recover()?;
        }
        Ok(runtime)
    }

    pub fn events(&self) -> Result<Vec<ProgressEvent>, RuntimeError> {
        Ok(self
            .events
            .lock()
            .map_err(|_| RuntimeError::Journal("event lock poisoned".into()))?
            .clone())
    }
    pub fn clear_events(&self) -> Result<(), RuntimeError> {
        self.events
            .lock()
            .map_err(|_| RuntimeError::Journal("event lock poisoned".into()))?
            .clear();
        Ok(())
    }
    pub fn drain_events(&self) -> Result<Vec<ProgressEvent>, RuntimeError> {
        Ok(self
            .events
            .lock()
            .map_err(|_| RuntimeError::Journal("event lock poisoned".into()))?
            .drain(..)
            .collect())
    }

    pub fn get_official_profile_summary(&self) -> Result<Value, RuntimeError> {
        let path = self.root.join("official-profile.json");
        if path.is_file() {
            return Ok(load_json(&path)?);
        }
        Ok(json!({ "installed": false, "path": Value::Null }))
    }

    /// `source` is the path selected by the host UI; this method never opens a dialog.
    pub fn import_official_profile(
        &self,
        source: &Path,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        self.copy_operation(
            "official-profile-import",
            source,
            &self.root.join("official-profile"),
            None,
        )
    }
    pub fn cancel(&self, id: u64) -> Result<(), RuntimeError> {
        let mut ops = self
            .operations
            .lock()
            .map_err(|_| RuntimeError::Journal("operation lock poisoned".into()))?;
        let op = ops
            .entries
            .get_mut(&id)
            .ok_or(RuntimeError::UnknownOperation(id))?;
        match op.state {
            OperationState::Running => {
                op.cancel = true;
                op.state = OperationState::Cancelling;
                Ok(())
            }
            OperationState::Committing | OperationState::Completed => {
                Err(RuntimeError::CommittedOperation(id))
            }
            _ => Ok(()),
        }
    }

    pub fn list_installations(&self) -> Result<InstallationListResponse, RuntimeError> {
        Ok(self.state()?.into())
    }
    pub fn create_installation(
        &self,
        source: &Path,
        name: String,
        platform: GamePlatform,
        ownership: Ownership,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source = safe_directory(source)?;
        let state = self.state()?;
        let id = allocate_installation_id(
            &source,
            platform,
            &state.installations.iter().map(|x| x.id.clone()).collect(),
        );
        let destination = self.root.join("installations").join(id.0.clone());
        let installation = Installation {
            id,
            name: valid_name(name)?,
            edition: Edition::Original,
            platform,
            source: source.clone(),
            install_path: if ownership == Ownership::LinkedExternal {
                source.clone()
            } else {
                destination.clone()
            },
            ownership,
        };
        if ownership == Ownership::LinkedExternal {
            let operation_id = self.start("installation-link")?;
            let _completion = OperationCompletion {
                runtime: self,
                id: operation_id,
            };
            self.persist_added(installation)?;
            self.complete_operation(operation_id);
            self.emit(ProgressEvent::Finished {
                operation_id,
                success: true,
                message: None,
            });
            return Ok(OperationResponse {
                operation_id,
                accepted: true,
            });
        }
        self.copy_operation(
            "installation-create",
            &source,
            &destination,
            Some(installation),
        )
    }
    pub fn copy_installation(
        &self,
        id: &InstallationId,
        name: String,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source_installation = self.find(id)?;
        let state = self.state()?;
        let new_id = allocate_installation_id(
            &source_installation.install_path,
            source_installation.platform,
            &state.installations.iter().map(|x| x.id.clone()).collect(),
        );
        let destination = self.root.join("installations").join(&new_id.0);
        let installation = Installation {
            id: new_id,
            name: valid_name(name)?,
            edition: source_installation.edition,
            platform: source_installation.platform,
            source: source_installation.install_path.clone(),
            install_path: destination.clone(),
            ownership: Ownership::ManagedCopy,
        };
        self.copy_operation(
            "installation-copy",
            &source_installation.install_path,
            &destination,
            Some(installation),
        )
    }
    pub fn reimport_installation(
        &self,
        id: &InstallationId,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let i = self.find(id)?;
        if i.ownership != Ownership::ManagedCopy {
            return Err(RuntimeError::Domain(
                "linked installations cannot be reimported in place".into(),
            ));
        }
        let source = i.source.clone();
        let destination = i.install_path.clone();
        self.copy_operation("installation-reimport", &source, &destination, Some(i))
    }
    pub fn repair_installation(
        &self,
        id: &InstallationId,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let i = self.find(id)?;
        if i.ownership != Ownership::ManagedCopy {
            return Err(RuntimeError::Domain(
                "linked installations cannot be repaired in place".into(),
            ));
        }
        let source = i.source.clone();
        let destination = i.install_path.clone();
        self.copy_operation("installation-repair", &source, &destination, Some(i))
    }
    pub fn delete_installation(
        &self,
        id: &InstallationId,
        delete_files: bool,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let mut state = self.state()?;
        let i = state
            .installations
            .iter()
            .find(|x| &x.id == id)
            .cloned()
            .ok_or_else(|| RuntimeError::Domain("installation not found".into()))?;
        let operation_id = self.start("installation-delete")?;
        let _completion = OperationCompletion {
            runtime: self,
            id: operation_id,
        };
        let mut pending = None;
        if delete_files && i.ownership == Ownership::ManagedCopy {
            self.validate_copy_destination("installation-create", &i.install_path)?;
            let trash = self
                .root
                .join(".runtime-replacements")
                .join(format!("delete-{operation_id}"));
            self.ensure_owned_directory(trash.parent().expect("quarantine parent"))?;
            self.require_missing(&trash)?;
            let journal = self.prepare(
                "installation-delete",
                None,
                Some(&i.install_path),
                None,
                Some(&trash),
                None,
            )?;
            self.begin_commit(operation_id)?;
            if self.owned_directory_exists(&i.install_path)? {
                self.rename_owned_directory(&i.install_path, &trash)?;
            }
            pending = Some((journal, trash));
        }
        state.installations.retain(|x| &x.id != id);
        if state.selected_id.as_ref() == Some(id) {
            state.selected_id = None;
        }
        if let Err(error) = self.save_state(&state) {
            if let Some((journal, trash)) = &pending {
                if self.owned_directory_exists(trash)?
                    && self.rename_owned_directory(trash, &i.install_path).is_ok()
                {
                    self.abort(operation_id, journal);
                }
            }
            return Err(error);
        }
        if let Some((journal, trash)) = pending {
            self.remove_owned_directory(&trash)?;
            self.finish_journal(&journal)?;
        }
        self.complete_operation(operation_id);
        Ok(OperationResponse {
            operation_id,
            accepted: true,
        })
    }
    pub fn set_name(
        &self,
        id: &InstallationId,
        name: String,
    ) -> Result<InstallationResponse, RuntimeError> {
        let mut s = self.state()?;
        let i = s
            .installations
            .iter_mut()
            .find(|x| &x.id == id)
            .ok_or_else(|| RuntimeError::Domain("installation not found".into()))?;
        i.name = valid_name(name)?;
        let out = i.clone();
        self.save_state(&s)?;
        Ok(InstallationResponse { installation: out })
    }
    pub fn set_edition(
        &self,
        id: &InstallationId,
        edition: Edition,
    ) -> Result<InstallationResponse, RuntimeError> {
        let mut s = self.state()?;
        let i = s
            .installations
            .iter_mut()
            .find(|x| &x.id == id)
            .ok_or_else(|| RuntimeError::Domain("installation not found".into()))?;
        i.edition = edition;
        let out = i.clone();
        self.save_state(&s)?;
        Ok(InstallationResponse { installation: out })
    }
    pub fn select(
        &self,
        id: Option<&InstallationId>,
    ) -> Result<InstallationListResponse, RuntimeError> {
        let mut s = self.state()?;
        if let Some(id) = id {
            self.find(id)?;
        }
        s.selected_id = id.cloned();
        self.save_state(&s)?;
        Ok(s.into())
    }

    pub fn prepare_patch_plan(
        &self,
        input: PatchPlanInput,
    ) -> Result<PatchPlanResponse, RuntimeError> {
        let platform = match input.platform {
            PatchPlatformInput::Win32 => patch_plan::PatchPlatform::Win32,
            PatchPlatformInput::Linux => patch_plan::PatchPlatform::Linux,
            PatchPlatformInput::Darwin => patch_plan::PatchPlatform::Darwin,
        };
        let patches = input
            .patches
            .into_iter()
            .map(|candidate| patch_plan::PatchCandidate {
                patch_type: match candidate.patch_type {
                    PatchTypeInput::Override => patch_plan::PatchType::Override,
                    PatchTypeInput::Copy => patch_plan::PatchType::Copy,
                    PatchTypeInput::Xdelta => patch_plan::PatchType::Xdelta,
                    PatchTypeInput::G3mPatch => patch_plan::PatchType::G3mPatch,
                    PatchTypeInput::Csx => patch_plan::PatchType::Csx,
                },
                patch: candidate.patch,
                to: candidate.to,
                mapped_target: candidate.mapped_target,
                mod_name: candidate.mod_name,
                mod_id: candidate.mod_id,
                mod_root: candidate.mod_root,
            })
            .collect();
        let approval = patch_plan::validate_patch_plan(&patch_plan::PatchPlanRequest {
            game_root: input.game_root,
            platform,
            patches,
        })?;
        Ok(PatchPlanResponse {
            operation_count: approval.operation_count,
            patch_count: approval.patch_count,
            snapshot_count: approval.snapshot_count,
        })
    }

    pub fn restore_patch_transaction(&self, game_root: &Path) -> Result<bool, RuntimeError> {
        let game_root = fs::canonicalize(game_root)?;
        let metadata = fs::symlink_metadata(&game_root)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(RuntimeError::Domain("invalid game root".into()));
        }
        let journal_path = game_root.join(".deltamod-community-patch-journal.json");
        let Some(mut journal) = patch_transaction::load_journal(&journal_path)? else {
            return Ok(false);
        };
        patch_transaction::restore(&game_root, &journal_path, &mut journal)?;
        Ok(true)
    }

    /// Legacy channel shape: `getInstallations` returns an array, not an envelope.
    pub fn legacy_installations(&self) -> Result<Value, RuntimeError> {
        let path = self.root.join("profiles").join("installations.json");
        if !path.is_file() {
            return Ok(json!([]));
        }
        let p: ProfileStore = load_json(&path)?;
        Ok(serde_json::to_value(
            p.installations.into_iter().take(256).collect::<Vec<_>>(),
        )?)
    }
    pub fn legacy_system_index(&self) -> Result<Value, RuntimeError> {
        let path = self.root.join("profiles").join("installations.json");
        if !path.is_file() {
            return Ok(json!(0));
        }
        let p: ProfileStore = load_json(&path)?;
        Ok(json!(p.current_index.unwrap_or(0)))
    }

    pub fn legacy_create_installation(
        &self,
        index: u32,
        source: &Path,
        name: String,
        copy_to_managed: bool,
        store: serde_json::Map<String, Value>,
    ) -> Result<bool, RuntimeError> {
        self.legacy_create(index, source, name, copy_to_managed, None, store)
    }

    /// Creates a managed installation holding a copy of one macOS application
    /// bundle (`<source>/<bundle>`) rather than the whole folder that contains it,
    /// which is often `/Applications`. Mods are then applied only to the copy.
    pub fn legacy_create_bundle_installation(
        &self,
        index: u32,
        source: &Path,
        bundle: &str,
        name: String,
        store: serde_json::Map<String, Value>,
    ) -> Result<bool, RuntimeError> {
        if !recovery::valid_bundle_name(bundle) {
            return Err(RuntimeError::Domain("invalid application bundle".into()));
        }
        self.legacy_create(index, source, name, true, Some(bundle), store)
    }

    fn legacy_create(
        &self,
        index: u32,
        source: &Path,
        name: String,
        copy_to_managed: bool,
        bundle: Option<&str>,
        mut store: serde_json::Map<String, Value>,
    ) -> Result<bool, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source = safe_directory(source)?;
        let profile = self.legacy_profile_path(index)?;
        if profile.exists() {
            return Err(RuntimeError::Domain(
                "installation profile already exists".into(),
            ));
        }
        fs::create_dir(&profile)?;
        let result = (|| {
            let game_path = if let Some(bundle) = bundle {
                let destination = profile.join("deltaruneInstall");
                let bundle_source = safe_directory(&source.join(bundle))?;
                self.copy_operation(
                    "legacy-bundle-create",
                    &bundle_source,
                    &destination.join(bundle),
                    None,
                )?;
                destination
            } else if copy_to_managed {
                let destination = profile.join("deltaruneInstall");
                self.copy_operation("legacy-installation-create", &source, &destination, None)?;
                destination
            } else {
                source.clone()
            };
            store.insert(
                "gamePath".into(),
                Value::String(game_path.to_string_lossy().into_owned()),
            );
            atomic_write_json(&profile.join("store.json"), &store, true)?;
            atomic_write_bytes(
                &profile.join("_cname"),
                valid_legacy_name(name)?.as_bytes(),
                false,
            )?;
            self.upsert_legacy_record(index, &store)?;
            Ok(true)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&profile);
        }
        result
    }

    pub fn legacy_store(&self, index: u32) -> Result<serde_json::Map<String, Value>, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let value: Value = load_json(&profile.join("store.json"))?;
        value
            .as_object()
            .cloned()
            .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))
    }

    pub fn legacy_set_name(&self, index: u32, name: String) -> Result<bool, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let name = valid_legacy_name(name)?;
        atomic_write_bytes(&profile.join("_cname"), name.as_bytes(), true)?;
        let path = self.legacy_profile_store_path();
        let mut profiles = self.load_legacy_profiles()?;
        let record = profiles
            .installations
            .iter_mut()
            .find(|record| record.index == Some(index))
            .ok_or_else(|| RuntimeError::Domain("installation profile not indexed".into()))?;
        record.name = Some(name);
        atomic_write_json(&path, &profiles, true)?;
        Ok(true)
    }

    pub fn legacy_remove_steam_integration(&self, index: u32) -> Result<bool, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let mut store = self.legacy_store(index)?;
        if store.get("isSteam").and_then(Value::as_bool) != Some(true) {
            return Ok(false);
        }
        remove_legacy_steam_link(&store);
        store.insert("isSteam".into(), Value::Bool(false));
        store.insert("steamAppId".into(), Value::String(String::new()));
        atomic_write_json(&profile.join("store.json"), &store, true)?;
        self.upsert_legacy_record(index, &store)?;
        Ok(true)
    }

    pub fn legacy_change_system_index(&self, index: u32) -> Result<(), RuntimeError> {
        self.existing_legacy_profile(index)?;
        let path = self.legacy_profile_store_path();
        let mut profiles = self.load_legacy_profiles()?;
        if !profiles
            .installations
            .iter()
            .any(|record| record.index == Some(index))
        {
            return Err(RuntimeError::Domain(
                "installation profile not indexed".into(),
            ));
        }
        profiles.current_index = Some(index);
        atomic_write_json(&path, &profiles, true)?;
        Ok(())
    }

    pub fn legacy_reimport_installation(
        &self,
        index: u32,
        source: &Path,
        platform: String,
    ) -> Result<LegacyReimportResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source = safe_directory(source)?;
        let profile = self.existing_legacy_profile(index)?;
        let store_path = profile.join("store.json");
        let default = profile.join("deltaruneInstall");
        let destination = if default.exists() {
            profile.join(format!(
                "deltaruneInstall-reimport-{}",
                self.next_operation_id()?
            ))
        } else {
            default
        };
        let operation =
            self.copy_operation("legacy-installation-reimport", &source, &destination, None)?;
        // The copy can take minutes. Snapshot only when publishing metadata so
        // profile changes completed during the copy survive success and rollback.
        let snapshot = (|| -> Result<_, RuntimeError> {
            let parent = store_path
                .parent()
                .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))?;
            let name = store_path
                .file_name()
                .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))?;
            let previous_store = read_relative_regular_file(
                parent,
                Path::new(name),
                deltamod_storage_domain::MAX_STORED_JSON_BYTES,
            )?;
            let previous_value: Value = parse_legacy_json(&previous_store)?;
            let store = previous_value
                .as_object()
                .cloned()
                .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))?;
            Ok((previous_store, store))
        })();
        let (previous_store, mut store) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let _ = fs::remove_dir_all(&destination);
                return Err(error);
            }
        };
        let update = (|| {
            store.insert(
                "gamePath".into(),
                Value::String(destination.to_string_lossy().into_owned()),
            );
            store.insert("gamePlatform".into(), Value::String(platform));
            store.insert("loadedDeltarune".into(), Value::Bool(true));
            atomic_write_json(&store_path, &store, true)?;
            self.upsert_legacy_record(index, &store)
        })();
        if let Err(error) = update {
            // Publishing the per-profile store can succeed before the registry write
            // fails. Restore it before removing the replacement it may reference.
            // If restoration fails too, retain the replacement so neither possible
            // store value points at files that this rollback has deleted.
            if atomic_write_bytes(&store_path, &previous_store, false).is_ok() {
                let _ = fs::remove_dir_all(&destination);
            }
            return Err(error);
        }
        Ok(LegacyReimportResponse {
            repaired: true,
            operation_id: operation.operation_id,
            destination,
        })
    }

    pub fn legacy_delete_installation(&self, index: u32) -> Result<bool, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let profile = self.existing_legacy_profile(index)?;
        if let Ok(store) = self.legacy_store(index) {
            remove_legacy_steam_link(&store);
        }
        let operation_id = self.start("legacy-installation-delete")?;
        let _completion = OperationCompletion {
            runtime: self,
            id: operation_id,
        };
        let trash = self
            .root
            .join(".runtime-replacements")
            .join(format!("legacy-delete-{operation_id}"));
        self.ensure_owned_directory(trash.parent().expect("trash has parent"))?;
        self.require_missing(&trash)?;
        let journal = self.prepare(
            "legacy-profile-delete",
            None,
            Some(&profile),
            None,
            Some(&trash),
            None,
        )?;
        self.rename_owned_directory(&profile, &trash)?;
        let mut profiles = self.load_legacy_profiles()?;
        profiles
            .installations
            .retain(|record| record.index != Some(index));
        profiles.current_index = Some(0);
        if let Err(error) = atomic_write_json(&self.legacy_profile_store_path(), &profiles, true) {
            if self.rename_owned_directory(&trash, &profile).is_ok() {
                self.abort(operation_id, &journal);
            }
            return Err(error.into());
        }
        self.remove_owned_directory(&trash)?;
        self.finish_journal(&journal)?;
        self.complete_operation(operation_id);
        self.emit(ProgressEvent::Finished {
            operation_id,
            success: true,
            message: None,
        });
        Ok(true)
    }

    /// Resolves the configured game folder solely from a validated legacy index.
    ///
    /// Linked installations may live outside the application data root. The persisted
    /// renderer-independent path is therefore revalidated as an absolute, non-linked
    /// directory every time it crosses back into a native operation.
    pub fn legacy_game_folder(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        let store = self.legacy_store(index)?;
        let path = store
            .get("gamePath")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| RuntimeError::Domain("installation game path is unavailable".into()))?;
        safe_directory(Path::new(path))
    }

    /// Resolves the managed folder solely from a validated legacy index.
    pub fn legacy_managed_folder(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let folder = profile.join("deltaruneInstall");
        let metadata = fs::symlink_metadata(&folder)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(RuntimeError::Domain(
                "managed installation folder is unavailable".into(),
            ));
        }
        let canonical = fs::canonicalize(folder)?;
        if !canonical.starts_with(&profile) {
            return Err(RuntimeError::Domain(
                "managed installation folder escaped profile".into(),
            ));
        }
        Ok(canonical)
    }

    pub fn legacy_profile_folder(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        self.existing_legacy_profile(index)
    }

    fn next_operation_id(&self) -> Result<u64, RuntimeError> {
        let relative = Path::new(".runtime-sequence.json");
        let current = match fs::symlink_metadata(self.root.join(relative)) {
            Ok(_) => serde_json::from_slice::<u64>(
                &deltamod_tools_runtime::read_relative_regular_file(&self.root, relative, 32)?,
            )?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        current
            .checked_add(1)
            .filter(|id| *id <= deltamod_native_core::staged_copy::JS_MAX_SAFE_INTEGER)
            .ok_or_else(|| RuntimeError::Journal("operation counter exhausted".into()))
    }

    fn legacy_profile_path(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        if index > MAX_LEGACY_INSTALLATION_INDEX {
            return Err(RuntimeError::Domain("invalid installation index".into()));
        }
        Ok(self.root.join(format!("deltamod_system-{index}")))
    }

    fn existing_legacy_profile(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        let path = self.legacy_profile_path(index)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(RuntimeError::Domain("invalid installation profile".into()));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(RuntimeError::Domain(
                    "installation profile is a reparse point".into(),
                ));
            }
        }
        let canonical = fs::canonicalize(path)?;
        if canonical.parent() != Some(self.root.as_path()) {
            return Err(RuntimeError::Domain(
                "installation profile escaped data root".into(),
            ));
        }
        Ok(canonical)
    }

    fn legacy_profile_store_path(&self) -> PathBuf {
        self.root.join("profiles").join("installations.json")
    }

    fn load_legacy_profiles(&self) -> Result<ProfileStore, RuntimeError> {
        let path = self.legacy_profile_store_path();
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(parse_legacy_json(
                &deltamod_tools_runtime::read_relative_regular_file(
                    &self.root,
                    Path::new("profiles/installations.json"),
                    1024 * 1024,
                )?,
            )?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ProfileStore::default())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn upsert_legacy_record(
        &self,
        index: u32,
        store: &serde_json::Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        let mut profiles = self.load_legacy_profiles()?;
        let record = if let Some(record) = profiles
            .installations
            .iter_mut()
            .find(|record| record.index == Some(index))
        {
            record
        } else {
            profiles.installations.push(InstallationRecord {
                index: Some(index),
                name: Some(format!("Install #{}", index + 1)),
                ..InstallationRecord::default()
            });
            profiles
                .installations
                .last_mut()
                .expect("record was just inserted")
        };
        record.pid = store
            .get("gamePid")
            .and_then(Value::as_str)
            .map(str::to_owned);
        record.steam = store.get("isSteam").and_then(Value::as_bool);
        record.valid = Some(true);
        record.issues = Some(Vec::new());
        record.can_open_in_undertale_mod_tool = Some(cfg!(windows));
        for key in ["steamAppId", "gamePlatform"] {
            if let Some(value) = store.get(key) {
                record.extra.insert(key.to_owned(), value.clone());
            }
        }
        profiles.installations.sort_by_key(|record| record.index);
        atomic_write_json(&self.legacy_profile_store_path(), &profiles, true)?;
        Ok(())
    }

    fn copy_operation(
        &self,
        kind: &str,
        source: &Path,
        destination: &Path,
        installation: Option<Installation>,
    ) -> Result<OperationResponse, RuntimeError> {
        self.validate_copy_destination(kind, destination)?;
        let id = self.start(kind)?;
        let _completion = OperationCompletion { runtime: self, id };
        // The staged copier requires a missing destination. Reimports stage beside
        // the live directory and publish only after the complete copy succeeds.
        let target = if self.owned_directory_exists(destination)? {
            self.root
                .join(".runtime-replacements")
                .join(format!("{id}"))
        } else {
            destination.to_path_buf()
        };
        if let Some(parent) = target.parent() {
            self.ensure_owned_directory(parent)?;
        }
        let staging = target.with_extension(format!("importing-{id}"));
        let backup = (target != destination)
            .then(|| destination.with_extension(format!("deltamod-replacing-{id}")));
        self.require_missing(&target)?;
        if let Some(backup) = &backup {
            self.require_missing(backup)?;
        }
        self.require_missing(&staging)?;
        let journal = self.prepare(
            kind,
            Some(source),
            Some(destination),
            Some(&staging),
            (target != destination).then_some(target.as_path()),
            backup.as_deref(),
        )?;
        let cancelled = || self.is_cancelled(id);
        let mut emit_progress = |done: u64, relative: &str| {
            self.emit(ProgressEvent::Phase {
                operation_id: id,
                phase: "copy".into(),
                completed: done,
                total: None,
            });
            let _ = relative;
            if cancelled() {
                Err(StagedCopyError::Cancelled)
            } else {
                Ok(())
            }
        };
        let result = self.copy.copy(
            source,
            &target,
            &staging,
            &cancelled,
            &mut emit_progress,
            &|| {
                self.begin_commit(id).map_err(|error| match error {
                    RuntimeError::Cancelled(_) => StagedCopyError::Cancelled,
                    error => StagedCopyError::CopyFailed(std::io::Error::other(error.to_string())),
                })
            },
        );
        match result {
            Ok(()) => {
                // Cancellation closes atomically at the publication boundary. A caller
                // must never receive "cancelled" after publication has been accepted.
                if let Err(error) = self.begin_commit(id) {
                    if target != destination {
                        self.remove_owned_directory(&target)?;
                    } else {
                        self.remove_owned_directory(destination)?;
                    }
                    self.abort(id, &journal);
                    return Err(error);
                }
                if target != destination {
                    let backup = backup.as_ref().expect("replacement has backup");
                    self.validate_copy_destination(kind, destination)?;
                    self.require_missing(backup)?;
                    self.rename_owned_directory(destination, backup)?;
                    if let Err(error) = self.rename_owned_directory(&target, destination) {
                        // Keep the journal and both candidates if rollback also fails.
                        // Recovery must see this failure rather than forget the backup.
                        if self.rename_owned_directory(backup, destination).is_ok() {
                            self.remove_owned_directory(&target)?;
                            self.abort(id, &journal);
                        }
                        return Err(error);
                    }
                }
                // Persist metadata before deleting any previous working copy.
                self.commit_state(id, journal.clone(), installation)?;
                if let Some(backup) = backup {
                    self.remove_owned_directory(&backup)?;
                }
                self.finish_journal(&journal)?;
                self.complete_operation(id);
                self.emit(ProgressEvent::Finished {
                    operation_id: id,
                    success: true,
                    message: None,
                });
                Ok(OperationResponse {
                    operation_id: id,
                    accepted: true,
                })
            }
            Err(e) => {
                self.remove_owned_directory(&staging)?;
                if self.owned_directory_exists(&target)? {
                    return Err(RuntimeError::Journal(
                        "copy failed with published output; recovery retained".into(),
                    ));
                }
                self.abort(id, &journal);
                self.emit(ProgressEvent::Finished {
                    operation_id: id,
                    success: false,
                    message: Some(e.to_string()),
                });
                Err(if matches!(e, StagedCopyError::Cancelled) {
                    RuntimeError::Cancelled(id)
                } else {
                    RuntimeError::Copy(e)
                })
            }
        }
    }
    fn start(&self, kind: &str) -> Result<u64, RuntimeError> {
        let mut o = self
            .operations
            .lock()
            .map_err(|_| RuntimeError::Journal("operation lock poisoned".into()))?;
        let id = self.next_operation_id()?;
        o.next = id;
        atomic_write_json(&self.root.join(".runtime-sequence.json"), &id, false)?;
        o.entries.insert(
            id,
            OperationEntry {
                state: OperationState::Running,
                cancel: false,
            },
        );
        self.emit(ProgressEvent::Started {
            operation_id: id,
            operation: kind.into(),
        });
        Ok(id)
    }
    fn is_cancelled(&self, id: u64) -> bool {
        self.operations
            .lock()
            .ok()
            .and_then(|o| o.entries.get(&id).map(|x| x.cancel))
            .unwrap_or(true)
    }
    fn emit(&self, event: ProgressEvent) {
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }
    fn state(&self) -> Result<PersistedState, RuntimeError> {
        match fs::symlink_metadata(&self.state_path) {
            Ok(_) => Ok(serde_json::from_slice(
                &deltamod_tools_runtime::read_relative_regular_file(
                    &self.root,
                    Path::new("installations-adapter.json"),
                    1024 * 1024,
                )?,
            )?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(PersistedState::default())
            }
            Err(error) => Err(error.into()),
        }
    }
    fn save_state(&self, state: &PersistedState) -> Result<(), RuntimeError> {
        atomic_write_json(&self.state_path, state, true)?;
        Ok(())
    }
    fn find(&self, id: &InstallationId) -> Result<Installation, RuntimeError> {
        self.state()?
            .installations
            .into_iter()
            .find(|x| &x.id == id)
            .ok_or_else(|| RuntimeError::Domain("installation not found".into()))
    }
    fn persist_added(&self, i: Installation) -> Result<(), RuntimeError> {
        let mut s = self.state()?;
        s.installations.push(i);
        self.save_state(&s)
    }
    fn prepare(
        &self,
        kind: &str,
        source: Option<&Path>,
        destination: Option<&Path>,
        staging: Option<&Path>,
        replacement: Option<&Path>,
        backup: Option<&Path>,
    ) -> Result<PathBuf, RuntimeError> {
        let id = self.operations.lock().ok().map(|o| o.next).unwrap_or(0);
        let path = self
            .root
            .join(".runtime-journals")
            .join(format!("{id}.json"));
        let j = Journal {
            version: 1,
            operation_id: id,
            kind: kind.into(),
            source: source.map(|p| p.to_string_lossy().into()),
            destination: destination.map(|p| p.to_string_lossy().into()),
            staging: staging.map(|p| p.to_string_lossy().into()),
            replacement: replacement.map(|p| p.to_string_lossy().into()),
            backup: backup.map(|p| p.to_string_lossy().into()),
            status: JournalStatus::Prepared,
        };
        self.validate_journal(&path, &j)?;
        self.require_missing(&path)?;
        atomic_write_json(&path, &j, false)?;
        Ok(path)
    }
    fn finish_journal(&self, path: &Path) -> Result<(), RuntimeError> {
        fs::remove_file(path).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        })?;
        Ok(())
    }
    fn commit_state(
        &self,
        id: u64,
        path: PathBuf,
        installation: Option<Installation>,
    ) -> Result<(), RuntimeError> {
        let mut s = self.state()?;
        if let Some(i) = installation {
            s.installations.retain(|x| x.id != i.id);
            s.installations.push(i);
            self.save_state(&s)?;
        }
        let mut journal = self.read_journal(&path)?;
        if journal.operation_id != id {
            return Err(RuntimeError::Journal("operation mismatch".into()));
        }
        journal.status = JournalStatus::Committed;
        atomic_write_json(&path, &journal, false)?;
        Ok(())
    }
    fn abort(&self, id: u64, journal: &Path) {
        let _ = self.finish_journal(journal);
        if let Ok(mut o) = self.operations.lock() {
            if let Some(e) = o.entries.get_mut(&id) {
                e.state = if e.cancel {
                    OperationState::Cancelled
                } else {
                    OperationState::Failed
                };
            }
        }
    }
    fn complete_operation(&self, id: u64) {
        if let Ok(mut operations) = self.operations.lock() {
            if let Some(entry) = operations.entries.get_mut(&id) {
                entry.state = OperationState::Completed;
            }
        }
    }
}

impl From<PersistedState> for InstallationListResponse {
    fn from(s: PersistedState) -> Self {
        Self {
            installations: s.installations,
            selected_id: s.selected_id,
        }
    }
}
fn valid_name(name: String) -> Result<String, RuntimeError> {
    let n = name.trim().to_owned();
    if n.is_empty() || n.len() > 100 {
        Err(RuntimeError::Domain("invalid installation name".into()))
    } else {
        Ok(n)
    }
}

fn valid_legacy_name(name: String) -> Result<String, RuntimeError> {
    let name = name.trim().to_owned();
    if name.is_empty() || name.len() > 80 || name.chars().any(char::is_control) {
        Err(RuntimeError::Domain("invalid installation name".into()))
    } else {
        Ok(name)
    }
}

fn safe_directory(path: &Path) -> Result<PathBuf, RuntimeError> {
    if !path.is_absolute() {
        return Err(RuntimeError::Domain("source must be absolute".into()));
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(RuntimeError::Domain(
            "source is not a safe directory".into(),
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(RuntimeError::Domain(
                "source directory is a reparse point".into(),
            ));
        }
    }
    Ok(fs::canonicalize(path)?)
}

fn remove_legacy_steam_link(store: &serde_json::Map<String, Value>) {
    if store.get("isSteam").and_then(Value::as_bool) != Some(true)
        || !store
            .get("gamePath")
            .and_then(Value::as_str)
            .is_some_and(|path| path.ends_with("deltaruneInstall"))
    {
        return;
    }
    let Some(path) = store
        .get("originalSteamPath")
        .and_then(Value::as_str)
        .map(Path::new)
    else {
        return;
    };
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };

    #[cfg(windows)]
    let (is_link, is_directory_link) = {
        use std::os::windows::fs::MetadataExt;
        let attributes = metadata.file_attributes();
        (attributes & 0x400 != 0, attributes & 0x10 != 0)
    };
    #[cfg(not(windows))]
    let is_link = metadata.file_type().is_symlink();

    if !is_link {
        return;
    }
    #[cfg(windows)]
    if is_directory_link {
        let _ = fs::remove_dir(path);
    } else {
        let _ = fs::remove_file(path);
    }
    #[cfg(not(windows))]
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests;
