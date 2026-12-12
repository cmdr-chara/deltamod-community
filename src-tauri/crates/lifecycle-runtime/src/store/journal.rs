use super::retention::release_generation_protection;
use super::*;

impl DurableLifecycleStore {
    pub fn assert_lease_current(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
    ) -> Result<(), StoreError> {
        let (lock, state, now_ms) = self.lock_and_load_authoritative()?;
        let result = require_record_and_lease(&state, record, lease, now_ms);
        drop(lock);
        result
    }

    // These arguments form one durable compare-and-swap boundary; grouping them
    // would obscure the operation/lease bindings enforced below.
    #[allow(clippy::too_many_arguments)]
    pub fn create_journal(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        previous_manifest: Option<&InstallationManifest>,
        target_manifest: &InstallationManifest,
        manifest_only_observations: &[ObservationSnapshot],
        _now_ms: u64,
    ) -> Result<(), StoreError> {
        self.create_journal_bound(
            record,
            lease,
            journal,
            previous_manifest,
            target_manifest,
            manifest_only_observations,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_profile_switch_journal(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        previous_manifest: Option<&InstallationManifest>,
        target_manifest: &InstallationManifest,
        manifest_only_observations: &[ObservationSnapshot],
        plan_fingerprint: &str,
        previous_profile: Option<&ActiveProfilePointer>,
        target_profile: &ActiveProfilePointer,
    ) -> Result<(), StoreError> {
        let commit = StoredProfileSwitchCommit {
            operation_id: record.request.operation_id().to_owned(),
            plan_fingerprint: plan_fingerprint.to_owned(),
            previous: previous_profile.cloned(),
            target: target_profile.clone(),
        };
        self.create_journal_bound(
            record,
            lease,
            journal,
            previous_manifest,
            target_manifest,
            manifest_only_observations,
            Some(commit),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_journal_bound(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        previous_manifest: Option<&InstallationManifest>,
        target_manifest: &InstallationManifest,
        manifest_only_observations: &[ObservationSnapshot],
        profile_commit: Option<StoredProfileSwitchCommit>,
    ) -> Result<(), StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        validate_journal_binding(journal, record, lease, now_ms)?;
        if journal.journal_sequence != 1
            || journal.manifest_generation_before
                != previous_manifest.map_or(0, InstallationManifest::generation)
            || journal.manifest_generation_after != target_manifest.generation()
            || journal.installation_id != target_manifest.installation_id()
            || ((journal.operation == LifecycleOperationKind::ProfileSwitch)
                != profile_commit.is_some())
        {
            return Err(StoreError::InvalidTransition);
        }
        let current = state.operation(record.request.operation_id())?;
        require_record_and_lease(&state, &current, lease, now_ms)?;
        if current != *record
            || state.journals.contains_key(record.request.operation_id())
            || state
                .generations
                .contains_key(&journal.recovery_generation_id)
            || state
                .profile_switch_commits
                .contains_key(record.request.operation_id())
            || state.manifest(&journal.installation_id)? != previous_manifest.cloned()
        {
            return Err(StoreError::StaleJournal);
        }
        if let Some(commit) = &profile_commit {
            commit
                .previous
                .as_ref()
                .map_or(Ok(()), ActiveProfilePointer::validate)
                .map_err(|_| StoreError::InvalidTransition)?;
            commit
                .target
                .validate()
                .map_err(|_| StoreError::InvalidTransition)?;
            if !valid_sha256(&commit.plan_fingerprint)
                || !record
                    .request
                    .intent()
                    .file_plan_fingerprint
                    .as_deref()
                    .is_some_and(|fingerprint| {
                        fingerprint.eq_ignore_ascii_case(&commit.plan_fingerprint)
                    })
                || state.active_profiles.get(&journal.installation_id) != commit.previous.as_ref()
                || !commit.target.matches_manifest(target_manifest)
            {
                return Err(StoreError::InvalidTransition);
            }
        }
        state.journals.insert(
            journal.operation_id.clone(),
            serde_json::to_string(journal)?,
        );
        state.generations.insert(
            journal.recovery_generation_id.clone(),
            StoredGeneration {
                generation_id: journal.recovery_generation_id.clone(),
                installation_id: journal.installation_id.clone(),
                operation_id: journal.operation_id.clone(),
                previous_manifest: previous_manifest.map(EncodedManifest::encode).transpose()?,
                target_manifest: EncodedManifest::encode(target_manifest)?,
                started_at_ms: journal.started_at_ms,
                completed_at_ms: None,
                completion_sequence: None,
                size_bytes: None,
                last_accessed_at_ms: Some(journal.started_at_ms),
                storage: None,
                viable: false,
                pinned: journal.pinned,
                protected_by_operations: BTreeSet::new(),
                manifest_only_observations: manifest_only_observations.to_vec(),
                previous_active_profile: profile_commit
                    .as_ref()
                    .and_then(|commit| commit.previous.clone()),
                target_active_profile: profile_commit.as_ref().map(|commit| commit.target.clone()),
            },
        );
        if let Some(commit) = profile_commit {
            state
                .profile_switch_commits
                .insert(journal.operation_id.clone(), commit);
        }
        let result = self.append_locked(
            &lock,
            &mut state,
            Some(JournalCheckpointKind::JournalCreated),
            Some(lease),
        );
        drop(lock);
        result
    }

    pub fn checkpoint_mutation(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        current: &LifecycleJournal,
        next: &LifecycleJournal,
        mutation_index: usize,
        _now_ms: u64,
    ) -> Result<(), StoreError> {
        let validation_now_ms = lease.acquired_at_ms;
        validate_journal_binding(current, record, lease, validation_now_ms)?;
        validate_journal_binding(next, record, lease, validation_now_ms)?;
        let current_mutation = current
            .mutations
            .get(mutation_index)
            .ok_or(StoreError::InvalidTransition)?;
        let next_mutation = next
            .mutations
            .get(mutation_index)
            .ok_or(StoreError::InvalidTransition)?;
        let allowed = match (current_mutation.checkpoint, next_mutation.checkpoint) {
            (MutationCheckpoint::Planned, MutationCheckpoint::Staged) => {
                current_mutation.action != deltamod_product_contracts::MutationAction::Delete
                    && next_mutation.staging_sha256 == next_mutation.expected_sha256
            }
            (MutationCheckpoint::Staged, MutationCheckpoint::BackupVerified) => {
                current_mutation.action == deltamod_product_contracts::MutationAction::Replace
                    && next_mutation.backup_sha256 == next_mutation.previous_sha256
            }
            (MutationCheckpoint::Planned, MutationCheckpoint::BackupVerified) => {
                current_mutation.action == deltamod_product_contracts::MutationAction::Delete
                    && next_mutation.backup_sha256 == next_mutation.previous_sha256
            }
            (MutationCheckpoint::Applied, MutationCheckpoint::OutputVerified) => true,
            _ => false,
        };
        let mut expected = current.clone().into_payload();
        expected.journal_sequence = next.journal_sequence;
        expected.updated_at_ms = next.updated_at_ms;
        expected.mutations[mutation_index] = next_mutation.clone();
        if !allowed
            || current.journal_sequence.checked_add(1) != Some(next.journal_sequence)
            || next.updated_at_ms < current.updated_at_ms
            || next.clone().into_payload() != expected
        {
            return Err(StoreError::InvalidTransition);
        }
        self.cas_journal_locked(
            record,
            lease,
            current,
            next,
            validation_now_ms,
            JournalCheckpointKind::Mutation {
                index: next_mutation.index,
                checkpoint: next_mutation.checkpoint,
            },
        )
    }

    pub fn transition_phase(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        next_phase: deltamod_product_contracts::OperationPhase,
        _now_ms: u64,
    ) -> Result<(OperationRecord, LifecycleJournal), StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        use deltamod_product_contracts::OperationPhase;
        validate_journal_binding(journal, record, lease, now_ms)?;
        let allowed = matches!(
            (journal.phase, next_phase),
            (OperationPhase::Preflight, OperationPhase::Staging)
                | (OperationPhase::Staging, OperationPhase::BackingUp)
                | (OperationPhase::BackingUp, OperationPhase::Applying)
                | (OperationPhase::Applying, OperationPhase::Verifying)
                | (OperationPhase::Verifying, OperationPhase::Committing)
                | (OperationPhase::Committing, OperationPhase::CleaningUp)
                | (OperationPhase::RollingBack, OperationPhase::CleaningUp)
        );
        if !allowed || record.state.terminal() {
            return Err(StoreError::InvalidTransition);
        }
        let next_revision = record
            .revision
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let mut next_record_payload = record.clone().into_payload();
        next_record_payload.phase = next_phase;
        next_record_payload.revision = next_revision;
        next_record_payload.updated_at_ms = now_ms.max(record.updated_at_ms);
        let next_record = OperationRecord::new(next_record_payload)?;
        let mut next_journal_payload = journal.clone().into_payload();
        next_journal_payload.phase = next_phase;
        next_journal_payload.operation_revision = next_revision;
        next_journal_payload.journal_sequence = journal
            .journal_sequence
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        next_journal_payload.updated_at_ms = now_ms.max(journal.updated_at_ms);
        let next_journal = LifecycleJournal::new(next_journal_payload)?;
        validate_journal_binding(&next_journal, &next_record, lease, now_ms)?;
        require_exact_binding(&state, record, lease, journal, now_ms)?;
        state.operations.insert(
            record.request.operation_id().to_owned(),
            serde_json::to_string(&next_record)?,
        );
        state.journals.insert(
            journal.operation_id.clone(),
            serde_json::to_string(&next_journal)?,
        );
        let result = self.append_locked(
            &lock,
            &mut state,
            Some(JournalCheckpointKind::Phase(next_phase)),
            Some(lease),
        );
        drop(lock);
        result.map(|()| (next_record, next_journal))
    }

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

    pub fn fail_without_journal(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        error: ProductError,
        _now_ms: u64,
    ) -> Result<OperationRecord, StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        let next_revision = record
            .revision
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let mut payload = record.clone().into_payload();
        payload.state = OperationState::Failed;
        payload.phase = deltamod_product_contracts::OperationPhase::Complete;
        payload.revision = next_revision;
        payload.updated_at_ms = now_ms.max(record.updated_at_ms);
        payload.error = Some(error);
        payload.result_fingerprint = None;
        let terminal = OperationRecord::new(payload)?;
        require_record_and_lease(&state, record, lease, now_ms)?;
        if state.journals.contains_key(record.request.operation_id()) {
            return Err(StoreError::InvalidTransition);
        }
        state.operations.insert(
            record.request.operation_id().to_owned(),
            serde_json::to_string(&terminal)?,
        );
        state.active_leases.remove(&lease.installation_id);
        release_generation_protection(&mut state, record.request.operation_id());
        self.append_locked(&lock, &mut state, None, Some(lease))?;
        drop(lock);
        Ok(terminal)
    }

    pub fn begin_failed_rollback(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        error: ProductError,
    ) -> Result<(OperationRecord, LifecycleJournal), StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        validate_journal_binding(journal, record, lease, now_ms)?;
        if record.state != OperationState::Running
            || matches!(
                journal.phase,
                deltamod_product_contracts::OperationPhase::Complete
                    | deltamod_product_contracts::OperationPhase::CleaningUp
            )
            || journal.manifest_commit_state != ManifestCommitState::NotStarted
            || journal.recovery_disposition() != JournalDisposition::RollBack
        {
            return Err(StoreError::InvalidTransition);
        }
        require_exact_binding(&state, record, lease, journal, now_ms)?;
        let mut record_payload = record.clone().into_payload();
        record_payload.state = OperationState::RecoveryRequired;
        record_payload.phase = deltamod_product_contracts::OperationPhase::RollingBack;
        record_payload.updated_at_ms = now_ms.max(record.updated_at_ms);
        record_payload.result_fingerprint = None;
        record_payload.error = Some(error);
        let rollback_record = OperationRecord::new(record_payload)?;
        let mut journal_payload = journal.clone().into_payload();
        journal_payload.phase = deltamod_product_contracts::OperationPhase::RollingBack;
        journal_payload.updated_at_ms = now_ms.max(journal.updated_at_ms);
        let rollback_journal = LifecycleJournal::new(journal_payload)?;
        validate_journal_binding(&rollback_journal, &rollback_record, lease, now_ms)?;
        state.operations.insert(
            record.request.operation_id().to_owned(),
            serde_json::to_string(&rollback_record)?,
        );
        state.journals.insert(
            journal.operation_id.clone(),
            serde_json::to_string(&rollback_journal)?,
        );
        self.append_locked(
            &lock,
            &mut state,
            Some(JournalCheckpointKind::Phase(
                deltamod_product_contracts::OperationPhase::RollingBack,
            )),
            Some(lease),
        )?;
        drop(lock);
        Ok((rollback_record, rollback_journal))
    }

