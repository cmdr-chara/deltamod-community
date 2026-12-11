use super::*;

impl ReleaseARuntime {
    pub(super) fn acquire(
        &mut self,
        request: &OperationRequest,
        identity: &ExecutionIdentity,
    ) -> Result<(OperationRecord, OperationLease), LifecycleOutcome> {
        let now_ms = self.store.now_ms();
        match self.store.acquire_or_replay(
            request,
            &identity.owner_instance_id,
            &identity.lease_id,
            now_ms,
            identity.lease_ttl_ms,
        ) {
            Ok(AcquireOutcome::Acquired { record, lease }) => Ok((record, lease)),
            Ok(AcquireOutcome::Existing(operation)) => Err(LifecycleOutcome::Existing {
                operation: Box::new(operation),
            }),
            Ok(AcquireOutcome::Busy {
                active_operation_id,
                expires_at_ms,
            }) => Err(LifecycleOutcome::Busy {
                error: Box::new(product_error(
                    ProductErrorCode::InstallationBusy,
                    "lifecycle.installation_busy",
                    Some(request.operation_id()),
                    Some(OperationPhase::Preflight),
                    true,
                    RecoveryAction::Retry,
                )),
                active_operation_id,
                expires_at_ms,
            }),
            Err(StoreError::IdempotencyConflict) => Err(LifecycleOutcome::Rejected {
                operation: None,
                error: Box::new(product_error(
                    ProductErrorCode::IdempotencyConflict,
                    "lifecycle.idempotency_conflict",
                    Some(request.operation_id()),
                    Some(OperationPhase::Preflight),
                    false,
                    RecoveryAction::NoAction,
                )),
                conflict: None,
                preflight: None,
            }),
            Err(error) => Err(LifecycleOutcome::Rejected {
                operation: None,
                error: Box::new(product_error(
                    store_error_code(&error),
                    "lifecycle.store_failed",
                    Some(request.operation_id()),
                    Some(OperationPhase::Preflight),
                    false,
                    RecoveryAction::NoAction,
                )),
                conflict: None,
                preflight: None,
            }),
        }
    }

