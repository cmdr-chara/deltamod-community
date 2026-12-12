use super::retention::release_generation_protection;
use super::*;

impl OperationStore for DurableLifecycleStore {
    type Error = StoreError;

    fn acquire_or_replay(
        &mut self,
        request: &OperationRequest,
        owner_instance_id: &str,
        lease_id: &str,
        _now_ms: u64,
        lease_ttl_ms: u64,
    ) -> Result<AcquireOutcome, Self::Error> {
        request.validate()?;
        if !request.intent().kind.mutates_files()
            || !valid_id(owner_instance_id, 128)
            || !valid_id(lease_id, 128)
            || lease_ttl_ms == 0
        {
            return Err(StoreError::InvalidTransition);
        }
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        let expires_at_ms = now_ms
            .checked_add(lease_ttl_ms)
            .ok_or(StoreError::InvalidTransition)?;
        if let Some(encoded) = state.operations.get(request.operation_id()) {
            let existing: OperationRecord = decode_current(encoded.as_bytes())?;
            drop(lock);
            return if same_semantic_request(&existing, request) {
                Ok(AcquireOutcome::Existing(existing))
            } else {
                Err(StoreError::IdempotencyConflict)
            };
        }
        if let Some(operation_id) = state.idempotency.get(request.idempotency_key()) {
            let existing = state.operation(operation_id)?;
            drop(lock);
            return if same_semantic_request(&existing, request) {
                Ok(AcquireOutcome::Existing(existing))
            } else {
                Err(StoreError::IdempotencyConflict)
            };
        }
        if let Some(active) = state.active_leases.get(&request.intent().installation_id) {
            let outcome = AcquireOutcome::Busy {
                active_operation_id: active.operation_id.clone(),
                expires_at_ms: active.expires_at_ms,
            };
            drop(lock);
            return Ok(outcome);
        }
        let fencing_token = state
            .next_fencing_tokens
            .get(&request.intent().installation_id)
            .copied()
            .unwrap_or_default()
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let lease = OperationLease {
            installation_id: request.intent().installation_id.clone(),
            operation_id: request.operation_id().to_owned(),
            lease_id: lease_id.to_owned(),
            owner_instance_id: owner_instance_id.to_owned(),
            fencing_token,
            acquired_at_ms: now_ms,
            expires_at_ms,
        };
        lease.validate()?;
        let record = OperationRecord::new(OperationRecordPayload {
            request: request.clone(),
            state: OperationState::Running,
            phase: deltamod_product_contracts::OperationPhase::Preflight,
            revision: 1,
            fencing_token,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            result_fingerprint: None,
            error: None,
        })?;
        state
            .next_fencing_tokens
            .insert(request.intent().installation_id.clone(), fencing_token);
        state.operations.insert(
            request.operation_id().to_owned(),
            serde_json::to_string(&record)?,
        );
        state.idempotency.insert(
            request.idempotency_key().to_owned(),
            request.operation_id().to_owned(),
        );
        state
            .active_leases
            .insert(lease.installation_id.clone(), lease.clone());
        self.append_locked(&lock, &mut state, None, Some(&lease))?;
        drop(lock);
        Ok(AcquireOutcome::Acquired { lease, record })
    }

    fn compare_and_swap(
        &mut self,
        lease: &OperationLease,
        expected_revision: u64,
        next: &OperationRecord,
    ) -> Result<CompareAndSwapOutcome, Self::Error> {
        next.validate()?;
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        let current = state.operation(&lease.operation_id)?;
        if state.active_leases.get(&lease.installation_id) != Some(lease)
            || current.fencing_token != lease.fencing_token
            || !lease.active_at(now_ms)
        {
            drop(lock);
            return Ok(CompareAndSwapOutcome::LostLease);
        }
        if current.revision != expected_revision {
            let current_revision = current.revision;
            drop(lock);
            return Ok(CompareAndSwapOutcome::StaleRevision { current_revision });
        }
        let state_transition =
            current.state == next.state || current.state.can_transition_to(next.state);
        if !state_transition
            || current.state.terminal()
            || current.request != next.request
            || current.fencing_token != next.fencing_token
            || current.created_at_ms != next.created_at_ms
            || current.revision.checked_add(1) != Some(next.revision)
            || next.updated_at_ms < current.updated_at_ms
        {
            return Err(StoreError::InvalidTransition);
        }
        state
            .operations
            .insert(lease.operation_id.clone(), serde_json::to_string(next)?);
        if next.state.terminal() {
            state.active_leases.remove(&lease.installation_id);
            release_generation_protection(&mut state, next.request.operation_id());
        }
        self.append_locked(&lock, &mut state, None, Some(lease))?;
        drop(lock);
        Ok(CompareAndSwapOutcome::Stored(Box::new(next.clone())))
    }