    pub fn terminalize(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        journal: &LifecycleJournal,
        terminalization: Terminalization,
    ) -> Result<(OperationRecord, LifecycleJournal), StoreError> {
        use deltamod_product_contracts::OperationPhase;
        let Terminalization {
            state,
            error,
            result_fingerprint,
            now_ms: _,
        } = terminalization;
        let (lock, mut durable, now_ms) = self.lock_and_load_authoritative()?;
        validate_journal_binding(journal, record, lease, now_ms)?;
        if journal.phase != OperationPhase::CleaningUp {
            return Err(StoreError::InvalidTransition);
        }
        let committed = journal.manifest_commit_state == ManifestCommitState::Published;
        let rolled_back = journal.manifest_commit_state == ManifestCommitState::NotStarted
            && journal.mutations.iter().all(|mutation| {
                matches!(
                    mutation.checkpoint,
                    MutationCheckpoint::NoEffect | MutationCheckpoint::RolledBack
                )
            });
        let terminal_state_matches = match state {
            OperationState::Succeeded => committed && error.is_none(),
            OperationState::Failed | OperationState::Cancelled => rolled_back && error.is_some(),
            OperationState::Recovered => committed || rolled_back,
            _ => false,
        };
        if !terminal_state_matches {
            return Err(StoreError::InvalidTransition);
        }
        let revision = record
            .revision
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let mut record_payload = record.clone().into_payload();
        record_payload.state = state;
        record_payload.phase = OperationPhase::Complete;
        record_payload.revision = revision;
        record_payload.updated_at_ms = now_ms.max(record.updated_at_ms);
        record_payload.error = error;
        record_payload.result_fingerprint = result_fingerprint;
        let terminal_record = OperationRecord::new(record_payload)?;
        let mut journal_payload = journal.clone().into_payload();
        journal_payload.phase = OperationPhase::Complete;
        journal_payload.operation_revision = revision;
        journal_payload.journal_sequence = journal
            .journal_sequence
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        journal_payload.updated_at_ms = now_ms.max(journal.updated_at_ms);
        let terminal_journal = LifecycleJournal::new(journal_payload)?;
        require_exact_binding(&durable, record, lease, journal, now_ms)?;
        durable.operations.insert(
            record.request.operation_id().to_owned(),
            serde_json::to_string(&terminal_record)?,
        );
        durable.journals.insert(
            journal.operation_id.clone(),
            serde_json::to_string(&terminal_journal)?,
        );
        durable.active_leases.remove(&lease.installation_id);
        durable.pending_manifests.remove(&journal.operation_id);
        let removed_profile_commit = durable.profile_switch_commits.remove(&journal.operation_id);
        if (journal.operation == LifecycleOperationKind::ProfileSwitch)
            != removed_profile_commit.is_some()
        {
            return Err(StoreError::Corrupt("terminal profile switch commit"));
        }
        release_generation_protection(&mut durable, record.request.operation_id());
        let completion_sequence = durable
            .store_sequence
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let generation = durable
            .generations
            .get_mut(&journal.recovery_generation_id)
            .ok_or(StoreError::Corrupt("terminal generation"))?;
        generation.completed_at_ms = Some(now_ms);
        generation.completion_sequence = Some(completion_sequence);
        generation.last_accessed_at_ms = Some(now_ms);
        generation.viable = committed;
        if committed {
            // The exact filesystem size is bound immediately after cleanup.
            // Until then the completed generation must still satisfy the
            // durable shape invariant without claiming measured bytes.
            generation.size_bytes.get_or_insert(0);
        } else {
            generation.size_bytes = Some(0);
            generation.storage = None;
        }
        let result = self.append_locked(
            &lock,
            &mut durable,
            Some(JournalCheckpointKind::Terminal(state)),
            Some(lease),
        );
        drop(lock);
        result.map(|()| (terminal_record, terminal_journal))
    }

