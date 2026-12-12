use super::*;

impl PersistedState {
    pub(super) fn operation(&self, operation_id: &str) -> Result<OperationRecord, StoreError> {
        let encoded = self
            .operations
            .get(operation_id)
            .ok_or(StoreError::NotFound)?;
        decode_current(encoded.as_bytes()).map_err(StoreError::from)
    }

    pub(super) fn journal(&self, operation_id: &str) -> Result<LifecycleJournal, StoreError> {
        let encoded = self
            .journals
            .get(operation_id)
            .ok_or(StoreError::NotFound)?;
        decode_current(encoded.as_bytes()).map_err(StoreError::from)
    }

    pub(super) fn manifest(
        &self,
        installation_id: &str,
    ) -> Result<Option<InstallationManifest>, StoreError> {
        self.manifests
            .get(installation_id)
            .map(EncodedManifest::decode)
            .transpose()
    }

    pub(super) fn validate(&self) -> Result<(), StoreError> {
        if self.version != STORE_VERSION {
            return Err(StoreError::Corrupt("store version"));
        }
        let mut seen_idempotency = BTreeSet::new();
        for (operation_id, encoded) in &self.operations {
            let record: OperationRecord = decode_current(encoded.as_bytes())?;
            if record.request.operation_id() != operation_id
                || !seen_idempotency.insert(record.request.idempotency_key().to_owned())
                || self.idempotency.get(record.request.idempotency_key()) != Some(operation_id)
                || self
                    .next_fencing_tokens
                    .get(&record.request.intent().installation_id)
                    .copied()
                    .unwrap_or_default()
                    < record.fencing_token
            {
                return Err(StoreError::Corrupt("operation index"));
            }
            if !record.state.terminal()
                && self
                    .active_leases
                    .get(&record.request.intent().installation_id)
                    .is_none_or(|lease| {
                        lease.operation_id.as_str() != operation_id.as_str()
                            || lease.fencing_token != record.fencing_token
                    })
            {
                return Err(StoreError::Corrupt("unleased operation"));
            }
        }
        if self.idempotency.len() != seen_idempotency.len()
            || self.idempotency.iter().any(|(key, operation_id)| {
                !self.operations.contains_key(operation_id)
                    || self
                        .operation(operation_id)
                        .map_or(true, |record| record.request.idempotency_key() != key)
            })
        {
            return Err(StoreError::Corrupt("idempotency index"));
        }
        for (installation_id, lease) in &self.active_leases {
            lease.validate()?;
            let record = self.operation(&lease.operation_id)?;
            if installation_id != &lease.installation_id
                || record.state.terminal()
                || record.request.intent().installation_id != *installation_id
                || record.fencing_token != lease.fencing_token
            {
                return Err(StoreError::Corrupt("active lease"));
            }
        }
        for (operation_id, encoded) in &self.journals {
            let journal: LifecycleJournal = decode_current(encoded.as_bytes())?;
            let record = self.operation(operation_id)?;
            if journal.operation_id != *operation_id
                || journal.operation_id != record.request.operation_id()
                || journal.idempotency_key != record.request.idempotency_key()
                || !journal
                    .request_fingerprint
                    .eq_ignore_ascii_case(record.request.request_fingerprint())
                || journal.installation_id != record.request.intent().installation_id
                || journal.operation != record.request.intent().kind
                || journal.operation_revision != record.revision
                || journal.fencing_token != record.fencing_token
            {
                return Err(StoreError::Corrupt("journal index"));
            }
            if journal.phase != deltamod_product_contracts::OperationPhase::Complete
                && ((journal.operation == LifecycleOperationKind::ProfileSwitch)
                    != self.profile_switch_commits.contains_key(operation_id))
            {
                return Err(StoreError::Corrupt("profile switch journal binding"));
            }
        }
        for (installation_id, manifest) in &self.manifests {
            if manifest.decode()?.installation_id() != installation_id {
                return Err(StoreError::Corrupt("manifest index"));
            }
        }
        for (installation_id, pointer) in &self.active_profiles {
            pointer.validate()?;
            let manifest = self
                .manifests
                .get(installation_id)
                .ok_or(StoreError::Corrupt("active profile manifest"))?
                .decode()?;
            if pointer.installation_id() != installation_id || !pointer.matches_manifest(&manifest)
            {
                return Err(StoreError::Corrupt("active profile manifest binding"));
            }
        }
        for (operation_id, manifest) in &self.pending_manifests {
            let journal = self.journal(operation_id)?;
            if manifest.decode()?.installation_id() != journal.installation_id
                || journal.manifest_commit_state != ManifestCommitState::TemporaryWritten
            {
                return Err(StoreError::Corrupt("pending manifest"));
            }
        }
        let mut completion_sequences = BTreeSet::new();
        for (generation_id, generation) in &self.generations {
            if generation_id != &generation.generation_id
                || !valid_id(generation_id, 128)
                || generation.operation_id.is_empty()
                || generation.target_manifest.decode()?.installation_id()
                    != generation.installation_id
                || generation
                    .previous_manifest
                    .as_ref()
                    .map(EncodedManifest::decode)
                    .transpose()?
                    .as_ref()
                    .is_some_and(|manifest| {
                        manifest.installation_id() != generation.installation_id
                    })
                || generation
                    .completed_at_ms
                    .is_some_and(|completed| completed < generation.started_at_ms)
                || generation.completed_at_ms.is_some() != generation.completion_sequence.is_some()
                || generation.completed_at_ms.is_some()
                    != (generation.size_bytes.is_some() && generation.last_accessed_at_ms.is_some())
                || generation
                    .completed_at_ms
                    .zip(generation.last_accessed_at_ms)
                    .is_some_and(|(completed, accessed)| accessed < completed)
                || generation.storage.as_ref().is_some_and(|storage| {
                    !storage.valid()
                        || storage.generation_id() != generation_id
                        || storage.operation_id() != generation.operation_id
                        || generation.size_bytes != Some(storage.size_bytes())
                })
                || generation.completion_sequence.is_some_and(|sequence| {
                    sequence == 0
                        || sequence > self.store_sequence
                        || !completion_sequences.insert(sequence)
                })
            {
                return Err(StoreError::Corrupt("recovery generation"));
            }
            let generation_operation = self.operation(&generation.operation_id)?;
            let previous_manifest = generation
                .previous_manifest
                .as_ref()
                .map(EncodedManifest::decode)
                .transpose()?;
            let target_manifest = generation.target_manifest.decode()?;
            if (generation.target_active_profile.is_some()
                != (generation_operation.request.intent().kind
                    == LifecycleOperationKind::ProfileSwitch))
                || generation
                    .previous_active_profile
                    .as_ref()
                    .is_some_and(|pointer| {
                        previous_manifest
                            .as_ref()
                            .is_none_or(|manifest| !pointer.matches_manifest(manifest))
                    })
                || generation
                    .target_active_profile
                    .as_ref()
                    .is_some_and(|pointer| !pointer.matches_manifest(&target_manifest))
            {
                return Err(StoreError::Corrupt("recovery generation profile binding"));
            }
            for operation_id in &generation.protected_by_operations {
                let protector = self.operation(operation_id)?;
                if protector.state.terminal()
                    || protector.request.intent().kind
                        != deltamod_product_contracts::LifecycleOperationKind::Recover
                    || protector.request.intent().installation_id != generation.installation_id
                {
                    return Err(StoreError::Corrupt("recovery generation protection"));
                }
            }
            if generation
                .manifest_only_observations
                .iter()
                .any(|observation| observation.validate().is_err())
            {
                return Err(StoreError::Corrupt("generation claim observations"));
            }
            if !generation.manifest_only_observations.is_empty() {
                let journal = self.journal(&generation.operation_id)?;
                let target = generation.target_manifest.decode()?;
                let target_claims: BTreeMap<_, _> = target
                    .ledger
                    .claims
                    .iter()
                    .map(|claim| (claim.path_identity_key.as_str(), claim))
                    .collect();
                let mutation_identities: BTreeSet<_> = journal
                    .mutations
                    .iter()
                    .map(|mutation| mutation.path_identity_key.as_str())
                    .collect();
                let mut observation_identities = BTreeSet::new();
                for observation in &generation.manifest_only_observations {
                    let claim = target_claims.get(observation.path_identity_key.as_str());
                    let state_matches_target = match (&observation.state, claim) {
                        (
                            ObservedFileState::Regular {
                                sha256,
                                link_count: 1,
                                ..
                            },
                            Some(claim),
                        ) => {
                            observation.path == claim.path
                                && sha256.eq_ignore_ascii_case(&claim.sha256)
                        }
                        (ObservedFileState::Missing, None) => true,
                        _ => false,
                    };
                    if observation.root_identity != journal.transaction_root
                        || mutation_identities.contains(observation.path_identity_key.as_str())
                        || !observation_identities.insert(observation.path_identity_key.as_str())
                        || !state_matches_target
                    {
                        return Err(StoreError::Corrupt("generation claim observation binding"));
                    }
                }
            }
        }
        for (generation_id, tombstone) in &self.pending_generation_deletions {
            let generation = self
                .generations
                .get(generation_id)
                .ok_or(StoreError::Corrupt("pending generation deletion"))?;
            if !tombstone.valid()
                || tombstone.generation_id() != generation_id
                || tombstone.installation_id() != generation.installation_id
                || tombstone.operation_id() != generation.operation_id
                || tombstone.completion_sequence() != generation.completion_sequence.unwrap_or(0)
                || tombstone.size_bytes() != generation.size_bytes.unwrap_or(0)
                || tombstone.last_accessed_at_ms() != generation.last_accessed_at_ms.unwrap_or(0)
                || tombstone.storage() != generation.storage.as_ref()
            {
                return Err(StoreError::Corrupt("pending generation deletion"));
            }
        }
        for (operation_id, commit) in &self.profile_switch_commits {
            commit
                .previous
                .as_ref()
                .map_or(Ok(()), ActiveProfilePointer::validate)?;
            commit.target.validate()?;
            let record = self.operation(operation_id)?;
            let journal = self.journal(operation_id)?;
            let generation = self
                .generations
                .get(&journal.recovery_generation_id)
                .ok_or(StoreError::Corrupt("profile switch generation"))?;
            let expected_active = if journal.manifest_commit_state == ManifestCommitState::Published
            {
                Some(&commit.target)
            } else {
                commit.previous.as_ref()
            };
            if commit.operation_id != *operation_id
                || !valid_sha256(&commit.plan_fingerprint)
                || record.state.terminal()
                || record.request.intent().kind != LifecycleOperationKind::ProfileSwitch
                || !record
                    .request
                    .intent()
                    .file_plan_fingerprint
                    .as_deref()
                    .is_some_and(|fingerprint| {
                        fingerprint.eq_ignore_ascii_case(&commit.plan_fingerprint)
                    })
                || journal.operation != LifecycleOperationKind::ProfileSwitch
                || journal.phase == deltamod_product_contracts::OperationPhase::Complete
                || commit.target.installation_id() != journal.installation_id
                || generation.previous_active_profile != commit.previous
                || generation.target_active_profile.as_ref() != Some(&commit.target)
                || self.active_profiles.get(&journal.installation_id) != expected_active
            {
                return Err(StoreError::Corrupt("profile switch commit"));
            }
        }
        Ok(())
    }
}
