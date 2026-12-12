use crate::{
    hex_digest,
    retention::{
        OperationHistoryEntry, PendingRecoveryDeletion, RecoveryDeletionPhase,
        RecoveryGenerationEntry, RecoveryGenerationStorage, RecoveryPurgeReceipt,
        RecoveryRemovalReceipt, RetentionSnapshot,
    },
    store_identity::{
        configure_no_follow, inspect_path, is_legacy_mac_volume_id, verify_opened_path,
        IdentityError, StableObjectIdentity, StoreObjectKind,
    },
    valid_id, valid_sha256, FaultInjector, FaultPoint, JournalCheckpointKind, MonotonicClock,
    NoFaults, SystemClock, TrustedClock,
};
use deltamod_product_contracts::{
    decode_current, validate_installation_manifest, validate_journal_binding, AcquireOutcome,
    CompareAndSwapOutcome, ContractDocument, FilesystemBoundaryError, InstallationClaimsLedger,
    JournalDisposition, LifecycleJournal, LifecycleMutationGuard, LifecycleOperationKind,
    LifecycleTransactionStore, ManifestCommitState, MutationCheckpoint, MutationFenceError,
    ObservationSnapshot, ObservedFileState, OperationLease, OperationRecord,
    OperationRecordPayload, OperationRequest, OperationState, OperationStore, ProductError,
    RecoveryAction, RecoveryGeneration, SchemaError, ValidatedMutationReconciliation,
    ValidatedMutationTransition, ValidatedRecoveryRebind,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use thiserror::Error;

mod frames;
mod helpers;
mod journal;
mod journal_completion;
mod persistence;
mod records;
mod recovery;
mod retention;
mod state;
mod transactions;

use frames::{encode_compacted_state_frame, encode_state_frame, replay_frames};
use helpers::*;
use records::*;

pub use transactions::DurableMutationGuard;

const STORE_VERSION: u32 = 1;
const FRAME_MAGIC: &[u8; 8] = b"DMLCST01";
const COMPACTED_FRAME_MAGIC: &[u8; 8] = b"DMLCSC01";
const FRAME_HEADER_BYTES: usize = 8 + 8 + 8 + 32;
const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallationManifest {
    pub records: Vec<deltamod_product_contracts::InstalledModRecord>,
    pub ledger: InstallationClaimsLedger,
}

impl InstallationManifest {
    pub fn new(
        mut records: Vec<deltamod_product_contracts::InstalledModRecord>,
        ledger: InstallationClaimsLedger,
    ) -> Result<Self, SchemaError> {
        records.sort_by(|left, right| left.instance_id.cmp(&right.instance_id));
        validate_installation_manifest(&records, &ledger)?;
        Ok(Self { records, ledger })
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.ledger.manifest_generation
    }

    #[must_use]
    pub fn installation_id(&self) -> &str {
        &self.ledger.installation_id
    }

    /// Stable digest used to bind an active-profile pointer to the exact
    /// manifest published in the same durable store frame.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let bytes = serde_json::to_vec(&(&self.ledger, &self.records)).unwrap_or_default();
        hex_digest(&bytes)
    }
}

/// Durable, read-only identity of the profile whose lockfile produced the
/// currently published installation manifest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActiveProfilePointer {
    installation_id: String,
    profile_id: String,
    lock_fingerprint: String,
    manifest_generation: u64,
    manifest_fingerprint: String,
}

impl ActiveProfilePointer {
    pub(crate) fn new(
        installation_id: impl Into<String>,
        profile_id: impl Into<String>,
        lock_fingerprint: impl Into<String>,
        manifest: &InstallationManifest,
    ) -> Result<Self, StoreError> {
        let pointer = Self {
            installation_id: installation_id.into(),
            profile_id: profile_id.into(),
            lock_fingerprint: lock_fingerprint.into(),
            manifest_generation: manifest.generation(),
            manifest_fingerprint: manifest.fingerprint(),
        };
        pointer.validate()?;
        if pointer.installation_id != manifest.installation_id() {
            return Err(StoreError::InvalidTransition);
        }
        Ok(pointer)
    }

    fn validate(&self) -> Result<(), StoreError> {
        if valid_id(&self.installation_id, 256)
            && valid_id(&self.profile_id, 256)
            && valid_sha256(&self.lock_fingerprint)
            && self.manifest_generation > 0
            && valid_sha256(&self.manifest_fingerprint)
        {
            Ok(())
        } else {
            Err(StoreError::Corrupt("active profile pointer"))
        }
    }

