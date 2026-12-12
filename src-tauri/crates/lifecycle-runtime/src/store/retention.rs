use super::*;

pub(super) fn active_journal_operation_ids(
    state: &PersistedState,
) -> Result<BTreeSet<String>, StoreError> {
    state
        .journals
        .iter()
        .filter_map(|(operation_id, encoded)| {
            let journal =
                decode_current::<LifecycleJournal>(encoded.as_bytes()).map_err(StoreError::from);
            match journal {
                Ok(journal)
                    if journal.phase != deltamod_product_contracts::OperationPhase::Complete =>
                {
                    Some(Ok(operation_id.clone()))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            }
        })
        .collect()
}

pub(super) fn generation_retention_entry(
    state: &PersistedState,
    generation: &StoredGeneration,
) -> Result<RecoveryGenerationEntry, StoreError> {
    let finished = generation.completed_at_ms.is_some();
    let completed_at_ms = generation
        .completed_at_ms
        .unwrap_or(generation.started_at_ms);
    let last_accessed_at_ms = generation.last_accessed_at_ms.unwrap_or(completed_at_ms);
    let active_journals = state
        .journals
        .values()
        .map(|encoded| decode_current::<LifecycleJournal>(encoded.as_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let active_generation_journals = active_journals
        .iter()
        .filter(|journal| {
            journal.recovery_generation_id == generation.generation_id
                && journal.phase != deltamod_product_contracts::OperationPhase::Complete
        })
        .count();
    let references = generation
        .protected_by_operations
        .len()
        .checked_add(active_generation_journals)
        .and_then(|count| u32::try_from(count).ok())
        .ok_or(StoreError::Corrupt("recovery generation reference count"))?;
    Ok(RecoveryGenerationEntry::new(
        RecoveryGeneration {
            generation_id: generation.generation_id.clone(),
            installation_id: generation.installation_id.clone(),
            size_bytes: generation.size_bytes.unwrap_or_default(),
            completed_at_ms,
            last_accessed_at_ms,
            active: !finished,
            finished,
            pinned: generation.pinned,
            journal_references: references,
            viable: generation.viable,
        },
        generation.operation_id.clone(),
        generation.completion_sequence.unwrap_or_default(),
    ))
}

pub(super) fn generation_retention_protected(
    state: &PersistedState,
    generation: &StoredGeneration,
) -> Result<bool, StoreError> {
    let active_journals = active_journal_operation_ids(state)?;
    let entry = generation_retention_entry(state, generation)?;
    let last_viable = generation.viable
        && !state.generations.values().any(|other| {
            other.generation_id != generation.generation_id
                && other.installation_id == generation.installation_id
                && other.viable
                && other.completed_at_ms.is_some()
                && !state
                    .pending_generation_deletions
                    .contains_key(&other.generation_id)
        });
    Ok(entry.protected(&active_journals) || last_viable)
}

pub(super) fn operation_history_entry(
    state: &PersistedState,
    operation_id: &str,
) -> Result<OperationHistoryEntry, StoreError> {
    let record = state.operation(operation_id)?;
    let active_journal_dependency = state
        .journals
        .get(operation_id)
        .map(|encoded| decode_current::<LifecycleJournal>(encoded.as_bytes()))
        .transpose()?
        .is_some_and(|journal| {
            journal.phase != deltamod_product_contracts::OperationPhase::Complete
        });
    Ok(OperationHistoryEntry::from_operation_record(
        &record,
        active_journal_dependency,
    ))
}

pub(super) fn retention_snapshot_from_state(
    state: &PersistedState,
) -> Result<RetentionSnapshot, StoreError> {
    let active_journal_operation_ids = active_journal_operation_ids(state)?;
    let mut recovery_generations = Vec::new();
    for generation in state.generations.values() {
        if state
            .pending_generation_deletions
            .contains_key(&generation.generation_id)
        {
            continue;
        }
        if generation.viable
            && generation.completed_at_ms.is_some()
            && state.journals.contains_key(&generation.operation_id)
            && generation.storage.is_none()
        {
            return Err(StoreError::RecoveryStorageChanged);
        }
        recovery_generations.push(generation_retention_entry(state, generation)?);
    }
    let operations = state
        .operations
        .keys()
        .map(|operation_id| operation_history_entry(state, operation_id))
        .collect::<Result<Vec<_>, _>>()?;
    let recovery_source_operation_ids = state
        .generations
        .values()
        .map(|generation| generation.operation_id.clone())
        .collect();
    Ok(RetentionSnapshot::with_recovery_sources(
        recovery_generations,
        operations,
        active_journal_operation_ids,
        recovery_source_operation_ids,
    ))
}

pub(super) fn pending_matches_entry(
    tombstone: &PendingRecoveryDeletion,
    expected: &RecoveryGenerationEntry,
) -> bool {
    tombstone.generation_id() == expected.generation.generation_id
        && tombstone.installation_id() == expected.generation.installation_id
        && tombstone.operation_id() == expected.operation_id
        && tombstone.completion_sequence() == expected.completion_sequence
        && tombstone.size_bytes() == expected.generation.size_bytes
        && tombstone.last_accessed_at_ms() == expected.generation.last_accessed_at_ms
}

pub(super) fn operation_referenced(state: &PersistedState, operation_id: &str) -> bool {
    state
        .active_leases
        .values()
        .any(|lease| lease.operation_id == operation_id)
        || state.pending_manifests.contains_key(operation_id)
        || state.profile_switch_commits.contains_key(operation_id)
        || state.generations.values().any(|generation| {
            generation.operation_id == operation_id
                || generation.protected_by_operations.contains(operation_id)
        })
        || state
            .pending_generation_deletions
            .values()
            .any(|tombstone| tombstone.operation_id() == operation_id)
}

pub(super) fn remove_operation_bundle(
    state: &mut PersistedState,
    operation_id: &str,
) -> Result<(), StoreError> {
    if operation_referenced(state, operation_id) {
        return Err(StoreError::RetentionRace);
    }
    let record = state.operation(operation_id)?;
    let recoverable = record.state == OperationState::RecoveryRequired
        || record
            .error
            .as_ref()
            .is_some_and(|error| error.recovery_action == RecoveryAction::Recover);
    if !record.state.terminal() || recoverable {
        return Err(StoreError::RetentionRace);
    }
    if state
        .journals
        .get(operation_id)
        .map(|encoded| decode_current::<LifecycleJournal>(encoded.as_bytes()))
        .transpose()?
        .is_some_and(|journal| {
            journal.phase != deltamod_product_contracts::OperationPhase::Complete
        })
    {
        return Err(StoreError::RetentionRace);
    }
    let idempotency_key = record.request.idempotency_key().to_owned();
    if state.idempotency.get(&idempotency_key).map(String::as_str) != Some(operation_id) {
        return Err(StoreError::Corrupt("idempotency index"));
    }
    state.journals.remove(operation_id);
    state.operations.remove(operation_id);
    state.idempotency.remove(&idempotency_key);
    Ok(())
}

pub(super) fn decode_generation(
    generation: &StoredGeneration,
) -> Result<RecoveryGenerationSnapshot, StoreError> {
    Ok(RecoveryGenerationSnapshot {
        generation_id: generation.generation_id.clone(),
        installation_id: generation.installation_id.clone(),
        operation_id: generation.operation_id.clone(),
        previous_manifest: generation
            .previous_manifest
            .as_ref()
            .map(EncodedManifest::decode)
            .transpose()?,
        target_manifest: generation.target_manifest.decode()?,
        completed_at_ms: generation
            .completed_at_ms
            .ok_or(StoreError::Corrupt("unfinished recovery generation"))?,
        completion_sequence: generation
            .completion_sequence
            .ok_or(StoreError::Corrupt("unfinished recovery generation"))?,
        size_bytes: generation
            .size_bytes
            .ok_or(StoreError::Corrupt("unfinished recovery generation"))?,
        last_accessed_at_ms: generation
            .last_accessed_at_ms
            .ok_or(StoreError::Corrupt("unfinished recovery generation"))?,
        pinned: generation.pinned,
        protected_by_operations: generation.protected_by_operations.clone(),
        manifest_only_observations: generation.manifest_only_observations.clone(),
    })
}

pub(super) fn release_generation_protection(state: &mut PersistedState, operation_id: &str) {
    for generation in state.generations.values_mut() {
        generation.protected_by_operations.remove(operation_id);
    }
}