    fn renew(
        &mut self,
        lease: &OperationLease,
        _now_ms: u64,
        lease_ttl_ms: u64,
    ) -> Result<Option<OperationLease>, Self::Error> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if lease_ttl_ms == 0 {
            return Ok(None);
        }
        let expires_at_ms = now_ms
            .checked_add(lease_ttl_ms)
            .ok_or(StoreError::InvalidTransition)?;
        if state.active_leases.get(&lease.installation_id) != Some(lease)
            || !lease.active_at(now_ms)
        {
            drop(lock);
            return Ok(None);
        }
        let mut renewed = lease.clone();
        renewed.expires_at_ms = expires_at_ms;
        renewed.validate()?;
        state
            .active_leases
            .insert(lease.installation_id.clone(), renewed.clone());
        self.append_locked(&lock, &mut state, None, Some(&renewed))?;
        drop(lock);
        Ok(Some(renewed))
    }

    fn release(&mut self, lease: &OperationLease) -> Result<bool, Self::Error> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if state.active_leases.get(&lease.installation_id) != Some(lease)
            || !lease.active_at(now_ms)
        {
            drop(lock);
            return Ok(false);
        }
        if !state.operation(&lease.operation_id)?.state.terminal() {
            return Err(StoreError::InvalidTransition);
        }
        state.active_leases.remove(&lease.installation_id);
        self.append_locked(&lock, &mut state, None, Some(lease))?;
        drop(lock);
        Ok(true)
    }
}

pub struct DurableMutationGuard<'a> {
    store: &'a mut DurableLifecycleStore,
    lock: File,
    state: PersistedState,
    lease: OperationLease,
    record: OperationRecord,
    journal: LifecycleJournal,
    fingerprint: String,
}

impl LifecycleMutationGuard for DurableMutationGuard<'_> {
    fn operation_id(&self) -> &str {
        self.journal.operation_id.as_str()
    }

    fn installation_id(&self) -> &str {
        self.journal.installation_id.as_str()
    }

    fn lease_id(&self) -> &str {
        self.lease.lease_id.as_str()
    }

    fn fencing_token(&self) -> u64 {
        self.lease.fencing_token
    }

    fn operation_revision(&self) -> u64 {
        self.record.revision
    }

    fn journal_sequence(&self) -> u64 {
        self.journal.journal_sequence
    }

    fn locked_journal_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn assert_current(&mut self, _now_ms: u64) -> Result<(), MutationFenceError> {
        let now_ms = self
            .store
            .persist_trusted_time_locked(&self.lock, &mut self.state)
            .map_err(|_| MutationFenceError::Store)?;
        self.store
            .verify_root_identity()
            .and_then(|()| self.store.verify_and_bind_lock(&self.lock).map(drop))
            .map_err(|_| MutationFenceError::Store)?;
        if self.state.active_leases.get(&self.lease.installation_id) != Some(&self.lease)
            || self.state.operation(&self.lease.operation_id).ok().as_ref() != Some(&self.record)
        {
            return Err(MutationFenceError::LostLease);
        }
        if !self.lease.active_at(now_ms) {
            return Err(MutationFenceError::Expired);
        }
        let journal = self
            .state
            .journal(&self.lease.operation_id)
            .map_err(|_| MutationFenceError::InvalidJournal)?;
        if journal.journal_sequence != self.journal.journal_sequence
            || journal
                .canonical_fingerprint()
                .map_err(|_| MutationFenceError::InvalidJournal)?
                != self.fingerprint
        {
            return Err(MutationFenceError::StaleJournalSequence);
        }
        Ok(())
    }

    fn checkpoint_after_side_effect(
        &mut self,
        now_ms: u64,
        transition: &ValidatedMutationTransition,
    ) -> Result<(), MutationFenceError> {
        self.assert_current(now_ms)?;
        if transition.current_journal() != &self.journal
            || transition.current_journal_fingerprint() != self.fingerprint
        {
            return Err(MutationFenceError::InvalidJournal);
        }
        let next = transition.next_journal();
        self.state.journals.insert(
            next.operation_id.clone(),
            serde_json::to_string(next).map_err(|_| MutationFenceError::Store)?,
        );
        self.store
            .append_locked(
                &self.lock,
                &mut self.state,
                Some(JournalCheckpointKind::Mutation {
                    index: next.mutations[transition.mutation_index()].index,
                    checkpoint: next.mutations[transition.mutation_index()].checkpoint,
                }),
                Some(&self.lease),
            )
            .map_err(|_| MutationFenceError::Store)?;
        self.journal = next.clone();
        self.fingerprint = next
            .canonical_fingerprint()
            .map_err(|_| MutationFenceError::InvalidJournal)?;
        Ok(())
    }

    fn checkpoint_after_reconciliation(
        &mut self,
        now_ms: u64,
        reconciliation: &ValidatedMutationReconciliation,
    ) -> Result<(), MutationFenceError> {
        self.assert_current(now_ms)?;
        if reconciliation.current_journal() != &self.journal
            || reconciliation.current_journal_fingerprint() != self.fingerprint
        {
            return Err(MutationFenceError::InvalidJournal);
        }
        let next = reconciliation.next_journal();
        self.state.journals.insert(
            next.operation_id.clone(),
            serde_json::to_string(next).map_err(|_| MutationFenceError::Store)?,
        );
        self.store
            .append_locked(
                &self.lock,
                &mut self.state,
                Some(JournalCheckpointKind::Mutation {
                    index: next.mutations[reconciliation.mutation_index()].index,
                    checkpoint: next.mutations[reconciliation.mutation_index()].checkpoint,
                }),
                Some(&self.lease),
            )
            .map_err(|_| MutationFenceError::Store)?;
        self.journal = next.clone();
        self.fingerprint = next
            .canonical_fingerprint()
            .map_err(|_| MutationFenceError::InvalidJournal)?;
        Ok(())
    }
}