    pub(super) fn preflight_install<W: LifecycleWorkspace>(
        &self,
        plan: &ValidatedInstallPlan,
        record: OperationRecord,
        lease: OperationLease,
        workspace: &W,
    ) -> Result<PreparedOperation, PreflightFailure> {
        let transaction_root = workspace
            .transaction_root_identity()
            .map_err(|error| preflight_filesystem_error(plan.request(), error, None))?;
        let previous_manifest = self
            .store
            .manifest(&plan.request().intent().installation_id)
            .map_err(|_| preflight_internal(plan.request(), None))?;
        let previous_record = previous_manifest.as_ref().and_then(|manifest| {
            manifest
                .records
                .iter()
                .find(|installed| installed.instance_id == plan.metadata().instance_id)
                .cloned()
        });
        if (plan.request().intent().kind == LifecycleOperationKind::Install
            && previous_record.is_some())
            || (plan.request().intent().kind == LifecycleOperationKind::Update
                && previous_record.is_none())
        {
            return Err(preflight_invalid(plan.request(), None));
        }
        let existing_claims = previous_manifest
            .as_ref()
            .map_or(&[][..], |manifest| manifest.ledger.claims.as_slice());
        let mut effective_claims = existing_claims.to_vec();
        let mut proposed = Vec::with_capacity(plan.files().len());
        let mut manifest_only_observations = Vec::with_capacity(plan.files().len());
        for file in plan.files() {
            let observation = workspace
                .observe_preflight_no_follow(&transaction_root, &file.path)
                .map_err(|error| preflight_filesystem_error(plan.request(), error, None))?;
            validate_preflight_observation(
                &observation,
                &transaction_root,
                &file.path,
                &file.path_identity_key,
            )
            .map_err(|error| preflight_filesystem_error(plan.request(), error, None))?;
            if let Some(expected) = file.expected_previous_sha256.as_deref() {
                if effective_claims
                    .iter()
                    .any(|claim| claim.path_identity_key == file.path_identity_key)
                {
                    return Err(preflight_invalid(plan.request(), None));
                }
                if let ObservedFileState::Regular {
                    sha256,
                    file_id,
                    link_count: 1,
                } = &observation.state
                {
                    if sha256.eq_ignore_ascii_case(expected) && valid_id(file_id, 256) {
                        effective_claims.push(FileClaim {
                            path: file.path.clone(),
                            path_identity_key: file.path_identity_key.clone(),
                            sha256: expected.to_ascii_lowercase(),
                            owners: BTreeSet::from([plan.metadata().instance_id.clone()]),
                        });
                    }
                }
            }
            proposed.push(ProposedClaim {
                observation,
                sha256: file.sha256.to_ascii_lowercase(),
            });
        }
        let analysis = analyze_install_claims(
            &plan.request().intent().installation_id,
            &transaction_root,
            &plan.metadata().instance_id,
            &effective_claims,
            &proposed,
        )
        .map_err(|_| preflight_invalid(plan.request(), None))?;
        let actions = match analysis {
            ClaimAnalysis::Ready(actions) => actions,
            ClaimAnalysis::Blocked(conflict) => {
                let code = conflict_code(&conflict);
                return Err(PreflightFailure {
                    error: Box::new(product_error(
                        code,
                        "lifecycle.conflict_detected",
                        Some(plan.request().operation_id()),
                        Some(OperationPhase::Preflight),
                        true,
                        RecoveryAction::ResolveConflict,
                    )),
                    conflict: Some(Box::new(conflict)),
                    report: None,
                });
            }
        };
        let generation = next_manifest_generation(previous_manifest.as_ref())
            .map_err(|_| preflight_invalid(plan.request(), None))?;
        let mut claims: BTreeMap<String, FileClaim> = effective_claims
            .iter()
            .cloned()
            .map(|claim| (claim.path_identity_key.clone(), claim))
            .collect();
        let mut prepared_mutations = Vec::new();
        let mut report_files = Vec::new();
        let planned_identities: BTreeSet<_> = plan
            .files()
            .iter()
            .map(|file| file.path_identity_key.clone())
            .collect();
        for ((file, proposal), action) in plan.files().iter().zip(proposed.iter()).zip(actions) {
            let previous = claims.get(&file.path_identity_key).cloned();
            let (report_action, mutation_action) = match &action {
                ClaimAction::Create(_) => {
                    (PreflightFileAction::Create, Some(MutationAction::Create))
                }
                ClaimAction::AddOwner(_) => (PreflightFileAction::CoOwnIdentical, None),
                ClaimAction::Replace(_) => {
                    (PreflightFileAction::Replace, Some(MutationAction::Replace))
                }
            };
            let next_claim = match action {
                ClaimAction::Create(claim)
                | ClaimAction::AddOwner(claim)
                | ClaimAction::Replace(claim) => claim,
            };
            claims.insert(next_claim.path_identity_key.clone(), next_claim);
            if let Some(action) = mutation_action {
                let index = u32::try_from(prepared_mutations.len())
                    .map_err(|_| preflight_invalid(plan.request(), None))?;
                let staging_path = generated_path("staging", index)
                    .map_err(|_| preflight_invalid(plan.request(), None))?;
                let backup_path = (action == MutationAction::Replace)
                    .then(|| generated_path("backup", index))
                    .transpose()
                    .map_err(|_| preflight_invalid(plan.request(), None))?;
                prepared_mutations.push(PreparedMutation {
                    mutation: JournalMutation {
                        index,
                        path: file.path.clone(),
                        path_identity_key: file.path_identity_key.clone(),
                        action,
                        checkpoint: MutationCheckpoint::Planned,
                        previous_sha256: previous.as_ref().map(|claim| claim.sha256.clone()),
                        expected_sha256: Some(file.sha256.to_ascii_lowercase()),
                        staging_path: Some(staging_path),
                        staging_sha256: None,
                        backup_path,
                        backup_sha256: None,
                    },
                    source: Some(file.source.clone()),
                });
            } else {
                manifest_only_observations.push(proposal.observation.clone());
            }
            report_files.push(PreflightFile {
                path: file.path.clone(),
                path_identity_key: file.path_identity_key.clone(),
                action: report_action,
                previous_sha256: previous.as_ref().map(|claim| claim.sha256.clone()),
                proposed_sha256: Some(file.sha256.to_ascii_lowercase()),
                existing_owners: previous.map_or_else(BTreeSet::new, |claim| claim.owners),
                backup_required: mutation_action == Some(MutationAction::Replace),
            });
        }
        if let Some(previous_record) = &previous_record {
            let mut removal_conflicts = Vec::new();
            for old_file in previous_record
                .files
                .iter()
                .filter(|file| !planned_identities.contains(&file.path_identity_key))
            {
                let claim = claims
                    .get(&old_file.path_identity_key)
                    .cloned()
                    .ok_or_else(|| preflight_invalid(plan.request(), None))?;
                let observation = workspace
                    .observe_preflight_no_follow(&transaction_root, &old_file.path)
                    .map_err(|error| preflight_filesystem_error(plan.request(), error, None))?;
                match plan_uninstall_claim(
                    &plan.metadata().instance_id,
                    &claim,
                    &transaction_root,
                    observation.clone(),
                )
                .map_err(|_| preflight_invalid(plan.request(), None))?
                {
                    UninstallAction::KeepForOtherOwners(next) => {
                        manifest_only_observations.push(observation);
                        claims.insert(next.path_identity_key.clone(), next);
                        report_files.push(preflight_from_claim(
                            &claim,
                            PreflightFileAction::KeepForOtherOwners,
                            false,
                        ));
                    }
                    UninstallAction::Delete { path } => {
                        claims.remove(&claim.path_identity_key);
                        let index = u32::try_from(prepared_mutations.len())
                            .map_err(|_| preflight_invalid(plan.request(), None))?;
                        prepared_mutations.push(PreparedMutation {
                            mutation: JournalMutation {
                                index,
                                path,
                                path_identity_key: claim.path_identity_key.clone(),
                                action: MutationAction::Delete,
                                checkpoint: MutationCheckpoint::Planned,
                                previous_sha256: Some(claim.sha256.clone()),
                                expected_sha256: None,
                                staging_path: None,
                                staging_sha256: None,
                                backup_path: Some(
                                    generated_path("backup", index)
                                        .map_err(|_| preflight_invalid(plan.request(), None))?,
                                ),
                                backup_sha256: None,
                            },
                            source: None,
                        });
                        report_files.push(preflight_from_claim(
                            &claim,
                            PreflightFileAction::Delete,
                            true,
                        ));
                    }
                    UninstallAction::AlreadyMissing { .. } => {
                        manifest_only_observations.push(observation);
                        claims.remove(&claim.path_identity_key);
                        report_files.push(preflight_from_claim(
                            &claim,
                            PreflightFileAction::AlreadyMissing,
                            false,
                        ));
                    }
                    UninstallAction::Blocked(conflict) => removal_conflicts.push(conflict),
                }
            }
            if !removal_conflicts.is_empty() {
                let conflict = ConflictReport::new(ConflictReportPayload {
                    installation_id: plan.request().intent().installation_id.clone(),
                    conflicts: removal_conflicts,
                })
                .map_err(|_| preflight_invalid(plan.request(), None))?;
                return Err(PreflightFailure {
                    error: Box::new(product_error(
                        conflict_code(&conflict),
                        "lifecycle.external_modification",
                        Some(plan.request().operation_id()),
                        Some(OperationPhase::Preflight),
                        true,
                        RecoveryAction::ResolveConflict,
                    )),
                    conflict: Some(Box::new(conflict)),
                    report: None,
                });
            }
        }
        let ledger = InstallationClaimsLedger::new(InstallationClaimsLedgerPayload {
            installation_id: plan.request().intent().installation_id.clone(),
            manifest_generation: generation,
            updated_at_ms: record.updated_at_ms,
            claims: claims.into_values().collect(),
        })
        .map_err(|_| preflight_invalid(plan.request(), None))?;
        let installed = InstalledModRecord::new(InstalledModPayload {
            instance_id: plan.metadata().instance_id.clone(),
            mod_id: plan.metadata().mod_id.clone(),
            installation_id: plan.request().intent().installation_id.clone(),
            display_name: plan.metadata().display_name.clone(),
            version: plan.metadata().version.clone(),
            provider: plan.metadata().provider.clone(),
            archive_sha256: plan.metadata().archive_sha256.clone(),
            file_plan_fingerprint: plan.source_fingerprint().to_owned(),
            manifest_generation: generation,
            installed_at_ms: previous_record
                .as_ref()
                .map_or(record.created_at_ms, |installed| installed.installed_at_ms),
            updated_at_ms: record.updated_at_ms,
            files: plan
                .files()
                .iter()
                .map(|file| InstalledFileRef {
                    path: file.path.clone(),
                    path_identity_key: file.path_identity_key.clone(),
                    expected_sha256: file.sha256.to_ascii_lowercase(),
                })
                .collect(),
        })
        .map_err(|_| preflight_invalid(plan.request(), None))?;
        let mut records = previous_manifest
            .as_ref()
            .map_or_else(Vec::new, |manifest| {
                manifest
                    .records
                    .iter()
                    .filter(|installed| installed.instance_id != plan.metadata().instance_id)
                    .cloned()
                    .collect()
            });
        for existing in &mut records {
            existing
                .try_update(|payload| {
                    payload.manifest_generation = generation;
                    payload.updated_at_ms = record.updated_at_ms;
                })
                .map_err(|_| preflight_invalid(plan.request(), None))?;
        }
        records.push(installed);
        let target_manifest = InstallationManifest::new(records, ledger)
            .map_err(|_| preflight_invalid(plan.request(), None))?;
        let backup_files = prepared_mutations
            .iter()
            .filter(|mutation| mutation.mutation.backup_path.is_some())
            .count() as u64;
        Ok(PreparedOperation {
            request: plan.request().clone(),
            record,
            lease,
            previous_manifest,
            target_manifest,
            transaction_root,
            manifest_only_observations,
            mutations: prepared_mutations,
            preflight: PreflightReport {
                operation_id: plan.request().operation_id().to_owned(),
                installation_id: plan.request().intent().installation_id.clone(),
                kind: plan.request().intent().kind,
                provider: Some(plan.metadata().provider.clone()),
                version: plan.metadata().version.clone(),
                file_plan_fingerprint: Some(plan.fingerprint().to_owned()),
                files: report_files,
                staging_bytes: plan.staging_bytes(),
                backup_files,
            },
            profile_commit: None,
        })
    }

