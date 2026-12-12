use super::retention::{
    decode_generation, generation_retention_entry, generation_retention_protected,
    operation_history_entry, operation_referenced, pending_matches_entry, remove_operation_bundle,
    retention_snapshot_from_state,
};
use super::*;

impl DurableLifecycleStore {
    /// Returns the profile pointer atomically associated with the currently
    /// published manifest, if the installation is profile-managed.
    pub fn active_profile(
        &self,
        installation_id: &str,
    ) -> Result<Option<ActiveProfilePointer>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        Ok(state.active_profiles.get(installation_id).cloned())
    }

    pub fn latest_recovery_generation(
        &self,
        installation_id: &str,
    ) -> Result<Option<RecoveryGenerationSnapshot>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        let generation = state
            .generations
            .values()
            .filter(|generation| {
                generation.installation_id == installation_id
                    && generation.viable
                    && generation.completed_at_ms.is_some()
                    && generation.completion_sequence.is_some()
                    && !state
                        .pending_generation_deletions
                        .contains_key(&generation.generation_id)
            })
            .max_by_key(|generation| generation.completion_sequence);
        generation.map(decode_generation).transpose()
    }

    /// Records a successful read of a recovery generation for persisted LRU
    /// ordering. The expected completion sequence prevents an access update
    /// from reviving or touching a replaced/deleting generation.
    pub fn touch_recovery_generation(
        &mut self,
        generation_id: &str,
        expected_completion_sequence: u64,
    ) -> Result<RecoveryGenerationSnapshot, StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if state
            .pending_generation_deletions
            .contains_key(generation_id)
        {
            return Err(StoreError::StaleRevision);
        }
        let generation = state
            .generations
            .get_mut(generation_id)
            .ok_or(StoreError::NotFound)?;
        if generation.completion_sequence != Some(expected_completion_sequence)
            || !generation.viable
        {
            return Err(StoreError::StaleRevision);
        }
        generation.last_accessed_at_ms = Some(
            generation
                .last_accessed_at_ms
                .unwrap_or(generation.completed_at_ms.unwrap_or_default())
                .max(now_ms),
        );
        let snapshot = decode_generation(generation)?;
        self.append_locked(&lock, &mut state, None, None)?;
        Ok(snapshot)
    }

    /// Persists the measured recovery-workspace size and exact object identity.
    /// This binding is immutable once recorded; a replay with the same metadata
    /// is idempotent, while a changed path/object/size fails closed.
    pub fn bind_recovery_generation_storage(
        &mut self,
        storage: RecoveryGenerationStorage,
    ) -> Result<RecoveryGenerationSnapshot, StoreError> {
        if !storage.valid() {
            return Err(StoreError::RecoveryStorageChanged);
        }
        let (lock, mut state, _) = self.lock_and_load_authoritative()?;
        if state
            .pending_generation_deletions
            .contains_key(storage.generation_id())
        {
            return Err(StoreError::RetentionRace);
        }
        let generation = state
            .generations
            .get_mut(storage.generation_id())
            .ok_or(StoreError::NotFound)?;
        if generation.operation_id != storage.operation_id()
            || !generation.viable
            || generation.completed_at_ms.is_none()
            || generation.completion_sequence.is_none()
        {
            return Err(StoreError::RecoveryStorageChanged);
        }
        match &generation.storage {
            Some(existing) if existing == &storage => return decode_generation(generation),
            Some(_) => return Err(StoreError::RecoveryStorageChanged),
            None => {}
        }
        generation.size_bytes = Some(storage.size_bytes());
        generation.last_accessed_at_ms = Some(
            generation
                .last_accessed_at_ms
                .unwrap_or(generation.completed_at_ms.unwrap_or_default()),
        );
        generation.storage = Some(storage);
        let snapshot = decode_generation(generation)?;
        self.append_locked(&lock, &mut state, None, None)?;
        Ok(snapshot)
    }

    /// Returns the authoritative retention view. Pending deletions are excluded
    /// from generation candidates and still contribute source-operation
    /// references until final metadata removal.
    pub fn retention_snapshot(&self) -> Result<RetentionSnapshot, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        retention_snapshot_from_state(&state)
    }

    /// Returns completed, viable journal-backed generations whose immutable
    /// workspace binding must be measured or revalidated before planning.
    pub fn recovery_generation_storage_requests(
        &self,
    ) -> Result<Vec<(String, String, String)>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        Ok(state
            .generations
            .values()
            .filter(|generation| {
                generation.viable
                    && generation.completed_at_ms.is_some()
                    && state.journals.contains_key(&generation.operation_id)
                    && !state
                        .pending_generation_deletions
                        .contains_key(&generation.generation_id)
            })
            .map(|generation| {
                (
                    generation.generation_id.clone(),
                    generation.operation_id.clone(),
                    generation.installation_id.clone(),
                )
            })
            .collect())
    }

    /// Durably prepares a generation deletion. No filesystem namespace change
    /// may occur before this tombstone is committed.
    pub fn prepare_recovery_generation_deletion(
        &mut self,
        expected: &RecoveryGenerationEntry,
    ) -> Result<PendingRecoveryDeletion, StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if let Some(existing) = state
            .pending_generation_deletions
            .get(&expected.generation.generation_id)
        {
            if pending_matches_entry(existing, expected) {
                return Ok(existing.clone());
            }
            return Err(StoreError::PendingDeletionConflict);
        }
        let generation = state
            .generations
            .get(&expected.generation.generation_id)
            .ok_or(StoreError::NotFound)?;
        if generation_retention_entry(&state, generation)? != *expected
            || generation_retention_protected(&state, generation)?
        {
            return Err(StoreError::RetentionRace);
        }
        let tombstone = PendingRecoveryDeletion::new(expected, generation.storage.clone(), now_ms);
        state
            .pending_generation_deletions
            .insert(expected.generation.generation_id.clone(), tombstone.clone());
        self.append_locked(&lock, &mut state, None, None)?;
        Ok(tombstone)
    }

    /// Lists durable deletion work in deterministic generation-ID order for
    /// startup reconciliation.
    pub fn pending_recovery_deletions(&self) -> Result<Vec<PendingRecoveryDeletion>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        Ok(state
            .pending_generation_deletions
            .values()
            .cloned()
            .collect())
    }

    /// Commits the identity-bound purge result while retaining the filesystem
    /// marker shell as a crash witness.
    pub fn mark_recovery_generation_purged(
        &mut self,
        expected: &PendingRecoveryDeletion,
        receipt: &RecoveryPurgeReceipt,
    ) -> Result<PendingRecoveryDeletion, StoreError> {
        let (lock, mut state, _) = self.lock_and_load_authoritative()?;
        let current = state
            .pending_generation_deletions
            .get_mut(expected.generation_id())
            .ok_or(StoreError::NotFound)?;
        if current != expected || !receipt.matches(current) {
            return Err(StoreError::PendingDeletionConflict);
        }
        if current.phase() == RecoveryDeletionPhase::Prepared {
            current.mark_purged();
            let updated = current.clone();
            self.append_locked(&lock, &mut state, None, None)?;
            return Ok(updated);
        }
        Ok(current.clone())
    }

    /// Finalizes a two-phase deletion after the exact quarantine shell is
    /// absent. Generation metadata goes first; operation/idempotency/journal
    /// records are removed only when no durable structure still references the
    /// source operation.
    pub fn finalize_recovery_generation_deletion(
        &mut self,
        expected: &PendingRecoveryDeletion,
        receipt: &RecoveryRemovalReceipt,
    ) -> Result<(), StoreError> {
        let (lock, mut state, _) = self.lock_and_load_authoritative()?;
        let current = state
            .pending_generation_deletions
            .get(expected.generation_id())
            .ok_or(StoreError::NotFound)?;
        if current != expected
            || current.phase() != RecoveryDeletionPhase::Purged
            || !receipt.matches(current)
        {
            return Err(StoreError::PendingDeletionConflict);
        }
        state.generations.remove(expected.generation_id());
        state
            .pending_generation_deletions
            .remove(expected.generation_id());
        self.append_locked(&lock, &mut state, None, None)?;
        Ok(())
    }

    /// Deletes one stale terminal operation and its idempotency/journal index
    /// atomically when the expected snapshot is still current and no generation
    /// or pending deletion references it.
    pub fn delete_operation_history(
        &mut self,
        expected: &OperationHistoryEntry,
    ) -> Result<(), StoreError> {
        let (lock, mut state, _) = self.lock_and_load_authoritative()?;
        let current = operation_history_entry(&state, expected.operation_id.as_str())?;
        if current != *expected || operation_referenced(&state, &expected.operation_id) {
            return Err(StoreError::RetentionRace);
        }
        remove_operation_bundle(&mut state, &expected.operation_id)?;
        self.append_locked(&lock, &mut state, None, None)?;
        Ok(())
    }

    pub(crate) fn restore_source_candidates(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
    ) -> Result<Vec<RecoveryGenerationSnapshot>, StoreError> {
        if record.request.intent().kind
            != deltamod_product_contracts::LifecycleOperationKind::Recover
        {
            return Err(StoreError::InvalidTransition);
        }
        let (lock, state, now_ms) = self.lock_and_load_authoritative()?;
        require_record_and_lease(&state, record, lease, now_ms)?;
        let operation_id = record.request.operation_id();
        let mut already_protected = state
            .generations
            .values()
            .filter(|generation| generation.protected_by_operations.contains(operation_id));
        if let Some(generation) = already_protected.next() {
            if already_protected.next().is_some() {
                return Err(StoreError::Corrupt("multiple restore source protections"));
            }
            let snapshot = decode_generation(generation)?;
            drop(lock);
            return Ok(vec![snapshot]);
        }
        let mut candidates = Vec::new();
        for generation in state.generations.values() {
            if generation.installation_id != lease.installation_id
                || !generation.viable
                || generation.completed_at_ms.is_none()
                || state
                    .pending_generation_deletions
                    .contains_key(&generation.generation_id)
            {
                continue;
            }
            let Some(completion_sequence) = generation.completion_sequence else {
                continue;
            };
            let source_operation = state.operation(&generation.operation_id)?;
            if source_operation.request.intent().kind
                == deltamod_product_contracts::LifecycleOperationKind::Recover
            {
                continue;
            }
            candidates.push((completion_sequence, decode_generation(generation)?));
        }
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
        drop(lock);
        Ok(candidates
            .into_iter()
            .map(|(_, generation)| generation)
            .collect())
    }

    pub(crate) fn protect_restore_source(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        expected: &RecoveryGenerationSnapshot,
    ) -> Result<(), StoreError> {
        if record.request.intent().kind
            != deltamod_product_contracts::LifecycleOperationKind::Recover
        {
            return Err(StoreError::InvalidTransition);
        }
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        require_record_and_lease(&state, record, lease, now_ms)?;
        let operation_id = record.request.operation_id();
        let mut already_protected = state
            .generations
            .values()
            .filter(|generation| generation.protected_by_operations.contains(operation_id));
        if let Some(generation) = already_protected.next() {
            if already_protected.next().is_some() {
                return Err(StoreError::Corrupt("multiple restore source protections"));
            }
            if decode_generation(generation)? != *expected {
                return Err(StoreError::StaleRevision);
            }
            drop(lock);
            return Ok(());
        }
        let generation = state
            .generations
            .get(&expected.generation_id)
            .ok_or(StoreError::NotFound)?;
        if generation.installation_id != lease.installation_id
            || !generation.viable
            || generation.completed_at_ms.is_none()
            || generation.completion_sequence.is_none()
            || decode_generation(generation)? != *expected
        {
            return Err(StoreError::StaleRevision);
        }
        let source_operation = state.operation(&generation.operation_id)?;
        if source_operation.request.intent().kind
            == deltamod_product_contracts::LifecycleOperationKind::Recover
        {
            return Err(StoreError::StaleRevision);
        }
        state
            .generations
            .get_mut(&expected.generation_id)
            .ok_or(StoreError::NotFound)?
            .protected_by_operations
            .insert(operation_id.to_owned());
        if let Some(generation) = state.generations.get_mut(&expected.generation_id) {
            generation.last_accessed_at_ms = Some(
                generation
                    .last_accessed_at_ms
                    .unwrap_or(generation.completed_at_ms.unwrap_or_default())
                    .max(now_ms),
            );
        }
        self.append_locked(&lock, &mut state, None, Some(lease))?;
        drop(lock);
        Ok(())
    }

    pub(crate) fn generation_manifest_only_observations(
        &self,
        generation_id: &str,
    ) -> Result<Vec<ObservationSnapshot>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        state
            .generations
            .get(generation_id)
            .map(|generation| generation.manifest_only_observations.clone())
            .ok_or(StoreError::NotFound)
    }

    pub fn interrupted_operations(&self) -> Result<Vec<InterruptedOperation>, StoreError> {
        let (_lock, state) = self.lock_and_load()?;
        let mut interrupted = Vec::new();
        for lease in state.active_leases.values() {
            let record = state.operation(&lease.operation_id)?;
            if !record.state.terminal() {
                interrupted.push(InterruptedOperation {
                    journal: state
                        .journals
                        .get(lease.operation_id.as_str())
                        .map(|encoded| decode_current(encoded.as_bytes()).map_err(StoreError::from))
                        .transpose()?,
                    record,
                    lease: lease.clone(),
                });
            }
        }
        interrupted.sort_by(|left, right| {
            left.record
                .request
                .operation_id()
                .cmp(right.record.request.operation_id())
        });
        Ok(interrupted)
    }
}