    pub fn recover_abandoned_preflight(
        &mut self,
        interrupted: &InterruptedOperation,
        _now_ms: u64,
    ) -> Result<OperationRecord, StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        if interrupted.journal.is_some()
            || interrupted.record.state.terminal()
            || interrupted.lease.active_at(now_ms)
        {
            return Err(StoreError::InvalidTransition);
        }
        let revision = interrupted
            .record
            .revision
            .checked_add(1)
            .ok_or(StoreError::SequenceExhausted)?;
        let mut payload = interrupted.record.clone().into_payload();
        payload.state = OperationState::Recovered;
        payload.phase = deltamod_product_contracts::OperationPhase::Complete;
        payload.revision = revision;
        payload.updated_at_ms = now_ms.max(interrupted.record.updated_at_ms);
        payload.error = None;
        let terminal = OperationRecord::new(payload)?;
        let current = state.operation(interrupted.record.request.operation_id())?;
        if current != interrupted.record
            || state.active_leases.get(&interrupted.lease.installation_id)
                != Some(&interrupted.lease)
        {
            return Err(StoreError::StaleRevision);
        }
        state.operations.insert(
            terminal.request.operation_id().to_owned(),
            serde_json::to_string(&terminal)?,
        );
        state
            .active_leases
            .remove(&interrupted.lease.installation_id);
        release_generation_protection(&mut state, interrupted.record.request.operation_id());
        self.append_locked(&lock, &mut state, None, None)?;
        drop(lock);
        Ok(terminal)
    }

    fn cas_journal_locked(
        &mut self,
        record: &OperationRecord,
        lease: &OperationLease,
        current: &LifecycleJournal,
        next: &LifecycleJournal,
        _now_ms: u64,
        checkpoint: JournalCheckpointKind,
    ) -> Result<(), StoreError> {
        let (lock, mut state, now_ms) = self.lock_and_load_authoritative()?;
        require_exact_binding(&state, record, lease, current, now_ms)?;
        state
            .journals
            .insert(current.operation_id.clone(), serde_json::to_string(next)?);
        let result = self.append_locked(&lock, &mut state, Some(checkpoint), Some(lease));
        drop(lock);
        result
    }
}