    pub(super) fn preflight_uninstall<W: LifecycleWorkspace>(
        &self,
        request: &OperationRequest,
        record: OperationRecord,
        lease: OperationLease,
        workspace: &W,
    ) -> Result<PreparedOperation, PreflightFailure> {
        let transaction_root = workspace
            .transaction_root_identity()
            .map_err(|error| preflight_filesystem_error(request, error, None))?;
        let previous_manifest = self
            .store
            .manifest(&request.intent().installation_id)
            .map_err(|_| preflight_internal(request, None))?
            .ok_or_else(|| preflight_invalid(request, None))?;
        let owner = request
            .intent()
            .mod_instance_id
            .as_deref()
            .ok_or_else(|| preflight_invalid(request, None))?;
        let installed = previous_manifest
            .records
            .iter()
            .find(|installed| installed.instance_id == owner)
            .cloned()
            .ok_or_else(|| preflight_invalid(request, None))?;
        let generation = previous_manifest
            .generation()
            .checked_add(1)
            .ok_or_else(|| preflight_invalid(request, None))?;
        let mut claims: BTreeMap<String, FileClaim> = previous_manifest
            .ledger
            .claims
            .iter()
            .cloned()
            .map(|claim| (claim.path_identity_key.clone(), claim))
            .collect();
        let mut prepared_mutations = Vec::new();
        let mut manifest_only_observations = Vec::with_capacity(installed.files.len());
        let mut report_files = Vec::new();
        let mut conflicts = Vec::new();
        for file in &installed.files {
            let claim = claims
                .get(&file.path_identity_key)
                .cloned()
                .ok_or_else(|| preflight_invalid(request, None))?;
            let observation = workspace
                .observe_preflight_no_follow(&transaction_root, &file.path)
                .map_err(|error| preflight_filesystem_error(request, error, None))?;
            let action =
                plan_uninstall_claim(owner, &claim, &transaction_root, observation.clone())
                    .map_err(|_| preflight_invalid(request, None))?;
            match action {
                UninstallAction::KeepForOtherOwners(next) => {
                    manifest_only_observations.push(observation);
                    claims.insert(next.path_identity_key.clone(), next.clone());
                    report_files.push(preflight_from_claim(
                        &claim,
                        PreflightFileAction::KeepForOtherOwners,
                        false,
                    ));
                }
                UninstallAction::Delete { path } => {
                    claims.remove(&claim.path_identity_key);
                    let index = u32::try_from(prepared_mutations.len())
                        .map_err(|_| preflight_invalid(request, None))?;
                    prepared_mutations.push(PreparedMutation {
                        mutation: JournalMutation {
                            index,
                            path: path.clone(),
                            path_identity_key: claim.path_identity_key.clone(),
                            action: MutationAction::Delete,
                            checkpoint: MutationCheckpoint::Planned,
                            previous_sha256: Some(claim.sha256.clone()),
                            expected_sha256: None,
                            staging_path: None,
                            staging_sha256: None,
                            backup_path: Some(
                                generated_path("backup", index)
                                    .map_err(|_| preflight_invalid(request, None))?,
                            ),
                            backup_sha256: None,
                        },
                        source: None,
                    });
                    report_files.push(preflight_from_claim(
                        &claim,
                        PreflightFileAction::Delete,
                        true,
                    ));
                }
                UninstallAction::AlreadyMissing { .. } => {
                    manifest_only_observations.push(observation);
                    claims.remove(&claim.path_identity_key);
                    report_files.push(preflight_from_claim(
                        &claim,
                        PreflightFileAction::AlreadyMissing,
                        false,
                    ));
                }
                UninstallAction::Blocked(conflict) => conflicts.push(conflict),
            }
        }
        if !conflicts.is_empty() {
            let conflict = ConflictReport::new(ConflictReportPayload {
                installation_id: request.intent().installation_id.clone(),
                conflicts,
            })
            .map_err(|_| preflight_invalid(request, None))?;
            return Err(PreflightFailure {
                error: Box::new(product_error(
                    conflict_code(&conflict),
                    "lifecycle.external_modification",
                    Some(request.operation_id()),
                    Some(OperationPhase::Preflight),
                    true,
                    RecoveryAction::ResolveConflict,
                )),
                conflict: Some(Box::new(conflict)),
                report: None,
            });
        }
        let ledger = InstallationClaimsLedger::new(InstallationClaimsLedgerPayload {
            installation_id: request.intent().installation_id.clone(),
            manifest_generation: generation,
            updated_at_ms: record.updated_at_ms,
            claims: claims.into_values().collect(),
        })
        .map_err(|_| preflight_invalid(request, None))?;
        let mut records = previous_manifest
            .records
            .iter()
            .filter(|candidate| candidate.instance_id != owner)
            .cloned()
            .collect::<Vec<_>>();
        for existing in &mut records {
            existing
                .try_update(|payload| {
                    payload.manifest_generation = generation;
                    payload.updated_at_ms = record.updated_at_ms;
                })
                .map_err(|_| preflight_invalid(request, None))?;
        }
        let target_manifest = InstallationManifest::new(records, ledger)
            .map_err(|_| preflight_invalid(request, None))?;
        let backup_files = prepared_mutations.len() as u64;
        Ok(PreparedOperation {
            request: request.clone(),
            record,
            lease,
            previous_manifest: Some(previous_manifest),
            target_manifest,
            transaction_root,
            manifest_only_observations,
            mutations: prepared_mutations,
            preflight: PreflightReport {
                operation_id: request.operation_id().to_owned(),
                installation_id: request.intent().installation_id.clone(),
                kind: LifecycleOperationKind::Uninstall,
                provider: Some(installed.provider.clone()),
                version: installed.version.clone(),
                file_plan_fingerprint: Some(installed.file_plan_fingerprint.clone()),
                files: report_files,
                staging_bytes: 0,
                backup_files,
            },
            profile_commit: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn preflight_profile_switch<W: LifecycleWorkspace>(
        &self,
        request: &OperationRequest,
        plan: &ProfileSwitchPlan,
        target_lock: &ProfileLockfile,
        resolved: &[ValidatedInstallPlan],
        record: OperationRecord,
        lease: OperationLease,
        workspace: &W,
    ) -> Result<PreparedOperation, PreflightFailure> {
        let transaction_root = workspace
            .transaction_root_identity()
            .map_err(|error| preflight_filesystem_error(request, error, None))?;
        let previous_manifest = self
            .store
            .manifest(plan.installation_id())
            .map_err(|_| preflight_internal(request, None))?;
        let previous_profile = self
            .store
            .active_profile(plan.installation_id())
            .map_err(|_| preflight_internal(request, None))?;
        let profile_preflight = plan.preflight(previous_manifest.as_ref(), resolved);
        if profile_preflight.disposition() == ProfilePreflightDisposition::Blocked {
            return Err(preflight_invalid(request, None));
        }
        let previous_profile_matches = match (
            plan.commit_boundary().previous_profile_id(),
            plan.previous_lock_fingerprint(),
            previous_profile.as_ref(),
        ) {
            (None, None, None) => true,
            (Some(profile_id), Some(lock_fingerprint), Some(pointer)) => {
                pointer.profile_id() == profile_id
                    && pointer
                        .lock_fingerprint()
                        .eq_ignore_ascii_case(lock_fingerprint)
                    && previous_manifest.as_ref().is_some_and(|manifest| {
                        pointer.manifest_generation() == manifest.generation()
                            && pointer
                                .manifest_fingerprint()
                                .eq_ignore_ascii_case(&manifest.fingerprint())
                    })
            }
            _ => false,
        };
        if !previous_profile_matches {
            return Err(preflight_invalid(request, None));
        }

        let resolved_by_instance: BTreeMap<_, _> = resolved
            .iter()
            .map(|resolved| (resolved.metadata().instance_id.as_str(), resolved))
            .collect();
        let current_records: BTreeMap<_, _> = previous_manifest
            .iter()
            .flat_map(|manifest| &manifest.records)
            .map(|installed| (installed.instance_id.clone(), installed.clone()))
            .collect();
        let current_claims: BTreeMap<_, _> = previous_manifest
            .iter()
            .flat_map(|manifest| &manifest.ledger.claims)
            .map(|claim| (claim.path_identity_key.clone(), claim.clone()))
            .collect();
        let mut simulated_records = current_records.clone();
        let mut simulated_claims = current_claims.clone();
        let mut sources_by_identity = BTreeMap::<String, StagingSource>::new();
        let mut effect_sequence_by_identity = BTreeMap::<String, u32>::new();

        for operation in profile_preflight.operations() {
            match operation.kind() {
                LifecycleOperationKind::Uninstall => {
                    simulated_records
                        .remove(operation.instance_id())
                        .ok_or_else(|| preflight_invalid(request, None))?;
                    let mut released = Vec::new();
                    for (identity_key, claim) in &mut simulated_claims {
                        if claim.owners.remove(operation.instance_id()) && claim.owners.is_empty() {
                            released.push(identity_key.clone());
                        }
                    }
                    for identity_key in released {
                        simulated_claims.remove(&identity_key);
                        effect_sequence_by_identity.insert(identity_key, operation.sequence());
                    }
                }
                LifecycleOperationKind::Install | LifecycleOperationKind::Update => {
                    let child = resolved_by_instance
                        .get(operation.instance_id())
                        .copied()
                        .ok_or_else(|| preflight_invalid(request, None))?;
                    if operation.kind() == LifecycleOperationKind::Install
                        && simulated_records.contains_key(operation.instance_id())
                        || operation.kind() == LifecycleOperationKind::Update
                            && !simulated_records.contains_key(operation.instance_id())
                    {
                        return Err(preflight_invalid(request, None));
                    }
                    if operation.kind() == LifecycleOperationKind::Update {
                        simulated_records.remove(operation.instance_id());
                        let mut released = Vec::new();
                        for (identity_key, claim) in &mut simulated_claims {
                            if claim.owners.remove(operation.instance_id())
                                && claim.owners.is_empty()
                            {
                                released.push(identity_key.clone());
                            }
                        }
                        for identity_key in released {
                            simulated_claims.remove(&identity_key);
                            effect_sequence_by_identity.insert(identity_key, operation.sequence());
                        }
                    }
                    for file in child.files() {
                        let changes_content = match simulated_claims
                            .get_mut(&file.path_identity_key)
                        {
                            Some(claim)
                                if claim.path == file.path
                                    && claim.sha256.eq_ignore_ascii_case(&file.sha256) =>
                            {
                                claim.owners.insert(operation.instance_id().to_owned());
                                false
                            }
                            Some(claim) if claim.owners.is_empty() => {
                                *claim = FileClaim {
                                    path: file.path.clone(),
                                    path_identity_key: file.path_identity_key.clone(),
                                    sha256: file.sha256.to_ascii_lowercase(),
                                    owners: BTreeSet::from([operation.instance_id().to_owned()]),
                                };
                                true
                            }
                            Some(_) => return Err(preflight_invalid(request, None)),
                            None => {
                                simulated_claims.insert(
                                    file.path_identity_key.clone(),
                                    FileClaim {
                                        path: file.path.clone(),
                                        path_identity_key: file.path_identity_key.clone(),
                                        sha256: file.sha256.to_ascii_lowercase(),
                                        owners: BTreeSet::from([operation
                                            .instance_id()
                                            .to_owned()]),
                                    },
                                );
                                true
                            }
                        };
                        if changes_content {
                            sources_by_identity
                                .insert(file.path_identity_key.clone(), file.source.clone());
                            effect_sequence_by_identity
                                .insert(file.path_identity_key.clone(), operation.sequence());
                        }
                    }
                    let installed_at_ms = current_records
                        .get(operation.instance_id())
                        .map_or(record.created_at_ms, |installed| installed.installed_at_ms);
                    simulated_records.insert(
                        operation.instance_id().to_owned(),
                        InstalledModRecord::new(InstalledModPayload {
                            instance_id: child.metadata().instance_id.clone(),
                            mod_id: child.metadata().mod_id.clone(),
                            installation_id: plan.installation_id().to_owned(),
                            display_name: child.metadata().display_name.clone(),
                            version: child.metadata().version.clone(),
                            provider: child.metadata().provider.clone(),
                            archive_sha256: child.metadata().archive_sha256.clone(),
                            file_plan_fingerprint: child.source_fingerprint().to_owned(),
                            manifest_generation: 1,
                            installed_at_ms,
                            updated_at_ms: record.updated_at_ms,
                            files: child
                                .files()
                                .iter()
                                .map(|file| InstalledFileRef {
                                    path: file.path.clone(),
                                    path_identity_key: file.path_identity_key.clone(),
                                    expected_sha256: file.sha256.to_ascii_lowercase(),
                                })
                                .collect(),
                        })
                        .map_err(|_| preflight_invalid(request, None))?,
                    );
                }
                _ => return Err(preflight_invalid(request, None)),
            }
        }

        let target_instances: BTreeSet<_> = target_lock
            .mods
            .iter()
            .map(|locked| locked.instance_id.as_str())
            .collect();
        if simulated_records.len() != target_instances.len()
            || simulated_records
                .keys()
                .any(|instance| !target_instances.contains(instance.as_str()))
        {
            return Err(preflight_invalid(request, None));
        }
        let exact_noop = plan.is_noop()
            && plan.commit_boundary().previous_profile_id() == Some(plan.target_profile_id())
            && plan.previous_lock_fingerprint().is_some_and(|fingerprint| {
                fingerprint.eq_ignore_ascii_case(plan.target_lock_fingerprint())
            });
        let target_manifest = if exact_noop {
            previous_manifest
                .clone()
                .ok_or_else(|| preflight_invalid(request, None))?
        } else {
            let generation = next_manifest_generation(previous_manifest.as_ref())
                .map_err(|_| preflight_invalid(request, None))?;
            for installed in simulated_records.values_mut() {
                installed
                    .try_update(|payload| {
                        payload.manifest_generation = generation;
                        payload.updated_at_ms = record.updated_at_ms;
                    })
                    .map_err(|_| preflight_invalid(request, None))?;
            }
            let ledger = InstallationClaimsLedger::new(InstallationClaimsLedgerPayload {
                installation_id: plan.installation_id().to_owned(),
                manifest_generation: generation,
                updated_at_ms: record.updated_at_ms,
                claims: simulated_claims.values().cloned().collect(),
            })
            .map_err(|_| preflight_invalid(request, None))?;
            InstallationManifest::new(simulated_records.into_values().collect(), ledger)
                .map_err(|_| preflight_invalid(request, None))?
        };
        validate_target_profile_manifest(target_lock, &target_manifest)
            .map_err(|_| preflight_invalid(request, None))?;

        let target_claims: BTreeMap<_, _> = target_manifest
            .ledger
            .claims
            .iter()
            .map(|claim| (claim.path_identity_key.clone(), claim))
            .collect();
        let mut identities_by_path = BTreeMap::<ValidatedRelativePath, String>::new();
        for claim in current_claims
            .values()
            .chain(target_claims.values().copied())
        {
            if identities_by_path
                .insert(claim.path.clone(), claim.path_identity_key.clone())
                .is_some_and(|existing| existing != claim.path_identity_key)
            {
                return Err(preflight_invalid(request, None));
            }
        }
        let mut ordered_identities: BTreeSet<_> = current_claims.keys().cloned().collect();
        ordered_identities.extend(target_claims.keys().cloned());
        let mut ordered_identities: Vec<_> = ordered_identities.into_iter().collect();
        ordered_identities.sort_by(|left, right| {
            effect_sequence_by_identity
                .get(left)
                .copied()
                .unwrap_or(u32::MAX)
                .cmp(
                    &effect_sequence_by_identity
                        .get(right)
                        .copied()
                        .unwrap_or(u32::MAX),
                )
                .then_with(|| left.cmp(right))
        });
        let mut prepared_mutations = Vec::new();
        let mut manifest_only_observations = Vec::new();
        let mut report_files = Vec::new();
        for identity_key in ordered_identities {
            let before = current_claims.get(&identity_key);
            let after = target_claims.get(&identity_key).copied();
            if before
                .zip(after)
                .is_some_and(|(before, after)| before.path != after.path)
            {
                return Err(preflight_invalid(request, None));
            }
            let claim = after
                .or(before)
                .ok_or_else(|| preflight_invalid(request, None))?;
            let observation = workspace
                .observe_preflight_no_follow(&transaction_root, &claim.path)
                .map_err(|error| preflight_filesystem_error(request, error, None))?;
            validate_preflight_observation(
                &observation,
                &transaction_root,
                &claim.path,
                &identity_key,
            )
            .map_err(|error| preflight_filesystem_error(request, error, None))?;
            let adopted_previous_sha = if before.is_none() {
                match &observation.state {
                    ObservedFileState::Regular { sha256, .. }
                        if resolved.iter().any(|child| {
                            child.files().iter().any(|file| {
                                file.path_identity_key == identity_key
                                    && file.expected_previous_sha256.as_deref().is_some_and(
                                        |expected| expected.eq_ignore_ascii_case(sha256),
                                    )
                            })
                        }) =>
                    {
                        Some(sha256.clone())
                    }
                    _ => None,
                }
            } else {
                None
            };
            let already_missing = before.is_some_and(|before| {
                after.is_none()
                    && before.owners.len() == 1
                    && observation.state == ObservedFileState::Missing
            });
            let observed_matches_before = match before {
                Some(before) => {
                    state_has_hash(&observation.state, &before.sha256) || already_missing
                }
                None => {
                    observation.state == ObservedFileState::Missing
                        || adopted_previous_sha.is_some()
                }
            };
            if !observed_matches_before {
                let conflict = ConflictReport::new(ConflictReportPayload {
                    installation_id: plan.installation_id().to_owned(),
                    conflicts: vec![FileConflict {
                        path: claim.path.clone(),
                        path_identity_key: identity_key.clone(),
                        reason: ConflictReason::ExternalModification,
                        expected_sha256: before.map(|claim| claim.sha256.clone()),
                        actual_sha256: match &observation.state {
                            ObservedFileState::Regular { sha256, .. } => Some(sha256.clone()),
                            _ => None,
                        },
                        proposed_sha256: after.map(|claim| claim.sha256.clone()),
                        existing_owners: before
                            .map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
                        requesting_owner: plan.target_profile_id().to_owned(),
                    }],
                })
                .map_err(|_| preflight_invalid(request, None))?;
                return Err(PreflightFailure {
                    error: Box::new(product_error(
                        ProductErrorCode::ExternalModification,
                        "lifecycle.external_modification",
                        Some(request.operation_id()),
                        Some(OperationPhase::Preflight),
                        true,
                        RecoveryAction::ResolveConflict,
                    )),
                    conflict: Some(Box::new(conflict)),
                    report: None,
                });
            }
            let logical_previous_sha256 = before
                .map(|claim| claim.sha256.clone())
                .or_else(|| adopted_previous_sha.clone());
            let physical_previous_sha256 = (!already_missing)
                .then(|| logical_previous_sha256.clone())
                .flatten();
            let mutation_action = match (physical_previous_sha256.as_deref(), after) {
                (None, Some(_)) if observation.state == ObservedFileState::Missing => {
                    Some(MutationAction::Create)
                }
                (None, Some(_)) => return Err(preflight_invalid(request, None)),
                (Some(previous), Some(after)) if !previous.eq_ignore_ascii_case(&after.sha256) => {
                    Some(MutationAction::Replace)
                }
                (Some(_), None) => Some(MutationAction::Delete),
                _ => None,
            };
            let report_action = match mutation_action {
                Some(MutationAction::Create) => PreflightFileAction::Create,
                Some(MutationAction::Replace) => PreflightFileAction::Replace,
                Some(MutationAction::Delete) => PreflightFileAction::Delete,
                None => PreflightFileAction::Unchanged,
            };
            report_files.push(PreflightFile {
                path: claim.path.clone(),
                path_identity_key: identity_key.clone(),
                action: report_action,
                previous_sha256: logical_previous_sha256,
                proposed_sha256: after.map(|claim| claim.sha256.clone()),
                existing_owners: before.map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
                backup_required: matches!(
                    mutation_action,
                    Some(MutationAction::Replace | MutationAction::Delete)
                ),
            });
            let Some(action) = mutation_action else {
                manifest_only_observations.push(observation);
                continue;
            };
            let index = u32::try_from(prepared_mutations.len())
                .map_err(|_| preflight_invalid(request, None))?;
            let expected_sha256 = after.map(|claim| claim.sha256.clone());
            let source = expected_sha256
                .as_ref()
                .map(|_| {
                    sources_by_identity
                        .get(&identity_key)
                        .cloned()
                        .ok_or_else(|| preflight_invalid(request, None))
                })
                .transpose()?;
            prepared_mutations.push(PreparedMutation {
                mutation: JournalMutation {
                    index,
                    path: claim.path.clone(),
                    path_identity_key: identity_key,
                    action,
                    checkpoint: MutationCheckpoint::Planned,
                    previous_sha256: physical_previous_sha256,
                    expected_sha256,
                    staging_path: (action != MutationAction::Delete)
                        .then(|| generated_path("staging", index))
                        .transpose()
                        .map_err(|_| preflight_invalid(request, None))?,
                    staging_sha256: None,
                    backup_path: matches!(action, MutationAction::Replace | MutationAction::Delete)
                        .then(|| generated_path("backup", index))
                        .transpose()
                        .map_err(|_| preflight_invalid(request, None))?,
                    backup_sha256: None,
                },
                source,
            });
        }
        let target_profile = ActiveProfilePointer::new(
            plan.installation_id(),
            plan.target_profile_id(),
            plan.target_lock_fingerprint(),
            &target_manifest,
        )
        .map_err(|_| preflight_invalid(request, None))?;
        let staging_bytes = resolved
            .iter()
            .try_fold(0_u64, |total, child| {
                total.checked_add(child.staging_bytes())
            })
            .ok_or_else(|| preflight_invalid(request, None))?;
        let backup_files = prepared_mutations
            .iter()
            .filter(|mutation| mutation.mutation.backup_path.is_some())
            .count() as u64;
        Ok(PreparedOperation {
            request: request.clone(),
            record,
            lease,
            previous_manifest,
            target_manifest,
            transaction_root,
            manifest_only_observations,
            mutations: prepared_mutations,
            preflight: PreflightReport {
                operation_id: request.operation_id().to_owned(),
                installation_id: plan.installation_id().to_owned(),
                kind: LifecycleOperationKind::ProfileSwitch,
                provider: None,
                version: None,
                file_plan_fingerprint: Some(plan.fingerprint().to_owned()),
                files: report_files,
                staging_bytes,
                backup_files,
            },
            profile_commit: Some(PreparedProfileCommit {
                plan_fingerprint: plan.fingerprint().to_owned(),
                previous: previous_profile,
                target: target_profile,
                exact_noop,
            }),
        })
    }

    pub(super) fn preflight_repair<W: LifecycleWorkspace>(
        &self,
        plan: &ValidatedRepairPlan,
        record: OperationRecord,
        lease: OperationLease,
        workspace: &W,
    ) -> Result<PreparedOperation, PreflightFailure> {
        let request = plan.request();
        let transaction_root = workspace
            .transaction_root_identity()
            .map_err(|error| preflight_filesystem_error(request, error, None))?;
        let previous_manifest = self
            .store
            .manifest(&request.intent().installation_id)
            .map_err(|_| preflight_internal(request, None))?
            .ok_or_else(|| preflight_invalid(request, None))?;
        if previous_manifest.generation() != plan.manifest_generation() {
            return Err(preflight_maintenance_changed(request, None));
        }
        let instance_id = request
            .intent()
            .mod_instance_id
            .as_deref()
            .ok_or_else(|| preflight_invalid(request, None))?;
        let installed = previous_manifest
            .records
            .iter()
            .find(|installed| installed.instance_id == instance_id)
            .cloned()
            .ok_or_else(|| preflight_invalid(request, None))?;
        let installed_files: BTreeMap<_, _> = installed
            .files
            .iter()
            .map(|file| (file.path_identity_key.as_str(), file))
            .collect();
        if plan.files().is_empty()
            || plan.files().iter().any(|file| {
                file.source != plan.source().staging_source(&file.path)
                    || installed_files
                        .get(file.path_identity_key.as_str())
                        .is_none_or(|installed| {
                            installed.path != file.path
                                || !installed.expected_sha256.eq_ignore_ascii_case(&file.sha256)
                        })
            })
        {
            return Err(preflight_invalid(request, None));
        }
        let planned: BTreeMap<_, _> = plan
            .files()
            .iter()
            .map(|file| (file.path_identity_key.as_str(), file))
            .collect();
        let mut mutations = Vec::with_capacity(plan.files().len());
        let mut manifest_only_observations = Vec::new();
        let mut report_files = Vec::with_capacity(installed.files.len());
        for installed_file in &installed.files {
            let observation = workspace
                .observe_preflight_no_follow(&transaction_root, &installed_file.path)
                .map_err(|error| preflight_filesystem_error(request, error, None))?;
            validate_preflight_observation(
                &observation,
                &transaction_root,
                &installed_file.path,
                &installed_file.path_identity_key,
            )
            .map_err(|error| preflight_filesystem_error(request, error, None))?;
            if let Some(file) = planned.get(installed_file.path_identity_key.as_str()) {
                if observation.state != ObservedFileState::Missing {
                    return Err(preflight_maintenance_changed(request, None));
                }
                let index =
                    u32::try_from(mutations.len()).map_err(|_| preflight_invalid(request, None))?;
                mutations.push(PreparedMutation {
                    mutation: JournalMutation {
                        index,
                        path: file.path.clone(),
                        path_identity_key: file.path_identity_key.clone(),
                        action: MutationAction::Create,
                        checkpoint: MutationCheckpoint::Planned,
                        previous_sha256: None,
                        expected_sha256: Some(file.sha256.to_ascii_lowercase()),
                        staging_path: Some(
                            generated_path("staging", index)
                                .map_err(|_| preflight_invalid(request, None))?,
                        ),
                        staging_sha256: None,
                        backup_path: None,
                        backup_sha256: None,
                    },
                    source: Some(file.source.clone()),
                });
                report_files.push(PreflightFile {
                    path: file.path.clone(),
                    path_identity_key: file.path_identity_key.clone(),
                    action: PreflightFileAction::Create,
                    previous_sha256: None,
                    proposed_sha256: Some(file.sha256.to_ascii_lowercase()),
                    existing_owners: previous_manifest
                        .ledger
                        .claims
                        .iter()
                        .find(|claim| claim.path_identity_key == file.path_identity_key)
                        .map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
                    backup_required: false,
                });
            } else {
                validate_regular_snapshot(
                    &observation,
                    &transaction_root,
                    &installed_file.path,
                    Some(&installed_file.path_identity_key),
                    &installed_file.expected_sha256,
                )
                .map_err(|error| preflight_filesystem_error(request, error, None))?;
                manifest_only_observations.push(observation);
                report_files.push(PreflightFile {
                    path: installed_file.path.clone(),
                    path_identity_key: installed_file.path_identity_key.clone(),
                    action: PreflightFileAction::Unchanged,
                    previous_sha256: Some(installed_file.expected_sha256.clone()),
                    proposed_sha256: Some(installed_file.expected_sha256.clone()),
                    existing_owners: previous_manifest
                        .ledger
                        .claims
                        .iter()
                        .find(|claim| claim.path_identity_key == installed_file.path_identity_key)
                        .map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
                    backup_required: false,
                });
            }
        }
        if mutations.len() != plan.files().len() {
            return Err(preflight_invalid(request, None));
        }
        let next_generation = previous_manifest
            .generation()
            .checked_add(1)
            .ok_or_else(|| preflight_invalid(request, None))?;
        let target_manifest = rebase_manifest(
            Some(&previous_manifest),
            &request.intent().installation_id,
            next_generation,
            record.updated_at_ms,
        )
        .map_err(|_| preflight_invalid(request, None))?;
        Ok(PreparedOperation {
            request: request.clone(),
            record,
            lease,
            previous_manifest: Some(previous_manifest),
            target_manifest,
            transaction_root,
            manifest_only_observations,
            mutations,
            preflight: PreflightReport {
                operation_id: request.operation_id().to_owned(),
                installation_id: request.intent().installation_id.clone(),
                kind: LifecycleOperationKind::Repair,
                provider: Some(installed.provider.clone()),
                version: installed.version.clone(),
                file_plan_fingerprint: Some(installed.file_plan_fingerprint.clone()),
                files: report_files,
                staging_bytes: plan.files().iter().map(|file| file.size_bytes).sum(),
                backup_files: 0,
            },
            profile_commit: None,
        })
    }

    pub(super) fn preflight_restore<W: LifecycleWorkspace>(
        &self,
        request: OperationRequest,
        record: OperationRecord,
        lease: OperationLease,
        generation: &RecoveryGenerationSnapshot,
        now_ms: u64,
        workspace: &W,
    ) -> Result<PreparedOperation, PreflightFailure> {
        let transaction_root = workspace
            .transaction_root_identity()
            .map_err(|error| preflight_filesystem_error(&request, error, None))?;
        let current = self
            .store
            .manifest(&request.intent().installation_id)
            .map_err(|_| preflight_internal(&request, None))?
            .ok_or_else(|| preflight_invalid(&request, None))?;
        let next_generation = current
            .generation()
            .checked_add(1)
            .ok_or_else(|| preflight_invalid(&request, None))?;
        let target = rebase_manifest(
            generation.previous_manifest.as_ref(),
            &request.intent().installation_id,
            next_generation,
            now_ms,
        )
        .map_err(|_| preflight_invalid(&request, None))?;
        let current_claims: BTreeMap<_, _> = current
            .ledger
            .claims
            .iter()
            .map(|claim| (claim.path_identity_key.clone(), claim))
            .collect();
        let target_claims: BTreeMap<_, _> = target
            .ledger
            .claims
            .iter()
            .map(|claim| (claim.path_identity_key.clone(), claim))
            .collect();
        let source_journal = self
            .store
            .journal_by_operation(&generation.operation_id)
            .map_err(|_| preflight_internal(&request, None))?;
        let identities: BTreeSet<_> = current_claims
            .keys()
            .chain(target_claims.keys())
            .cloned()
            .collect();
        let mut mutations = Vec::new();
        let mut manifest_only_observations = Vec::new();
        let mut report_files = Vec::new();
        for identity_key in identities {
            let before = current_claims.get(&identity_key).copied();
            let after = target_claims.get(&identity_key).copied();
            let path = before
                .map(|claim| &claim.path)
                .or_else(|| after.map(|claim| &claim.path))
                .ok_or_else(|| preflight_invalid(&request, None))?;
            if before.is_some_and(|claim| after.is_some_and(|next| claim.path != next.path)) {
                return Err(preflight_invalid(&request, None));
            }
            let observation = workspace
                .observe_preflight_no_follow(&transaction_root, path)
                .map_err(|error| preflight_filesystem_error(&request, error, None))?;
            validate_preflight_observation(&observation, &transaction_root, path, &identity_key)
                .map_err(|error| preflight_filesystem_error(&request, error, None))?;
            require_claim_observation(before, &observation)
                .map_err(|error| preflight_filesystem_error(&request, error, None))?;
            let (action, report_action, source) = match (before, after) {
                (Some(_before), None) => (
                    Some(MutationAction::Delete),
                    PreflightFileAction::Delete,
                    None,
                ),
                (None, Some(after)) => (
                    Some(MutationAction::Create),
                    PreflightFileAction::Create,
                    Some(recovery_source(generation, source_journal.as_ref(), after)?),
                ),
                (Some(before), Some(after))
                    if !before.sha256.eq_ignore_ascii_case(&after.sha256) =>
                {
                    (
                        Some(MutationAction::Replace),
                        PreflightFileAction::Replace,
                        Some(recovery_source(generation, source_journal.as_ref(), after)?),
                    )
                }
                (Some(_), Some(_)) => (None, PreflightFileAction::Unchanged, None),
                (None, None) => return Err(preflight_invalid(&request, None)),
            };
            if action.is_none() {
                manifest_only_observations.push(observation);
            }
            if let Some(action) = action {
                let index = u32::try_from(mutations.len())
                    .map_err(|_| preflight_invalid(&request, None))?;
                mutations.push(PreparedMutation {
                    mutation: JournalMutation {
                        index,
                        path: path.clone(),
                        path_identity_key: identity_key.clone(),
                        action,
                        checkpoint: MutationCheckpoint::Planned,
                        previous_sha256: before.map(|claim| claim.sha256.clone()),
                        expected_sha256: after.map(|claim| claim.sha256.clone()),
                        staging_path: (action != MutationAction::Delete)
                            .then(|| generated_path("staging", index))
                            .transpose()
                            .map_err(|_| preflight_invalid(&request, None))?,
                        staging_sha256: None,
                        backup_path: (action != MutationAction::Create)
                            .then(|| generated_path("backup", index))
                            .transpose()
                            .map_err(|_| preflight_invalid(&request, None))?,
                        backup_sha256: None,
                    },
                    source,
                });
            }
            report_files.push(PreflightFile {
                path: path.clone(),
                path_identity_key: identity_key,
                action: report_action,
                previous_sha256: before.map(|claim| claim.sha256.clone()),
                proposed_sha256: after.map(|claim| claim.sha256.clone()),
                existing_owners: before.map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
                backup_required: matches!(
                    action,
                    Some(MutationAction::Replace | MutationAction::Delete)
                ),
            });
        }
        Ok(PreparedOperation {
            request: request.clone(),
            record,
            lease,
            previous_manifest: Some(current),
            target_manifest: target,
            transaction_root,
            manifest_only_observations,
            preflight: PreflightReport {
                operation_id: request.operation_id().to_owned(),
                installation_id: request.intent().installation_id.clone(),
                kind: LifecycleOperationKind::Recover,
                provider: None,
                version: None,
                file_plan_fingerprint: request.intent().file_plan_fingerprint.clone(),
                staging_bytes: 0,
                backup_files: mutations
                    .iter()
                    .filter(|mutation| mutation.mutation.backup_path.is_some())
                    .count() as u64,
                files: report_files,
            },
            mutations,
            profile_commit: None,
        })
    }
}