    fn matches_manifest(&self, manifest: &InstallationManifest) -> bool {
        self.installation_id == manifest.installation_id()
            && self.manifest_generation == manifest.generation()
            && self
                .manifest_fingerprint
                .eq_ignore_ascii_case(&manifest.fingerprint())
    }

    #[must_use]
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    #[must_use]
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    #[must_use]
    pub fn lock_fingerprint(&self) -> &str {
        &self.lock_fingerprint
    }

    #[must_use]
    pub const fn manifest_generation(&self) -> u64 {
        self.manifest_generation
    }

    #[must_use]
    pub fn manifest_fingerprint(&self) -> &str {
        &self.manifest_fingerprint
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryGenerationSnapshot {
    pub generation_id: String,
    pub installation_id: String,
    pub operation_id: String,
    pub previous_manifest: Option<InstallationManifest>,
    pub target_manifest: InstallationManifest,
    pub completed_at_ms: u64,
    pub completion_sequence: u64,
    pub size_bytes: u64,
    pub last_accessed_at_ms: u64,
    pub pinned: bool,
    pub protected_by_operations: BTreeSet<String>,
    pub manifest_only_observations: Vec<ObservationSnapshot>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterruptedOperation {
    pub record: OperationRecord,
    pub lease: OperationLease,
    pub journal: Option<LifecycleJournal>,
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("lifecycle store I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("lifecycle store serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("lifecycle contract validation failed: {0}")]
    Schema(#[from] SchemaError),
    #[error("durable lifecycle state is corrupt: {0}")]
    Corrupt(&'static str),
    #[error("operation identity conflicts with durable history")]
    IdempotencyConflict,
    #[error("operation or journal was not found")]
    NotFound,
    #[error("installation already has a mutating operation")]
    InstallationBusy,
    #[error("operation lease is stale or expired")]
    LostLease,
    #[error("operation revision is stale")]
    StaleRevision,
    #[error("journal fingerprint or sequence is stale")]
    StaleJournal,
    #[error("invalid lifecycle state transition")]
    InvalidTransition,
    #[error("retention candidate changed or gained a durable reference")]
    RetentionRace,
    #[error("recovery-generation storage metadata is missing or changed")]
    RecoveryStorageChanged,
    #[error("pending recovery deletion does not match durable state")]
    PendingDeletionConflict,
    #[error("journal sequence has no remaining recovery headroom")]
    SequenceExhausted,
    #[error("manifest destination changed before publication: {0}")]
    ManifestClaimChanged(#[source] FilesystemBoundaryError),
    #[error("lifecycle store object identity changed: {0}")]
    StoreIdentityChanged(&'static str),
    #[error(transparent)]
    Injected(#[from] crate::InjectedFault),
}

#[derive(Clone, Debug)]
pub struct Terminalization {
    pub state: OperationState,
    pub error: Option<ProductError>,
    pub result_fingerprint: Option<String>,
    pub now_ms: u64,
}

/// Evidence from atomically replacing the append log with one checksummed
/// compacted snapshot. The durable store sequence is preserved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreLogCompaction {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub store_sequence: u64,
}

pub struct DurableLifecycleStore {
    root: PathBuf,
    log_path: PathBuf,
    lock_path: PathBuf,
    identity: StoreIdentityBinding,
    clock: Arc<MonotonicClock>,
    faults: Box<dyn FaultInjector>,
}

impl std::fmt::Debug for DurableLifecycleStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DurableLifecycleStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl DurableLifecycleStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_clock(root, Arc::new(SystemClock))
    }

    pub fn open_with_clock(
        root: impl AsRef<Path>,
        clock: Arc<dyn TrustedClock>,
    ) -> Result<Self, StoreError> {
        let root = root.as_ref();
        match fs::symlink_metadata(root) {
            Ok(_) => {
                inspect_path(root, StoreObjectKind::Directory)
                    .map_err(|error| map_identity_error(error, "unsafe store root"))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::create_dir_all(root)?;
        let root = fs::canonicalize(root)?;
        let root_identity = inspect_path(&root, StoreObjectKind::Directory)
            .map_err(|error| map_identity_error(error, "unsafe store root"))?;
        let store = Self {
            log_path: root.join("lifecycle-state.log"),
            lock_path: root.join("lifecycle-state.lock"),
            root,
            identity: StoreIdentityBinding {
                root: root_identity,
                lock: Mutex::new(None),
                log: Mutex::new(None),
            },
            clock: Arc::new(MonotonicClock::new(clock)),
            faults: Box::<NoFaults>::default(),
        };
        let (_lock, state) = store.lock_and_load()?;
        state.validate()?;
        Ok(store)
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    #[must_use]
    pub fn clock(&self) -> Arc<dyn TrustedClock> {
        self.clock.clone()
    }

    pub fn set_fault_injector(&mut self, faults: impl FaultInjector + 'static) {
        self.faults = Box::new(faults);
    }

    pub fn clear_fault_injector(&mut self) {
        self.faults = Box::<NoFaults>::default();
    }

    pub fn check_fault(&mut self, point: FaultPoint) -> Result<(), StoreError> {
        self.faults.check(&point).map_err(StoreError::from)
    }

    /// Atomically compacts the append log to one checksummed snapshot without
    /// resetting durable ordering. A crash before replacement leaves the old
    /// log authoritative; a crash after replacement leaves the compacted frame
    /// independently replayable. Other already-open store instances fail their
    /// identity fence and must reopen.
    pub fn compact_append_log(&mut self) -> Result<StoreLogCompaction, StoreError> {
        let (lock, mut state, _) = self.lock_and_load_authoritative()?;
        if state.store_sequence == 0 {
            return Ok(StoreLogCompaction {
                bytes_before: 0,
                bytes_after: 0,
                store_sequence: 0,
            });
        }
        let mut log_options = OpenOptions::new();
        log_options.read(true).write(true);
        configure_no_follow(&mut log_options);
        let log = log_options.open(&self.log_path).map_err(|error| {
            map_store_object_open_error(
                error,
                &self.log_path,
                StoreObjectKind::RegularFile,
                "store log",
            )
        })?;
        let old_identity = self.verify_and_bind_log(&log)?;
        let bytes_before = log.metadata()?.len();
        drop(log);

        let (temporary_path, temporary_name, mut temporary) = (0_u8..32)
            .find_map(|attempt| {
                let name = format!(
                    ".lifecycle-state-compact-{}-{}-{attempt}.tmp",
                    state.store_sequence,
                    std::process::id()
                );
                let path = self.root.join(&name);
                let mut options = OpenOptions::new();
                options.read(true).write(true).create_new(true);
                configure_no_follow(&mut options);
                match options.open(&path) {
                    Ok(file) => Some(Ok((path, name, file))),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(error) => Some(Err(StoreError::Io(error))),
                }
            })
            .transpose()?
            .ok_or(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "no compact-log temporary name was available",
            )))?;
        let new_identity =
            verify_opened_path(&temporary_path, &temporary, StoreObjectKind::RegularFile)
                .map_err(|error| map_identity_error(error, "compact log temporary"))?;
        state.store_identity = Some(self.current_store_identity(new_identity.clone())?);
        let frame = encode_compacted_state_frame(&state)?;
        temporary.write_all(&frame)?;
        temporary.flush()?;
        temporary.sync_all()?;
        verify_opened_path(&temporary_path, &temporary, StoreObjectKind::RegularFile)
            .map_err(|error| map_identity_error(error, "compact log temporary"))?;
        drop(temporary);

        self.verify_root_identity()?;
        self.verify_and_bind_lock(&lock)?;
        let current_log = log_options.open(&self.log_path).map_err(|error| {
            map_store_object_open_error(
                error,
                &self.log_path,
                StoreObjectKind::RegularFile,
                "store log",
            )
        })?;
        if self.verify_and_bind_log(&current_log)? != old_identity {
            return Err(StoreError::StoreIdentityChanged("store log"));
        }
        drop(current_log);

        #[cfg(windows)]
        {
            let root = fence_windows::MutationRoot::open(&self.root)
                .map_err(|_| StoreError::StoreIdentityChanged("store root"))?;
            root.into_directory()
                .replace_child(
                    std::ffi::OsStr::new(&temporary_name),
                    std::ffi::OsStr::new("lifecycle-state.log"),
                )
                .map_err(|_| StoreError::StoreIdentityChanged("store log"))?;
        }
        #[cfg(unix)]
        {
            deltamod_tools_runtime::rename_owned_file_replace(
                &self.root,
                Path::new(&temporary_name),
                Path::new("lifecycle-state.log"),
            )
            .map_err(|_| StoreError::StoreIdentityChanged("store log"))?;
        }
        sync_store_directory(&self.root)?;
        let compacted = log_options.open(&self.log_path).map_err(|error| {
            map_store_object_open_error(
                error,
                &self.log_path,
                StoreObjectKind::RegularFile,
                "store log",
            )
        })?;
        let observed = verify_opened_path(&self.log_path, &compacted, StoreObjectKind::RegularFile)
            .map_err(|error| map_identity_error(error, "compacted store log"))?;
        if observed != new_identity {
            return Err(StoreError::StoreIdentityChanged("compacted store log"));
        }
        let bytes_after = compacted.metadata()?.len();
        drop(compacted);
        self.replace_bound_log_identity(&old_identity, new_identity)?;
        self.verify_persisted_identity(&state)?;
        Ok(StoreLogCompaction {
            bytes_before,
            bytes_after,
            store_sequence: state.store_sequence,
        })
    }

    pub fn operation_by_id(
        &self,
        operation_id: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        state
            .operations
            .get(operation_id)
            .map(|encoded| {
                decode_current::<OperationRecord>(encoded.as_bytes()).map_err(StoreError::from)
            })
            .transpose()
    }

    pub fn operations(&self) -> Result<Vec<OperationRecord>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        let mut operations = state
            .operations
            .values()
            .map(|encoded| {
                decode_current::<OperationRecord>(encoded.as_bytes()).map_err(StoreError::from)
            })
            .collect::<Result<Vec<_>, _>>()?;
        operations.sort_by(|left, right| {
            right.updated_at_ms.cmp(&left.updated_at_ms).then_with(|| {
                left.request
                    .operation_id()
                    .cmp(right.request.operation_id())
            })
        });
        Ok(operations)
    }

    pub fn operation_by_idempotency_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        state
            .idempotency
            .get(idempotency_key)
            .map(|operation_id| state.operation(operation_id))
            .transpose()
    }

    pub fn journal_by_operation(
        &self,
        operation_id: &str,
    ) -> Result<Option<LifecycleJournal>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        state
            .journals
            .get(operation_id)
            .map(|encoded| {
                decode_current::<LifecycleJournal>(encoded.as_bytes()).map_err(StoreError::from)
            })
            .transpose()
    }

    pub fn journals(&self) -> Result<Vec<LifecycleJournal>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        let mut journals = state
            .journals
            .values()
            .map(|encoded| {
                decode_current::<LifecycleJournal>(encoded.as_bytes()).map_err(StoreError::from)
            })
            .collect::<Result<Vec<_>, _>>()?;
        journals.sort_by(|left, right| {
            right
                .updated_at_ms
                .cmp(&left.updated_at_ms)
                .then_with(|| left.operation_id.cmp(&right.operation_id))
        });
        Ok(journals)
    }

    pub fn manifest(
        &self,
        installation_id: &str,
    ) -> Result<Option<InstallationManifest>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        state.manifest(installation_id)
    }
}

/// Whether a store object recorded in persisted state is the one bound now.
/// A volume id written by an earlier macOS version was a boot-specific device
/// number, so only its file id can still be compared.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_final_sequence_replays_and_rejects_any_further_append() {
        let mut state = PersistedState {
            store_sequence: u64::MAX,
            ..PersistedState::default()
        };
        state.trusted_time_floor_ms = 77;
        let frame = encode_state_frame(&state).unwrap();

