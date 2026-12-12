use super::*;

pub(super) fn same_persisted_object(
    expected: &StableObjectIdentity,
    current: Option<&StableObjectIdentity>,
) -> bool {
    current.is_some_and(|current| {
        current == expected
            || (is_legacy_mac_volume_id(expected.volume_id) && current.file_id == expected.file_id)
    })
}

pub(super) fn next_store_sequence(current: u64) -> Result<u64, StoreError> {
    current.checked_add(1).ok_or(StoreError::SequenceExhausted)
}

pub(super) fn map_store_object_open_error(
    error: std::io::Error,
    path: &Path,
    expected_kind: StoreObjectKind,
    label: &'static str,
) -> StoreError {
    match inspect_path(path, expected_kind) {
        Err(IdentityError::Unsafe | IdentityError::WrongKind | IdentityError::Replaced) => {
            StoreError::StoreIdentityChanged(label)
        }
        #[cfg(not(any(unix, windows)))]
        Err(IdentityError::Unavailable) => StoreError::StoreIdentityChanged(label),
        Ok(_) | Err(IdentityError::Io(_)) => StoreError::Io(error),
    }
}

pub(super) fn map_identity_error(error: IdentityError, label: &'static str) -> StoreError {
    match error {
        IdentityError::Io(error) => StoreError::Io(error),
        IdentityError::Unsafe | IdentityError::WrongKind | IdentityError::Replaced => {
            StoreError::StoreIdentityChanged(label)
        }
        #[cfg(not(any(unix, windows)))]
        IdentityError::Unavailable => StoreError::StoreIdentityChanged(label),
    }
}

#[cfg(unix)]
pub(super) fn sync_store_directory(path: &Path) -> Result<(), StoreError> {
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(windows)]
pub(super) fn sync_store_directory(path: &Path) -> Result<(), StoreError> {
    use std::os::windows::fs::OpenOptionsExt as _;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    options.open(path)?.sync_all()?;
    Ok(())
}

pub(super) fn map_bound_identity_error(error: IdentityError, label: &'static str) -> StoreError {
    match error {
        IdentityError::Io(error) if error.kind() != std::io::ErrorKind::NotFound => {
            StoreError::Io(error)
        }
        IdentityError::Io(_)
        | IdentityError::Unsafe
        | IdentityError::WrongKind
        | IdentityError::Replaced => StoreError::StoreIdentityChanged(label),
        #[cfg(not(any(unix, windows)))]
        IdentityError::Unavailable => StoreError::StoreIdentityChanged(label),
    }
}

pub(super) fn bind_identity(
    binding: &Mutex<Option<StableObjectIdentity>>,
    current: &StableObjectIdentity,
    label: &'static str,
) -> Result<(), StoreError> {
    let mut binding = binding
        .lock()
        .map_err(|_| StoreError::StoreIdentityChanged(label))?;
    if binding.as_ref().is_some_and(|bound| bound != current) {
        return Err(StoreError::StoreIdentityChanged(label));
    }
    if binding.is_none() {
        *binding = Some(current.clone());
    }
    Ok(())
}

pub(super) fn same_semantic_request(
    existing: &OperationRecord,
    request: &OperationRequest,
) -> bool {
    existing.request.idempotency_key() == request.idempotency_key()
        && existing
            .request
            .request_fingerprint()
            .eq_ignore_ascii_case(request.request_fingerprint())
}

pub(super) fn require_record_and_lease(
    state: &PersistedState,
    record: &OperationRecord,
    lease: &OperationLease,
    now_ms: u64,
) -> Result<(), StoreError> {
    let durable = state.operation(record.request.operation_id())?;
    if durable.revision != record.revision {
        return Err(StoreError::StaleRevision);
    }
    if durable != *record
        || state.active_leases.get(&lease.installation_id) != Some(lease)
        || durable.fencing_token != lease.fencing_token
        || !lease.active_at(now_ms)
    {
        return Err(StoreError::LostLease);
    }
    Ok(())
}

pub(super) fn require_exact_binding(
    state: &PersistedState,
    record: &OperationRecord,
    lease: &OperationLease,
    journal: &LifecycleJournal,
    now_ms: u64,
) -> Result<(), StoreError> {
    require_record_and_lease(state, record, lease, now_ms)?;
    let durable = state.journal(record.request.operation_id())?;
    if durable.journal_sequence != journal.journal_sequence
        || durable.canonical_fingerprint()? != journal.canonical_fingerprint()?
    {
        return Err(StoreError::StaleJournal);
    }
    validate_journal_binding(&durable, record, lease, now_ms)?;
    Ok(())
}