impl LifecycleTransactionStore for DurableLifecycleStore {
    type Guard<'a>
        = DurableMutationGuard<'a>
    where
        Self: 'a;

    fn lock_mutation<'a>(
        &'a mut self,
        lease: &OperationLease,
        expected_record: &OperationRecord,
        expected_journal: &LifecycleJournal,
        _now_ms: u64,
    ) -> Result<Self::Guard<'a>, <Self as OperationStore>::Error> {
        let (lock, state, now_ms) = self.lock_and_load_authoritative()?;
        require_exact_binding(&state, expected_record, lease, expected_journal, now_ms)?;
        let fingerprint = expected_journal.canonical_fingerprint()?;
        Ok(DurableMutationGuard {
            store: self,
            lock,
            state,
            lease: lease.clone(),
            record: expected_record.clone(),
            journal: expected_journal.clone(),
            fingerprint,
        })
    }

    fn rebind_and_lock_recovery<'a>(
        &'a mut self,
        rebind: &ValidatedRecoveryRebind,
        _now_ms: u64,
    ) -> Result<Self::Guard<'a>, <Self as OperationStore>::Error> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        let stalled = state.operation(rebind.stalled_record().request.operation_id())?;
        let stalled_journal = state.journal(rebind.stalled_record().request.operation_id())?;
        let active = state
            .active_leases
            .get(&rebind.stalled_record().request.intent().installation_id)
            .ok_or(StoreError::LostLease)?;
        if stalled != *rebind.stalled_record()
            || stalled_journal != *rebind.stalled_journal()
            || stalled_journal.canonical_fingerprint()? != rebind.stalled_journal_fingerprint()
            || active.active_at(now_ms)
        {
            return Err(StoreError::StaleJournal);
        }
        state.operations.insert(
            rebind.recovery_record().request.operation_id().to_owned(),
            serde_json::to_string(rebind.recovery_record())?,
        );
        state.journals.insert(
            rebind.recovery_journal().operation_id.clone(),
            serde_json::to_string(rebind.recovery_journal())?,
        );
        state.active_leases.insert(
            rebind.recovery_lease().installation_id.clone(),
            rebind.recovery_lease().clone(),
        );
        self.append_locked(&lock, &mut state, None, Some(rebind.recovery_lease()))?;
        let fingerprint = rebind.recovery_journal().canonical_fingerprint()?;
        Ok(DurableMutationGuard {
            store: self,
            lock,
            state,
            lease: rebind.recovery_lease().clone(),
            record: rebind.recovery_record().clone(),
            journal: rebind.recovery_journal().clone(),
            fingerprint,
        })
    }
}