        let (reopened, valid_length) = replay_frames(&frame, u64::MAX).unwrap();
        assert_eq!(valid_length, frame.len());
        assert_eq!(reopened.store_sequence, u64::MAX);
        assert_eq!(reopened.trusted_time_floor_ms, 77);
        assert!(matches!(
            next_store_sequence(reopened.store_sequence),
            Err(StoreError::SequenceExhausted)
        ));

        let mut impossible_tail = frame.clone();
        impossible_tail.extend_from_slice(&frame);
        assert!(matches!(
            replay_frames(&impossible_tail, u64::MAX),
            Err(StoreError::Corrupt("frames after exhausted sequence"))
        ));
    }
}

#[cfg(test)]
mod persisted_identity_tests {
    use super::*;

    fn identity(volume_id: u128, file_id: u128) -> StableObjectIdentity {
        StableObjectIdentity { volume_id, file_id }
    }

    #[test]
    fn persisted_objects_must_match_exactly_by_default() {
        let current = identity(1 << 127 | 7, 42);
        assert!(same_persisted_object(&current.clone(), Some(&current)));
        assert!(!same_persisted_object(
            &identity(1 << 127 | 8, 42),
            Some(&current)
        ));
        assert!(!same_persisted_object(&current, None));
    }

    #[test]
    fn legacy_device_numbers_compare_by_file_on_macos_only() {
        let current = identity(1 << 127 | 7, 42);
        let legacy = identity(16_777_229, 42);
        assert_eq!(
            same_persisted_object(&legacy, Some(&current)),
            cfg!(target_os = "macos")
        );
        assert!(!same_persisted_object(
            &identity(16_777_229, 43),
            Some(&current)
        ));
    }
}
