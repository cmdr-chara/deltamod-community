use super::*;

mod profile_switch;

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
