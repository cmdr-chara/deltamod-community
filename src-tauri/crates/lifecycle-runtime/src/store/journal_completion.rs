use super::retention::release_generation_protection;
use super::*;

impl DurableLifecycleStore {
    pub fn write_manifest_temporary(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        _now_ms: u64,
    ) -> Result<LifecycleJournal, StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        validate_journal_binding(journal, record, lease, now_ms)?;
        if journal.phase != deltamod_product_contracts::OperationPhase::Committing
            || journal.manifest_commit_state != ManifestCommitState::NotStarted
            || !journal
                .mutations
                .iter()
                .all(|mutation| mutation.checkpoint == MutationCheckpoint::OutputVerified)
        {
            return Err(StoreError::InvalidTransition);
        }
        let mut payload = journal.clone().into_payload();
        payload.journal_sequence = journal
            .journal_sequence
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        payload.updated_at_ms = now_ms.max(journal.updated_at_ms);
        payload.manifest_commit_state = ManifestCommitState::TemporaryWritten;
        let next = LifecycleJournal::new(payload)?;
        validate_journal_binding(&next, record, lease, now_ms)?;
        require_exact_binding(&state, record, lease, journal, now_ms)?;
        let generation = state
            .generations
            .get(&journal.recovery_generation_id)
            .ok_or(StoreError::Corrupt("journal generation"))?;
        state.pending_manifests.insert(
            journal.operation_id.clone(),
            generation.target_manifest.clone(),
        );
        state
            .journals
            .insert(journal.operation_id.clone(), serde_json::to_string(&next)?);
        let result = self.append_locked(
            &lock,
            &mut state,
            Some(JournalCheckpointKind::ManifestTemporary),
            Some(lease),
        );
        drop(lock);
        result.map(|()| next)
    }

    pub fn publish_manifest<F>(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        _now_ms: u64,
        validate_claims: F,
    ) -> Result<LifecycleJournal, StoreError>
    where
        F: FnOnce() -> Result<(), FilesystemBoundaryError>,
    {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        validate_journal_binding(journal, record, lease, now_ms)?;
        if journal.phase != deltamod_product_contracts::OperationPhase::Committing
            || journal.manifest_commit_state != ManifestCommitState::TemporaryWritten
        {
            return Err(StoreError::InvalidTransition);
        }
        let mut payload = journal.clone().into_payload();
        payload.journal_sequence = journal
            .journal_sequence
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        payload.updated_at_ms = now_ms.max(journal.updated_at_ms);
        payload.manifest_commit_state = ManifestCommitState::Published;
        let next = LifecycleJournal::new(payload)?;
        validate_journal_binding(&next, record, lease, now_ms)?;
        require_exact_binding(&state, record, lease, journal, now_ms)?;
        let pending = state
            .pending_manifests
            .remove(&journal.operation_id)
            .ok_or(StoreError::Corrupt("missing temporary manifest"))?;
        let target_manifest = pending.decode()?;
        if target_manifest.generation() != journal.manifest_generation_after {
            return Err(StoreError::Corrupt("temporary manifest generation"));
        }
        if journal.operation == LifecycleOperationKind::ProfileSwitch {
            let commit = state
                .profile_switch_commits
                .get(&journal.operation_id)
                .ok_or(StoreError::Corrupt("missing profile switch commit"))?;
            if state.active_profiles.get(&journal.installation_id) != commit.previous.as_ref()
                || !commit.target.matches_manifest(&target_manifest)
            {
                return Err(StoreError::InvalidTransition);
            }
            state
                .active_profiles
                .insert(journal.installation_id.clone(), commit.target.clone());
        } else {
            state.active_profiles.remove(&journal.installation_id);
        }
        state
            .manifests
            .insert(journal.installation_id.clone(), pending);
        state
            .journals
            .insert(journal.operation_id.clone(), serde_json::to_string(&next)?);
        let result = self.append_locked_with_validation(
            &lock,
            &mut state,
            Some(JournalCheckpointKind::ManifestPublished),
            Some(lease),
            || validate_claims().map_err(StoreError::ManifestClaimChanged),
        );
        drop(lock);
        result.map(|()| next)
    }

    pub fn complete_manifest_only<F>(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        generation_id: &str,
        target: &InstallationManifest,
        result_fingerprint: &str,
        validate_claims: F,
    ) -> Result<OperationRecord, StoreError>
    where
        F: FnOnce() -> Result<(), FilesystemBoundaryError>,
    {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if !valid_id(generation_id, 128)
            || record.state != OperationState::Running
            || record.request.intent().kind == LifecycleOperationKind::ProfileSwitch
        {
            return Err(StoreError::InvalidTransition);
        }
        let next_revision = record
            .revision
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let mut payload = record.clone().into_payload();
        payload.state = OperationState::Succeeded;
        payload.phase = deltamod_product_contracts::OperationPhase::Complete;
        payload.revision = next_revision;
        payload.updated_at_ms = now_ms.max(record.updated_at_ms);
        payload.result_fingerprint = Some(result_fingerprint.to_owned());
        payload.error = None;
        let terminal = OperationRecord::new(payload)?;
        require_record_and_lease(&state, record, lease, now_ms)?;
        let previous = state.manifest(&lease.installation_id)?;
        let expected_generation = previous
            .as_ref()
            .map_or(Some(1), |manifest| manifest.generation().checked_add(1));
        if target.installation_id() != lease.installation_id
            || Some(target.generation()) != expected_generation
            || state.generations.contains_key(generation_id)
        {
            return Err(StoreError::InvalidTransition);
        }
        state.manifests.insert(
            lease.installation_id.clone(),
            EncodedManifest::encode(target)?,
        );
        state.active_profiles.remove(&lease.installation_id);
        state.operations.insert(
            record.request.operation_id().to_owned(),
            serde_json::to_string(&terminal)?,
        );
        state.active_leases.remove(&lease.installation_id);
        let completion_sequence = state
            .store_sequence
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        state.generations.insert(
            generation_id.to_owned(),
            StoredGeneration {
                generation_id: generation_id.to_owned(),
                installation_id: lease.installation_id.clone(),
                operation_id: record.request.operation_id().to_owned(),
                previous_manifest: previous.as_ref().map(EncodedManifest::encode).transpose()?,
                target_manifest: EncodedManifest::encode(target)?,
                started_at_ms: record.created_at_ms,
                completed_at_ms: Some(now_ms),
                completion_sequence: Some(completion_sequence),
                size_bytes: Some(0),
                last_accessed_at_ms: Some(now_ms),
                storage: None,
                viable: true,
                pinned: false,
                protected_by_operations: BTreeSet::new(),
                manifest_only_observations: Vec::new(),
                previous_active_profile: None,
                target_active_profile: None,
            },
        );
        release_generation_protection(&mut state, record.request.operation_id());
        let result = self.append_locked_with_validation(
            &lock,
            &mut state,
            Some(JournalCheckpointKind::ManifestOnlyCommit),
            Some(lease),
            || validate_claims().map_err(StoreError::ManifestClaimChanged),
        );
        drop(lock);
        result.map(|()| terminal)
    }

    /// Atomically publishes a manifest and its active-profile pointer for a
    /// profile switch that has no destination-file mutations.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn complete_profile_switch_manifest_only<F>(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        generation_id: &str,
        target: &InstallationManifest,
        result_fingerprint: &str,
        plan_fingerprint: &str,
        previous_profile: Option<&ActiveProfilePointer>,
        target_profile: &ActiveProfilePointer,
        validate_claims: F,
    ) -> Result<OperationRecord, StoreError>
    where
        F: FnOnce() -> Result<(), FilesystemBoundaryError>,
    {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if !valid_id(generation_id, 128)
            || !valid_sha256(plan_fingerprint)
            || record.state != OperationState::Running
            || record.request.intent().kind != LifecycleOperationKind::ProfileSwitch
            || !record
                .request
                .intent()
                .file_plan_fingerprint
                .as_deref()
                .is_some_and(|fingerprint| fingerprint.eq_ignore_ascii_case(plan_fingerprint))
        {
            return Err(StoreError::InvalidTransition);
        }
        let next_revision = record
            .revision
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let mut payload = record.clone().into_payload();
        payload.state = OperationState::Succeeded;
        payload.phase = deltamod_product_contracts::OperationPhase::Complete;
        payload.revision = next_revision;
        payload.updated_at_ms = now_ms.max(record.updated_at_ms);
        payload.result_fingerprint = Some(result_fingerprint.to_owned());
        payload.error = None;
        let terminal = OperationRecord::new(payload)?;
        require_record_and_lease(&state, record, lease, now_ms)?;
        let previous = state.manifest(&lease.installation_id)?;
        let expected_generation = previous
            .as_ref()
            .map_or(Some(1), |manifest| manifest.generation().checked_add(1));
        target_profile
            .validate()
            .map_err(|_| StoreError::InvalidTransition)?;
        if previous_profile != state.active_profiles.get(&lease.installation_id)
            || target.installation_id() != lease.installation_id
            || Some(target.generation()) != expected_generation
            || !target_profile.matches_manifest(target)
            || state.generations.contains_key(generation_id)
            || state
                .profile_switch_commits
                .contains_key(record.request.operation_id())
        {
            return Err(StoreError::InvalidTransition);
        }
        state.manifests.insert(
            lease.installation_id.clone(),
            EncodedManifest::encode(target)?,
        );
        state
            .active_profiles
            .insert(lease.installation_id.clone(), target_profile.clone());
        state.operations.insert(
            record.request.operation_id().to_owned(),
            serde_json::to_string(&terminal)?,
        );
        state.active_leases.remove(&lease.installation_id);
        let completion_sequence = state
            .store_sequence
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        state.generations.insert(
            generation_id.to_owned(),
            StoredGeneration {
                generation_id: generation_id.to_owned(),
                installation_id: lease.installation_id.clone(),
                operation_id: record.request.operation_id().to_owned(),
                previous_manifest: previous.as_ref().map(EncodedManifest::encode).transpose()?,
                target_manifest: EncodedManifest::encode(target)?,
                started_at_ms: record.created_at_ms,
                completed_at_ms: Some(now_ms),
                completion_sequence: Some(completion_sequence),
                size_bytes: Some(0),
                last_accessed_at_ms: Some(now_ms),
                storage: None,
                viable: true,
                pinned: false,
                protected_by_operations: BTreeSet::new(),
                manifest_only_observations: Vec::new(),
                previous_active_profile: previous_profile.cloned(),
                target_active_profile: Some(target_profile.clone()),
            },
        );
        release_generation_protection(&mut state, record.request.operation_id());
        let result = self.append_locked_with_validation(
            &lock,
            &mut state,
            Some(JournalCheckpointKind::ManifestOnlyCommit),
            Some(lease),
            || validate_claims().map_err(StoreError::ManifestClaimChanged),
        );
        drop(lock);
        result.map(|()| terminal)
    }

    /// Completes an exact-active replay under a fresh outer request without
    /// creating a new manifest generation or rewriting the profile pointer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn complete_profile_switch_noop<F>(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        result_fingerprint: &str,
        plan_fingerprint: &str,
        target_profile: &ActiveProfilePointer,
        validate_claims: F,
    ) -> Result<OperationRecord, StoreError>
    where
        F: FnOnce() -> Result<(), FilesystemBoundaryError>,
    {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if !valid_sha256(plan_fingerprint)
            || record.state != OperationState::Running
            || record.request.intent().kind != LifecycleOperationKind::ProfileSwitch
            || !record
                .request
                .intent()
                .file_plan_fingerprint
                .as_deref()
                .is_some_and(|fingerprint| fingerprint.eq_ignore_ascii_case(plan_fingerprint))
        {
            return Err(StoreError::InvalidTransition);
        }
        require_record_and_lease(&state, record, lease, now_ms)?;
        let manifest = state
            .manifest(&lease.installation_id)?
            .ok_or(StoreError::InvalidTransition)?;
        if state.active_profiles.get(&lease.installation_id) != Some(target_profile)
            || !target_profile.matches_manifest(&manifest)
            || state.journals.contains_key(record.request.operation_id())
            || state
                .profile_switch_commits
                .contains_key(record.request.operation_id())
        {
            return Err(StoreError::InvalidTransition);
        }
        let next_revision = record
            .revision
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let mut payload = record.clone().into_payload();
        payload.state = OperationState::Succeeded;
        payload.phase = deltamod_product_contracts::OperationPhase::Complete;
        payload.revision = next_revision;
        payload.updated_at_ms = now_ms.max(record.updated_at_ms);
        payload.result_fingerprint = Some(result_fingerprint.to_owned());
        payload.error = None;
        let terminal = OperationRecord::new(payload)?;
        state.operations.insert(
            record.request.operation_id().to_owned(),
            serde_json::to_string(&terminal)?,
        );
        state.active_leases.remove(&lease.installation_id);
        release_generation_protection(&mut state, record.request.operation_id());
        let result =
            self.append_locked_with_validation(&lock, &mut state, None, Some(lease), || {
                validate_claims().map_err(StoreError::ManifestClaimChanged)
            });
        drop(lock);
        result.map(|()| terminal)
    }
}
